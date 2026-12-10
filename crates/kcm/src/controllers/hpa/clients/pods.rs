//! The pods an HPA's scale target runs, LISTed live by label selector at each reconcile. Upstream
//! reads its pod lister; u7s keeps no such cache (the shared pod projection omits requests,
//! Ready times and `startTime`), so a cluster pays only when an HPA exists.

use super::{failure, optional_timestamp_ms, timestamp_ms, Http, JSON};
use crate::controllers::hpa::quantity::milli_value;
use crate::controllers::hpa::replica::{CondStatus, ContainerInfo, Phase, PodInfo, ReadyCondition};
use crate::informer::enc;
use crate::narrow::PackedLabels;
use serde::Deserialize;
use std::collections::BTreeMap;

const PAGE_LIMIT: usize = 500;

#[derive(Deserialize, Default)]
struct PodList {
    #[serde(default)]
    metadata: ListMeta,
    items: Option<Vec<RawPod>>,
}

#[derive(Deserialize, Default)]
struct ListMeta {
    #[serde(rename = "continue")]
    continue_: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct RawPod {
    #[serde(default)]
    metadata: RawMeta,
    #[serde(default)]
    spec: RawSpec,
    #[serde(default)]
    status: RawStatus,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct RawMeta {
    #[serde(default)]
    name: String,
    #[serde(default)]
    labels: PackedLabels,
    deletion_timestamp: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct RawSpec {
    #[serde(default, deserialize_with = "super::null_as_empty")]
    containers: Vec<RawContainer>,
    #[serde(default, deserialize_with = "super::null_as_empty")]
    init_containers: Vec<RawContainer>,
    resources: Option<RawResources>,
    overhead: Option<BTreeMap<String, String>>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct RawContainer {
    #[serde(default)]
    name: String,
    resources: Option<RawResources>,
    restart_policy: Option<String>,
}

#[derive(Deserialize, Default)]
struct RawResources {
    requests: Option<BTreeMap<String, String>>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct RawStatus {
    #[serde(default)]
    phase: String,
    start_time: Option<String>,
    #[serde(default, deserialize_with = "super::null_as_empty")]
    conditions: Vec<RawCondition>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawCondition {
    #[serde(rename = "type")]
    type_: String,
    #[serde(default)]
    status: String,
    last_transition_time: Option<String>,
}

fn quantities(
    m: Option<BTreeMap<String, String>>,
    what: &str,
) -> Result<BTreeMap<String, i64>, String> {
    m.into_iter()
        .flatten()
        .map(|(k, v)| match milli_value(&v) {
            Some(m) => Ok((k, m)),
            None => Err(format!("invalid quantity {v:?} for {what} {k}")),
        })
        .collect()
}

fn requests(r: Option<RawResources>) -> Result<BTreeMap<String, i64>, String> {
    quantities(r.and_then(|r| r.requests), "request")
}

fn phase(s: &str) -> Phase {
    match s {
        "Pending" => Phase::Pending,
        "Running" => Phase::Running,
        "Succeeded" => Phase::Succeeded,
        "Failed" => Phase::Failed,
        _ => Phase::Unknown,
    }
}

fn cond_status(s: &str) -> CondStatus {
    match s {
        "True" => CondStatus::True,
        "False" => CondStatus::False,
        _ => CondStatus::Unknown,
    }
}

fn containers(cs: Vec<RawContainer>, init: bool) -> Result<Vec<ContainerInfo>, String> {
    cs.into_iter()
        .map(|c| {
            Ok(ContainerInfo {
                restartable: init && c.restart_policy.as_deref() == Some("Always"),
                name: c.name,
                requests: requests(c.resources)?,
            })
        })
        .collect()
}

fn convert(p: RawPod) -> Result<PodInfo, String> {
    let name = p.metadata.name;
    let ctx = |e: String| format!("pod {name}: {e}");
    let ready = p
        .status
        .conditions
        .into_iter()
        .find(|c| c.type_ == "Ready")
        .map(|c| {
            Ok(ReadyCondition {
                status: cond_status(&c.status),
                last_transition_ms: timestamp_ms(c.last_transition_time.as_deref())?,
            })
        })
        .transpose()
        .map_err(ctx)?;
    let pod_requests = p
        .spec
        .resources
        .map(|r| requests(Some(r)))
        .transpose()
        .map_err(ctx)?
        .unwrap_or_default();
    Ok(PodInfo {
        labels: p.metadata.labels,
        deleting: p.metadata.deletion_timestamp.is_some(),
        start_time_ms: optional_timestamp_ms(p.status.start_time.as_deref()).map_err(ctx)?,
        phase: phase(&p.status.phase),
        ready,
        containers: containers(p.spec.containers, false).map_err(ctx)?,
        init_containers: containers(p.spec.init_containers, true).map_err(ctx)?,
        pod_requests,
        overhead: quantities(p.spec.overhead, "overhead").map_err(ctx)?,
        name,
    })
}

/// Every pod in `namespace` matching `selector`, read from the apiserver now. An unreadable pod
/// fails the whole list: a replica count computed from a partial set would be wrong.
pub async fn list_pods<H: Http>(
    http: &H,
    namespace: &str,
    selector: &str,
) -> Result<Vec<PodInfo>, String> {
    let base = format!(
        "/api/v1/namespaces/{}/pods?limit={PAGE_LIMIT}&labelSelector={}",
        enc(namespace),
        enc(selector)
    );
    let mut out = Vec::new();
    let mut cont = String::new();
    loop {
        let url = match cont.is_empty() {
            true => base.clone(),
            false => format!("{base}&continue={}", enc(&cont)),
        };
        let (st, body) = http.get(&url, JSON).await?;
        if !st.is_success() {
            return Err(failure("GET", &url, st, &body));
        }
        let page: PodList = serde_json::from_str(&body).map_err(|e| format!("GET {url}: {e}"))?;
        drop(body);
        for p in page.items.into_iter().flatten() {
            out.push(convert(p)?);
        }
        match page.metadata.continue_.filter(|c| !c.is_empty()) {
            Some(c) => cont = c,
            None => return Ok(out),
        }
    }
}
