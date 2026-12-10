//! `k8s.io/client-go/scale`: GET and PUT the `scale` subresource of any group resource, which
//! the apiserver serves for built-in workloads and CRDs alike.

use super::discovery::{Discovery, Mapping};
use super::{failure, Http, JSON};
use crate::informer::enc;
use hyper::StatusCode;
use serde_json::{json, Value};
use std::fmt;
use std::sync::Arc;

/// The fields of an `autoscaling/v1` Scale the HPA reads and writes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Scale {
    pub namespace: String,
    pub name: String,
    pub uid: String,
    pub resource_version: String,
    pub replicas: i32,
    pub status_replicas: i32,
    /// `status.selector`: the label selector string of the target's pods.
    pub selector: String,
}

#[derive(Debug, PartialEq, Eq)]
pub enum ScaleError {
    /// The update raced another writer; the caller refetches and retries (`RetryOnConflict`).
    Conflict(String),
    Other(String),
}

impl fmt::Display for ScaleError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ScaleError::Conflict(m) | ScaleError::Other(m) => f.write_str(m),
        }
    }
}

impl From<String> for ScaleError {
    fn from(m: String) -> Self {
        ScaleError::Other(m)
    }
}

/// A `schema.GroupResource`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GroupResource {
    pub group: String,
    pub resource: String,
}

impl fmt::Display for GroupResource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.group.as_str() {
            "" => f.write_str(&self.resource),
            g => write!(f, "{}.{g}", self.resource),
        }
    }
}

impl From<&Mapping> for GroupResource {
    fn from(m: &Mapping) -> Self {
        GroupResource {
            group: m.group.clone(),
            resource: m.resource.clone(),
        }
    }
}

pub struct ScaleClient<H> {
    http: Arc<H>,
    discovery: Arc<Discovery<H>>,
}

impl<H: Http> ScaleClient<H> {
    pub fn new(http: Arc<H>, discovery: Arc<Discovery<H>>) -> Self {
        ScaleClient { http, discovery }
    }

    /// The preferred-version mapping of `gr`: whatever version a mapping came from, the scale
    /// client talks to the preferred one.
    async fn preferred(&self, gr: &GroupResource) -> Result<Mapping, String> {
        self.discovery
            .resource_for(&gr.group, &gr.resource)
            .await
            .map_err(|e| {
                format!("unable to get client for {gr}: unable to get full preferred group-version-resource for {gr}: {e}")
            })
    }

    fn path(m: &Mapping, ns: &str, name: &str) -> String {
        let ns = match ns {
            "" => String::new(),
            ns => format!("/namespaces/{}", enc(ns)),
        };
        format!("{}{ns}/{}/{}/scale", m.base(), m.resource, enc(name))
    }

    pub async fn get(&self, ns: &str, gr: &GroupResource, name: &str) -> Result<Scale, ScaleError> {
        let m = self.preferred(gr).await?;
        let path = Self::path(&m, ns, name);
        let (st, body) = self.http.get(&path, JSON).await?;
        if !st.is_success() {
            return Err(ScaleError::Other(failure("GET", &path, st, &body)));
        }
        Ok(decode(&body, &path)?)
    }

    /// PUTs `scale` in the kind the endpoint advertises. The write carries the
    /// `resourceVersion` read by [`get`](Self::get), so a concurrent change is a `Conflict`.
    pub async fn update(
        &self,
        ns: &str,
        gr: &GroupResource,
        scale: &Scale,
    ) -> Result<Scale, ScaleError> {
        let m = self.preferred(gr).await?;
        let kind = self.discovery.scale_kind(&m).await.map_err(|e| {
            format!(
                "could not find proper group-version for scale subresource of {}/{} {}: {e}",
                m.group, m.version, m.resource
            )
        })?;
        let path = Self::path(&m, ns, &scale.name);
        let mut meta = json!({"name": scale.name, "namespace": scale.namespace});
        for (k, v) in [
            ("uid", &scale.uid),
            ("resourceVersion", &scale.resource_version),
        ] {
            if !v.is_empty() {
                meta[k] = json!(v);
            }
        }
        let body = json!({
            "apiVersion": kind.api_version(),
            "kind": kind.kind,
            "metadata": meta,
            "spec": {"replicas": scale.replicas},
        });
        let (st, resp) = self.http.put(&path, body.to_string()).await?;
        if st == StatusCode::CONFLICT {
            return Err(ScaleError::Conflict(failure("PUT", &path, st, &resp)));
        }
        if !st.is_success() {
            return Err(ScaleError::Other(failure("PUT", &path, st, &resp)));
        }
        Ok(decode(&resp, &path)?)
    }

    /// `scaleForResourceMappings`: the scale of the first mapping that answers, else the first
    /// error.
    pub async fn get_for_mappings(
        &self,
        ns: &str,
        name: &str,
        mappings: &[Mapping],
    ) -> Result<(Scale, GroupResource), ScaleError> {
        let mut first_err = None;
        for m in mappings {
            let gr = GroupResource::from(m);
            match self.get(ns, &gr, name).await {
                Ok(s) => return Ok((s, gr)),
                Err(e) => {
                    first_err.get_or_insert(e);
                }
            }
        }
        Err(first_err.unwrap_or_else(|| ScaleError::Other("unrecognized resource".into())))
    }
}

fn decode(body: &str, path: &str) -> Result<Scale, String> {
    let v: Value = serde_json::from_str(body).map_err(|e| format!("{path}: {e}"))?;
    let selector = match &v["status"]["selector"] {
        Value::String(s) => s.clone(),
        Value::Null => String::new(),
        _ => {
            return Err(format!(
                "received an object from a /scale endpoint which was not convertible to autoscaling Scale: {path}: status.selector is not a string"
            ))
        }
    };
    let text = |p: &Value| p.as_str().unwrap_or_default().to_owned();
    let int = |p: &Value| p.as_i64().unwrap_or(0) as i32;
    Ok(Scale {
        namespace: text(&v["metadata"]["namespace"]),
        name: text(&v["metadata"]["name"]),
        uid: text(&v["metadata"]["uid"]),
        resource_version: text(&v["metadata"]["resourceVersion"]),
        replicas: int(&v["spec"]["replicas"]),
        status_replicas: int(&v["status"]["replicas"]),
        selector,
    })
}
