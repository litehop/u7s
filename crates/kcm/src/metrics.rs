//! Prometheus metrics served on `/metrics`, registered in the process-wide default registry.
//! Names, labels and buckets are those of the Go kube-controller-manager.

use prometheus::{
    exponential_buckets, Histogram, HistogramOpts, HistogramVec, IntCounter, IntCounterVec,
    IntGauge, IntGaugeVec, Opts,
};
use std::sync::LazyLock;

fn register<C: prometheus::core::Collector + Clone + 'static>(c: C) -> C {
    prometheus::default_registry()
        .register(Box::new(c.clone()))
        .expect("each metric is registered once per process");
    c
}

fn counter_vec(name: &str, help: &str, labels: &[&str]) -> IntCounterVec {
    register(IntCounterVec::new(Opts::new(name, help), labels).expect("valid metric definition"))
}

fn histogram_vec(name: &str, help: &str, buckets: Vec<f64>, labels: &[&str]) -> HistogramVec {
    register(
        HistogramVec::new(HistogramOpts::new(name, help).buckets(buckets), labels)
            .expect("valid metric definition"),
    )
}

/// `kubernetes_build_info`, as `component-base/version/prometheus`.
pub fn register_build_info() {
    let (major, minor) = u7s_version::major_minor();
    let g = register(
        IntGaugeVec::new(
            Opts::new(
                "kubernetes_build_info",
                "A metric with a constant '1' value labeled by major, minor, git version, git commit, git tree state, build date, Go version, and compiler from which Kubernetes was built, and platform on which it is running.",
            ),
            &[
                "major",
                "minor",
                "gitVersion",
                "gitCommit",
                "gitTreeState",
                "buildDate",
                "goVersion",
                "compiler",
                "platform",
            ],
        )
        .expect("valid metric definition"),
    );
    g.with_label_values(&[
        major,
        minor,
        &u7s_version::git_version(),
        u7s_version::GIT_COMMIT,
        "clean",
        u7s_version::BUILD_DATE,
        "",
        "rustc",
        &u7s_version::platform(),
    ])
    .set(1);
}

/// `running_managed_controllers`, as `component-base/metrics/prometheus/controllers`.
pub fn register_running_controllers(names: &[String]) {
    let g = register(
        IntGaugeVec::new(
            Opts::new(
                "running_managed_controllers",
                "Indicates where instances of a controller are currently running",
            ),
            &["manager", "name"],
        )
        .expect("valid metric definition"),
    );
    for n in names {
        g.with_label_values(&["kube-controller-manager", n]).set(1);
    }
}

pub static REST_CLIENT_REQUESTS: LazyLock<IntCounterVec> = LazyLock::new(|| {
    counter_vec(
        "rest_client_requests_total",
        "Number of HTTP requests, partitioned by status code, method, and host.",
        &["code", "host", "method"],
    )
});

pub static REST_CLIENT_LATENCY: LazyLock<HistogramVec> = LazyLock::new(|| {
    histogram_vec(
        "rest_client_request_duration_seconds",
        "Request latency in seconds. Broken down by verb, and host.",
        vec![
            0.005, 0.025, 0.1, 0.25, 0.5, 1.0, 2.0, 4.0, 8.0, 15.0, 30.0, 60.0,
        ],
        &["host", "verb"],
    )
});

/// Buckets of the workqueue histograms, `10e-9` to `1000` by tens.
fn workqueue_buckets() -> Vec<f64> {
    vec![
        10e-9, 10e-8, 10e-7, 10e-6, 10e-5, 10e-4, 10e-3, 10e-2, 10e-1, 10.0, 100.0, 1000.0,
    ]
}

static WQ_ADDS: LazyLock<IntCounterVec> = LazyLock::new(|| {
    counter_vec(
        "workqueue_adds_total",
        "Total number of adds handled by workqueue",
        &["name"],
    )
});
static WQ_DEPTH: LazyLock<IntGaugeVec> = LazyLock::new(|| {
    register(
        IntGaugeVec::new(
            Opts::new("workqueue_depth", "Current depth of workqueue"),
            &["name"],
        )
        .expect("valid metric definition"),
    )
});
static WQ_RETRIES: LazyLock<IntCounterVec> = LazyLock::new(|| {
    counter_vec(
        "workqueue_retries_total",
        "Total number of retries handled by workqueue",
        &["name"],
    )
});
static WQ_QUEUE_DURATION: LazyLock<HistogramVec> = LazyLock::new(|| {
    histogram_vec(
        "workqueue_queue_duration_seconds",
        "How long in seconds an item stays in workqueue before being requested.",
        workqueue_buckets(),
        &["name"],
    )
});
static WQ_WORK_DURATION: LazyLock<HistogramVec> = LazyLock::new(|| {
    histogram_vec(
        "workqueue_work_duration_seconds",
        "How long in seconds processing an item from workqueue takes.",
        workqueue_buckets(),
        &["name"],
    )
});

/// The series of one named workqueue.
pub struct Workqueue {
    pub adds: IntCounter,
    pub depth: IntGauge,
    pub retries: IntCounter,
    pub queue_duration: Histogram,
    pub work_duration: Histogram,
}

impl Workqueue {
    pub fn new(name: &str) -> Self {
        Workqueue {
            adds: WQ_ADDS.with_label_values(&[name]),
            depth: WQ_DEPTH.with_label_values(&[name]),
            retries: WQ_RETRIES.with_label_values(&[name]),
            queue_duration: WQ_QUEUE_DURATION.with_label_values(&[name]),
            work_duration: WQ_WORK_DURATION.with_label_values(&[name]),
        }
    }
}

const HPA: &str = "horizontal_pod_autoscaler_controller";

fn hpa_buckets() -> Vec<f64> {
    exponential_buckets(0.001, 2.0, 15).expect("valid buckets")
}

/// The HPA controller's metrics (`podautoscaler/monitor`).
pub mod hpa {
    use super::*;

    pub static RECONCILIATIONS: LazyLock<IntCounterVec> = LazyLock::new(|| {
        counter_vec(
            &format!("{HPA}_reconciliations_total"),
            "Number of reconciliations of HPA controller. The label 'action' should be either 'scale_down', 'scale_up', or 'none'. Also, the label 'error' should be either 'spec', 'internal', or 'none'. Note that if both spec and internal errors happen during a reconciliation, the first one to occur is reported in `error` label.",
            &["action", "error"],
        )
    });
    pub static RECONCILIATION_DURATION: LazyLock<HistogramVec> = LazyLock::new(|| {
        histogram_vec(
            &format!("{HPA}_reconciliation_duration_seconds"),
            "The time(seconds) that the HPA controller takes to reconcile once. The label 'action' should be either 'scale_down', 'scale_up', or 'none'. Also, the label 'error' should be either 'spec', 'internal', or 'none'. Note that if both spec and internal errors happen during a reconciliation, the first one to occur is reported in `error` label.",
            hpa_buckets(),
            &["action", "error"],
        )
    });
    pub static METRIC_COMPUTATIONS: LazyLock<IntCounterVec> = LazyLock::new(|| {
        counter_vec(
            &format!("{HPA}_metric_computation_total"),
            "Number of metric computations. The label 'action' should be either 'scale_down', 'scale_up', or 'none'. Also, the label 'error' should be either 'spec', 'internal', or 'none'. The label 'metric_type' corresponds to HPA.spec.metrics[*].type",
            &["action", "error", "metric_type"],
        )
    });
    pub static METRIC_COMPUTATION_DURATION: LazyLock<HistogramVec> = LazyLock::new(|| {
        histogram_vec(
            &format!("{HPA}_metric_computation_duration_seconds"),
            "The time(seconds) that the HPA controller takes to calculate one metric. The label 'action' should be either 'scale_down', 'scale_up', or 'none'. The label 'error' should be either 'spec', 'internal', or 'none'. The label 'metric_type' corresponds to HPA.spec.metrics[*].type",
            hpa_buckets(),
            &["action", "error", "metric_type"],
        )
    });
    pub static NUM_HPAS: LazyLock<IntGauge> = LazyLock::new(|| {
        register(
            IntGauge::new(
                format!("{HPA}_num_horizontal_pod_autoscalers"),
                "Current number of controlled HPA objects.",
            )
            .expect("valid metric definition"),
        )
    });
    pub static DESIRED_REPLICAS: LazyLock<IntGaugeVec> = LazyLock::new(|| {
        register(
            IntGaugeVec::new(
                Opts::new(
                    format!("{HPA}_desired_replicas"),
                    "Current desired replica count for HPA objects.",
                ),
                &["namespace", "hpa_name"],
            )
            .expect("valid metric definition"),
        )
    });
    pub static STALE_SYNC_SKIPS: LazyLock<IntCounterVec> = LazyLock::new(|| {
        counter_vec(
            &format!("{HPA}_stale_sync_skips_total"),
            "Total number of HPA syncs skipped due to a stale watch cache.",
            &["group", "resource"],
        )
    });

    /// Registers every series, so a scrape lists them before the first reconcile. Upstream
    /// registers the controller's metrics when it is constructed, not on first use.
    pub fn register_all() {
        LazyLock::force(&RECONCILIATIONS);
        LazyLock::force(&RECONCILIATION_DURATION);
        LazyLock::force(&METRIC_COMPUTATIONS);
        LazyLock::force(&METRIC_COMPUTATION_DURATION);
        LazyLock::force(&NUM_HPAS);
        LazyLock::force(&DESIRED_REPLICAS);
        LazyLock::force(&STALE_SYNC_SKIPS);
    }
}
