//! Horizontal pod autoscaling, matching upstream's `podautoscaler` (release-1.37): the work
//! queue and informer handlers here, the reconcile in [`reconcile`], and below it the replica
//! calculator, the stabilization and `behavior` engine, condition handling, the HPA selector
//! store and the API clients. Pods are LISTed live by selector at each reconcile instead of
//! read from a pod lister, so a cluster pays for them only where an HPA exists.
//!
//! Feature gates, each verified against release-1.37 `pkg/features/kube_features.go`, are
//! default-on, so only their on-paths exist: `HPAConfigurableTolerance` (GA, locked on),
//! `HPAGeneration`, `HPAOptimizedSelectorStore`, `HPAScaleToZero`, `StaleControllerConsistencyHPA`
//! (all Beta, on since 1.37) and `PodLevelResources` (Beta, on since 1.34).

pub mod behavior;
pub mod clients;
pub mod conditions;
pub mod consistency;
pub mod label_selector;
pub mod metrics_calc;
pub mod monitor;
pub mod object;
pub mod quantity;
pub mod reconcile;
pub mod replica;
pub mod selector_store;
pub mod types;

use super::Ctx;
use crate::{
    events::Recorder,
    informer::{Config, Event, Informer},
    time::now_ms,
    workqueue::{self, Queue},
};
use object::Hpa;
use reconcile::{Reconciler, Settings};
use std::{sync::Arc, time::Duration};

pub const NAME: &str = "horizontal-pod-autoscaler-controller";

/// Upstream's `--horizontal-pod-autoscaler-*` flags and `--concurrent-horizontal-pod-autoscaler-syncs`,
/// with their defaults.
pub struct Flags {
    pub sync_period: Duration,
    pub downscale_stabilization: Duration,
    pub tolerance: f64,
    pub cpu_initialization_period: Duration,
    pub initial_readiness_delay: Duration,
    pub concurrent_syncs: usize,
}

impl Default for Flags {
    fn default() -> Self {
        Flags {
            sync_period: Duration::from_secs(15),
            downscale_stabilization: Duration::from_secs(300),
            tolerance: 0.1,
            cpu_initialization_period: Duration::from_secs(300),
            initial_readiness_delay: Duration::from_secs(30),
            concurrent_syncs: 5,
        }
    }
}

/// The component the HPA's Events are attributed to.
const EVENT_COMPONENT: &str = "horizontal-pod-autoscaler";
/// Upstream's discovery mapper resets every 30 s, the custom metrics version every sync period;
/// they share one snapshot here, so it resets at the shorter of the two.
const MAPPER_RESET: Duration = Duration::from_secs(30);

struct Controller {
    hpas: Arc<Informer<Hpa>>,
    queue: Queue,
    resync: Duration,
    reconciler: Reconciler<crate::client::ApiClient, Recorder>,
}

pub async fn run(ctx: Ctx) -> Result<(), String> {
    crate::metrics::hpa::register_all();
    let f = &ctx.hpa;
    let settings = Settings {
        tolerance: f.tolerance,
        downscale_stabilization_secs: i32::try_from(f.downscale_stabilization.as_secs())
            .unwrap_or(i32::MAX),
        cpu_initialization_period_ms: f.cpu_initialization_period.as_millis() as i64,
        initial_readiness_delay_ms: f.initial_readiness_delay.as_millis() as i64,
    };
    let c = Arc::new(Controller {
        hpas: ctx
            .informers
            .informer(Config::new("/apis/autoscaling/v2/horizontalpodautoscalers")),
        queue: workqueue::queue(),
        resync: f.sync_period,
        reconciler: Reconciler::new(
            ctx.client.clone(),
            Recorder::new(ctx.client.clone(), EVENT_COMPONENT),
            &settings,
        ),
    });
    c.subscribe();
    c.hpas.wait_synced().await?;
    let reset = f.sync_period.min(MAPPER_RESET).max(Duration::from_secs(1));
    let (q, worker, resetter) = (c.queue.clone(), c.clone(), c.clone());
    tokio::select! {
        r = workqueue::serve(NAME, q, f.concurrent_syncs, workqueue::RETRY, move |key| {
            let c = worker.clone();
            async move { c.process(key).await }
        }) => r,
        r = async move {
            let mut tick = tokio::time::interval_at(tokio::time::Instant::now() + reset, reset);
            loop {
                tick.tick().await;
                resetter.reconciler.reset_discovery();
            }
        } => r,
    }
}

/// What an informer update does to the queue.
#[derive(Debug, PartialEq, Eq)]
enum Enqueue {
    /// A spec change: reconcile now.
    Now,
    /// A status-only change: wait the resync period, so the controller's own status write does
    /// not reconcile it in a loop.
    Later,
}

fn on_update(old: &Hpa, new: &Hpa) -> Enqueue {
    if old.generation != new.generation {
        Enqueue::Now
    } else {
        Enqueue::Later
    }
}

impl Controller {
    fn subscribe(self: &Arc<Self>) {
        let c = self.clone();
        self.hpas.subscribe(move |ev| match ev {
            Event::Applied { old: None, new } => c.enqueue_hpa(new),
            Event::Applied { old: Some(old), new } => match on_update(old, new) {
                Enqueue::Now => c.enqueue_hpa(new),
                Enqueue::Later => c.queue.add_after(new.key(), c.resync),
            },
            Event::Deleted(h) => c.reconciler.unregister(h),
        });
    }

    fn enqueue_hpa(&self, hpa: &Hpa) {
        self.reconciler.register(hpa);
        self.queue.add(hpa.key());
    }

    /// `processNextWorkItem`: reconcile, then queue the key again one resync period out unless
    /// the HPA is gone. A failure is logged and retried at that period, not with backoff.
    async fn process(&self, key: String) -> Result<(), String> {
        let (ns, name) = key.split_once('/').unwrap_or(("", &key));
        let cached = self.hpas.get(ns, name);
        let (deleted, result) = self
            .reconciler
            .reconcile_key(
                &key,
                cached.as_deref(),
                &self.hpas.last_sync_resource_version(),
                now_ms(),
            )
            .await;
        if let Err(e) = result {
            tracing::warn!("horizontal pod autoscaler {key}: {e}");
        }
        if !deleted {
            self.queue.add_after(key, self.resync);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
