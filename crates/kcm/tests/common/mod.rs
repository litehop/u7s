#![allow(dead_code)]

use hyper::Method;
use politeia::HyperApiClient;
use serde::Deserialize;
use std::{
    collections::BTreeMap,
    os::unix::process::CommandExt,
    path::PathBuf,
    process::{Child, Command, Stdio},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering::Relaxed},
        Arc,
    },
    time::{Duration, Instant},
};
use tokio::{net::TcpListener, sync::watch};
use u7s_kcm::{
    informer::{Informer, Object},
    narrow::Meta,
};

pub const CM_PATH: &str = "/api/v1/namespaces/default/configmaps";

#[derive(Deserialize)]
pub struct Cm {
    pub metadata: Meta,
}

impl Object for Cm {
    fn namespace(&self) -> &str {
        self.metadata.namespace.as_deref().unwrap_or("")
    }
    fn name(&self) -> &str {
        &self.metadata.name
    }
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

pub fn apiserver_bin() -> PathBuf {
    static BIN: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    BIN.get_or_init(|| {
        let out = Command::new(std::env::var("CARGO").unwrap_or_else(|_| "cargo".into()))
            .args([
                "build",
                "--locked",
                "--quiet",
                "-p",
                "u7s-apiserver",
                "--message-format=json",
            ])
            .stderr(Stdio::inherit())
            .output()
            .unwrap();
        assert!(out.status.success(), "building u7s-apiserver failed");
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .filter(|m| {
                m["reason"] == "compiler-artifact" && m["target"]["name"] == "u7s-apiserver"
            })
            .filter_map(|m| m["executable"].as_str().map(PathBuf::from))
            .next_back()
            .expect("cargo reported no u7s-apiserver executable")
    })
    .clone()
}

/// Spawns `cmd` in its own process group with a detached watchdog that SIGKILLs
/// the group once this process is gone. Drop cannot run when the test process
/// is SIGKILLed or aborts, and that leaked a real apiserver per occurrence.
pub fn spawn_guarded(cmd: &mut Command) -> Child {
    let child = cmd.process_group(0).spawn().unwrap();
    let mut watchdog = Command::new("sh")
        .args([
            "-c",
            "while kill -0 \"$1\" 2>/dev/null && kill -0 \"$2\" 2>/dev/null; do sleep 1; done; \
             kill -0 \"$1\" 2>/dev/null || kill -s KILL -- \"-$2\"",
            "sh",
            &std::process::id().to_string(),
            &child.id().to_string(),
        ])
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    std::thread::spawn(move || watchdog.wait());
    child
}

pub struct Apiserver {
    pub dir: PathBuf,
    pub port: u16,
    child: Option<Child>,
    bin: PathBuf,
}

impl Apiserver {
    pub async fn start(name: &str) -> Apiserver {
        Self::start_with_bin(name, apiserver_bin()).await
    }

    pub async fn start_with_bin(name: &str, bin: PathBuf) -> Apiserver {
        Self::start_on(name, bin, free_port()).await
    }

    /// `free_port()` releases the port before the apiserver binds it, so another
    /// process can take it in between; `boot` recovers by re-picking. `restart` keeps
    /// its port (proxies dial it) and fails loud if it cannot bind it.
    pub async fn start_on(name: &str, bin: PathBuf, port: u16) -> Apiserver {
        let dir = std::env::temp_dir().join(format!("u7s-kcm-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut s = Apiserver {
            dir,
            port,
            child: None,
            bin,
        };
        s.boot(true).await;
        s
    }

    async fn boot(&mut self, repick: bool) {
        // Concurrent boots in one test binary contend (4 at once took 58s vs 4.2s serial),
        // so a loaded runner blew the readiness deadline.
        static BOOT: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
        let _boot = BOOT.lock().await;
        const BIND_ATTEMPTS: u32 = 5;
        for attempt in 1..=BIND_ATTEMPTS {
            let log_start = std::fs::metadata(self.dir.join("apiserver.log"))
                .map(|m| m.len() as usize)
                .unwrap_or(0);
            let Err(status) = self.boot_once().await else {
                return;
            };
            let log = std::fs::read_to_string(self.dir.join("apiserver.log")).unwrap_or_default();
            let lost_port_race = log.get(log_start..).is_some_and(|l| {
                l.contains("binding --listen") && l.contains("Address already in use")
            });
            assert!(
                repick && lost_port_race && attempt < BIND_ATTEMPTS,
                "apiserver exited before ready ({status}, attempt {attempt}/{BIND_ATTEMPTS}):\n{}",
                self.log_tail()
            );
            self.port = free_port();
        }
    }

    async fn boot_once(&mut self) -> Result<(), std::process::ExitStatus> {
        let d = |f: &str| self.dir.join(f).to_string_lossy().into_owned();
        let log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.dir.join("apiserver.log"))
            .unwrap();
        let child = spawn_guarded(
            Command::new(&self.bin)
                .args([
                    "--db",
                    &d("state.db"),
                    "--listen",
                    &format!("127.0.0.1:{}", self.port),
                    "--kubeconfig",
                    &d("kubeconfig"),
                    "--sa-key",
                    &d("sa.key"),
                    "--sa-pub",
                    &d("sa.pub"),
                    "--ca-key",
                    &d("ca.key"),
                    "--ca-cert",
                    &d("ca.crt"),
                    "--proxy-client-ca-key",
                    &d("pk.key"),
                    "--proxy-client-ca-cert",
                    &d("pk.crt"),
                ])
                .stdout(Stdio::from(log.try_clone().unwrap()))
                .stderr(Stdio::from(log)),
        );
        self.child = Some(child);
        let deadline = Instant::now() + Duration::from_secs(90);
        loop {
            if let Ok(c) = self.admin_at(self.port) {
                if let Ok((st, _)) = c.request(Method::GET, "/readyz", None).await {
                    if st.is_success() {
                        return Ok(());
                    }
                }
            }
            if let Some(status) = self.child.as_mut().unwrap().try_wait().unwrap() {
                return Err(status);
            }
            assert!(
                Instant::now() < deadline,
                "apiserver not ready after 90s:\n{}",
                self.log_tail()
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    fn log_tail(&self) -> String {
        let log = std::fs::read_to_string(self.dir.join("apiserver.log")).unwrap_or_default();
        let lines: Vec<&str> = log.lines().collect();
        lines[lines.len().saturating_sub(40)..].join("\n")
    }

    pub fn stop(&mut self) {
        if let Some(mut c) = self.child.take() {
            let killed = c.kill();
            let waited = c.wait();
            if std::thread::panicking() {
                return;
            }
            if let Err(e) = killed {
                assert_eq!(
                    e.kind(),
                    std::io::ErrorKind::InvalidInput,
                    "kill apiserver: {e}"
                );
            }
            waited.expect("wait for apiserver exit");
        }
    }

    pub async fn restart(&mut self) {
        self.stop();
        self.boot(false).await;
    }

    pub fn admin_at(&self, port: u16) -> anyhow_free::Result<HyperApiClient> {
        let mut c = politeia::kubeconfig_client(self.dir.join("kubeconfig").to_str().unwrap())
            .map_err(|e| e.to_string())?;
        c.server = format!("https://127.0.0.1:{port}");
        Ok(c)
    }

    /// Admin client straight to the apiserver (writes and ground truth).
    pub fn admin(&self) -> Admin {
        Admin(u7s_kcm::client::ApiClient::with_limit(
            self.admin_at(self.port).unwrap(),
            -1.0,
            0,
        ))
    }

    /// Client that dials `port` (a proxy) instead of the apiserver.
    pub fn client_via(&self, port: u16) -> Arc<u7s_kcm::client::ApiClient> {
        Arc::new(self.admin_at(port).unwrap().into())
    }
}

mod anyhow_free {
    pub type Result<T> = std::result::Result<T, String>;
}

impl Drop for Apiserver {
    fn drop(&mut self) {
        self.stop();
        if !std::thread::panicking() {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }
}

/// The real `u7s-kcm` binary running `controllers` against `api`; killed on drop. Runs with
/// per-controller ServiceAccount credentials like production; a test of the shared-identity mode
/// passes `--use-service-account-credentials=false` in `extra_args` (the last occurrence wins).
pub struct Kcm {
    child: Child,
    log: PathBuf,
}

impl Kcm {
    pub fn start(api: &Apiserver, controllers: &[&str]) -> Kcm {
        Kcm::start_with(api, controllers, &[])
    }

    pub fn start_with(api: &Apiserver, controllers: &[&str], extra_args: &[&str]) -> Kcm {
        Kcm::spawn(api, controllers, extra_args, Stdio::inherit())
    }

    /// Like `start`, but stderr goes to a file readable through `log()`.
    pub fn start_logged(api: &Apiserver, controllers: &[&str]) -> Kcm {
        Kcm::start_logged_with(api, controllers, &[])
    }

    pub fn start_logged_with(api: &Apiserver, controllers: &[&str], extra_args: &[&str]) -> Kcm {
        let log = std::fs::File::create(api.dir.join("kcm.log")).unwrap();
        Kcm::spawn(api, controllers, extra_args, Stdio::from(log))
    }

    /// Whether the process has ended; the KCM exits when a controller returns an error.
    pub fn exited(&mut self) -> bool {
        self.child.try_wait().unwrap().is_some()
    }

    pub fn log(&self) -> String {
        std::fs::read_to_string(&self.log).unwrap_or_default()
    }

    fn spawn(api: &Apiserver, controllers: &[&str], extra_args: &[&str], stderr: Stdio) -> Kcm {
        let d = |f: &str| api.dir.join(f).to_string_lossy().into_owned();
        let kubeconfig = std::fs::read_to_string(api.dir.join("kubeconfig"))
            .unwrap()
            .replace(":6443", &format!(":{}", api.port));
        std::fs::write(api.dir.join("kcm-kubeconfig"), kubeconfig).unwrap();
        Kcm {
            child: Command::new(env!("CARGO_BIN_EXE_u7s-kcm"))
                .args(["--kubeconfig", &d("kcm-kubeconfig")])
                .args(["--root-ca-file", &d("ca-bundle.pem")])
                .args(["--controllers", &controllers.join(",")])
                .arg("--use-service-account-credentials")
                .args(["--secure-port", "0"])
                .args(extra_args)
                .stdout(Stdio::null())
                .stderr(stderr)
                .spawn()
                .unwrap(),
            log: api.dir.join("kcm.log"),
        }
    }
}

impl Drop for Kcm {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Fails if `log` shows a controller sync touching `ns` being retried as an error. A namespace
/// being deleted refuses every create, so retrying it can never succeed and just burns backoff.
pub fn assert_namespace_not_retried(log: &str, ns: &str) {
    let retried: Vec<_> = log
        .lines()
        .filter(|l| l.contains("failed, retrying") && l.contains(ns))
        .collect();
    assert!(
        retried.is_empty(),
        "a terminating namespace must end the sync quietly, not as a retried error: {retried:#?}"
    );
}

/// Polls `get` every 100ms until `ok`; fails only when the observed state stops changing for
/// `within` (see `Stall`), so a slow-but-advancing run is not mistaken for a hang.
pub async fn eventually<F, Fut, T: std::fmt::Debug>(
    what: &str,
    within: Duration,
    get: F,
    ok: impl Fn(&T) -> bool,
) -> T
where
    F: Fn() -> Fut,
    Fut: std::future::Future<Output = T>,
{
    let mut stall = Stall::new(within);
    loop {
        let v = get().await;
        if ok(&v) {
            return v;
        }
        stall.check(format!("{v:?}"), what, &v);
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Polls `get` every 50ms until `ok`; a hard `guard` deadline that only catches hangs, however
/// the state changes.
pub async fn eventually_hang_guard<F, Fut, T: std::fmt::Debug>(
    what: &str,
    guard: Duration,
    get: F,
    ok: impl Fn(&T) -> bool,
) -> T
where
    F: Fn() -> Fut,
    Fut: std::future::Future<Output = T>,
{
    let deadline = Instant::now() + guard;
    loop {
        let v = get().await;
        if ok(&v) {
            return v;
        }
        assert!(Instant::now() < deadline, "{what}: last state {v:?}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Polls a boolean condition every 200ms until it holds, with a hard `within` deadline.
pub async fn eventually_true(what: &str, within: Duration, mut ok: impl AsyncFnMut() -> bool) {
    let deadline = Instant::now() + within;
    while !ok().await {
        assert!(Instant::now() < deadline, "{what}");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

pub struct Admin(pub u7s_kcm::client::ApiClient);

impl Admin {
    async fn call(&self, m: Method, path: &str, body: Option<String>, ct: &str) {
        let (st, b) = self
            .0
            .request_with_content_type(m, path, body, ct)
            .await
            .unwrap_or_else(|e| panic!("{path}: {e:#}"));
        assert!(st.is_success(), "{path}: {st} {b}");
    }

    pub async fn create_namespace(&self, name: &str) {
        let body = serde_json::json!({
            "apiVersion": "v1", "kind": "Namespace", "metadata": {"name": name}});
        self.call(
            Method::POST,
            "/api/v1/namespaces",
            Some(body.to_string()),
            "application/json",
        )
        .await;
    }

    /// Deletes `name` and returns once it is `Terminating`. With no namespace controller running
    /// it stays that way, so the apiserver answers every create in it with 403
    /// `NamespaceTerminating`.
    pub async fn terminate_namespace(&self, name: &str) {
        let path = format!("/api/v1/namespaces/{name}");
        self.call(Method::DELETE, &path, None, "application/json")
            .await;
        let (st, b) = self
            .0
            .request_with_content_type(Method::GET, &path, None, "application/json")
            .await
            .unwrap();
        let ns: serde_json::Value = serde_json::from_str(&b).unwrap();
        assert!(
            st.is_success() && ns["status"]["phase"] == "Terminating",
            "namespace {name} must linger as Terminating for the test to mean anything: {st} {b}"
        );
    }

    pub async fn create_cm(&self, name: &str, pad: usize) {
        let body = serde_json::json!({
            "apiVersion": "v1", "kind": "ConfigMap",
            "metadata": {"name": name},
            "data": {"pad": "x".repeat(pad)},
        });
        self.call(
            Method::POST,
            CM_PATH,
            Some(body.to_string()),
            "application/json",
        )
        .await;
    }

    pub async fn touch_cm(&self, name: &str, v: &str) {
        self.call(
            Method::PUT,
            &format!("{CM_PATH}/{name}"),
            Some(
                serde_json::json!({"apiVersion": "v1", "kind": "ConfigMap",
                    "metadata": {"name": name}, "data": {"v": v}})
                .to_string(),
            ),
            "application/json",
        )
        .await;
    }

    pub async fn delete_cm(&self, name: &str) {
        self.call(
            Method::DELETE,
            &format!("{CM_PATH}/{name}"),
            None,
            "application/json",
        )
        .await;
    }

    /// name -> resourceVersion as the store sees it right now.
    pub async fn truth(&self) -> BTreeMap<String, String> {
        let (st, body) = self.0.request(Method::GET, CM_PATH, None).await.unwrap();
        assert!(st.is_success(), "{st}");
        let v: serde_json::Value = serde_json::from_str(&body).unwrap();
        v["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| {
                (
                    format!("default/{}", i["metadata"]["name"].as_str().unwrap()),
                    i["metadata"]["resourceVersion"]
                        .as_str()
                        .unwrap()
                        .to_owned(),
                )
            })
            .collect()
    }
}

pub fn cache(inf: &Informer<Cm>) -> BTreeMap<String, String> {
    inf.with(|m| {
        m.iter()
            .map(|v| {
                (
                    format!("{}/{}", v.namespace(), v.name()),
                    v.metadata.resource_version.clone().unwrap(),
                )
            })
            .collect()
    })
}

/// Waits until the informer's cache equals the store's current state exactly
/// (same keys, same resourceVersions); panics with both sides otherwise.
pub async fn converge(inf: &Informer<Cm>, admin: &Admin, within: Duration) {
    let deadline = Instant::now() + within;
    loop {
        let (truth, got) = (admin.truth().await, cache(inf));
        if truth == got {
            return;
        }
        if Instant::now() > deadline {
            let missing: Vec<_> = truth
                .keys()
                .filter(|k| !got.contains_key(*k))
                .take(5)
                .collect();
            let extra: Vec<_> = got
                .keys()
                .filter(|k| !truth.contains_key(*k))
                .take(5)
                .collect();
            let stale: Vec<_> = truth
                .iter()
                .filter(|(k, v)| got.get(*k).is_some_and(|g| g != *v))
                .map(|(k, _)| k)
                .take(5)
                .collect();
            panic!(
                "cache never converged: store has {} cache has {}; missing {missing:?} extra {extra:?} stale {stale:?}; {:?}",
                truth.len(),
                got.len(),
                inf.stats()
            );
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// TCP proxy that can sever live connections or refuse new ones, counting
/// every connection attempt.
pub struct Proxy {
    pub port: u16,
    blocked: Arc<AtomicBool>,
    pub attempts: Arc<AtomicU64>,
    epoch: watch::Sender<u64>,
}

impl Proxy {
    pub async fn start(target: u16) -> Proxy {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        let blocked = Arc::new(AtomicBool::new(false));
        let attempts = Arc::new(AtomicU64::new(0));
        let (epoch, _) = watch::channel(0u64);
        let (b, a, e) = (blocked.clone(), attempts.clone(), epoch.clone());
        tokio::spawn(async move {
            loop {
                let Ok((mut down, _)) = l.accept().await else {
                    return;
                };
                a.fetch_add(1, Relaxed);
                if b.load(Relaxed) {
                    continue;
                }
                let mut rx = e.subscribe();
                tokio::spawn(async move {
                    let Ok(mut up) = tokio::net::TcpStream::connect(("127.0.0.1", target)).await
                    else {
                        return;
                    };
                    tokio::select! {
                        _ = tokio::io::copy_bidirectional(&mut down, &mut up) => {}
                        _ = rx.changed() => {}
                    }
                });
            }
        });
        Proxy {
            port,
            blocked,
            attempts,
            epoch,
        }
    }

    pub fn block(&self, on: bool) {
        self.blocked.store(on, Relaxed);
    }

    pub fn sever(&self) {
        self.epoch.send_modify(|e| *e += 1);
    }
}

/// Progress-based wait deadline: a loop fails only when its observed state stops changing for
/// `within`, or after `cap` however steadily it changes, so a slow-but-advancing run under
/// parallel load is not mistaken for a hang.
pub struct Stall {
    started: Instant,
    stall_deadline: Instant,
    last: String,
    within: Duration,
    cap: Duration,
}

impl Stall {
    pub fn new(within: Duration) -> Self {
        let now = Instant::now();
        Stall {
            started: now,
            stall_deadline: now + within,
            last: String::new(),
            within,
            cap: within * 4,
        }
    }

    /// Records `marker` (anything that changes when the system advances, e.g. resourceVersions);
    /// false once the wait has stalled or hit the cap.
    pub fn alive(&mut self, marker: String) -> bool {
        if marker != self.last {
            self.last = marker;
            self.stall_deadline = Instant::now() + self.within;
        }
        Instant::now() < self.stall_deadline && self.started.elapsed() < self.cap
    }

    /// Panics with `state` when the wait has stalled or hit the cap.
    pub fn check(&mut self, marker: String, what: &str, state: &dyn std::fmt::Debug) {
        assert!(
            self.alive(marker),
            "{what}: no state change for {:?} ({:?} since start, cap {:?}): {state:?}",
            self.within,
            self.started.elapsed(),
            self.cap
        );
    }
}
