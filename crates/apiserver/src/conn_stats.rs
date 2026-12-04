//! Open-connection gauges per authenticated identity and per client IP, used to size
//! connection limits from measured load rather than idle spot checks.
//!
//! Cardinality is bounded by construction: identities come from a fixed label set
//! ([`identity_label`]) and at most [`MAX_TRACKED_IPS`] distinct client IPs get their own
//! series (the rest share `other`). Series are never removed, so the sampler records zeros
//! for idle keys and the series count cannot grow past that bound.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use prometheus::{HistogramOpts, HistogramVec, IntGaugeVec, Opts};

const MAX_TRACKED_IPS: usize = 64;
const SCOPE_IDENTITY: &str = "identity";
const SCOPE_IP: &str = "ip";
const SCOPE_UPGRADE: &str = "upgrade";
const KEY_OTHER_IP: &str = "other";
pub const IDENTITY_UNATTRIBUTED: &str = "unattributed";

/// Bounded identity class for a connection. Test-namespace ServiceAccounts, kubelets and
/// all other users collapse into classes so a tenant minting identities cannot mint series.
pub fn identity_label(username: &str) -> &'static str {
    match crate::metrics::user_label(username) {
        crate::metrics::USER_LABEL_OTHER => {}
        known => return known,
    }
    if username.starts_with("system:node:") {
        "system:node"
    } else if username == "system:kube-proxy" {
        "system:kube-proxy"
    } else if username == "system:anonymous" {
        "system:anonymous"
    } else if username.starts_with("system:serviceaccount:kube-system:") {
        "serviceaccount:kube-system-other"
    } else if username.starts_with("system:serviceaccount:") {
        "serviceaccount:other-namespace"
    } else {
        "user:other"
    }
}

pub struct ConnStats {
    open: IntGaugeVec,
    peak: IntGaugeVec,
    sampled: HistogramVec,
    state: Mutex<HashMap<(&'static str, String), i64>>,
}

impl ConnStats {
    fn new() -> Self {
        let labels = &["scope", "key"];
        Self {
            open: IntGaugeVec::new(
                Opts::new(
                    "u7s_apiserver_open_connections",
                    "Open client connections by scope (identity, ip, upgrade) and key.",
                ),
                labels,
            )
            .expect("static metric definition is valid"),
            peak: IntGaugeVec::new(
                Opts::new(
                    "u7s_apiserver_open_connections_peak",
                    "High-water mark of u7s_apiserver_open_connections since process start.",
                ),
                labels,
            )
            .expect("static metric definition is valid"),
            sampled: HistogramVec::new(
                HistogramOpts::new(
                    "u7s_apiserver_open_connections_sampled",
                    "Once-per-second samples of u7s_apiserver_open_connections, for percentiles.",
                )
                .buckets(vec![
                    0.0, 1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 8.0, 10.0, 12.0, 16.0, 24.0, 32.0, 48.0,
                    64.0, 96.0, 128.0, 192.0, 256.0, 512.0, 1024.0,
                ]),
                labels,
            )
            .expect("static metric definition is valid"),
            state: Mutex::default(),
        }
    }

    fn register(&self) {
        let r = prometheus::default_registry();
        r.register(Box::new(self.open.clone()))
            .and_then(|()| r.register(Box::new(self.peak.clone())))
            .and_then(|()| r.register(Box::new(self.sampled.clone())))
            .expect("connection metrics are registered exactly once per process");
    }

    fn add(&self, scope: &'static str, key: &str, delta: i64) {
        let mut state = self.state.lock().unwrap();
        let n = state.entry((scope, key.to_owned())).or_insert(0);
        *n += delta;
        let n = *n;
        self.open.with_label_values(&[scope, key]).set(n);
        let peak = self.peak.with_label_values(&[scope, key]);
        if n > peak.get() {
            peak.set(n);
        }
    }

    fn ip_key(&self, ip: std::net::IpAddr) -> String {
        let key = ip.to_canonical().to_string();
        let state = self.state.lock().unwrap();
        let tracked = state.keys().filter(|(s, _)| *s == SCOPE_IP).count();
        if state.contains_key(&(SCOPE_IP, key.clone())) || tracked < MAX_TRACKED_IPS {
            key
        } else {
            KEY_OTHER_IP.to_owned()
        }
    }

    pub fn open(self: &Arc<Self>, ip: std::net::IpAddr) -> Arc<ConnHandle> {
        let ip_key = self.ip_key(ip);
        self.add(SCOPE_IP, &ip_key, 1);
        self.add(SCOPE_IDENTITY, IDENTITY_UNATTRIBUTED, 1);
        Arc::new(ConnHandle {
            stats: Arc::clone(self),
            ip_key,
            identity: Mutex::new(IDENTITY_UNATTRIBUTED),
            upgraded: AtomicBool::new(false),
        })
    }

    fn sample(&self) {
        for ((scope, key), n) in self.state.lock().unwrap().iter() {
            self.sampled
                .with_label_values(&[scope, key.as_str()])
                .observe(*n as f64);
        }
    }
}

/// One accepted connection's contribution to the gauges, released on drop.
pub struct ConnHandle {
    stats: Arc<ConnStats>,
    ip_key: String,
    identity: Mutex<&'static str>,
    upgraded: AtomicBool,
}

impl ConnHandle {
    /// Moves the connection to the identity class of the latest authenticated request.
    pub fn attribute(&self, username: &str) {
        let new = identity_label(username);
        let mut cur = self.identity.lock().unwrap();
        if *cur != new {
            self.stats.add(SCOPE_IDENTITY, *cur, -1);
            self.stats.add(SCOPE_IDENTITY, new, 1);
            *cur = new;
        }
    }

    /// Flags the connection as carrying a protocol upgrade (exec/attach/portforward).
    pub fn mark_upgrade(&self) {
        if !self.upgraded.swap(true, Ordering::Relaxed) {
            self.stats.add(SCOPE_UPGRADE, "connections", 1);
        }
    }
}

impl Drop for ConnHandle {
    fn drop(&mut self) {
        self.stats.add(SCOPE_IP, &self.ip_key, -1);
        self.stats
            .add(SCOPE_IDENTITY, self.identity.get_mut().unwrap(), -1);
        if *self.upgraded.get_mut() {
            self.stats.add(SCOPE_UPGRADE, "connections", -1);
        }
    }
}

/// Request extension giving the auth layer access to its connection's handle.
#[derive(Clone)]
pub struct ConnExt(pub Arc<ConnHandle>);

static GLOBAL: LazyLock<Arc<ConnStats>> = LazyLock::new(|| {
    let s = ConnStats::new();
    s.register();
    Arc::new(s)
});

pub fn global() -> &'static Arc<ConnStats> {
    &GLOBAL
}

pub(crate) fn spawn_sampler() {
    static STARTED: AtomicBool = AtomicBool::new(false);
    if STARTED.swap(true, Ordering::SeqCst) {
        return;
    }
    let stats = Arc::clone(global());
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(1));
        loop {
            tick.tick().await;
            stats.sample();
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(n: u32) -> std::net::IpAddr {
        std::net::IpAddr::V4(std::net::Ipv4Addr::from(0x0a00_0000 + n))
    }

    #[test]
    fn identity_label_set_is_bounded_under_attacker_minted_identities() {
        let mut seen = std::collections::HashSet::new();
        for i in 0..1000 {
            seen.insert(identity_label(&format!(
                "system:serviceaccount:ns{i}:sa{i}"
            )));
            seen.insert(identity_label(&format!("system:node:n{i}")));
            seen.insert(identity_label(&format!("user{i}")));
            seen.insert(identity_label(&format!(
                "system:serviceaccount:kube-system:minted{i}"
            )));
        }
        assert!(
            seen.len() <= 4,
            "tenant-minted identities must collapse into classes or the gauge grows unbounded: {seen:?}"
        );
    }

    #[test]
    fn known_system_identities_keep_their_own_series() {
        assert_eq!(
            identity_label("system:kube-controller-manager"),
            "system:kube-controller-manager"
        );
        assert_eq!(identity_label("system:node:worker-1"), "system:node");
        assert_eq!(identity_label("system:kube-proxy"), "system:kube-proxy");
    }

    #[test]
    fn attribution_moves_the_connection_and_drop_releases_everything() {
        let stats = Arc::new(ConnStats::new());
        let h = stats.open(ip(1));
        let g = |scope, key| stats.open.with_label_values(&[scope, key]).get();
        assert_eq!(g(SCOPE_IDENTITY, IDENTITY_UNATTRIBUTED), 1);
        h.attribute("system:node:a");
        h.mark_upgrade();
        assert_eq!(g(SCOPE_IDENTITY, IDENTITY_UNATTRIBUTED), 0);
        assert_eq!(g(SCOPE_IDENTITY, "system:node"), 1);
        let h2 = stats.open(ip(1));
        h2.attribute("system:node:b");
        assert_eq!(g(SCOPE_IDENTITY, "system:node"), 2);
        assert_eq!(g(SCOPE_IP, "10.0.0.1"), 2);
        drop(h);
        drop(h2);
        assert_eq!(
            stats
                .peak
                .with_label_values(&[SCOPE_IDENTITY, "system:node"])
                .get(),
            2,
            "peak must survive the drop; it is the number the limit is sized from"
        );
        for (scope, key) in [
            (SCOPE_IDENTITY, "system:node"),
            (SCOPE_IP, "10.0.0.1"),
            (SCOPE_UPGRADE, "connections"),
        ] {
            assert_eq!(g(scope, key), 0, "{scope}/{key} leaked after close");
        }
    }

    #[test]
    fn ip_series_are_capped_so_scanners_cannot_mint_series() {
        let stats = Arc::new(ConnStats::new());
        let _keep: Vec<_> = (0..(MAX_TRACKED_IPS as u32 + 20))
            .map(|i| stats.open(ip(i)))
            .collect();
        let ips = stats
            .state
            .lock()
            .unwrap()
            .keys()
            .filter(|(s, _)| *s == SCOPE_IP)
            .count();
        assert_eq!(
            ips,
            MAX_TRACKED_IPS + 1,
            "tracked IPs plus the shared `other`"
        );
    }
}
