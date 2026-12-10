//! The replica calculator: from the metrics the metrics APIs returned and the pods the selector
//! matched, the replica count each metric asks for. Pure: callers fetch pods and metrics.

use crate::narrow::PackedLabels;
use std::collections::{BTreeMap, HashMap, HashSet};

/// Per-metric ratio band around 1.0 inside which the replica count is left alone.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Tolerances {
    pub scale_down: f64,
    pub scale_up: f64,
}

impl Tolerances {
    pub fn is_within(&self, usage_ratio: f64) -> bool {
        (1.0 - self.scale_down) <= usage_ratio && usage_ratio <= (1.0 + self.scale_up)
    }
}

/// One pod's sample, milli-units. `timestamp_ms` and `window_ms` are the metrics API's.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PodMetric {
    pub value: i64,
    pub timestamp_ms: i64,
    pub window_ms: i64,
}

pub type PodMetrics = HashMap<String, PodMetric>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    Pending,
    Running,
    Succeeded,
    Failed,
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CondStatus {
    True,
    False,
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReadyCondition {
    pub status: CondStatus,
    pub last_transition_ms: i64,
}

#[derive(Clone, Debug, Default)]
pub struct ContainerInfo {
    pub name: String,
    /// An init container with `restartPolicy: Always`.
    pub restartable: bool,
    /// Requests by resource name, milli-units.
    pub requests: BTreeMap<String, i64>,
}

/// What the calculator reads of a pod.
#[derive(Clone, Debug)]
pub struct PodInfo {
    pub name: String,
    pub labels: PackedLabels,
    pub deleting: bool,
    pub phase: Phase,
    pub start_time_ms: Option<i64>,
    /// The `Ready` condition; `None` when the pod has none.
    pub ready: Option<ReadyCondition>,
    pub containers: Vec<ContainerInfo>,
    pub init_containers: Vec<ContainerInfo>,
    /// `spec.resources.requests`, milli-units.
    pub pod_requests: BTreeMap<String, i64>,
    pub overhead: BTreeMap<String, i64>,
}

impl PodInfo {
    fn is_ready(&self) -> bool {
        self.ready.is_some_and(|c| c.status == CondStatus::True)
    }
}

pub struct ReplicaCalculator {
    pub cpu_initialization_period_ms: i64,
    pub delay_of_initial_readiness_ms: i64,
}

pub struct ResourceReplicas {
    pub replicas: i32,
    pub utilization: i32,
    pub raw_utilization: i64,
}

#[derive(Default)]
struct Groups {
    ready_count: usize,
    unready: HashSet<String>,
    missing: HashSet<String>,
    ignored: HashSet<String>,
}

fn ceil_i32(x: f64) -> i32 {
    x.ceil() as i32
}

/// `GetResourceUtilizationRatio`: ratio of current to target utilization, the current utilization
/// percentage, and the raw average. Metrics without a request are extraneous and skipped.
pub fn get_resource_utilization_ratio(
    metrics: &PodMetrics,
    requests: &HashMap<String, i64>,
    target_utilization: i32,
) -> Result<(f64, i32, i64), String> {
    let (mut metrics_total, mut requests_total, mut entries) = (0i64, 0i64, 0i64);
    for (pod, metric) in metrics {
        let Some(request) = requests.get(pod) else {
            continue;
        };
        metrics_total = metrics_total.wrapping_add(metric.value);
        requests_total = requests_total.wrapping_add(*request);
        entries += 1;
    }
    if requests_total == 0 {
        return Err("no metrics returned matched known pods".to_string());
    }
    let current = (metrics_total.wrapping_mul(100) / requests_total) as i32;
    Ok((
        f64::from(current) / f64::from(target_utilization),
        current,
        metrics_total / entries,
    ))
}

/// `GetMetricUsageRatio`; `metrics` must not be empty.
pub fn get_metric_usage_ratio(metrics: &PodMetrics, target_usage: i64) -> (f64, i64) {
    let total = metrics.values().fold(0i64, |a, m| a.wrapping_add(m.value));
    let current = total / metrics.len() as i64;
    (current as f64 / target_usage as f64, current)
}

fn group_pods(
    pods: &[PodInfo],
    metrics: &PodMetrics,
    resource: &str,
    cpu_initialization_period_ms: i64,
    delay_of_initial_readiness_ms: i64,
    now_ms: i64,
) -> Groups {
    let mut g = Groups::default();
    for pod in pods {
        if pod.deleting || pod.phase == Phase::Failed {
            g.ignored.insert(pod.name.clone());
            continue;
        }
        if pod.phase == Phase::Pending {
            g.unready.insert(pod.name.clone());
            continue;
        }
        let Some(metric) = metrics.get(&pod.name) else {
            g.missing.insert(pod.name.clone());
            continue;
        };
        if resource == "cpu" {
            let unready = match (pod.ready, pod.start_time_ms) {
                (Some(cond), Some(start)) => {
                    if start + cpu_initialization_period_ms > now_ms {
                        cond.status == CondStatus::False
                            || metric.timestamp_ms < cond.last_transition_ms + metric.window_ms
                    } else {
                        cond.status == CondStatus::False
                            && start + delay_of_initial_readiness_ms > cond.last_transition_ms
                    }
                }
                _ => true,
            };
            if unready {
                g.unready.insert(pod.name.clone());
                continue;
            }
        }
        g.ready_count += 1;
    }
    g
}

fn remove_metrics_for_pods(metrics: &mut PodMetrics, pods: &HashSet<String>) {
    for p in pods {
        metrics.remove(p);
    }
}

fn is_supported_pod_level_resource(name: &str) -> bool {
    name == "cpu" || name == "memory" || name.starts_with("hugepages-")
}

fn add_opt(a: Option<i64>, b: Option<i64>) -> Option<i64> {
    match (a, b) {
        (None, x) | (x, None) => x,
        (Some(a), Some(b)) => Some(a.wrapping_add(b)),
    }
}

fn max_opt(a: Option<i64>, b: Option<i64>) -> Option<i64> {
    match (a, b) {
        (None, x) | (x, None) => x,
        (Some(a), Some(b)) => Some(a.max(b)),
    }
}

/// `resourcehelpers.PodRequests(pod, {})[resource]`: containers plus restartable init containers,
/// raised to the largest init-time footprint, overridden by pod-level requests, plus overhead.
fn pod_level_request(pod: &PodInfo, resource: &str) -> Option<i64> {
    let get = |c: &ContainerInfo| c.requests.get(resource).copied();
    let mut reqs = pod.containers.iter().fold(None, |a, c| add_opt(a, get(c)));
    let mut restartable = None;
    let mut init_max = None;
    for c in &pod.init_containers {
        if c.restartable {
            reqs = add_opt(reqs, get(c));
            restartable = add_opt(restartable, get(c));
            init_max = max_opt(init_max, restartable);
        } else {
            init_max = max_opt(init_max, add_opt(get(c), restartable));
        }
    }
    reqs = max_opt(reqs, init_max);
    if is_supported_pod_level_resource(resource) {
        if let Some(v) = pod.pod_requests.get(resource) {
            reqs = Some(*v);
        }
    }
    add_opt(reqs, pod.overhead.get(resource).copied())
}

fn pod_requests_from_containers(
    pod: &PodInfo,
    container: &str,
    resource: &str,
) -> Result<i64, String> {
    let mut request = 0i64;
    for c in pod
        .containers
        .iter()
        .chain(pod.init_containers.iter().filter(|c| c.restartable))
    {
        if container.is_empty() || container == c.name {
            let Some(v) = c.requests.get(resource) else {
                return Err(format!(
                    "missing request for {resource} in container {} of Pod {}",
                    c.name, pod.name
                ));
            };
            request = request.wrapping_add(*v);
        }
        if container == c.name {
            return Ok(request);
        }
    }
    if !container.is_empty() {
        return Err(format!(
            "container {container} not found in Pod {}",
            pod.name
        ));
    }
    Ok(request)
}

/// `calculateRequests`: each pod's request for `resource`, using pod-level requests when set and
/// no container is named.
pub fn calculate_requests(
    pods: &[PodInfo],
    container: &str,
    resource: &str,
) -> Result<HashMap<String, i64>, String> {
    let mut requests = HashMap::with_capacity(pods.len());
    for pod in pods {
        let pod_level_set = pod
            .pod_requests
            .keys()
            .any(|k| is_supported_pod_level_resource(k));
        let request = if pod_level_set && container.is_empty() {
            pod_level_request(pod, resource).ok_or_else(|| {
                format!(
                    "missing pod-level request for {resource} in Pod {}",
                    pod.name
                )
            })?
        } else {
            pod_requests_from_containers(pod, container, resource)?
        };
        requests.insert(pod.name.clone(), request);
    }
    Ok(requests)
}

/// The shared tail of the resource and plain-metric calculations: with the missing and unready
/// pods filled in, the count the new ratio asks for, unless it is within tolerance or would
/// flip the scale direction.
fn rebalanced_replicas(
    current: i32,
    usage_ratio: f64,
    new_ratio: f64,
    metrics_len: usize,
    tolerances: Tolerances,
) -> i32 {
    if tolerances.is_within(new_ratio)
        || (usage_ratio < 1.0 && new_ratio > 1.0)
        || (usage_ratio > 1.0 && new_ratio < 1.0)
    {
        return current;
    }
    let new_replicas = ceil_i32(new_ratio * metrics_len as f64);
    if (new_ratio < 1.0 && new_replicas > current) || (new_ratio > 1.0 && new_replicas < current) {
        return current;
    }
    new_replicas
}

fn zero_metric() -> PodMetric {
    PodMetric::default()
}

impl ReplicaCalculator {
    /// `GetResourceReplicas`: replicas for a target utilization percentage of `resource`. `pods`
    /// are those the selector matched; `metrics` the resource metrics API's answer (one container's
    /// when `container` is set).
    #[allow(clippy::too_many_arguments)]
    pub fn get_resource_replicas(
        &self,
        current_replicas: i32,
        target_utilization: i32,
        resource: &str,
        tolerances: Tolerances,
        mut metrics: PodMetrics,
        pods: &[PodInfo],
        container: &str,
        now_ms: i64,
    ) -> Result<ResourceReplicas, String> {
        if pods.is_empty() {
            return Err("no pods returned by selector while calculating replica count".into());
        }
        let g = group_pods(
            pods,
            &metrics,
            resource,
            self.cpu_initialization_period_ms,
            self.delay_of_initial_readiness_ms,
            now_ms,
        );
        remove_metrics_for_pods(&mut metrics, &g.ignored);
        remove_metrics_for_pods(&mut metrics, &g.unready);
        if metrics.is_empty() {
            return Err("did not receive metrics for targeted pods (pods might be unready)".into());
        }
        let requests = calculate_requests(pods, container, resource)?;
        let (usage_ratio, utilization, raw_utilization) =
            get_resource_utilization_ratio(&metrics, &requests, target_utilization)?;
        let done = |replicas| {
            Ok(ResourceReplicas {
                replicas,
                utilization,
                raw_utilization,
            })
        };

        let scale_up_with_unready = !g.unready.is_empty() && usage_ratio > 1.0;
        if !scale_up_with_unready && g.missing.is_empty() {
            if tolerances.is_within(usage_ratio) {
                return done(current_replicas);
            }
            return done(ceil_i32(usage_ratio * g.ready_count as f64));
        }

        if !g.missing.is_empty() {
            if usage_ratio < 1.0 {
                let fallback = i64::from(target_utilization.max(100));
                for pod in &g.missing {
                    let value = requests[pod].wrapping_mul(fallback) / 100;
                    metrics.insert(
                        pod.clone(),
                        PodMetric {
                            value,
                            ..zero_metric()
                        },
                    );
                }
            } else if usage_ratio > 1.0 {
                for pod in &g.missing {
                    metrics.insert(pod.clone(), zero_metric());
                }
            }
        }
        if scale_up_with_unready {
            for pod in &g.unready {
                metrics.insert(pod.clone(), zero_metric());
            }
        }

        let (new_ratio, _, _) =
            get_resource_utilization_ratio(&metrics, &requests, target_utilization)?;
        done(rebalanced_replicas(
            current_replicas,
            usage_ratio,
            new_ratio,
            metrics.len(),
            tolerances,
        ))
    }

    /// `GetRawResourceReplicas`: replicas for a raw per-pod usage target of `resource`.
    #[allow(clippy::too_many_arguments)]
    pub fn get_raw_resource_replicas(
        &self,
        current_replicas: i32,
        target_usage: i64,
        resource: &str,
        tolerances: Tolerances,
        metrics: PodMetrics,
        pods: &[PodInfo],
        now_ms: i64,
    ) -> Result<(i32, i64), String> {
        self.calc_plain_metric_replicas(
            metrics,
            current_replicas,
            target_usage,
            tolerances,
            pods,
            resource,
            now_ms,
        )
    }

    /// `GetMetricReplicas`: replicas for a per-pod custom metric.
    pub fn get_metric_replicas(
        &self,
        current_replicas: i32,
        target_usage: i64,
        tolerances: Tolerances,
        metrics: PodMetrics,
        pods: &[PodInfo],
        now_ms: i64,
    ) -> Result<(i32, i64), String> {
        self.calc_plain_metric_replicas(
            metrics,
            current_replicas,
            target_usage,
            tolerances,
            pods,
            "",
            now_ms,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn calc_plain_metric_replicas(
        &self,
        mut metrics: PodMetrics,
        current_replicas: i32,
        target_usage: i64,
        tolerances: Tolerances,
        pods: &[PodInfo],
        resource: &str,
        now_ms: i64,
    ) -> Result<(i32, i64), String> {
        if pods.is_empty() {
            return Err("no pods returned by selector while calculating replica count".into());
        }
        let g = group_pods(
            pods,
            &metrics,
            resource,
            self.cpu_initialization_period_ms,
            self.delay_of_initial_readiness_ms,
            now_ms,
        );
        remove_metrics_for_pods(&mut metrics, &g.ignored);
        remove_metrics_for_pods(&mut metrics, &g.unready);
        if metrics.is_empty() {
            return Err("did not receive metrics for targeted pods (pods might be unready)".into());
        }
        let (usage_ratio, usage) = get_metric_usage_ratio(&metrics, target_usage);

        let scale_up_with_unready = !g.unready.is_empty() && usage_ratio > 1.0;
        if !scale_up_with_unready && g.missing.is_empty() {
            if tolerances.is_within(usage_ratio) {
                return Ok((current_replicas, usage));
            }
            return Ok((ceil_i32(usage_ratio * g.ready_count as f64), usage));
        }

        if !g.missing.is_empty() {
            if usage_ratio < 1.0 {
                for pod in &g.missing {
                    metrics.insert(
                        pod.clone(),
                        PodMetric {
                            value: target_usage,
                            ..zero_metric()
                        },
                    );
                }
            } else if usage_ratio > 1.0 {
                for pod in &g.missing {
                    metrics.insert(pod.clone(), zero_metric());
                }
            }
        }
        if scale_up_with_unready {
            for pod in &g.unready {
                metrics.insert(pod.clone(), zero_metric());
            }
        }

        let (new_ratio, _) = get_metric_usage_ratio(&metrics, target_usage);
        Ok((
            rebalanced_replicas(
                current_replicas,
                usage_ratio,
                new_ratio,
                metrics.len(),
                tolerances,
            ),
            usage,
        ))
    }

    /// `GetObjectMetricReplicas` for a `Value` target. Upstream returns no timestamp here.
    pub fn get_object_metric_replicas(
        &self,
        current_replicas: i32,
        target_usage: i64,
        usage: i64,
        tolerances: Tolerances,
        pods: &[PodInfo],
    ) -> Result<i32, String> {
        let usage_ratio = usage as f64 / target_usage as f64;
        self.usage_ratio_replica_count(current_replicas, usage_ratio, tolerances, pods)
    }

    /// `getUsageRatioReplicaCount`. At zero current replicas the ratio alone decides, so a
    /// zero-replica target can scale up without any ready pod.
    fn usage_ratio_replica_count(
        &self,
        current_replicas: i32,
        usage_ratio: f64,
        tolerances: Tolerances,
        pods: &[PodInfo],
    ) -> Result<i32, String> {
        if current_replicas == 0 {
            return Ok(ceil_i32(usage_ratio));
        }
        if tolerances.is_within(usage_ratio) {
            return Ok(current_replicas);
        }
        let ready = get_ready_pods_count(pods)
            .map_err(|e| format!("unable to calculate ready pods: {e}"))?;
        let float = usage_ratio * ready as f64;
        Ok(if float > f64::from(i32::MAX) {
            i32::MAX
        } else {
            ceil_i32(float)
        })
    }

    /// `GetObjectPerPodMetricReplicas`: returns the count and the per-pod usage.
    pub fn get_object_per_pod_metric_replicas(
        &self,
        status_replicas: i32,
        target_average_usage: i64,
        usage: i64,
        tolerances: Tolerances,
    ) -> (i32, i64) {
        let mut replicas = status_replicas;
        let usage_ratio = usage as f64 / (target_average_usage as f64 * f64::from(replicas));
        if !tolerances.is_within(usage_ratio) {
            replicas = ceil_i32(usage as f64 / target_average_usage as f64);
        }
        (
            replicas,
            (usage as f64 / f64::from(status_replicas)).ceil() as i64,
        )
    }

    /// `GetExternalMetricReplicas`: `values` are the series the external metrics API returned.
    /// Returns the count and the summed usage.
    pub fn get_external_metric_replicas(
        &self,
        current_replicas: i32,
        target_usage: i64,
        values: &[i64],
        tolerances: Tolerances,
        pods: &[PodInfo],
    ) -> Result<(i32, i64), String> {
        let mut usage = 0i64;
        for &v in values {
            if v > 0 && usage > i64::MAX - v {
                usage = i64::MAX;
                break;
            }
            usage = usage.wrapping_add(v);
        }
        let usage_ratio = usage as f64 / target_usage as f64;
        let replicas =
            self.usage_ratio_replica_count(current_replicas, usage_ratio, tolerances, pods)?;
        Ok((replicas, usage))
    }

    /// `GetExternalPerPodMetricReplicas`: returns the count and the per-pod usage.
    pub fn get_external_per_pod_metric_replicas(
        &self,
        status_replicas: i32,
        target_usage_per_pod: i64,
        values: &[i64],
        tolerances: Tolerances,
    ) -> (i32, i64) {
        let mut usage = 0i64;
        for &v in values {
            usage = usage.wrapping_add(v);
            if usage < 0 {
                usage = i64::MAX;
                break;
            }
        }
        let mut replicas = status_replicas;
        let usage_ratio = usage as f64 / (target_usage_per_pod as f64 * f64::from(replicas));
        if !tolerances.is_within(usage_ratio) {
            let r = (usage as f64 / target_usage_per_pod as f64).ceil();
            replicas = if r > f64::from(i32::MAX) {
                i32::MAX
            } else {
                r as i32
            };
        }
        let per_pod = if usage as f64 >= i64::MAX as f64 {
            i64::MAX
        } else {
            (usage as f64 / f64::from(status_replicas)).ceil() as i64
        };
        (replicas, per_pod)
    }
}

/// `getReadyPodsCount`: Running and Ready pods; an empty list is an error.
pub fn get_ready_pods_count(pods: &[PodInfo]) -> Result<i64, String> {
    if pods.is_empty() {
        return Err("no pods returned by selector while calculating replica count".into());
    }
    Ok(pods
        .iter()
        .filter(|p| p.phase == Phase::Running && p.is_ready())
        .count() as i64)
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 10_000_000;
    const TOL: Tolerances = Tolerances {
        scale_down: 0.1,
        scale_up: 0.1,
    };

    fn calc() -> ReplicaCalculator {
        ReplicaCalculator {
            cpu_initialization_period_ms: 120_000,
            delay_of_initial_readiness_ms: 10_000,
        }
    }

    fn container(name: &str, resource: &str, milli: i64) -> ContainerInfo {
        ContainerInfo {
            name: name.into(),
            restartable: false,
            requests: BTreeMap::from([(resource.to_string(), milli)]),
        }
    }

    fn pod(name: &str, cpu_request: i64) -> PodInfo {
        PodInfo {
            name: name.into(),
            labels: PackedLabels::default(),
            deleting: false,
            phase: Phase::Running,
            start_time_ms: Some(NOW - 3_600_000),
            ready: Some(ReadyCondition {
                status: CondStatus::True,
                last_transition_ms: NOW - 3_000_000,
            }),
            containers: vec![container("app", "cpu", cpu_request)],
            init_containers: vec![],
            pod_requests: BTreeMap::new(),
            overhead: BTreeMap::new(),
        }
    }

    fn metrics(values: &[(&str, i64)]) -> PodMetrics {
        values
            .iter()
            .map(|(n, v)| {
                (
                    n.to_string(),
                    PodMetric {
                        value: *v,
                        timestamp_ms: NOW,
                        window_ms: 30_000,
                    },
                )
            })
            .collect()
    }

    fn resource_replicas(
        current: i32,
        target: i32,
        m: PodMetrics,
        pods: &[PodInfo],
    ) -> Result<i32, String> {
        calc()
            .get_resource_replicas(current, target, "cpu", TOL, m, pods, "", NOW)
            .map(|r| r.replicas)
    }

    #[test]
    fn utilization_above_target_scales_up_proportionally() {
        let pods = [pod("a", 100), pod("b", 100), pod("c", 100)];
        let m = metrics(&[("a", 150), ("b", 150), ("c", 150)]);
        let r = calc()
            .get_resource_replicas(3, 50, "cpu", TOL, m, &pods, "", NOW)
            .unwrap();
        assert_eq!(
            (r.replicas, r.utilization, r.raw_utilization),
            (9, 150, 150),
            "150% against a 50% target triples the fleet; a wrong ratio mis-sizes every HPA"
        );
    }

    #[test]
    fn ratio_inside_tolerance_keeps_current_replicas() {
        let pods = [pod("a", 100), pod("b", 100)];
        let m = metrics(&[("a", 105), ("b", 105)]);
        assert_eq!(
            resource_replicas(2, 100, m, &pods),
            Ok(2),
            "without tolerance the HPA flaps on every sample"
        );
    }

    #[test]
    fn tolerance_is_directional() {
        let t = Tolerances {
            scale_down: 0.5,
            scale_up: 0.0,
        };
        assert!(t.is_within(0.5) && t.is_within(1.0) && !t.is_within(1.01) && !t.is_within(0.49));
    }

    #[test]
    fn missing_pod_counts_as_fully_used_on_scale_down() {
        let pods = [pod("a", 100), pod("b", 100), pod("c", 100)];
        let m = metrics(&[("a", 10), ("b", 10)]);
        assert_eq!(
            resource_replicas(3, 50, m, &pods),
            Ok(3),
            "(10+10+100)/300 is 40% of a 50% target: ceil(0.8*3)=3. Without counting the pod \
             that has no sample the HPA would shrink to 1 on a possibly busy pod's blind spot"
        );
    }

    #[test]
    fn missing_pod_counts_as_idle_on_scale_up() {
        let pods = [pod("a", 100), pod("b", 100), pod("c", 100)];
        let m = metrics(&[("a", 200), ("b", 200)]);
        assert_eq!(
            resource_replicas(3, 100, m, &pods),
            Ok(4),
            "(200+200+0)/300=133% so ceil(1.33*3)=4: the unsampled pod is assumed idle"
        );
    }

    #[test]
    fn filling_in_missing_pods_never_flips_the_scale_direction() {
        let pods = [pod("a", 100), pod("b", 100), pod("c", 100)];
        let m = metrics(&[("a", 110), ("b", 110)]);
        assert_eq!(
            resource_replicas(10, 100, m, &pods),
            Ok(10),
            "110% asks to scale up, but with the idle missing pod the ratio drops below 1: hold"
        );
    }

    #[test]
    fn unready_pod_is_treated_as_idle_when_scaling_up() {
        let mut unready = pod("c", 100);
        unready.phase = Phase::Pending;
        let pods = [pod("a", 100), pod("b", 100), unready];
        let m = metrics(&[("a", 300), ("b", 300), ("c", 300)]);
        let r = calc()
            .get_resource_replicas(3, 100, "cpu", TOL, m, &pods, "", NOW)
            .unwrap();
        assert_eq!(
            r.replicas, 6,
            "(300+300+0)/300 is 200% of target so ceil(2.0*3)=6: counting the pending pod as \
             idle stops the HPA from over-scaling for pods that are not serving yet"
        );
    }

    #[test]
    fn failed_and_deleting_pods_are_ignored_entirely() {
        let mut failed = pod("c", 100);
        failed.phase = Phase::Failed;
        let mut deleting = pod("d", 100);
        deleting.deleting = true;
        let pods = [pod("a", 100), pod("b", 100), failed, deleting];
        let m = metrics(&[("a", 200), ("b", 200), ("c", 5), ("d", 5)]);
        assert_eq!(
            resource_replicas(4, 100, m, &pods),
            Ok(4),
            "ratio 2.0 over the 2 ready pods, ceil(2*2)=4; terminated pods' samples must not count"
        );
    }

    #[test]
    fn cpu_of_a_pod_that_never_became_ready_is_ignored_but_memory_is_not() {
        let mut p = pod("a", 100);
        p.start_time_ms = None;
        let m = metrics(&[("a", 500)]);
        assert!(
            resource_replicas(1, 100, m.clone(), &[p.clone()]).is_err(),
            "CPU of a pod with no start time is startup noise and must be dropped"
        );
        p.containers = vec![container("app", "memory", 100)];
        let r = calc()
            .get_resource_replicas(1, 100, "memory", TOL, m, &[p], "", NOW)
            .unwrap();
        assert_eq!(r.replicas, 5, "memory readiness is never consulted");
    }

    #[test]
    fn cpu_sample_older_than_one_window_after_ready_is_ignored_during_init() {
        let mut p = pod("a", 100);
        p.start_time_ms = Some(NOW - 110_000);
        p.ready = Some(ReadyCondition {
            status: CondStatus::True,
            last_transition_ms: NOW - 100_000,
        });
        let mut m = metrics(&[("a", 500)]);
        m.get_mut("a").unwrap().timestamp_ms = NOW - 90_000;
        assert!(
            resource_replicas(1, 100, m, &[p.clone()]).is_err(),
            "the sample was taken less than one window after the pod turned ready"
        );
        let m = metrics(&[("a", 500)]);
        assert_eq!(resource_replicas(1, 100, m, &[p]), Ok(5));
    }

    #[test]
    fn after_init_period_only_a_never_ready_pod_is_ignored() {
        let mut p = pod("a", 100);
        p.start_time_ms = Some(NOW - 600_000);
        p.ready = Some(ReadyCondition {
            status: CondStatus::False,
            last_transition_ms: NOW - 599_000,
        });
        assert!(
            resource_replicas(1, 100, metrics(&[("a", 500)]), &[p.clone()]).is_err(),
            "unready since just after start: it never served, so its CPU is not load"
        );
        p.ready = Some(ReadyCondition {
            status: CondStatus::False,
            last_transition_ms: NOW - 1_000,
        });
        assert_eq!(
            resource_replicas(1, 100, metrics(&[("a", 500)]), &[p]),
            Ok(5),
            "a pod that was ready and went unready is still loaded: keep its sample"
        );
    }

    #[test]
    fn empty_pod_list_and_empty_metrics_are_errors_not_zero_replicas() {
        assert!(resource_replicas(1, 100, metrics(&[("a", 1)]), &[]).is_err());
        assert!(resource_replicas(1, 100, PodMetrics::new(), &[pod("a", 100)]).is_err());
    }

    #[test]
    fn zero_requests_cannot_yield_a_utilization() {
        let mut p = pod("a", 0);
        p.containers = vec![container("app", "cpu", 0)];
        assert_eq!(
            resource_replicas(1, 100, metrics(&[("a", 10)]), &[p]),
            Err("no metrics returned matched known pods".into())
        );
    }

    #[test]
    fn requests_sum_containers_and_sidecars_but_not_plain_init_containers() {
        let mut p = pod("a", 100);
        p.containers.push(container("b", "cpu", 50));
        let mut sidecar = container("side", "cpu", 20);
        sidecar.restartable = true;
        p.init_containers = vec![sidecar, container("init", "cpu", 10)];
        let r = calculate_requests(&[p.clone()], "", "cpu").unwrap();
        assert_eq!(
            r["a"], 170,
            "a sidecar runs for the pod's life, a plain init container does not"
        );
        let r = calculate_requests(&[p.clone()], "side", "cpu").unwrap();
        assert_eq!(
            r["a"], 20,
            "a named sidecar is addressable like any container"
        );
        assert_eq!(
            calculate_requests(&[p.clone()], "b", "cpu").unwrap()["a"],
            50
        );
        assert!(calculate_requests(&[p.clone()], "nope", "cpu")
            .unwrap_err()
            .contains("not found"));
        p.containers[0].requests.clear();
        assert!(
            calculate_requests(&[p], "", "cpu")
                .unwrap_err()
                .contains("missing request"),
            "a container without a request makes utilization undefined"
        );
    }

    #[test]
    fn named_container_request_is_only_that_containers() {
        let mut p = pod("a", 100);
        p.containers.push(container("b", "cpu", 50));
        assert_eq!(
            calculate_requests(&[p], "b", "cpu").unwrap()["a"],
            50,
            "a ContainerResource metric is a percentage of that container's request alone"
        );
    }

    #[test]
    fn pod_level_requests_override_containers_unless_a_container_is_named() {
        let mut p = pod("a", 100);
        p.pod_requests = BTreeMap::from([("cpu".to_string(), 400)]);
        p.overhead = BTreeMap::from([("cpu".to_string(), 25)]);
        assert_eq!(
            calculate_requests(&[p.clone()], "", "cpu").unwrap()["a"],
            425
        );
        assert_eq!(
            calculate_requests(&[p.clone()], "app", "cpu").unwrap()["a"],
            100,
            "an HPA that names a container targets that container, not the pod budget"
        );
        assert!(
            calculate_requests(&[p], "", "ephemeral-storage")
                .unwrap_err()
                .contains("pod-level"),
            "a resource neither the pod nor its containers request cannot be a utilization"
        );
    }

    #[test]
    fn init_container_peak_raises_the_pod_level_request() {
        let mut p = pod("a", 100);
        p.pod_requests = BTreeMap::from([("memory".to_string(), 1)]);
        p.init_containers = vec![container("init", "cpu", 300)];
        assert_eq!(
            calculate_requests(&[p], "", "cpu").unwrap()["a"],
            300,
            "init containers run alone first, so the pod must fit the larger of the two phases"
        );
    }

    #[test]
    fn plain_metric_missing_pod_counts_at_target_on_scale_down() {
        let pods = [pod("a", 100), pod("b", 100), pod("c", 100)];
        let m = metrics(&[("a", 2), ("b", 2)]);
        let (replicas, usage) = calc()
            .get_metric_replicas(3, 10, TOL, m, &pods, NOW)
            .unwrap();
        assert_eq!(usage, 2);
        assert_eq!(
            replicas, 2,
            "the unsampled pod counts at the target (2+2+10)/3: ceil(0.47*3)=2; ignoring it \
             would shrink to ceil(0.2*2)=1 and over-cut"
        );
    }

    #[test]
    fn plain_metric_scales_with_ready_pods_when_every_pod_reports() {
        let pods = [pod("a", 100), pod("b", 100)];
        let m = metrics(&[("a", 30), ("b", 30)]);
        let (replicas, usage) = calc()
            .get_raw_resource_replicas(2, 10, "memory", TOL, m, &pods, NOW)
            .unwrap();
        assert_eq!((replicas, usage), (6, 30));
    }

    #[test]
    fn object_metric_at_zero_replicas_scales_from_the_ratio_alone() {
        let c = calc();
        assert_eq!(
            c.get_object_metric_replicas(0, 100_000, 250_000, TOL, &[]),
            Ok(3),
            "no pods exist at zero replicas: tolerance and ready counts must not block scale-up"
        );
        assert_eq!(c.get_object_metric_replicas(0, 100_000, 0, TOL, &[]), Ok(0));
    }

    #[test]
    fn object_metric_uses_ready_pods_not_current_replicas() {
        let mut starting = pod("c", 100);
        starting.ready = None;
        let pods = [pod("a", 100), pod("b", 100), starting];
        assert_eq!(
            calc().get_object_metric_replicas(3, 100_000, 200_000, TOL, &pods),
            Ok(4),
            "ratio 2.0 over 2 ready pods; unready pods do not serve the object's load"
        );
        assert_eq!(
            calc().get_object_metric_replicas(3, 100_000, 105_000, TOL, &pods),
            Ok(3)
        );
        assert!(calc()
            .get_object_metric_replicas(3, 100_000, 200_000, TOL, &[])
            .is_err());
    }

    #[test]
    fn object_metric_replica_count_saturates_at_int32() {
        let pods = [pod("a", 100)];
        assert_eq!(
            calc().get_object_metric_replicas(1, 1, i64::MAX, TOL, &pods),
            Ok(i32::MAX)
        );
    }

    #[test]
    fn object_per_pod_metric_divides_the_object_total_by_the_target() {
        let (replicas, usage) = calc().get_object_per_pod_metric_replicas(4, 100_000, 800_000, TOL);
        assert_eq!((replicas, usage), (8, 200_000));
        let (replicas, usage) = calc().get_object_per_pod_metric_replicas(4, 100_000, 410_000, TOL);
        assert_eq!(
            (replicas, usage),
            (4, 102_500),
            "within tolerance keeps the count"
        );
    }

    #[test]
    fn external_total_scales_against_ready_pods_and_caps_the_sum() {
        let pods = [pod("a", 100), pod("b", 100)];
        let (replicas, usage) = calc()
            .get_external_metric_replicas(2, 100_000, &[100_000, 300_000], TOL, &pods)
            .unwrap();
        assert_eq!(
            (replicas, usage),
            (8, 400_000),
            "a Value target is the whole load: ratio 4.0 times the 2 ready pods"
        );
        let (_, usage) = calc()
            .get_external_metric_replicas(2, 100_000, &[i64::MAX, 5], TOL, &pods)
            .unwrap();
        assert_eq!(
            usage,
            i64::MAX,
            "an overflowing sum must saturate, not wrap negative"
        );
    }

    #[test]
    fn external_per_pod_clamps_overflow_and_per_pod_usage() {
        let (replicas, usage) =
            calc().get_external_per_pod_metric_replicas(2, 100_000, &[100_000, 300_000], TOL);
        assert_eq!((replicas, usage), (4, 200_000));
        let (replicas, usage) =
            calc().get_external_per_pod_metric_replicas(2, 1, &[i64::MAX, i64::MAX], TOL);
        assert_eq!((replicas, usage), (i32::MAX, i64::MAX));
    }

    #[test]
    fn ready_pod_count_requires_running_and_ready() {
        let mut pending_ready = pod("c", 1);
        pending_ready.phase = Phase::Pending;
        let mut not_ready = pod("b", 1);
        not_ready.ready = Some(ReadyCondition {
            status: CondStatus::False,
            last_transition_ms: 0,
        });
        assert_eq!(
            get_ready_pods_count(&[pod("a", 1), not_ready, pending_ready]),
            Ok(1)
        );
        assert!(get_ready_pods_count(&[]).is_err());
    }
}
