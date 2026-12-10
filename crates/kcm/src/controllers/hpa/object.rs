//! A cached `HorizontalPodAutoscaler`: identity, spec and status as the controller reads them.

use super::types::{HpaSpec, HpaStatus};
use crate::informer::Object;
use serde::Deserialize;

#[derive(Clone, Debug, Default)]
pub struct Hpa {
    pub name: String,
    pub namespace: String,
    pub uid: String,
    pub generation: i64,
    pub spec: HpaSpec,
    pub status: HpaStatus,
}

impl Hpa {
    pub fn key(&self) -> String {
        format!("{}/{}", self.namespace, self.name)
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Meta {
    name: String,
    namespace: Option<String>,
    uid: Option<String>,
    generation: Option<i64>,
}

#[derive(Deserialize)]
struct Raw {
    metadata: Meta,
    spec: Option<HpaSpec>,
    status: Option<HpaStatus>,
}

impl<'de> Deserialize<'de> for Hpa {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let r = Raw::deserialize(d)?;
        Ok(Hpa {
            name: r.metadata.name,
            namespace: r.metadata.namespace.unwrap_or_default(),
            uid: r.metadata.uid.unwrap_or_default(),
            generation: r.metadata.generation.unwrap_or(0),
            spec: r.spec.unwrap_or_default(),
            status: r.status.unwrap_or_default(),
        })
    }
}

impl Object for Hpa {
    fn namespace(&self) -> &str {
        &self.namespace
    }
    fn name(&self) -> &str {
        &self.name
    }
}
