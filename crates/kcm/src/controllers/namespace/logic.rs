//! The decisions of the namespace deleter that need no apiserver: which discovered resources
//! are deletable, what remains after a delete pass, and which status conditions follow.

use serde_json::{json, Value};
use std::{collections::BTreeMap, fmt};

/// Upstream's `finalizerEstimateSeconds`: how long to wait for content that holds finalizers.
pub const FINALIZER_ESTIMATE_SECS: i64 = 15;

pub const DISCOVERY_FAILURE: &str = "NamespaceDeletionDiscoveryFailure";
pub const GV_PARSING_FAILURE: &str = "NamespaceDeletionGroupVersionParsingFailure";
pub const CONTENT_FAILURE: &str = "NamespaceDeletionContentFailure";
pub const CONTENT_REMAINING: &str = "NamespaceContentRemaining";
pub const FINALIZERS_REMAINING: &str = "NamespaceFinalizersRemaining";

#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Gvr {
    pub group: String,
    pub version: String,
    pub resource: String,
}

impl Gvr {
    pub fn pods() -> Gvr {
        Gvr {
            group: String::new(),
            version: "v1".into(),
            resource: "pods".into(),
        }
    }

    fn base(&self) -> String {
        match self.group.is_empty() {
            true => format!("/api/{}", self.version),
            false => format!("/apis/{}/{}", self.group, self.version),
        }
    }

    pub fn namespaced_path(&self, ns: &str) -> String {
        format!("{}/namespaces/{ns}/{}", self.base(), self.resource)
    }
}

/// `group/version, Resource=name`, the form upstream puts in its error messages.
impl fmt::Display for Gvr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}/{}, Resource={}",
            self.group, self.version, self.resource
        )
    }
}

/// A namespaced resource that can be deleted, with the verbs that pick how its content is
/// removed and checked.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Resource {
    pub gvr: Gvr,
    pub list: bool,
    pub delete_collection: bool,
}

/// Upstream's `schema.ParseGroupVersion`.
pub fn parse_group_version(s: &str) -> Result<(String, String), String> {
    match s.matches('/').count() {
        0 => Ok((String::new(), s.to_owned())),
        1 => {
            let (g, v) = s.split_once('/').unwrap_or_default();
            Ok((g.to_owned(), v.to_owned()))
        }
        _ => Err(format!("unexpected GroupVersion string: {s}")),
    }
}

/// The deletable namespaced resources of one discovered `APIResourceList`. Subresources and
/// resources without `delete` are not content to remove.
pub fn deletable(gv: &str, list: &Value) -> Result<Vec<Resource>, String> {
    let (group, version) = parse_group_version(gv)?;
    let mut out = Vec::new();
    for r in list["resources"].as_array().into_iter().flatten() {
        let Some(name) = r["name"].as_str() else {
            continue;
        };
        let has = |verb: &str| {
            r["verbs"]
                .as_array()
                .is_some_and(|v| v.iter().any(|x| x == verb))
        };
        if r["namespaced"] != true || name.contains('/') || !has("delete") {
            continue;
        }
        out.push(Resource {
            gvr: Gvr {
                group: group.clone(),
                version: version.clone(),
                resource: name.to_owned(),
            },
            list: has("list"),
            delete_collection: has("deletecollection"),
        });
    }
    Ok(out)
}

/// Upstream's `ServerPreferredResources` selection: one version per group resource. The
/// preferred version wins; a resource served only by other versions keeps the first (highest
/// priority) of them. `lists` are `(is the group's preferred version, resources)` in server
/// order.
pub fn preferred(lists: Vec<(bool, Vec<Resource>)>) -> Vec<Resource> {
    let mut out: Vec<Resource> = Vec::new();
    let mut at: BTreeMap<(String, String), usize> = BTreeMap::new();
    for (is_preferred, resources) in lists {
        for r in resources {
            let key = (r.gvr.group.clone(), r.gvr.resource.clone());
            match at.get(&key) {
                Some(&i) if is_preferred => out[i] = r,
                Some(_) => {}
                None => {
                    at.insert(key, out.len());
                    out.push(r);
                }
            }
        }
    }
    out
}

/// The message of the discovery condition when some group versions could not be read, in
/// upstream's `ErrGroupDiscoveryFailed` wording.
pub fn discovery_failed_message(failed: &BTreeMap<String, String>) -> String {
    let each: Vec<_> = failed.iter().map(|(gv, e)| format!("{gv}: {e}")).collect();
    format!(
        "Discovery failed for some groups, {} failing: unable to retrieve the complete list of server APIs: {}",
        failed.len(),
        each.join(", ")
    )
}

/// What one resource still holds after its delete pass.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct GvrState {
    pub estimate: i64,
    pub remaining: usize,
    pub finalizers: BTreeMap<String, usize>,
}

/// The state of a resource from what is left in the namespace after deleting. `estimate` is the
/// graceful-termination wait computed before the delete. Remaining items with finalizers are
/// normal and wait `FINALIZER_ESTIMATE_SECS`; remaining items with none and no grace period
/// should already be gone, which is an error.
pub fn after_delete(
    estimate: i64,
    ns: &str,
    gvr: &Gvr,
    left: usize,
    finalizers: BTreeMap<String, usize>,
) -> (GvrState, Result<(), String>) {
    if left == 0 {
        return (GvrState::default(), Ok(()));
    }
    let mut state = GvrState {
        estimate,
        remaining: left,
        finalizers,
    };
    if estimate == 0 && state.finalizers.is_empty() {
        return (
            state,
            Err(format!(
                "unexpected items still remain in namespace: {ns} for gvr: {gvr}"
            )),
        );
    }
    if estimate == 0 {
        state.estimate = FINALIZER_ESTIMATE_SECS;
    }
    (state, Ok(()))
}

/// How long pods may still take to terminate: the longest grace period of a pod that has not
/// finished, or zero once the namespace has been deleting for that long.
pub fn graceful_estimate(
    pods: impl IntoIterator<Item = (Option<String>, Option<i64>)>,
    deleted_at: i64,
    now: i64,
) -> i64 {
    let longest = pods
        .into_iter()
        .filter(|(phase, _)| !matches!(phase.as_deref(), Some("Succeeded" | "Failed")))
        .filter_map(|(_, grace)| grace)
        .max()
        .unwrap_or(0);
    if now - deleted_at >= longest {
        0
    } else {
        longest
    }
}

#[derive(Default)]
pub struct Totals {
    remaining: BTreeMap<Gvr, usize>,
    finalizers: BTreeMap<String, usize>,
}

impl Totals {
    pub fn add(&mut self, gvr: &Gvr, state: &GvrState) {
        if state.remaining == 0 {
            return;
        }
        self.remaining.insert(gvr.clone(), state.remaining);
        for (f, n) in &state.finalizers {
            *self.finalizers.entry(f.clone()).or_default() += n;
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cond {
    pub type_: &'static str,
    pub status: &'static str,
    pub reason: &'static str,
    pub message: String,
}

/// Collects what went wrong in one pass, as upstream's `namespaceConditionUpdater`.
#[derive(Default)]
pub struct Failures {
    new: Vec<Cond>,
    content_errors: Vec<String>,
}

impl Failures {
    fn failing(&mut self, type_: &'static str, reason: &'static str, message: String) {
        self.new.push(Cond {
            type_,
            status: "True",
            reason,
            message,
        });
    }

    pub fn discovery(&mut self, message: String) {
        self.failing(DISCOVERY_FAILURE, "DiscoveryFailed", message);
    }

    pub fn group_version_parsing(&mut self, message: String) {
        self.failing(GV_PARSING_FAILURE, "GroupVersionParsingFailed", message);
    }

    pub fn content_error(&mut self, message: String) {
        self.content_errors.push(message);
    }

    pub fn totals(&mut self, t: &Totals) {
        if !t.remaining.is_empty() {
            let mut each: Vec<_> = t
                .remaining
                .iter()
                .map(|(g, n)| format!("{}.{} has {n} resource instances", g.resource, g.group))
                .collect();
            each.sort();
            self.failing(
                CONTENT_REMAINING,
                "SomeResourcesRemain",
                format!("Some resources are remaining: {}", each.join(", ")),
            );
        }
        if !t.finalizers.is_empty() {
            let mut each: Vec<_> = t
                .finalizers
                .iter()
                .map(|(f, n)| format!("{f} in {n} resource instances"))
                .collect();
            each.sort();
            self.failing(
                FINALIZERS_REMAINING,
                "SomeFinalizersRemain",
                format!(
                    "Some content in the namespace has finalizers remaining: {}",
                    each.join(", ")
                ),
            );
        }
    }

    /// The failing conditions of this pass, including the content failure that sums up the
    /// per-resource delete errors.
    pub fn finish(mut self) -> Vec<Cond> {
        if !self.content_errors.is_empty() {
            let mut msgs = std::mem::take(&mut self.content_errors);
            msgs.sort();
            let message = format!(
                "Failed to delete all resource types, {} remaining: {}",
                msgs.len(),
                msgs.join(", ")
            );
            self.failing(CONTENT_FAILURE, "ContentDeletionFailed", message);
        }
        self.new
    }
}

const TYPES: [&str; 5] = [
    DISCOVERY_FAILURE,
    GV_PARSING_FAILURE,
    CONTENT_FAILURE,
    CONTENT_REMAINING,
    FINALIZERS_REMAINING,
];

fn ok_condition(type_: &'static str) -> (&'static str, &'static str) {
    match type_ {
        DISCOVERY_FAILURE => ("ResourcesDiscovered", "All resources successfully discovered"),
        GV_PARSING_FAILURE => (
            "ParsedGroupVersions",
            "All legacy kube types successfully parsed",
        ),
        CONTENT_FAILURE => (
            "ContentDeleted",
            "All content successfully deleted, may be waiting on finalization",
        ),
        CONTENT_REMAINING => ("ContentRemoved", "All content successfully removed"),
        _ => (
            "ContentHasNoFinalizers",
            "All content-preserving finalizers finished",
        ),
    }
}

/// Brings the five conditions this controller owns in line with `found`, the failing
/// conditions of this pass; the others become False. `lastTransitionTime` moves only when the
/// status flips. Returns whether anything changed, so an unchanged namespace costs no write.
pub fn update_conditions(existing: &mut Value, found: &[Cond], now: &str) -> bool {
    if !existing.is_array() {
        *existing = json!([]);
    }
    let list = existing.as_array_mut().expect("just made an array");
    let mut changed = false;
    for type_ in TYPES {
        let want = found
            .iter()
            .find(|c| c.type_ == type_)
            .cloned()
            .unwrap_or_else(|| {
                let (reason, message) = ok_condition(type_);
                Cond {
                    type_,
                    status: "False",
                    reason,
                    message: message.to_owned(),
                }
            });
        let Some(at) = list.iter().position(|c| c["type"] == type_) else {
            list.push(json!({"type": type_, "status": want.status, "reason": want.reason,
                "message": want.message, "lastTransitionTime": now}));
            changed = true;
            continue;
        };
        let old = &mut list[at];
        if old["status"] == want.status
            && old["message"] == want.message
            && old["reason"] == want.reason
        {
            continue;
        }
        if old["status"] != want.status {
            old["lastTransitionTime"] = now.into();
        }
        old["status"] = want.status.into();
        old["reason"] = want.reason.into();
        old["message"] = want.message.into();
        changed = true;
    }
    changed
}

/// `spec.finalizers` without `token`, sorted as upstream sends them.
pub fn without_finalizer(spec_finalizers: &Value, token: &str) -> Vec<String> {
    let mut out: Vec<String> = spec_finalizers
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(|f| *f != token)
        .map(str::to_owned)
        .collect();
    out.sort();
    out.dedup();
    out
}

/// What to do with a namespace after its content was deleted.
#[derive(Debug, PartialEq, Eq)]
pub enum Next {
    /// Something could not be deleted or discovered: the namespace must not be released.
    Retry(String),
    /// Content is still going away; look again after the estimate.
    Wait(i64),
    /// Nothing is left: remove the finalizer.
    Release,
}

pub fn next(errors: &[String], estimate: i64) -> Next {
    if !errors.is_empty() {
        Next::Retry(errors.join(", "))
    } else if estimate > 0 {
        Next::Wait(estimate)
    } else {
        Next::Release
    }
}
