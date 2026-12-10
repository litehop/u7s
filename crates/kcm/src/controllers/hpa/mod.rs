//! Horizontal pod autoscaling logic, matching upstream's `podautoscaler` (release-1.37): the
//! replica calculator, the stabilization and `behavior` engine, condition handling and the HPA
//! selector store. No I/O: pods and metrics arrive as plain inputs, and time as epoch
//! milliseconds.
//!
//! Feature gates, each verified against release-1.37 `pkg/features/kube_features.go`, are
//! default-on, so only their on-paths exist here: `HPAConfigurableTolerance` (GA, locked on),
//! `HPAGeneration`, `HPAOptimizedSelectorStore`, `HPAScaleToZero`, `StaleControllerConsistencyHPA`
//! (all Beta, on since 1.37) and `PodLevelResources` (Beta, on since 1.34).

// Nothing calls this module yet; removed when the controller is wired.
#![allow(dead_code)]

pub mod behavior;
pub mod clients;
pub mod conditions;
pub mod metrics_calc;
pub mod quantity;
pub mod replica;
pub mod selector_store;
pub mod types;
