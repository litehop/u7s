//! The HPA controller's Prometheus observations (`podautoscaler/monitor`).

use crate::metrics::hpa as m;
use std::time::Duration;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    None,
    ScaleUp,
    ScaleDown,
}

impl Action {
    fn label(self) -> &'static str {
        match self {
            Action::None => "none",
            Action::ScaleUp => "scale_up",
            Action::ScaleDown => "scale_down",
        }
    }

    /// The action a proposal of `proposed` replicas implies for a target at `current`.
    pub fn of(proposed: i32, current: i32) -> Action {
        match proposed.cmp(&current) {
            std::cmp::Ordering::Greater => Action::ScaleUp,
            std::cmp::Ordering::Less => Action::ScaleDown,
            std::cmp::Ordering::Equal => Action::None,
        }
    }
}

/// `errSpec`: the HPA's own spec is at fault, as opposed to anything else that went wrong.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fault {
    None,
    Spec,
    Internal,
}

impl Fault {
    fn label(self) -> &'static str {
        match self {
            Fault::None => "none",
            Fault::Spec => "spec",
            Fault::Internal => "internal",
        }
    }
}

pub fn reconciliation(action: Action, fault: Fault, took: Duration) {
    let labels = [action.label(), fault.label()];
    m::RECONCILIATIONS.with_label_values(&labels).inc();
    m::RECONCILIATION_DURATION
        .with_label_values(&labels)
        .observe(took.as_secs_f64());
}

pub fn metric_computation(action: Action, fault: Fault, took: Duration, metric_type: &str) {
    let labels = [action.label(), fault.label(), metric_type];
    m::METRIC_COMPUTATIONS.with_label_values(&labels).inc();
    m::METRIC_COMPUTATION_DURATION
        .with_label_values(&labels)
        .observe(took.as_secs_f64());
}

pub fn hpa_added() {
    m::NUM_HPAS.inc();
}

pub fn hpa_deleted() {
    m::NUM_HPAS.dec();
}

pub fn desired_replicas(namespace: &str, name: &str, replicas: i32) {
    m::DESIRED_REPLICAS
        .with_label_values(&[namespace, name])
        .set(i64::from(replicas));
}

pub fn requeue_skip(group: &str, resource: &str) {
    m::STALE_SYNC_SKIPS
        .with_label_values(&[group, resource])
        .inc();
}
