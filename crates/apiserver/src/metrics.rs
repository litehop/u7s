use std::sync::LazyLock;

use prometheus::{
    HistogramOpts, HistogramVec, IntCounter, IntCounterVec, IntGauge, IntGaugeVec, Opts,
};

/// Identifies this apiserver in the `component` label of upstream-named metrics — mirrors
/// real kube-apiserver's `component="apiserver"` self-identification so a client scraping
/// both binaries can tell u7s's series apart from the scheduler's.
pub const COMPONENT: &str = "u7s";

/// Gauge of active long-running (streaming) apiserver requests, broken out by verb, group,
/// version, resource, subresource, scope and component — matches upstream
/// `apiserver_longrunning_requests` exactly. Today the only long-running verb this apiserver
/// brackets is `watch` (see `handlers::watch`); `subresource` is always empty since no watch
/// targets a subresource.
pub static LONGRUNNING_REQUESTS: LazyLock<IntGaugeVec> = LazyLock::new(|| {
    let gauge = IntGaugeVec::new(
        Opts::new(
            "apiserver_longrunning_requests",
            "Gauge of all active long-running apiserver requests over unit of time broken out \
             by verb, group, version, resource, subresource, scope and component.",
        ),
        &[
            "verb",
            "group",
            "version",
            "resource",
            "subresource",
            "scope",
            "component",
        ],
    )
    .expect("static metric definition is valid");
    prometheus::default_registry()
        .register(Box::new(gauge.clone()))
        .expect("apiserver_longrunning_requests is registered exactly once per process");
    gauge
});

/// Counter of watch events actually written to a client's HTTP body, broken out by group,
/// version and resource — matches upstream `apiserver_watch_events_total`.
pub static WATCH_EVENTS_TOTAL: LazyLock<IntCounterVec> = LazyLock::new(|| {
    let counter = IntCounterVec::new(
        Opts::new(
            "apiserver_watch_events_total",
            "Total number of watch events sent to watchers, broken out by group, version and \
             resource.",
        ),
        &["group", "version", "resource"],
    )
    .expect("static metric definition is valid");
    prometheus::default_registry()
        .register(Box::new(counter.clone()))
        .expect("apiserver_watch_events_total is registered exactly once per process");
    counter
});

/// Counter of apiserver requests, broken out by verb, group, version, resource, scope and
/// HTTP status code — matches upstream `apiserver_request_total`. Instrumented at two sites:
/// `auth::AuthService::call` records every non-watch request once the inner
/// handler responds, covering every verb and status code — including handler-encoded outcomes
/// such as a CRD-tombstone or expired-continue-token 410, not just RBAC's own 401/403. Watch
/// is recorded separately by `handlers::watch` (200 open, 410 expired resourceVersion, 429
/// per-client limit) because `AuthService::call` explicitly skips `verb == "watch"` to avoid
/// double-counting a stream whose outcome the handler commits to before the wrapping
/// middleware would otherwise observe it.
pub static REQUEST_TOTAL: LazyLock<IntCounterVec> = LazyLock::new(|| {
    let counter = IntCounterVec::new(
        Opts::new(
            "apiserver_request_total",
            "Counter of apiserver requests broken out by verb, group, version, resource, \
             scope, HTTP status code and a bounded user (u7s-only).",
        ),
        &[
            "verb", "group", "version", "resource", "scope", "code", "user",
        ],
    )
    .expect("static metric definition is valid");
    prometheus::default_registry()
        .register(Box::new(counter.clone()))
        .expect("apiserver_request_total is registered exactly once per process");
    counter
});

/// `user` label for requests that failed authentication (401, or 429 before a credential
/// was verified).
pub const USER_LABEL_UNAUTHENTICATED: &str = "unauthenticated";
/// `user` label for every authenticated identity outside the fixed allowlist.
pub const USER_LABEL_OTHER: &str = "other";

/// Maps an authenticated username to the bounded `user` label of `apiserver_request_total`.
/// Upstream has no such label; u7s has no audit log, so this is how per-controller write
/// rates are observed. The value set is a fixed allowlist (the controller-manager, the
/// scheduler and the kube-system ServiceAccounts in `KCM_CONTROLLER_SERVICE_ACCOUNTS`) plus
/// `other`, never a prefix match: anyone able to create kube-system ServiceAccounts or
/// certificates (kubelets are `system:node:<name>`) would otherwise mint unbounded series.
pub fn user_label(username: &str) -> &'static str {
    match username {
        "system:kube-controller-manager" => "system:kube-controller-manager",
        "system:kube-scheduler" => "system:kube-scheduler",
        _ => username
            .strip_prefix("system:serviceaccount:kube-system:")
            .and_then(|sa| {
                crate::state::KCM_CONTROLLER_SERVICE_ACCOUNTS
                    .iter()
                    .find(|known| **known == sa)
            })
            .copied()
            .unwrap_or(USER_LABEL_OTHER),
    }
}

/// Compile-time-args-checked wrapper for REQUEST_TOTAL increments.
/// The 7-parameter signature prevents label-order drift and count-mismatch
/// panics if a future edit changes REQUEST_TOTAL's registered labels — the
/// helper must be updated in lockstep, forcing every call site to update too.
/// `user` must come from [`user_label`] or [`USER_LABEL_UNAUTHENTICATED`] so the
/// label stays bounded.
pub fn record_request_total(
    verb: &str,
    group: &str,
    version: &str,
    resource: &str,
    scope: &str,
    code: &str,
    user: &str,
) {
    REQUEST_TOTAL
        .with_label_values(&[verb, group, version, resource, scope, code, user])
        .inc();
}

/// Snapshot of `Store::watch_receiver_count` — the number of watch streams currently open
/// across every resource type. Set at scrape time in `handlers::metrics::metrics` rather than
/// bookkept incrementally: `tokio::sync::broadcast::Sender::receiver_count` already tracks
/// this lock-free, so there is nothing to accumulate here.
pub static WATCH_BROADCAST_RECEIVERS: LazyLock<IntGauge> = LazyLock::new(|| {
    let gauge = IntGauge::new(
        "u7s_watch_broadcast_receivers",
        "Current number of active subscribers on the store's shared watch broadcast channel.",
    )
    .expect("static metric definition is valid");
    prometheus::default_registry()
        .register(Box::new(gauge.clone()))
        .expect("u7s_watch_broadcast_receivers is registered exactly once per process");
    gauge
});

/// Request-body bytes currently charged to `UnreadBudgetLayer` (admitted, body not yet ended).
/// Bytes h2 parks before the charge, or beyond it, are not counted.
pub static UNREAD_BODY_BYTES: LazyLock<IntGauge> = LazyLock::new(|| {
    let gauge = IntGauge::new(
        "u7s_unread_body_bytes",
        "Request-body bytes currently charged against the unread-body budget.",
    )
    .expect("static metric definition is valid");
    prometheus::default_registry()
        .register(Box::new(gauge.clone()))
        .expect("u7s_unread_body_bytes is registered exactly once per process");
    gauge
});

/// Time spent inside `Store::watch()`'s initial-connect call, labeled by the exact resource
/// identity (`group`, `resource`) already in scope at the call site via `WatchConfig`. This
/// call synchronously performs the ring-buffer replay scan before the returned stream is even
/// constructed, so timing the outer call captures that scan's real cost. Named without the
/// `u7s_` prefix, matching this file's other `apiserver_*` siblings (`apiserver_watch_events_total`
/// etc.): this measures a request-lifecycle event squarely in upstream's naming territory, even
/// though no literal upstream metric of this exact name exists.
pub static WATCH_OPEN_DURATION_SECONDS: LazyLock<HistogramVec> = LazyLock::new(|| {
    let histogram = HistogramVec::new(
        HistogramOpts::new(
            "apiserver_watch_open_duration_seconds",
            "Time spent opening a watch stream (including the initial ring-buffer replay \
             scan), by group and resource.",
        )
        // 5us..82ms exponential (factor 2, 15 buckets) — brackets the measured O(ring) scan-cost
        // range (10.9us at 1k ring occupancy to 670.8us at 100k occupancy, per a throwaway
        // microbenchmark). Shared bucket shape with the store crate's sibling
        // u7s_watch_lag_recovery_duration_seconds so the two are directly comparable.
        .buckets(
            prometheus::exponential_buckets(5e-6, 2.0, 15)
                .expect("static bucket definition is valid"),
        ),
        &["group", "resource"],
    )
    .expect("static metric definition is valid");
    prometheus::default_registry()
        .register(Box::new(histogram.clone()))
        .expect("apiserver_watch_open_duration_seconds is registered exactly once per process");
    histogram
});

/// Counter of watch opens, split by whether the request carried a `labelSelector` or
/// `fieldSelector` (either counts as `has_selector="true"`). The store's deletion_log keeps a
/// full object body per tombstone specifically so a selector-scoped watch reconnecting after
/// ring compaction can still evaluate its selector against the deleted object — this metric
/// quantifies how often that fidelity is ever actually exercised versus paid for as
/// write-and-never-read insurance on every deletion.
///
/// Incremented once per watch open in `handlers::watch::watch_generic_impl`, after
/// `label_selector`/`field_selector` are defaulted to empty strings, so both selector kinds
/// are checked in one place regardless of which (or both) the request supplied.
pub static WATCH_OPENS_TOTAL: LazyLock<IntCounterVec> = LazyLock::new(|| {
    let counter = IntCounterVec::new(
        Opts::new(
            "u7s_apiserver_watch_opens_total",
            "Total number of watch streams opened, by whether the request carried a \
             labelSelector or fieldSelector.",
        ),
        &["has_selector"],
    )
    .expect("static metric definition is valid");
    prometheus::default_registry()
        .register(Box::new(counter.clone()))
        .expect("u7s_apiserver_watch_opens_total is registered exactly once per process");
    counter
});

/// Counter of SA JWT authentications accepted past their `kubernetes.io.warnafter` claim —
/// i.e. tokens that are only still valid because of the pod-bound-token expiration-extension
/// safety net (see `handlers::tokens::POD_BOUND_TOKEN_EXTENSION_SECS`), well past the window
/// the caller actually requested. A steady non-zero rate means real workloads are relying on
/// the extension rather than refreshing tokens on schedule — mirrors upstream Kubernetes'
/// stale-projected-token audit-annotation/metric pattern, which exists so operators can decide
/// whether the safety net is still needed before ever considering narrowing or removing it.
pub static STALE_SA_TOKENS_TOTAL: LazyLock<IntCounter> = LazyLock::new(|| {
    let counter = IntCounter::new(
        "u7s_stale_sa_tokens_total",
        "Total number of SA JWT authentications accepted after the token's kubernetes.io.warnafter \
         timestamp has passed, indicating reliance on the pod-bound-token expiration extension.",
    )
    .expect("static metric definition is valid");
    prometheus::default_registry()
        .register(Box::new(counter.clone()))
        .expect("u7s_stale_sa_tokens_total is registered exactly once per process");
    counter
});

/// Counter of SA-JWT signature-verify cache hits — a hit means the RSA modexp
/// (`num_bigint_dig::biguint::monty::montgomery`, 4.4% apiserver self-time per the
/// 2026-08-06 samply triage) was skipped because this exact token's signature bytes were
/// already verified valid and the cached result hasn't reached the token's `exp` yet. See
/// `sa_sig_cache` module doc for the cache-key and TTL invariants.
pub static SA_SIG_CACHE_HITS_TOTAL: LazyLock<IntCounter> = LazyLock::new(|| {
    let counter = IntCounter::new(
        "u7s_sa_sig_cache_hits_total",
        "Total number of SA JWT authentications that skipped RSA signature verification via \
         the signature-verify cache.",
    )
    .expect("static metric definition is valid");
    prometheus::default_registry()
        .register(Box::new(counter.clone()))
        .expect("u7s_sa_sig_cache_hits_total is registered exactly once per process");
    counter
});

/// Counter of SA-JWT signature-verify cache misses (new token, expired entry, or entry
/// evicted under load) — every miss falls through to a full RSA modexp. Compared against
/// `u7s_sa_sig_cache_hits_total`, a persistently low hit rate signals the cache cap
/// (`--sa-sig-cache-size` / `U7S_SA_SIG_CACHE_SIZE`) is too small for the deployment's
/// unique-token cardinality.
pub static SA_SIG_CACHE_MISSES_TOTAL: LazyLock<IntCounter> = LazyLock::new(|| {
    let counter = IntCounter::new(
        "u7s_sa_sig_cache_misses_total",
        "Total number of SA JWT authentications that missed the signature-verify cache and \
         ran a full RSA signature verification.",
    )
    .expect("static metric definition is valid");
    prometheus::default_registry()
        .register(Box::new(counter.clone()))
        .expect("u7s_sa_sig_cache_misses_total is registered exactly once per process");
    counter
});

/// Current number of entries held in the SA-JWT signature-verify cache. Set on every insert
/// and eviction (`sa_sig_cache::SigCache::insert`) rather than derived at scrape time, since
/// the cache is behind a `std::sync::RwLock` shared across request-handling tasks.
pub static SA_SIG_CACHE_SIZE: LazyLock<IntGauge> = LazyLock::new(|| {
    let gauge = IntGauge::new(
        "u7s_sa_sig_cache_size",
        "Current number of entries in the SA JWT signature-verify cache.",
    )
    .expect("static metric definition is valid");
    prometheus::default_registry()
        .register(Box::new(gauge.clone()))
        .expect("u7s_sa_sig_cache_size is registered exactly once per process");
    gauge
});

/// Counter of aggregated-discovery documents built by `build_aggregated_discovery`, broken out
/// by which discovery route triggered the build (`/api`, `/apis`, `/discovery/v2`), whether the
/// core `/api/v1` group was included, and whether any `APIService` was registered at build time.
/// `has_apiservice` exists so a future discovery cache's design can be checked against the baseline
/// rate of calls that involve a live APIService backend -- see the caller-token-forwarding
/// cache-safety doc on `build_aggregated_discovery` itself for why that case cannot be served
/// from a naive shared cache.
pub static DISCOVERY_BUILD_TOTAL: LazyLock<IntCounterVec> = LazyLock::new(|| {
    let counter = IntCounterVec::new(
        Opts::new(
            "u7s_discovery_build_total",
            "Total number of aggregated-discovery documents built, broken out by discovery \
             route, whether the core group was included, and whether an APIService was \
             registered at build time.",
        ),
        &["version", "include_core", "has_apiservice"],
    )
    .expect("static metric definition is valid");
    prometheus::default_registry()
        .register(Box::new(counter.clone()))
        .expect("u7s_discovery_build_total is registered exactly once per process");
    counter
});

/// Counter of failed `bootstrap_apply::apply_yaml_bundle` calls — every vendored or
/// operator-supplied manifest under `/etc/u7s/manifests` (including CoreDNS's) is
/// installed via Server-Side Apply against this apiserver's own just-bound listener at boot,
/// and a failure there is fatal (see `bootstrap_apply::apply_well_known_manifest_dir`). This
/// counter is a signal an operator has that an install failed.
pub static BOOTSTRAP_APPLY_FAILURES_TOTAL: LazyLock<IntCounter> = LazyLock::new(|| {
    let counter = IntCounter::new(
        "u7s_bootstrap_apply_failures_total",
        "Total number of failed in-process bootstrap addon YAML apply attempts (e.g. CoreDNS \
         Server-Side Apply against this apiserver's own listener).",
    )
    .expect("static metric definition is valid");
    prometheus::default_registry()
        .register(Box::new(counter.clone()))
        .expect("u7s_bootstrap_apply_failures_total is registered exactly once per process");
    counter
});

/// Nominal concurrency-share seats for a PriorityLevelConfiguration, labeled by
/// `priority_level` — matches upstream `apiserver_flowcontrol_nominal_limit_seats`. The
/// upstream APF e2e conformance test (`[sig-api-machinery] API priority and fairness`)
/// polls `/metrics` for exactly this series (by name and `priority_level` label) as part of
/// its "wait for steady state" check after creating a PriorityLevelConfiguration; without it,
/// that poll never observes the new priority level and times out. Set from
/// `handlers::resource`'s create/replace hooks whenever a PriorityLevelConfiguration is
/// written — u7s has no fair-queuing controller loop actually consuming these seats (see
/// `crate::apf`'s module doc), so the value is the object's own declared
/// `nominalConcurrencyShares`, not a live-computed allocation.
pub static APF_NOMINAL_LIMIT_SEATS: LazyLock<IntGaugeVec> = LazyLock::new(|| {
    let gauge = IntGaugeVec::new(
        Opts::new(
            "apiserver_flowcontrol_nominal_limit_seats",
            "Nominal number of execution seats configured for each priority level, broken out \
             by priority_level.",
        ),
        &["priority_level"],
    )
    .expect("static metric definition is valid");
    prometheus::default_registry()
        .register(Box::new(gauge.clone()))
        .expect("apiserver_flowcontrol_nominal_limit_seats is registered exactly once per process");
    gauge
});

/// Remaining lifetime of the client certificate on each authenticated request that presented
/// one. Same name, buckets and meaning as upstream's x509 authenticator histogram
/// (staging/src/k8s.io/apiserver/pkg/authentication/request/x509/x509.go).
pub static CLIENT_CERT_EXPIRATION_SECONDS: LazyLock<prometheus::Histogram> = LazyLock::new(|| {
    let histogram = prometheus::Histogram::with_opts(
        HistogramOpts::new(
            "apiserver_client_certificate_expiration_seconds",
            "Distribution of the remaining lifetime on the certificate used to authenticate a \
             request.",
        )
        .buckets(vec![
            0.0, 1800.0, 3600.0, 7200.0, 21600.0, 43200.0, 86400.0, 172800.0, 345600.0, 604800.0,
            2592000.0, 7776000.0, 15552000.0, 31104000.0,
        ]),
    )
    .expect("static metric definition is valid");
    prometheus::default_registry()
        .register(Box::new(histogram.clone()))
        .expect("apiserver_client_certificate_expiration_seconds is registered once per process");
    histogram
});

/// Seconds until each cert in the inventory expires (negative once expired), one series per
/// cert, covering every CA and apiserver-held leaf even when nobody calls (the histogram above
/// only sees certs that arrive on requests). Name, labels and meaning match k3s's
/// `k3s_certificate_expiration_seconds`.
pub static CERT_EXPIRATION_SECONDS: LazyLock<prometheus::GaugeVec> = LazyLock::new(|| {
    let gauge = prometheus::GaugeVec::new(
        Opts::new(
            "u7s_certificate_expiration_seconds",
            "Seconds until each certificate in the PKI inventory expires.",
        ),
        &["cert", "subject", "usages"],
    )
    .expect("static metric definition is valid");
    prometheus::default_registry()
        .register(Box::new(gauge.clone()))
        .expect("u7s_certificate_expiration_seconds is registered exactly once per process");
    gauge
});

/// Rotations (or publications of a rotated cert, e.g. rewriting its kubeconfig) that failed,
/// by cert name. Non-zero means a component may still hold the old, expiring cert.
pub static CERT_ROTATION_FAILURES: LazyLock<IntCounterVec> = LazyLock::new(|| {
    let counter = IntCounterVec::new(
        Opts::new(
            "u7s_certificate_rotation_failures_total",
            "Certificate rotations or publications of a rotated certificate that failed, by \
             certificate name.",
        ),
        &["cert"],
    )
    .expect("static metric definition is valid");
    prometheus::default_registry()
        .register(Box::new(counter.clone()))
        .expect("u7s_certificate_rotation_failures_total is registered exactly once per process");
    counter
});

/// Requests rejected with 429 by the in-flight pools, by pool (`inflight`, `mutating`). Upstream's
/// closest names (`apiserver_dropped_requests_total`, `apiserver_flowcontrol_rejected_requests_total`)
/// are gone or carry flow-schema labels these pools do not have.
pub static INFLIGHT_REJECTED_TOTAL: LazyLock<IntCounterVec> = LazyLock::new(|| {
    let counter = IntCounterVec::new(
        Opts::new(
            "u7s_inflight_rejected_total",
            "Requests rejected with 429 because an in-flight pool had no seat, by pool.",
        ),
        &["kind"],
    )
    .expect("static metric definition is valid");
    prometheus::default_registry()
        .register(Box::new(counter.clone()))
        .expect("u7s_inflight_rejected_total is registered exactly once per process");
    counter
});

/// Admission rejections by plugin. Upstream only counts webhook rejections
/// (`apiserver_admission_webhook_rejection_count`); this covers every plugin.
pub static ADMISSION_REJECTED_TOTAL: LazyLock<IntCounterVec> = LazyLock::new(|| {
    let counter = IntCounterVec::new(
        Opts::new(
            "u7s_admission_rejected_total",
            "Requests rejected by an admission plugin, by plugin.",
        ),
        &["plugin"],
    )
    .expect("static metric definition is valid");
    prometheus::default_registry()
        .register(Box::new(counter.clone()))
        .expect("u7s_admission_rejected_total is registered exactly once per process");
    counter
});

/// Same name and `result` label (`success`, `failure`, `error`) as upstream's
/// `authentication_attempts`.
pub static AUTHENTICATION_ATTEMPTS: LazyLock<IntCounterVec> = LazyLock::new(|| {
    let counter = IntCounterVec::new(
        Opts::new(
            "authentication_attempts",
            "Counter of authenticated attempts.",
        ),
        &["result"],
    )
    .expect("static metric definition is valid");
    prometheus::default_registry()
        .register(Box::new(counter.clone()))
        .expect("authentication_attempts is registered exactly once per process");
    counter
});

/// Authentication failures by cause; upstream has no per-reason counter.
pub static AUTHENTICATION_FAILURES_TOTAL: LazyLock<IntCounterVec> = LazyLock::new(|| {
    let counter = IntCounterVec::new(
        Opts::new(
            "u7s_authentication_failures_total",
            "Requests that presented a credential that failed authentication, by reason.",
        ),
        &["reason"],
    )
    .expect("static metric definition is valid");
    prometheus::default_registry()
        .register(Box::new(counter.clone()))
        .expect("u7s_authentication_failures_total is registered exactly once per process");
    counter
});

/// Same name and `result` label (`allowed`, `denied`) as upstream's
/// `authorization_attempts_total`.
pub static AUTHORIZATION_ATTEMPTS_TOTAL: LazyLock<IntCounterVec> = LazyLock::new(|| {
    let counter = IntCounterVec::new(
        Opts::new(
            "authorization_attempts_total",
            "Counter of authorization attempts broken down by result.",
        ),
        &["result"],
    )
    .expect("static metric definition is valid");
    prometheus::default_registry()
        .register(Box::new(counter.clone()))
        .expect("authorization_attempts_total is registered exactly once per process");
    counter
});

pub fn record_admission_rejected(plugin: &str) {
    ADMISSION_REJECTED_TOTAL.with_label_values(&[plugin]).inc();
}

#[cfg(test)]
mod tests {
    use prometheus::core::Collector;
    use prometheus::{IntCounterVec, Opts};

    /// record_request_total's compile-time-checked signature only protects against label-order
    /// drift; it says nothing about whether the underlying IntCounterVec actually keeps series
    /// accounting proportional to the number of distinct label combos rather than, say,
    /// silently collapsing or exploding them. A THROWAWAY vector (never registered against any
    /// registry) is used here so this test can run any number of times without permanently
    /// growing the process-global `apiserver_request_total` series count across the test suite.
    #[test]
    fn record_request_total_cardinality_ceiling_is_bounded_and_proportional_to_label_combos() {
        let local_vec = IntCounterVec::new(
            Opts::new("test_request_total_local", "Test-only, do not use"),
            &["verb", "group", "version", "resource", "scope", "code"],
        )
        .expect("static metric definition is valid");

        for i in 0..500 {
            local_vec
                .with_label_values(&[
                    "get",
                    "core",
                    "v1",
                    &format!("resource-{i}"),
                    "namespace",
                    "200",
                ])
                .inc();
        }

        let series_count = local_vec.collect()[0].get_metric().len();
        assert_eq!(
            series_count, 500,
            "IntCounterVec should hold exactly N=500 series for N=500 unique label combos — \
             if this fails, the crate's series-count semantics have changed"
        );
    }

    /// Anyone able to create kube-system ServiceAccounts or node certificates controls the
    /// username; the `user` label must stay bounded no matter how many identities they mint,
    /// or a tenant exhausts apiserver memory through /metrics series.
    #[test]
    fn user_label_value_set_is_bounded_under_attacker_minted_identities() {
        let mut seen = std::collections::BTreeSet::new();
        for i in 0..1000 {
            seen.insert(super::user_label(&format!(
                "system:serviceaccount:kube-system:minted-{i}"
            )));
            seen.insert(super::user_label(&format!("system:node:minted-{i}")));
            seen.insert(super::user_label(&format!(
                "system:serviceaccount:ns-{i}:x"
            )));
            seen.insert(super::user_label(&format!("minted-{i}")));
        }
        for sa in crate::state::KCM_CONTROLLER_SERVICE_ACCOUNTS {
            seen.insert(super::user_label(&format!(
                "system:serviceaccount:kube-system:{sa}"
            )));
            assert_eq!(
                super::user_label(&format!("system:serviceaccount:kube-system:{sa}")),
                *sa,
                "controller SA {sa} must be attributable by its own name"
            );
        }
        seen.insert(super::user_label("system:kube-controller-manager"));
        seen.insert(super::user_label("system:kube-scheduler"));
        seen.insert(super::USER_LABEL_UNAUTHENTICATED);
        let bound = crate::state::KCM_CONTROLLER_SERVICE_ACCOUNTS.len() + 2 + 2;
        assert!(
            seen.len() <= bound,
            "user label produced {} values, bound is {bound}: {seen:?}",
            seen.len()
        );
        assert_eq!(
            super::user_label("system:serviceaccount:default:job-controller"),
            super::USER_LABEL_OTHER,
            "a same-named SA outside kube-system must not impersonate a controller"
        );
    }
}
