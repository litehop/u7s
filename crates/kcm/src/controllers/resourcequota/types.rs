use crate::informer::Object;
use serde::{Deserialize, Deserializer};
use serde_json::{json, Value};

/// A ResourceQuota as the controller reads it. Only the identity, `spec` and `status` are kept
/// (as the document `u7s_quota` takes): there are few quotas, so a document is cheaper than a
/// mirror struct, and `managedFields` and annotations stay out of the cache.
#[derive(Clone, Debug)]
pub struct Quota {
    pub namespace: String,
    pub name: String,
    pub doc: Value,
}

impl<'de> Deserialize<'de> for Quota {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let mut v = Value::deserialize(d)?;
        let text = |k: &str| v["metadata"][k].as_str().unwrap_or("").to_owned();
        let (namespace, name, uid) = (text("namespace"), text("name"), text("uid"));
        let rv = text("resourceVersion");
        let doc = json!({
            "metadata": {"namespace": namespace, "name": name, "uid": uid, "resourceVersion": rv},
            "spec": v["spec"].take(),
            "status": v["status"].take(),
        });
        Ok(Quota {
            namespace,
            name,
            doc,
        })
    }
}

impl Quota {
    pub fn key(&self) -> String {
        format!("{}/{}", self.namespace, self.name)
    }

    pub fn uid(&self) -> &str {
        self.doc["metadata"]["uid"].as_str().unwrap_or("")
    }

    /// The version this quota was cached at, which a status computed from it is written against.
    pub fn resource_version(&self) -> &str {
        self.doc["metadata"]["resourceVersion"].as_str().unwrap_or("")
    }
}

impl Object for Quota {
    fn namespace(&self) -> &str {
        &self.namespace
    }
    fn name(&self) -> &str {
        &self.name
    }
}
