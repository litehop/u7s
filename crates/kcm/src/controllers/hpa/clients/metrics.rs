//! The HPA's metrics client (`podautoscaler/metrics`): resource metrics from
//! `metrics.k8s.io`, per-pod and per-object metrics from `custom.metrics.k8s.io`, and
//! `external.metrics.k8s.io`. Values are milli-units, timestamps seconds since the epoch.

use super::discovery::{Discovery, CUSTOM_METRICS_GROUP};
use super::scale::GroupResource;
use super::{failure, go_duration, milli_value, timestamp, Http, JSON};
use crate::informer::enc;
use serde_json::Value;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

const RESOURCE_METRICS: &str = "/apis/metrics.k8s.io/v1beta1";
const EXTERNAL_METRICS: &str = "/apis/external.metrics.k8s.io/v1beta1";
/// `metricServerDefaultMetricWindow`.
const DEFAULT_WINDOW: Duration = Duration::from_secs(60);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PodMetric {
    pub timestamp: i64,
    pub window: Duration,
    pub value: i64,
}

/// Pod name to its metric.
pub type PodMetricsInfo = HashMap<String, PodMetric>;

/// A `CrossVersionObjectReference`.
#[derive(Clone, Debug)]
pub struct ObjectRef {
    pub api_version: String,
    pub kind: String,
    pub name: String,
}

pub struct MetricsClient<H> {
    http: Arc<H>,
    discovery: Arc<Discovery<H>>,
}

impl<H: Http> MetricsClient<H> {
    pub fn new(http: Arc<H>, discovery: Arc<Discovery<H>>) -> Self {
        MetricsClient { http, discovery }
    }

    async fn fetch(&self, path: &str, query: &[(&str, &str)]) -> Result<Value, String> {
        let query: Vec<String> = query
            .iter()
            .filter(|(_, v)| !v.is_empty())
            .map(|(k, v)| format!("{k}={}", enc(v)))
            .collect();
        let url = match query.is_empty() {
            true => path.to_owned(),
            false => format!("{path}?{}", query.join("&")),
        };
        let (st, body) = self.http.get(&url, JSON).await?;
        if !st.is_success() {
            return Err(failure("GET", &url, st, &body));
        }
        serde_json::from_str(&body).map_err(|e| format!("GET {url}: {e}"))
    }

    /// The usage of `resource` by every pod matching `selector`, and the first item's
    /// timestamp. With a `container` its usage alone, else the sum over the pod's containers.
    /// A pod missing the resource is left out rather than failing the read.
    pub async fn get_resource_metric(
        &self,
        resource: &str,
        namespace: &str,
        selector: &str,
        container: &str,
    ) -> Result<(PodMetricsInfo, i64), String> {
        let list = self
            .fetch(
                &format!("{RESOURCE_METRICS}/namespaces/{}/pods", enc(namespace)),
                &[("labelSelector", selector)],
            )
            .await
            .map_err(|e| format!("unable to fetch metrics from resource metrics API: {e}"))?;
        let items = list["items"].as_array().map(Vec::as_slice).unwrap_or(&[]);
        if items.is_empty() {
            return Err("no metrics returned from resource metrics API".into());
        }
        let mut res = PodMetricsInfo::with_capacity(items.len());
        for m in items {
            let value = match container {
                "" => pod_usage(m, resource)?,
                c => container_usage(m, resource, c)?,
            };
            if let Some(value) = value {
                res.insert(
                    m["metadata"]["name"]
                        .as_str()
                        .unwrap_or_default()
                        .to_owned(),
                    PodMetric {
                        timestamp: timestamp(m["timestamp"].as_str().unwrap_or_default())?,
                        window: go_duration(m["window"].as_str().unwrap_or("0"))?,
                        value,
                    },
                );
            }
        }
        let first = timestamp(items[0]["timestamp"].as_str().unwrap_or_default())?;
        Ok((res, first))
    }

    async fn custom_base(&self) -> Result<String, String> {
        let version = self.discovery.custom_metrics_version().await?;
        Ok(format!("/apis/{CUSTOM_METRICS_GROUP}/{version}"))
    }

    /// `qualResourceForKind`: `resource.group` of the kind's preferred mapping.
    async fn qualified_resource(&self, group: &str, kind: &str) -> Result<String, String> {
        let m = self
            .discovery
            .rest_mapping(group, kind)
            .await
            .map_err(|e| {
                let gk = match group {
                    "" => kind.to_owned(),
                    g => format!("{kind}.{g}"),
                };
                format!("unable to map kind {gk} to resource: {e}")
            })?;
        Ok(GroupResource::from(&m).to_string())
    }

    /// The metric of every pod matching `selector`, and the first item's timestamp.
    pub async fn get_raw_metric(
        &self,
        metric: &str,
        namespace: &str,
        selector: &str,
        metric_selector: &str,
    ) -> Result<(PodMetricsInfo, i64), String> {
        let wrap = |e: String| format!("unable to fetch metrics from custom metrics API: {e}");
        let resource = self.qualified_resource("", "Pod").await.map_err(wrap)?;
        let path = format!(
            "{}/namespaces/{}/{resource}/*/{}",
            self.custom_base().await.map_err(wrap)?,
            enc(namespace),
            enc(metric)
        );
        let list = self
            .fetch(
                &path,
                &[
                    ("labelSelector", selector),
                    ("metricLabelSelector", metric_selector),
                ],
            )
            .await
            .map_err(wrap)?;
        let items = list["items"].as_array().map(Vec::as_slice).unwrap_or(&[]);
        if items.is_empty() {
            return Err("no metrics returned from custom metrics API".into());
        }
        let mut res = PodMetricsInfo::with_capacity(items.len());
        for m in items {
            let window = m["windowSeconds"]
                .as_i64()
                .or_else(|| m["window"].as_i64())
                .map_or(DEFAULT_WINDOW, |s| Duration::from_secs(s.max(0) as u64));
            res.insert(
                m["describedObject"]["name"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned(),
                PodMetric {
                    timestamp: timestamp(m["timestamp"].as_str().unwrap_or_default())?,
                    window,
                    value: quantity(&m["value"])?,
                },
            );
        }
        let first = timestamp(items[0]["timestamp"].as_str().unwrap_or_default())?;
        Ok((res, first))
    }

    /// The metric of one object, and its timestamp. A `Namespace` reference reads the
    /// namespace-scoped metric of the HPA's own namespace, as upstream.
    pub async fn get_object_metric(
        &self,
        metric: &str,
        namespace: &str,
        object: &ObjectRef,
        metric_selector: &str,
    ) -> Result<(i64, i64), String> {
        let wrap = |e: String| format!("unable to fetch metrics from custom metrics API: {e}");
        let (group, _) = split_api_version(&object.api_version);
        let base = self.custom_base().await.map_err(wrap)?;
        let path = if object.kind == "Namespace" && group.is_empty() {
            format!(
                "{base}/namespaces/{}/metrics/{}",
                enc(namespace),
                enc(metric)
            )
        } else {
            let resource = self
                .qualified_resource(group, &object.kind)
                .await
                .map_err(wrap)?;
            format!(
                "{base}/namespaces/{}/{resource}/{}/{}",
                enc(namespace),
                enc(&object.name),
                enc(metric)
            )
        };
        let list = self
            .fetch(&path, &[("metricLabelSelector", metric_selector)])
            .await
            .map_err(wrap)?;
        let items = list["items"].as_array().map(Vec::as_slice).unwrap_or(&[]);
        let [item] = items else {
            return Err(wrap(format!(
                "the custom metrics API server returned {} results when we asked for exactly one",
                items.len()
            )));
        };
        Ok((
            quantity(&item["value"])?,
            timestamp(item["timestamp"].as_str().unwrap_or_default())?,
        ))
    }

    /// Every value of the external metric matching `selector`, and the first item's timestamp.
    pub async fn get_external_metric(
        &self,
        metric: &str,
        namespace: &str,
        selector: &str,
    ) -> Result<(Vec<i64>, i64), String> {
        let list = self
            .fetch(
                &format!(
                    "{EXTERNAL_METRICS}/namespaces/{}/{}",
                    enc(namespace),
                    enc(metric)
                ),
                &[("labelSelector", selector)],
            )
            .await
            .map_err(|e| format!("unable to fetch metrics from external metrics API: {e}"))?;
        let items = list["items"].as_array().map(Vec::as_slice).unwrap_or(&[]);
        if items.is_empty() {
            return Err("no metrics returned from external metrics API".into());
        }
        let values = items
            .iter()
            .map(|m| quantity(&m["value"]))
            .collect::<Result<_, _>>()?;
        let first = timestamp(items[0]["timestamp"].as_str().unwrap_or_default())?;
        Ok((values, first))
    }
}

fn quantity(v: &Value) -> Result<i64, String> {
    let s = v.as_str().unwrap_or_default();
    milli_value(s).ok_or_else(|| format!("invalid quantity {s:?}"))
}

/// `schema.FromAPIVersionAndKind`: an unparseable apiVersion leaves the group empty.
fn split_api_version(api_version: &str) -> (&str, &str) {
    match api_version.split_once('/') {
        None => ("", api_version),
        Some((g, v)) if !v.contains('/') => (g, v),
        Some(_) => ("", ""),
    }
}

fn pod_usage(m: &Value, resource: &str) -> Result<Option<i64>, String> {
    let containers = m["containers"].as_array().map(Vec::as_slice).unwrap_or(&[]);
    if containers.is_empty() {
        return Ok(None);
    }
    let mut sum = 0i64;
    for c in containers {
        match c["usage"][resource].as_str() {
            Some(_) => sum += quantity(&c["usage"][resource])?,
            None => return Ok(None),
        }
    }
    Ok(Some(sum))
}

fn container_usage(m: &Value, resource: &str, container: &str) -> Result<Option<i64>, String> {
    let found = m["containers"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|c| c["name"] == container);
    match found {
        Some(c) if c["usage"][resource].is_string() => quantity(&c["usage"][resource]).map(Some),
        _ => Ok(None),
    }
}
