// Raw-frame HTTP/2 probe against a live apiserver: measures the memory the server holds for
// request-body bytes that arrive before any request-level admission, and per-connection RSS.
//
//   cargo bench -p u7s-apiserver --bench h2_preadmission -- \
//       --addr 127.0.0.1:6444 --ca temp/u7s/ca.crt --pid <apiserver pid> \
//       --mode window|tiny|idle --conns 1,8,32,128 --streams 1,10,100
//
// Modes: `window` sends HEADERS (POST, no credentials) then 4 x 16 KiB DATA frames filling the
// advertised stream window; `tiny` fills the same window with 1-byte DATA frames; `idle` opens
// connections, does one GET /version and holds them. Every probe is capped (--cap-secs, default
// 120) and reports RSS from `ps` for the apiserver pid. `--cert/--key` present a client cert.
// `--streams` is clamped to the server's advertised MAX_CONCURRENT_STREAMS and connection
// window (see `effective_streams`). One size per invocation: restart the apiserver between
// sizes, because the allocator keeps freed pages resident and RSS cannot separate them.

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName};
use rustls::{ClientConfig, RootCertStore};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::Barrier;
use tokio_rustls::TlsConnector;

const PREFACE: &[u8] = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n";
const HEADERS: u8 = 1;
const SETTINGS: u8 = 4;
const WINDOW_UPDATE: u8 = 8;
const DATA: u8 = 0;
const END_STREAM: u8 = 1;
const END_HEADERS: u8 = 4;

struct Args {
    addr: String,
    ca: String,
    pid: String,
    mode: String,
    server_name: String,
    conns: Vec<usize>,
    streams: Vec<usize>,
    cap: Duration,
    hold: Duration,
    cert: Option<(String, String)>,
    tokens: Vec<String>,
}

fn parse_args() -> Args {
    let v: Vec<String> = std::env::args().collect();
    let get = |k: &str| v.iter().position(|a| a == k).map(|i| v[i + 1].clone());
    let list = |s: String| {
        s.split(',')
            .map(|x| x.parse().unwrap())
            .collect::<Vec<usize>>()
    };
    let cert = match (get("--cert"), get("--key")) {
        (Some(c), Some(k)) => Some((c, k)),
        _ => None,
    };
    Args {
        addr: get("--addr").expect("--addr"),
        ca: get("--ca").expect("--ca"),
        pid: get("--pid").expect("--pid"),
        mode: get("--mode").expect("--mode"),
        server_name: get("--server-name").unwrap_or_else(|| "localhost".into()),
        conns: list(get("--conns").unwrap_or_else(|| "1".into())),
        streams: list(get("--streams").unwrap_or_else(|| "1".into())),
        cap: Duration::from_secs(get("--cap-secs").map_or(120, |s| s.parse().unwrap())),
        hold: Duration::from_secs(get("--hold-secs").map_or(5, |s| s.parse().unwrap())),
        cert,
        tokens: get("--tokens-file").map_or(vec![], |f| {
            std::fs::read_to_string(f)
                .unwrap()
                .lines()
                .map(String::from)
                .collect()
        }),
    }
}

fn frame(ty: u8, flags: u8, sid: u32, payload: &[u8]) -> Vec<u8> {
    let n = payload.len();
    let mut f = Vec::with_capacity(9 + n);
    f.extend_from_slice(&[(n >> 16) as u8, (n >> 8) as u8, n as u8, ty, flags]);
    f.extend_from_slice(&sid.to_be_bytes());
    f.extend_from_slice(payload);
    f
}

fn lit(out: &mut Vec<u8>, prefix: &[u8], val: &str) {
    out.extend_from_slice(prefix);
    out.push(val.len() as u8);
    out.extend_from_slice(val.as_bytes());
}

fn request_headers(
    method_post: bool,
    path: &str,
    content_length: Option<usize>,
    token: Option<&str>,
) -> Vec<u8> {
    let mut h = vec![if method_post { 0x83 } else { 0x82 }, 0x87];
    lit(&mut h, &[0x04], path);
    lit(&mut h, &[0x01], "localhost");
    if let Some(t) = token {
        h.extend_from_slice(&[0x0f, 0x08]);
        h.push(0x7f);
        let v = format!("Bearer {t}");
        let mut n = v.len() - 127;
        while n >= 128 {
            h.push((n & 0x7f) as u8 | 0x80);
            n >>= 7;
        }
        h.push(n as u8);
        h.extend_from_slice(v.as_bytes());
    }
    if let Some(cl) = content_length {
        lit(&mut h, &[0x0f, 0x0d], &cl.to_string());
        lit(&mut h, &[0x0f, 0x10], "application/json");
    }
    h
}

async fn read_frame<R: AsyncReadExt + Unpin>(r: &mut R) -> std::io::Result<(u8, u8, u32, Vec<u8>)> {
    let mut h = [0u8; 9];
    r.read_exact(&mut h).await?;
    let n = (h[0] as usize) << 16 | (h[1] as usize) << 8 | h[2] as usize;
    let sid = u32::from_be_bytes([h[5] & 0x7f, h[6], h[7], h[8]]);
    let mut p = vec![0u8; n];
    r.read_exact(&mut p).await?;
    Ok((h[3], h[4], sid, p))
}

#[derive(Default)]
struct Counters {
    resp_headers: AtomicUsize,
    rst: AtomicUsize,
    goaway: AtomicUsize,
    goaway_code: std::sync::atomic::AtomicU32,
    closed: AtomicUsize,
    sent_bytes: AtomicU64,
    planned_bytes: AtomicU64,
    effective_streams: AtomicUsize,
}

fn tls_config(a: &Args) -> Arc<ClientConfig> {
    let mut roots = RootCertStore::empty();
    let pem = std::fs::read(&a.ca).unwrap();
    for c in CertificateDer::pem_slice_iter(&pem) {
        roots.add(c.unwrap()).unwrap();
    }
    let b = ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_root_certificates(roots);
    let mut cfg = match &a.cert {
        Some((c, k)) => {
            let cp = std::fs::read(c).unwrap();
            let chain: Vec<_> = CertificateDer::pem_slice_iter(&cp)
                .map(|c| c.unwrap())
                .collect();
            let key = PrivateKeyDer::from_pem_slice(&std::fs::read(k).unwrap()).unwrap();
            b.with_client_auth_cert(chain, key).unwrap()
        }
        None => b.with_no_client_auth(),
    };
    cfg.alpn_protocols = vec![b"h2".to_vec()];
    Arc::new(cfg)
}

fn ps_field(pid: &str, field: &str) -> String {
    let o = std::process::Command::new("ps")
        .args(["-o", field, "-p", pid])
        .output()
        .expect("ps must run");
    assert!(
        o.status.success(),
        "ps found no process {pid}; the apiserver died or --pid is wrong"
    );
    String::from_utf8_lossy(&o.stdout).trim().to_string()
}

fn assert_is_apiserver(pid: &str) {
    let comm = ps_field(pid, "comm=");
    assert!(
        comm.contains("u7s-apiserver"),
        "--pid {pid} is {comm:?}, not u7s-apiserver"
    );
}

async fn rss_kib(pid: &str) -> u64 {
    let pid = pid.to_string();
    tokio::task::spawn_blocking(move || {
        ps_field(&pid, "rss=")
            .parse()
            .expect("ps rss must be a number")
    })
    .await
    .unwrap()
}

#[allow(clippy::too_many_arguments)]
async fn conn_task(
    a: Arc<Args>,
    tls: Arc<ClientConfig>,
    streams: usize,
    idx: usize,
    ready: Arc<Barrier>,
    go: Arc<Barrier>,
    c: Arc<Counters>,
) {
    let tcp = match TcpStream::connect(&a.addr).await {
        Ok(t) => t,
        Err(_) => {
            c.closed.fetch_add(1, Relaxed);
            ready.wait().await;
            go.wait().await;
            return;
        }
    };
    let token = (!a.tokens.is_empty()).then(|| a.tokens[idx % a.tokens.len()].as_str());
    let name = ServerName::try_from(a.server_name.clone()).unwrap();
    let tls_stream = TlsConnector::from(tls).connect(name, tcp).await.unwrap();
    let (mut r, mut w) = tokio::io::split(tls_stream);
    let mut hello = PREFACE.to_vec();
    hello.extend(frame(SETTINGS, 0, 0, &[]));
    w.write_all(&hello).await.unwrap();

    let mut win: usize = 65535;
    let mut max_streams: usize = usize::MAX;
    let mut conn_win: usize = 65535;
    let (mut got_settings, mut got_wu) = (false, false);
    tokio::time::timeout(Duration::from_secs(5), async {
        while !(got_settings && got_wu) {
            let (ty, fl, sid, p) = read_frame(&mut r).await.expect("handshake read");
            if ty == SETTINGS && fl & 1 == 0 {
                got_settings = true;
                for kv in p.chunks(6) {
                    let v = u32::from_be_bytes([kv[2], kv[3], kv[4], kv[5]]) as usize;
                    match u16::from_be_bytes([kv[0], kv[1]]) {
                        3 => max_streams = v,
                        4 => win = v,
                        _ => {}
                    }
                }
                w.write_all(&frame(SETTINGS, 1, 0, &[])).await.unwrap();
            }
            if ty == WINDOW_UPDATE && sid == 0 {
                got_wu = true;
                conn_win += u32::from_be_bytes([p[0] & 0x7f, p[1], p[2], p[3]]) as usize;
            }
        }
    })
    .await
    .expect("h2 handshake did not deliver SETTINGS and a connection WINDOW_UPDATE in 5s");
    let streams = if a.mode == "idle" {
        streams
    } else {
        streams.min(max_streams).min(conn_win / win)
    };
    c.effective_streams.store(streams, Relaxed);
    if a.mode != "idle" {
        c.planned_bytes.fetch_add((streams * win) as u64, Relaxed);
    }

    if a.mode == "idle" {
        let h = request_headers(false, "/version", None, token);
        w.write_all(&frame(HEADERS, END_HEADERS | END_STREAM, 1, &h))
            .await
            .unwrap();
        loop {
            let (ty, fl, sid, _) = read_frame(&mut r).await.unwrap();
            if sid == 1 && fl & END_STREAM != 0 && (ty == DATA || ty == HEADERS) {
                break;
            }
        }
    }

    let cc = c.clone();
    tokio::spawn(async move {
        loop {
            match read_frame(&mut r).await {
                Ok((1, _, _, _)) => {
                    cc.resp_headers.fetch_add(1, Relaxed);
                }
                Ok((3, _, _, _)) => {
                    cc.rst.fetch_add(1, Relaxed);
                }
                Ok((7, _, _, p)) => {
                    cc.goaway.fetch_add(1, Relaxed);
                    cc.goaway_code
                        .store(u32::from_be_bytes([p[4], p[5], p[6], p[7]]), Relaxed);
                }
                Ok(_) => {}
                Err(_) => {
                    cc.closed.fetch_add(1, Relaxed);
                    return;
                }
            }
        }
    });

    ready.wait().await;
    go.wait().await;
    if a.mode == "idle" {
        tokio::time::sleep(Duration::from_secs(3600)).await;
        return;
    }
    let tiny = a.mode == "tiny";
    let hdr = request_headers(
        true,
        "/api/v1/namespaces/default/configmaps",
        Some(1 << 20),
        token,
    );
    let chunk = vec![0u8; 16384];
    for i in 0..streams {
        let sid = 1 + 2 * i as u32;
        let mut buf = frame(HEADERS, END_HEADERS, sid, &hdr);
        if tiny {
            let one = frame(DATA, 0, sid, &[0]);
            for _ in 0..win {
                buf.extend_from_slice(&one);
            }
        } else {
            let mut left = win;
            while left > 0 {
                let n = left.min(16384);
                buf.extend(frame(DATA, 0, sid, &chunk[..n]));
                left -= n;
            }
        }
        if w.write_all(&buf).await.is_err() {
            return;
        }
        c.sent_bytes.fetch_add(win as u64, Relaxed);
    }
    tokio::time::sleep(Duration::from_secs(3600)).await;
}

async fn probe(a: Arc<Args>, tls: Arc<ClientConfig>, n: usize, s: usize) {
    let base = rss_kib(&a.pid).await;
    let c = Arc::new(Counters::default());
    let ready = Arc::new(Barrier::new(n + 1));
    let go = Arc::new(Barrier::new(n + 1));
    let handles: Vec<_> = (0..n)
        .map(|i| {
            tokio::spawn(conn_task(
                a.clone(),
                tls.clone(),
                s,
                i,
                ready.clone(),
                go.clone(),
                c.clone(),
            ))
        })
        .collect();
    let started = Instant::now();
    let ready_ok = tokio::time::timeout(a.cap, ready.wait()).await.is_ok();
    tokio::time::sleep(Duration::from_secs(2)).await;
    let after_ready = rss_kib(&a.pid).await;
    let mut peak = after_ready;
    let send_start = Instant::now();
    let go_ok = tokio::time::timeout(a.cap, go.wait()).await.is_ok();
    let mut capped = !(ready_ok && go_ok);
    let deadline = send_start + a.cap;
    let mut settled_at = None;
    let mut last_sent = 0;
    let total = c.planned_bytes.load(Relaxed);
    let eff_streams = c.effective_streams.load(Relaxed);
    while Instant::now() < deadline {
        peak = peak.max(rss_kib(&a.pid).await);
        let sent = c.sent_bytes.load(Relaxed);
        if a.mode == "idle" || sent >= total {
            let t = *settled_at.get_or_insert_with(Instant::now);
            if t.elapsed() >= a.hold {
                break;
            }
        } else if sent != last_sent {
            last_sent = sent;
        }
    }
    if settled_at.is_none() && a.mode != "idle" {
        capped = true;
    }
    let send_secs = send_start.elapsed().as_secs_f64();
    let fin = rss_kib(&a.pid).await;
    println!(
        "PROBE mode={} conns={} streams={} effective_streams={} base_kib={} ready_kib={} peak_kib={} final_kib={} \
         sent_bytes={} resp_headers={} rst={} goaway={} goaway_code={} closed={} secs={:.1} total_secs={:.1} capped={}",
        a.mode, n, s, eff_streams, base, after_ready, peak, fin, c.sent_bytes.load(Relaxed),
        c.resp_headers.load(Relaxed), c.rst.load(Relaxed), c.goaway.load(Relaxed),
        c.goaway_code.load(Relaxed),
        c.closed.load(Relaxed), send_secs, started.elapsed().as_secs_f64(), capped
    );
    for h in handles {
        h.abort();
    }
    tokio::time::sleep(Duration::from_secs(3)).await;
}

#[tokio::main]
async fn main() {
    let hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |i| {
        hook(i);
        std::process::exit(1);
    }));
    let a = Arc::new(parse_args());
    assert_is_apiserver(&a.pid);
    assert!(
        a.conns.len() == 1 && (a.mode == "idle" || a.streams.len() == 1),
        "one size per invocation: restart the apiserver between sizes, the allocator keeps freed pages"
    );
    let tls = tls_config(&a);
    let streams = if a.mode == "idle" {
        vec![0]
    } else {
        a.streams.clone()
    };
    for &n in &a.conns {
        for &s in &streams {
            probe(a.clone(), tls.clone(), n, s).await;
        }
    }
}
