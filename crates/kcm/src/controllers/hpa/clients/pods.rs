//! The pods an HPA's scale target runs, LISTed live by label selector at each reconcile. Upstream
//! reads its pod lister; u7s keeps no such cache (the shared pod projection omits requests,
//! Ready times and `startTime`), so a cluster pays only when an HPA exists.

use super::{failure, milli_value, timestamp, Http, JSON};
use crate::informer::enc;
use serde::Deserialize;
use std::collections::BTreeMap;

const PAGE_LIMIT: usize = 500;

/// What the replica calculator reads of a pod. Times are seconds since the epoch, requests are
/// milli-units by resource name.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PodInput {
    pub name: String,
    pub phase: String,
    pub deletion_timestamp: Option<i64>,
    pub start_time: Option<i64>,
    pub ready: Option<ReadyCondition>,
    pub containers: Vec<ContainerInput>,
    pub init_containers: Vec<InitContainerInput>,
    /// `spec.resources.requests`.
    pub pod_requests: Option<BTreeMap<String, i64>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReadyCondition {
    /// `True`, `False` or `Unknown`.
    pub status: String,
    pub last_transition_time: Option<i64>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ContainerInput {
    pub name: String,
    pub requests: BTreeMap<String, i64>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct InitContainerInput {
    pub name: String,
    pub requests: BTreeMap<String, i64>,
    /// `restartPolicy: Always`, a sidecar that runs beside the containers.
    pub restartable: bool,
}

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
    deletion_timestamp: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct RawSpec {
    #[serde(default)]
    containers: Vec<RawContainer>,
    #[serde(default)]
    init_containers: Vec<RawContainer>,
    resources: Option<RawResources>,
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
    #[serde(default)]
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

fn requests(r: Option<RawResources>) -> Result<BTreeMap<String, i64>, String> {
    r.and_then(|r| r.requests)
        .into_iter()
        .flatten()
        .map(|(k, v)| match milli_value(&v) {
            Some(m) => Ok((k, m)),
            None => Err(format!("invalid quantity {v:?} for request {k}")),
        })
        .collect()
}

fn time(s: Option<String>) -> Result<Option<i64>, String> {
    s.as_deref().map(timestamp).transpose()
}

fn convert(p: RawPod) -> Result<PodInput, String> {
    let name = p.metadata.name;
    let ctx = |e: String| format!("pod {name}: {e}");
    let ready = p
        .status
        .conditions
        .into_iter()
        .find(|c| c.type_ == "Ready")
        .map(|c| {
            Ok(ReadyCondition {
                status: c.status,
                last_transition_time: time(c.last_transition_time)?,
            })
        })
        .transpose()
        .map_err(ctx)?;
    let containers = p
        .spec
        .containers
        .into_iter()
        .map(|c| {
            Ok(ContainerInput {
                name: c.name,
                requests: requests(c.resources)?,
            })
        })
        .collect::<Result<_, String>>()
        .map_err(ctx)?;
    let init_containers = p
        .spec
        .init_containers
        .into_iter()
        .map(|c| {
            Ok(InitContainerInput {
                restartable: c.restart_policy.as_deref() == Some("Always"),
                name: c.name,
                requests: requests(c.resources)?,
            })
        })
        .collect::<Result<_, String>>()
        .map_err(ctx)?;
    let pod_requests = p
        .spec
        .resources
        .filter(|r| r.requests.is_some())
        .map(|r| requests(Some(r)))
        .transpose()
        .map_err(ctx)?;
    Ok(PodInput {
        deletion_timestamp: time(p.metadata.deletion_timestamp).map_err(ctx)?,
        start_time: time(p.status.start_time).map_err(ctx)?,
        phase: p.status.phase,
        ready,
        containers,
        init_containers,
        pod_requests,
        name,
    })
}

/// Every pod in `namespace` matching `selector`, read from the apiserver now. An unreadable pod
/// fails the whole list: a replica count computed from a partial set would be wrong.
pub async fn list_pods<H: Http>(
    http: &H,
    namespace: &str,
    selector: &str,
) -> Result<Vec<PodInput>, String> {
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
