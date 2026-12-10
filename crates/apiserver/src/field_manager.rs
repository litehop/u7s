//! Server-side-apply field ownership: the `metadata.managedFields` bookkeeping that lets an
//! apply detect conflicts, take ownership with `force`, and remove fields it stopped
//! applying. Field identity follows structured-merge-diff's path elements (`f:` field, `k:`
//! keyed list item, `v:` set member); list merge keys come from the same tables
//! strategic-merge-patch uses, so ownership and merge agree on what an item is.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{json, Map, Value};

use crate::patch::{ssa_merge_key_for_path, MergeKeyKind};
use crate::types::DeleteOptions;

/// One structured-merge-diff path: `["f:spec", "f:containers", "k:{\"name\":\"c\"}", "f:image"]`.
pub(crate) type Path = Vec<String>;
type PathSet = BTreeSet<Path>;

const OPERATION_APPLY: &str = "Apply";
const OPERATION_UPDATE: &str = "Update";

/// Server-managed identity fields no manager owns (structured-merge-diff's `stripMeta`).
const UNOWNED: &[&str] = &[
    "apiVersion",
    "kind",
    "metadata.name",
    "metadata.namespace",
    "metadata.creationTimestamp",
    "metadata.selfLink",
    "metadata.uid",
    "metadata.clusterName",
    "metadata.generation",
    "metadata.managedFields",
    "metadata.resourceVersion",
];

/// String maps the schema marks granular: the map itself is a member alongside its keys.
const MAP_FIELDS: &[&str] = &["metadata.labels", "metadata.annotations"];

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Manager {
    name: String,
    operation: &'static str,
    api_version: String,
    subresource: Option<String>,
    time: Option<String>,
    set: PathSet,
}

impl Manager {
    /// Upstream identifies a manager by name, operation, subresource and apiVersion, except
    /// that an applier's apiVersion is blanked: it has one entry across versions.
    fn is(
        &self,
        name: &str,
        operation: &str,
        subresource: Option<&str>,
        api_version: &str,
    ) -> bool {
        (operation == OPERATION_APPLY || self.api_version == api_version)
            && self.name == name
            && self.operation == operation
            && self.subresource.as_deref() == subresource
    }
}

#[derive(Debug)]
pub(crate) struct Conflict {
    manager: String,
    api_version: String,
    field: String,
}

pub(crate) struct Request<'a> {
    pub manager: &'a str,
    pub api_version: &'a str,
    pub subresource: Option<&'a str>,
    /// CRD `openAPIV3Schema` for custom resources, `None` for built-ins.
    pub schema: Option<&'a Value>,
    pub now: &'a str,
}

pub(crate) struct ApplyPlan {
    /// Fields the manager applied before, no longer applies, and nobody else owns.
    removals: Vec<Path>,
    /// Removals whose emptied parent stays as a null: the CRD schema does not describe it, so
    /// the apiserver's structural null pruning never reaches it.
    keep_null: PathSet,
    managers: Vec<Manager>,
    mine: Option<usize>,
}

#[derive(Default)]
struct Extracted {
    set: PathSet,
    /// Members that carry a comparable value: scalars and atomic lists.
    values: BTreeMap<Path, Value>,
}

fn join(dotted: &str, key: &str) -> String {
    if dotted.is_empty() {
        key.to_string()
    } else {
        format!("{dotted}.{key}")
    }
}

fn extract(obj: &Value, schema: Option<&Value>) -> Extracted {
    let mut out = Extracted::default();
    if let Some(m) = obj.as_object() {
        walk_children(m, "", &mut Vec::new(), schema, &mut out);
    }
    out
}

/// `ToFieldSet` of a pruned object: a null the removal left behind is still a member.
fn member_set(obj: &Value, schema: Option<&Value>) -> PathSet {
    fn nulls(m: &Map<String, Value>, path: &mut Path, out: &mut PathSet) {
        for (k, v) in m {
            path.push(format!("f:{k}"));
            match v {
                Value::Null => {
                    out.insert(path.clone());
                }
                Value::Object(c) => nulls(c, path, out),
                _ => {}
            }
            path.pop();
        }
    }
    let mut set = extract(obj, schema).set;
    if let Some(m) = obj.as_object() {
        nulls(m, &mut Vec::new(), &mut set);
    }
    set
}

fn walk_children(
    m: &Map<String, Value>,
    dotted: &str,
    path: &mut Path,
    schema: Option<&Value>,
    out: &mut Extracted,
) {
    for (k, child) in m {
        let d = join(dotted, k);
        if UNOWNED.contains(&d.as_str()) {
            continue;
        }
        path.push(format!("f:{k}"));
        walk_field(child, &d, path, schema, out);
        path.pop();
    }
}

fn walk_field(
    v: &Value,
    dotted: &str,
    path: &mut Path,
    schema: Option<&Value>,
    out: &mut Extracted,
) {
    match v {
        Value::Null => {}
        Value::Object(m) if !m.is_empty() => {
            if MAP_FIELDS.contains(&dotted) || !is_named(path, schema) {
                out.set.insert(path.clone());
            }
            walk_children(m, dotted, path, schema, out);
        }
        Value::Array(items) => walk_list(items, v, dotted, path, schema, out),
        _ => {
            out.set.insert(path.clone());
            if !v.as_object().is_some_and(Map::is_empty) {
                out.values.insert(path.clone(), v.clone());
            }
        }
    }
}

fn walk_list(
    items: &[Value],
    list: &Value,
    dotted: &str,
    path: &mut Path,
    schema: Option<&Value>,
    out: &mut Extracted,
) {
    match ssa_merge_key_for_path(dotted, schema) {
        MergeKeyKind::Key(keys) => {
            if let Some(ids) = item_ids(items, &keys) {
                for (item, id) in items.iter().zip(ids) {
                    path.push(id);
                    out.set.insert(path.clone());
                    if let Some(m) = item.as_object() {
                        walk_children(m, dotted, path, schema, out);
                    }
                    path.pop();
                }
                return;
            }
        }
        MergeKeyKind::Set => {
            if items
                .iter()
                .all(|i| !i.is_object() && !i.is_array() && !i.is_null())
            {
                for item in items {
                    path.push(format!("v:{item}"));
                    out.set.insert(path.clone());
                    out.values.insert(path.clone(), item.clone());
                    path.pop();
                }
                return;
            }
        }
        MergeKeyKind::Replace | MergeKeyKind::Unknown => {}
    }
    out.set.insert(path.clone());
    out.values.insert(path.clone(), list.clone());
}

/// A port's `protocol` is part of its identity and defaults to TCP, so an item that omits it
/// is the same item as one that spells it out.
fn key_value(v: Option<&Value>, key: &str) -> Option<Value> {
    match v {
        Some(v) => Some(v.clone()),
        None if key == "protocol" => Some(Value::String("TCP".into())),
        None => None,
    }
}

/// `k:{...}` identity per item, or `None` when any item lacks every key field or two items
/// collide — the list is then treated as atomic, as upstream does for an unkeyable list.
fn item_ids(items: &[Value], keys: &[String]) -> Option<Vec<String>> {
    let mut seen = BTreeSet::new();
    let mut ids = Vec::with_capacity(items.len());
    for item in items {
        let obj = item.as_object()?;
        let mut key = Map::new();
        for k in keys {
            if let Some(v) = key_value(obj.get(k), k) {
                key.insert(k.clone(), v);
            }
        }
        if !keys.iter().any(|k| k != "protocol" && obj.contains_key(k)) {
            return None;
        }
        let id = format!("k:{}", Value::Object(key));
        if !seen.insert(id.clone()) {
            return None;
        }
        ids.push(id);
    }
    Some(ids)
}

fn parse_fields_v1(node: &Value) -> PathSet {
    fn go(node: &Value, path: &mut Path, out: &mut PathSet) {
        let Some(m) = node.as_object() else { return };
        if m.is_empty() {
            if !path.is_empty() {
                out.insert(path.clone());
            }
            return;
        }
        for (k, child) in m {
            if k == "." {
                out.insert(path.clone());
            } else {
                path.push(k.clone());
                go(child, path, out);
                path.pop();
            }
        }
    }
    let mut out = PathSet::new();
    go(node, &mut Vec::new(), &mut out);
    out
}

fn to_fields_v1(set: &PathSet) -> Value {
    #[derive(Default)]
    struct Node {
        member: bool,
        children: BTreeMap<String, Node>,
    }
    fn render(n: &Node) -> Value {
        let mut m = Map::new();
        if n.member && !n.children.is_empty() {
            m.insert(".".into(), json!({}));
        }
        for (k, c) in &n.children {
            m.insert(k.clone(), render(c));
        }
        Value::Object(m)
    }
    let mut root = Node::default();
    for path in set {
        let mut n = &mut root;
        for e in path {
            n = n.children.entry(e.clone()).or_default();
        }
        n.member = true;
    }
    render(&root)
}

fn read_managers(obj: &Value) -> Vec<Manager> {
    obj["metadata"]["managedFields"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|e| {
            Some(Manager {
                name: e.get("manager")?.as_str()?.to_string(),
                operation: match e.get("operation")?.as_str()? {
                    OPERATION_APPLY => OPERATION_APPLY,
                    OPERATION_UPDATE => OPERATION_UPDATE,
                    _ => return None,
                },
                api_version: e.get("apiVersion")?.as_str()?.to_string(),
                subresource: e
                    .get("subresource")
                    .and_then(|v| v.as_str())
                    .map(String::from),
                time: e.get("time").and_then(|v| v.as_str()).map(String::from),
                set: parse_fields_v1(e.get("fieldsV1")?),
            })
        })
        .collect()
}

fn write_managers(obj: &mut Value, managers: &[Manager]) {
    let Some(meta) = obj.get_mut("metadata").and_then(|m| m.as_object_mut()) else {
        return;
    };
    if managers.is_empty() {
        meta.remove("managedFields");
        return;
    }
    let entries: Vec<Value> = managers
        .iter()
        .map(|m| {
            let mut e = json!({
                "manager": m.name,
                "operation": m.operation,
                "apiVersion": m.api_version,
                "fieldsType": "FieldsV1",
                "fieldsV1": to_fields_v1(&m.set),
            });
            if let Some(t) = &m.time {
                e["time"] = json!(t);
            }
            if let Some(s) = &m.subresource {
                e["subresource"] = json!(s);
            }
            e
        })
        .collect();
    meta.insert("managedFields".into(), Value::Array(entries));
}

fn elem_matches(item: &Value, elem: &str) -> bool {
    if let Some(k) = elem.strip_prefix("k:") {
        let Ok(Value::Object(key)) = serde_json::from_str::<Value>(k) else {
            return false;
        };
        key.iter()
            .all(|(kk, vv)| key_value(item.get(kk), kk).as_ref() == Some(vv))
    } else if let Some(v) = elem.strip_prefix("v:") {
        serde_json::from_str::<Value>(v).is_ok_and(|v| *item == v)
    } else {
        false
    }
}

fn get_at<'a>(mut v: &'a Value, path: &[String]) -> Option<&'a Value> {
    for e in path {
        v = match e.strip_prefix("f:") {
            Some(f) => v.as_object()?.get(f)?,
            None => v.as_array()?.iter().find(|i| elem_matches(i, e))?,
        };
    }
    Some(v)
}

fn get_at_mut<'a>(mut v: &'a mut Value, path: &[String]) -> Option<&'a mut Value> {
    for e in path {
        v = match e.strip_prefix("f:") {
            Some(f) => v.as_object_mut()?.get_mut(f)?,
            None => v.as_array_mut()?.iter_mut().find(|i| elem_matches(i, e))?,
        };
    }
    Some(v)
}

fn is_item(elem: &str) -> bool {
    elem.starts_with("k:") || elem.starts_with("v:")
}

fn owns(set: &PathSet, p: &Path) -> bool {
    if p.last().is_some_and(|e| is_item(e)) {
        set.range(p.clone()..)
            .next()
            .is_some_and(|q| q.starts_with(p))
    } else {
        set.contains(p)
    }
}

fn display_path(path: &[String]) -> String {
    let mut s = String::new();
    for e in path {
        if let Some(f) = e.strip_prefix("f:") {
            s.push('.');
            s.push_str(f);
        } else if let Some(k) = e.strip_prefix("k:") {
            if let Ok(Value::Object(m)) = serde_json::from_str::<Value>(k) {
                let parts: Vec<String> = m.iter().map(|(k, v)| format!("{k}={v}")).collect();
                s.push_str(&format!("[{}]", parts.join(",")));
            }
        } else if let Some(v) = e.strip_prefix("v:") {
            s.push_str(&format!("[={v}]"));
        }
    }
    s
}

/// The fields a write through `subresource` (`None` is the main resource) neither takes nor
/// owns, as upstream's per-strategy `GetResetFields` (release-1.37). `kind` is the built-in
/// kind; `None` is a custom resource. The main resource of every kind with a status
/// subresource resets `status` (a `CertificateSigningRequest` also `spec`); custom
/// resources' `/status` resets all of `metadata`.
pub(crate) fn reset_fields(
    kind: Option<&str>,
    subresource: Option<&str>,
) -> &'static [&'static [&'static str]] {
    match (kind, subresource) {
        (Some("CertificateSigningRequest"), None) => &[&["spec"], &["status"]],
        (_, None) => &[&["status"]],
        (None, Some(_)) => &[&["metadata"], &["spec"]],
        (Some("Deployment"), Some("status")) => &[&["spec"], &["metadata", "labels"]],
        (Some("Pod"), Some("status")) => &[
            &["spec"],
            &["metadata", "deletionTimestamp"],
            &["metadata", "ownerReferences"],
        ],
        (Some("CertificateSigningRequest"), Some("status")) => {
            &[&["spec"], &["status", "conditions"]]
        }
        (Some("CertificateSigningRequest"), Some("approval")) => {
            &[&["spec"], &["status", "certificate"]]
        }
        (Some(kind), Some(_)) if STATUS_RESETS_METADATA.contains(&kind) => {
            &[&["metadata"], &["spec"]]
        }
        (Some(_), Some(_)) => &[&["spec"]],
    }
}

/// Built-in kinds whose status strategy resets all of `metadata` as well as `spec`; every
/// other kind's resets `spec` only.
const STATUS_RESETS_METADATA: &[&str] = &[
    "APIService",
    "FlowSchema",
    "PriorityLevelConfiguration",
    "PodCertificateRequest",
    "ResourceClaim",
    "CSINode",
    "DeviceTaintRule",
    "ServiceCIDR",
    "StorageVersionMigration",
    "ValidatingAdmissionPolicy",
    "VolumeAttachment",
];

/// Remove each of `paths` (object members, outermost first) from `body`.
pub(crate) fn strip_paths(body: &mut Value, paths: &[&[&str]]) {
    for path in paths {
        let Some((last, parents)) = path.split_last() else {
            continue;
        };
        let mut at = Some(&mut *body);
        for p in parents {
            at = at.and_then(|v| v.get_mut(*p));
        }
        if let Some(o) = at.and_then(Value::as_object_mut) {
            o.remove(*last);
        }
    }
}

/// The part of an apply body the apply actually manages: a kind with a status subresource
/// never takes `status` from a main-resource write, so it owns nothing there.
pub(crate) fn applied_fields(
    body: &Value,
    kind: Option<&str>,
    has_status_subresource: bool,
) -> Value {
    let mut applied = body.clone();
    if has_status_subresource {
        strip_paths(&mut applied, reset_fields(kind, None));
    }
    applied
}

const FIELD_MANAGER_HEADER: &str = "x-u7s-field-manager";
const FORCE_HEADER: &str = "x-u7s-force";

/// Forward `?fieldManager=`/`?force=` to a handler that has no query extractor of its own
/// (custom-resource patch, reached through the generic handler's fallback).
pub(crate) fn forward_query(
    headers: &mut axum::http::HeaderMap,
    manager: Option<&str>,
    force: bool,
) {
    if let Some(Ok(v)) = manager.map(axum::http::HeaderValue::from_str) {
        headers.insert(FIELD_MANAGER_HEADER, v);
    }
    if force {
        headers.insert(FORCE_HEADER, axum::http::HeaderValue::from_static("true"));
    }
}

/// The manager and `force` flag of a request whose query was forwarded by [`forward_query`].
pub(crate) fn forwarded_query(headers: &axum::http::HeaderMap) -> (String, bool) {
    let get = |h: &str| headers.get(h).and_then(|v| v.to_str().ok());
    let user_agent = headers
        .get(axum::http::header::USER_AGENT)
        .and_then(|v| v.to_str().ok());
    (
        request_manager(get(FIELD_MANAGER_HEADER), user_agent),
        get(FORCE_HEADER) == Some("true"),
    )
}

/// Who is writing, for handlers that record ownership of a non-apply write.
pub(crate) struct WriteIdentity {
    manager: String,
    now: String,
    force: bool,
}

impl WriteIdentity {
    pub(crate) fn new(query_manager: Option<&str>, headers: &axum::http::HeaderMap) -> Self {
        let forwarded = headers
            .get(FIELD_MANAGER_HEADER)
            .and_then(|v| v.to_str().ok());
        let user_agent = headers
            .get(axum::http::header::USER_AGENT)
            .and_then(|v| v.to_str().ok());
        Self {
            manager: request_manager(query_manager.or(forwarded), user_agent),
            now: crate::util::utc_now_rfc3339(),
            force: headers.get(FORCE_HEADER).and_then(|v| v.to_str().ok()) == Some("true"),
        }
    }

    /// Plan an apply of `patch` to a subresource of `live`. Only the top-level members in
    /// `fields` are applied: the others belong to the main resource (or are reset by the
    /// subresource's strategy), so this manager must not come to own them.
    pub(crate) fn plan_subresource_apply(
        &self,
        live: &Value,
        patch: &Value,
        fields: &[&str],
        api_version: &str,
        subresource: &str,
        schema: Option<&Value>,
    ) -> Result<ApplyPlan, crate::status::StatusError> {
        let mut applied = Value::Object(
            fields
                .iter()
                .filter_map(|f| patch.get(*f).map(|v| (f.to_string(), v.clone())))
                .collect(),
        );
        crate::handlers::json_patch::strip_managed_fields(&mut applied);
        plan_apply(
            live,
            &applied,
            self.force,
            &Request {
                manager: &self.manager,
                api_version,
                subresource: Some(subresource),
                schema,
                now: &self.now,
            },
        )
        .map_err(PlanError::into_status)
    }

    /// Record a subresource write: an apply owns exactly what its plan names, anything
    /// else is an Update of the fields that changed.
    pub(crate) fn record_subresource_write(
        &self,
        plan: Option<&ApplyPlan>,
        before: &Value,
        after: &mut Value,
        api_version: &str,
        subresource: &str,
        schema: Option<&Value>,
    ) -> Result<(), crate::status::StatusError> {
        match plan {
            Some(plan) => {
                plan.record(after);
                Ok(())
            }
            None => self.record(before, after, api_version, Some(subresource), schema),
        }
    }

    /// Record `after` as an Update by this writer of `before` (`Value::Null` for a create).
    pub(crate) fn record(
        &self,
        before: &Value,
        after: &mut Value,
        api_version: &str,
        subresource: Option<&str>,
        schema: Option<&Value>,
    ) -> Result<(), crate::status::StatusError> {
        record_update(
            before,
            after,
            &Request {
                manager: &self.manager,
                api_version,
                subresource,
                schema,
                now: &self.now,
            },
        )
    }
}

/// The manager name upstream records for a request without `?fieldManager=`: the user agent's
/// product token.
pub(crate) fn request_manager(query: Option<&str>, user_agent: Option<&str>) -> String {
    if let Some(q) = query.filter(|q| !q.is_empty()) {
        return q.to_string();
    }
    user_agent
        .and_then(|ua| ua.split('/').next())
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .unwrap_or("unknown")
        .to_string()
}

/// What a write did to an object, as paths in one version of it.
#[derive(Clone, Default)]
struct Comparison {
    /// Fields the write added or modified.
    touched: PathSet,
    removed: PathSet,
}

fn compare(old: &Extracted, new: &Extracted) -> Comparison {
    let mut touched: PathSet = new.set.difference(&old.set).cloned().collect();
    for (path, value) in &new.values {
        if old.values.get(path).is_some_and(|v| v != value) {
            touched.insert(path.clone());
        }
    }
    Comparison {
        touched,
        removed: old.set.difference(&new.set).cloned().collect(),
    }
}

/// The write's comparison at each version a manager recorded its fields in, as
/// structured-merge-diff's updater computes it: the old and new objects are converted to the
/// manager's version and compared there, so a manager's set is never rewritten.
struct Versions<'a> {
    old: &'a Value,
    new: &'a Value,
    req: &'a Request<'a>,
    local: Comparison,
    cache: BTreeMap<String, Option<Comparison>>,
}

enum Moved {
    Same,
    Missing,
    To(Extracted),
}

impl<'a> Versions<'a> {
    fn new(old: &'a Value, new: &'a Value, req: &'a Request<'a>, local: Comparison) -> Self {
        Versions {
            old,
            new,
            req,
            local,
            cache: BTreeMap::new(),
        }
    }

    fn moved(&self, obj: &Value, version: &str) -> Result<Moved, crate::status::StatusError> {
        let kind = self.new["kind"].as_str().unwrap_or("");
        if obj.is_null() {
            return Ok(Moved::To(Extracted::default()));
        }
        match crate::convert::between(kind, self.req.api_version, version, obj) {
            Ok(None) => Ok(Moved::Same),
            Ok(Some(v)) => Ok(Moved::To(extract(&v, self.req.schema))),
            Err(crate::convert::BetweenError::MissingVersion) => Ok(Moved::Missing),
            Err(crate::convert::BetweenError::Convert(e)) => Err(crate::status::Status::unknown(
                format!("failed to convert {kind} to {version} to compare managed fields: {e}"),
            )),
        }
    }

    /// `None` when the version is not served: upstream drops that manager.
    fn at(&mut self, version: &str) -> Result<Option<Comparison>, crate::status::StatusError> {
        if version == self.req.api_version {
            return Ok(Some(self.local.clone()));
        }
        if let Some(c) = self.cache.get(version) {
            return Ok(c.clone());
        }
        let c = match (
            self.moved(self.new, version)?,
            self.moved(self.old, version)?,
        ) {
            (Moved::Same, _) | (_, Moved::Same) => Some(self.local.clone()),
            (Moved::Missing, _) | (_, Moved::Missing) => None,
            (Moved::To(new), Moved::To(old)) => Some(compare(&old, &new)),
        };
        self.cache.insert(version.to_string(), c.clone());
        Ok(c)
    }
}

/// Why an apply could not be planned.
#[derive(Debug)]
pub(crate) enum PlanError {
    Conflicts(Vec<Conflict>),
    Failed(crate::status::StatusError),
}

impl From<crate::status::StatusError> for PlanError {
    fn from(e: crate::status::StatusError) -> Self {
        PlanError::Failed(e)
    }
}

impl PlanError {
    pub(crate) fn into_status(self) -> crate::status::StatusError {
        match self {
            PlanError::Conflicts(c) => Conflict::into_status(c),
            PlanError::Failed(e) => e,
        }
    }
}

/// Decide what an apply of `applied` onto `live` owns, conflicts with, and removes. `live`
/// is `Value::Null` for an apply that creates the object.
pub(crate) fn plan_apply(
    live: &Value,
    applied: &Value,
    force: bool,
    req: &Request<'_>,
) -> Result<ApplyPlan, PlanError> {
    let ext = extract(applied, req.schema);
    let mut managers = read_managers(live);
    let me = managers.iter().position(|m| {
        m.is(
            req.manager,
            OPERATION_APPLY,
            req.subresource,
            req.api_version,
        )
    });
    let mut merged = Value::Null;
    if me.is_some() || managers.iter().any(|m| m.api_version != req.api_version) {
        merged = live.clone();
        crate::patch::strategic_merge_patch_ssa(&mut merged, applied).map_err(|e| {
            crate::status::Status::internal(format!("failed to merge the applied config: {e:?}"))
        })?;
    }
    let dropped = match me {
        Some(i) => prune(&merged, &managers, i, &ext, req)?,
        None => PathSet::new(),
    };

    let touched_here: PathSet = ext
        .values
        .iter()
        .filter(|(path, value)| get_at(live, path).is_some_and(|current| current != *value))
        .map(|(path, _)| path.clone())
        .collect();
    let local = Comparison {
        touched: touched_here,
        removed: PathSet::new(),
    };
    let mut versions = Versions::new(live, &merged, req, local);

    let mut conflicts = Vec::new();
    let mut subtract: Vec<(usize, PathSet)> = Vec::new();
    for (i, m) in managers.iter().enumerate() {
        if Some(i) == me {
            continue;
        }
        let Some(cmp) = versions.at(&m.api_version)? else {
            subtract.push((i, m.set.clone()));
            continue;
        };
        let hit: PathSet = m.set.intersection(&cmp.touched).cloned().collect();
        conflicts.extend(hit.iter().map(|p| Conflict {
            manager: m.name.clone(),
            api_version: m.api_version.clone(),
            field: display_path(p),
        }));
        let lost: PathSet = hit.union(&cmp.removed).cloned().collect();
        subtract.push((i, lost));
    }
    if !conflicts.is_empty() && !force {
        return Err(PlanError::Conflicts(conflicts));
    }
    for (i, lost) in subtract {
        managers[i].set.retain(|p| !lost.contains(p));
    }

    let mut removals: Vec<Path> = dropped
        .iter()
        .filter(|p| {
            // Still applied, just with a different shape (atomic list <-> keyed items): the
            // field is not dropped, so neither it nor its items may be deleted.
            // An explicit empty struct is a member but holds nothing: its old children go.
            let covered_by_atomic = ext
                .values
                .iter()
                .any(|(q, v)| p.starts_with(q) && v.as_object().is_none_or(|o| !o.is_empty()));
            let still_applied_below = ext
                .set
                .range((*p).clone()..)
                .next()
                .is_some_and(|q| q.starts_with(p));
            !covered_by_atomic && !still_applied_below
        })
        .filter(|p| {
            !managers
                .iter()
                .enumerate()
                .any(|(i, m)| Some(i) != me && owns(&m.set, p))
        })
        .cloned()
        .collect();
    // Items first, so an item is matched by its key fields before its own children (which
    // include those key fields) are removed; then deepest-first so a map is only emptied
    // after its entries.
    sort_for_removal(&mut removals);

    let unchanged = me
        .is_some_and(|i| managers[i].set == ext.set && managers[i].api_version == req.api_version);
    let time = match me {
        Some(i) if unchanged => managers[i].time.clone(),
        _ => Some(req.now.to_string()),
    };
    let mine = Manager {
        name: req.manager.to_string(),
        operation: OPERATION_APPLY,
        api_version: req.api_version.to_string(),
        subresource: req.subresource.map(String::from),
        time,
        set: ext.set,
    };
    match me {
        Some(i) => managers[i] = mine,
        None => managers.push(mine),
    }
    managers.retain(|m| {
        !m.set.is_empty()
            || m.is(
                req.manager,
                OPERATION_APPLY,
                req.subresource,
                req.api_version,
            )
    });
    let mine = managers.iter().position(|m| {
        m.is(
            req.manager,
            OPERATION_APPLY,
            req.subresource,
            req.api_version,
        )
    });
    let keep_null = removals
        .iter()
        .filter(|p| {
            req.schema.is_some_and(|s| {
                p.split_last()
                    .is_some_and(|(_, parent)| !parent.is_empty() && !described(parent, s))
            })
        })
        .cloned()
        .collect();
    Ok(ApplyPlan {
        removals,
        keep_null,
        managers,
        mine,
    })
}

fn sort_for_removal(paths: &mut [Path]) {
    paths.sort_by_key(|p| {
        (
            !p.last().is_some_and(|e| is_item(e)),
            std::cmp::Reverse(p.len()),
        )
    });
}

/// Structured-merge-diff's `prune`: the fields (at the request's version) the applier owned
/// in its previous set and no longer sends, minus what another manager or the applier's new
/// set still owns at any version. The previous set is removed from `merged` at the version it
/// was recorded in, each manager's version then adds back what its managers own (path
/// membership only), addBackDanglingItems puts back everything outside the previous set that
/// the pruning dropped, and the result is converted to the request's version, where
/// conversion defaults come back.
fn prune(
    merged: &Value,
    managers: &[Manager],
    me: usize,
    ext: &Extracted,
    req: &Request<'_>,
) -> Result<PathSet, crate::status::StatusError> {
    let previous = &managers[me];
    if previous.set.is_empty() {
        return Ok(PathSet::new());
    }
    let kind = merged["kind"].as_str().unwrap_or("");
    let convert =
        |obj: &Value, from: &str, dst: &str| match crate::convert::between(kind, from, dst, obj) {
            Ok(v) => Ok(Some(v.unwrap_or_else(|| obj.clone()))),
            Err(crate::convert::BetweenError::MissingVersion) => Ok(None),
            Err(crate::convert::BetweenError::Convert(e)) => Err(crate::status::Status::unknown(
                format!("failed to convert {kind} to {dst} to prune managed fields: {e}"),
            )),
        };
    let Some(at_last) = convert(merged, req.api_version, &previous.api_version)? else {
        return Ok(PathSet::new());
    };
    let mut pruned = at_last.clone();
    let last_set = ensure_named_fields(&previous.set, req.schema);
    let mut last: Vec<Path> = last_set.iter().cloned().collect();
    sort_for_removal(&mut last);
    for p in &last {
        remove_member(&mut pruned, p, true);
    }
    let mut at_version: BTreeMap<&str, PathSet> = BTreeMap::new();
    for (i, m) in managers.iter().enumerate() {
        if i != me {
            at_version
                .entry(&m.api_version)
                .or_default()
                .extend(m.set.iter().cloned());
        }
    }
    at_version
        .entry(req.api_version)
        .or_default()
        .extend(ext.set.iter().cloned());
    // The previous version first, so a field the conversion needs is back before it runs.
    let mut order: Vec<(&str, PathSet)> = Vec::new();
    if let Some(managed) = at_version.remove(previous.api_version.as_str()) {
        order.push((&previous.api_version, managed));
    }
    order.extend(at_version);
    let (mut current, mut from) = (at_last.clone(), previous.api_version.as_str());
    for (version, managed) in order {
        let (Some(m), Some(p)) = (
            convert(&current, from, version)?,
            convert(&pruned, from, version)?,
        ) else {
            continue;
        };
        let pruned_set = ensure_named_fields(&member_set(&p, req.schema), req.schema);
        let managed = ensure_named_fields(&managed, req.schema);
        let mut lost: Vec<Path> = ensure_named_fields(&member_set(&m, req.schema), req.schema)
            .into_iter()
            .filter(|q| !pruned_set.contains(q) && !owns(&managed, q))
            .collect();
        sort_for_removal(&mut lost);
        let mut next = m.clone();
        for q in &lost {
            remove_member(&mut next, q, true);
        }
        (current, pruned, from) = (m, next, version);
    }
    // addBackDanglingItems: start again from the unpruned object and remove only what the
    // pruning dropped that the applier had in its previous set.
    let Some(pruned) = convert(&pruned, from, &previous.api_version)? else {
        return Ok(PathSet::new());
    };
    let pruned_set = ensure_named_fields(&member_set(&pruned, req.schema), req.schema);
    let mut dangling: Vec<Path> =
        ensure_named_fields(&member_set(&at_last, req.schema), req.schema)
            .into_iter()
            .filter(|q| !pruned_set.contains(q) && last_set.contains(q))
            .collect();
    sort_for_removal(&mut dangling);
    let mut pruned = at_last;
    for q in &dangling {
        remove_member(&mut pruned, q, true);
    }
    let from = previous.api_version.as_str();
    // Converting through the hub even at the same version would re-add the hub's defaults.
    let pruned = if from == req.api_version {
        pruned
    } else {
        let Some(pruned) = convert(&pruned, from, req.api_version)? else {
            return Ok(PathSet::new());
        };
        pruned
    };
    let remaining = ensure_named_fields(&member_set(&pruned, req.schema), req.schema);
    let applied = ensure_named_fields(&ext.set, req.schema);
    Ok(
        ensure_named_fields(&member_set(merged, req.schema), req.schema)
            .difference(&remaining)
            .filter(|p| !applied.contains(*p))
            .cloned()
            .collect(),
    )
}

/// `EnsureNamedFieldsAreMembers`: an object field with a member beneath it is itself a member,
/// so removing it takes everything under it. Identity fields no manager owns are never
/// ancestors of a member, or `metadata` would go with its labels.
/// With a CRD schema only fields it declares under `properties` are named; a key of an
/// `additionalProperties` map is not, and neither is anything the schema does not describe.
fn ensure_named_fields(set: &PathSet, schema: Option<&Value>) -> PathSet {
    let mut out = set.clone();
    for p in set {
        for n in 1..p.len() {
            let q = &p[..n];
            if q[n - 1].starts_with("f:") && !holds_unowned(q) && is_named(q, schema) {
                out.insert(q.to_vec());
            }
        }
    }
    out
}

/// `atom.Map.FindField` along the path: the last element names a declared field. Identity
/// and metadata fields are not in a CRD's schema, so they stay named.
fn is_named(path: &[String], schema: Option<&Value>) -> bool {
    let Some(mut node) = schema else {
        return true;
    };
    if matches!(path[0].as_str(), "f:apiVersion" | "f:kind" | "f:metadata") {
        return true;
    }
    for (i, e) in path.iter().enumerate() {
        let last = i + 1 == path.len();
        if let Some(name) = e.strip_prefix("f:") {
            if let Some(field) = node.get("properties").and_then(|p| p.get(name)) {
                node = field;
            } else if let Some(value) = node.get("additionalProperties").filter(|v| v.is_object()) {
                if last {
                    return false;
                }
                node = value;
            } else {
                return false;
            }
        } else if let Some(items) = node.get("items").filter(|v| v.is_object()) {
            node = items;
        } else {
            return false;
        }
    }
    true
}

/// Whether the CRD schema describes the field at `path` (declared under `properties`, or a key
/// of an `additionalProperties` map): the apiserver prunes a null there. Beneath a subtree the
/// schema leaves open (preserve-unknown, or no `properties`) a null is data and stays.
fn described(path: &[String], schema: &Value) -> bool {
    let mut node = schema;
    for e in path {
        let next = match e.strip_prefix("f:") {
            Some(name) => node
                .get("properties")
                .and_then(|p| p.get(name))
                .or_else(|| node.get("additionalProperties").filter(|v| v.is_object())),
            None => node.get("items").filter(|v| v.is_object()),
        };
        match next {
            Some(n) => node = n,
            None => return false,
        }
    }
    true
}

fn holds_unowned(path: &[String]) -> bool {
    let Some(names) = path
        .iter()
        .map(|e| e.strip_prefix("f:"))
        .collect::<Option<Vec<_>>>()
    else {
        return false;
    };
    let dotted = format!("{}.", names.join("."));
    UNOWNED.iter().any(|u| u.starts_with(&dotted))
}

impl ApplyPlan {
    /// Whether this apply deletes `fields` (object members, outermost first) because the
    /// applier owned it before and no longer sends it.
    pub(crate) fn removes(&self, fields: &[&str]) -> bool {
        let want: Path = fields.iter().map(|f| format!("f:{f}")).collect();
        self.removals.contains(&want)
    }

    /// Keep only the applier's owned paths for which `keep` holds. The body still carries
    /// the dropped fields (a list item's key is read from it); only ownership excludes them.
    pub(crate) fn retain_owned(&mut self, keep: impl Fn(&Path) -> bool) {
        if let Some(m) = self.mine.and_then(|i| self.managers.get_mut(i)) {
            m.set.retain(keep);
        }
    }

    /// Delete the fields this apply dropped, then record the new ownership on `obj`.
    pub(crate) fn remove_dropped_fields(&self, obj: &mut Value) {
        for path in &self.removals {
            remove_member(obj, path, self.keep_null.contains(path));
        }
    }

    pub(crate) fn record(&self, obj: &mut Value) {
        write_managers(obj, &self.managers);
    }
}

/// `RemoveItems` for one member: the field or list item goes with everything under it. A map
/// or list the removal leaves empty becomes null (the typed walker's `w.out == nil`); only
/// that one level. `keep_null` keeps that null as the pruned object does, where ToFieldSet
/// still counts it a member; the applied object drops it.
fn remove_member(obj: &mut Value, path: &Path, keep_null: bool) {
    let Some((last, parent_path)) = path.split_last() else {
        return;
    };
    let Some(parent) = get_at_mut(obj, parent_path) else {
        return;
    };
    let emptied = if let Some(f) = last.strip_prefix("f:") {
        let Some(map) = parent.as_object_mut() else {
            return;
        };
        map.remove(f).is_some() && map.is_empty()
    } else {
        let Some(arr) = parent.as_array_mut() else {
            return;
        };
        let before = arr.len();
        arr.retain(|i| !elem_matches(i, last));
        arr.len() < before && arr.is_empty()
    };
    if emptied {
        if let Some((field, grandparent)) = parent_path.split_last() {
            if let (Some(f), Some(gp)) = (
                field.strip_prefix("f:"),
                get_at_mut(obj, grandparent).and_then(|g| g.as_object_mut()),
            ) {
                if keep_null {
                    gp.insert(f.to_string(), Value::Null);
                } else {
                    gp.remove(f);
                }
            }
        }
    }
}

/// Upstream's rule for the managedFields a non-apply write carries (fieldmanager.go
/// `decodeLiveOrNew`): `[]` or `[{}]` resets ownership, a decodable non-empty list is the
/// base the write's changes are layered on, anything else falls back to the live object's.
/// A subresource write never takes ownership from the request object.
fn base_managers(live: &[Manager], after: &Value, subresource: bool) -> Vec<Manager> {
    if subresource {
        return live.to_vec();
    }
    if let Some(entries) = after["metadata"]["managedFields"].as_array() {
        let reset = entries.is_empty()
            || (entries.len() == 1 && entries[0].as_object().is_some_and(|o| o.is_empty()));
        if reset {
            return Vec::new();
        }
    }
    let supplied = read_managers(after);
    if supplied.is_empty() {
        live.to_vec()
    } else {
        supplied
    }
}

/// Record on `after` that `manager` changed every field that differs from `before`, taking
/// those fields (and dropping fields that disappeared) from every other manager. Runs for
/// every non-apply write, including ones whose body carries no managedFields (PUT, POST),
/// so ownership is never lost by a write that did not mention it.
pub(crate) fn record_update(
    before: &Value,
    after: &mut Value,
    req: &Request<'_>,
) -> Result<(), crate::status::StatusError> {
    let here = compare(&extract(before, req.schema), &extract(after, req.schema));
    let changed = here.touched.clone();

    let live = read_managers(before);
    let mut managers = base_managers(&live, after, req.subresource.is_some());
    let mut versions = Versions::new(before, after, req, here);
    let mut dropped = Vec::new();
    for (i, m) in managers.iter_mut().enumerate() {
        let Some(cmp) = versions.at(&m.api_version)? else {
            dropped.push(i);
            continue;
        };
        m.set
            .retain(|p| !cmp.touched.contains(p) && !cmp.removed.contains(p));
    }
    drop(versions);
    let mut i = 0;
    managers.retain(|_| {
        i += 1;
        !dropped.contains(&(i - 1))
    });
    if !changed.is_empty() {
        let idx = managers.iter().position(|m| {
            m.is(
                req.manager,
                OPERATION_UPDATE,
                req.subresource,
                req.api_version,
            )
        });
        match idx {
            Some(i) => {
                managers[i].set.extend(changed);
                managers[i].time = Some(req.now.to_string());
            }
            None => managers.push(Manager {
                name: req.manager.to_string(),
                operation: OPERATION_UPDATE,
                api_version: req.api_version.to_string(),
                subresource: req.subresource.map(String::from),
                time: Some(req.now.to_string()),
                set: changed,
            }),
        }
    }
    managers.retain(|m| !m.set.is_empty());
    write_managers(after, &managers);
    Ok(())
}

impl Conflict {
    /// Upstream's 409: one `FieldManagerConflict` cause per conflicting field.
    pub(crate) fn into_status(conflicts: Vec<Conflict>) -> crate::status::StatusError {
        let n = conflicts.len();
        let lines: Vec<String> = conflicts
            .iter()
            .map(|c| {
                format!(
                    "conflict with \"{}\" using {}: {}",
                    c.manager, c.api_version, c.field
                )
            })
            .collect();
        let causes: Vec<Value> = conflicts
            .iter()
            .map(|c| {
                json!({
                    "reason": "FieldManagerConflict",
                    "message": format!("conflict with \"{}\" using {}", c.manager, c.api_version),
                    "field": c.field,
                })
            })
            .collect();
        let message = format!(
            "Apply failed with {n} conflict{}: {}",
            if n == 1 { "" } else { "s" },
            lines.join("\n")
        );
        crate::status::Status::conflict_with_causes(message, causes)
    }
}

const FIELD_MANAGER_MAX_LENGTH: usize = 128;

fn go_printable(c: char) -> bool {
    crate::go_unicode::is_print(c)
}

/// Go's `strconv.Quote`, which upstream's error messages use for string values.
pub(crate) fn go_quote(s: &str) -> String {
    let mut out = String::from("\"");
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{7}' => out.push_str("\\a"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{b}' => out.push_str("\\v"),
            c if go_printable(c) => out.push(c),
            c if (c as u32) < 0x20 || c as u32 == 0x7f => {
                out.push_str(&format!("\\x{:02x}", c as u32))
            }
            c if (c as u32) < 0x10000 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push_str(&format!("\\U{:08x}", c as u32)),
        }
    }
    out.push('"');
    out
}

type FieldError = (String, &'static str, String);

/// Upstream's `ValidatePatchOptions` over the raw query pairs of a patch request whose
/// media type is already known to be supported.
fn validate_patch_options(is_apply: bool, query: &[(String, String)]) -> Vec<FieldError> {
    let first = |k: &str| query.iter().find(|(n, _)| n == k).map(|(_, v)| v.as_str());
    let mut errs: Vec<FieldError> = Vec::new();
    if is_apply {
        if first("fieldManager").unwrap_or_default().is_empty() {
            errs.push((
                "fieldManager".into(),
                "FieldValueRequired",
                "Required value: is required for apply patch".into(),
            ));
        }
    } else if first("force").is_some() {
        errs.push((
            "force".into(),
            "FieldValueForbidden",
            "Forbidden: may not be specified for non-apply patch".into(),
        ));
    }
    errs.extend(validate_common_options(query));
    errs
}

/// Upstream's `ValidateDryRun`.
fn validate_dry_run(dry_run: &[&str]) -> Option<FieldError> {
    dry_run.iter().any(|v| *v != "All").then(|| {
        (
            "dryRun".into(),
            "FieldValueNotSupported",
            format!(
                "Unsupported value: {}: supported values: \"All\"",
                serde_json::to_string(&dry_run).unwrap_or_default()
            ),
        )
    })
}

fn query_dry_run(query: &[(String, String)]) -> Vec<&str> {
    query
        .iter()
        .filter(|(n, _)| n == "dryRun")
        .map(|(_, v)| v.as_str())
        .collect()
}

/// Upstream's `ValidateDeleteOptions` over the effective options of a DELETE.
fn validate_delete_options(opts: &DeleteOptions) -> Vec<FieldError> {
    let mut errs: Vec<FieldError> = Vec::new();
    let policy = opts.propagation_policy.as_deref();
    if let (Some(p), Some(_)) = (policy, opts.orphan_dependents) {
        errs.push((
            "propagationPolicy".into(),
            "FieldValueInvalid",
            format!(
                "Invalid value: {}: orphanDependents and deletionPropagation cannot be both set",
                go_quote(p)
            ),
        ));
    }
    if let Some(p) = policy {
        if !["Foreground", "Background", "Orphan"].contains(&p) {
            errs.push((
                "propagationPolicy".into(),
                "FieldValueNotSupported",
                format!(
                    "Unsupported value: {}: supported values: \"Foreground\", \"Background\", \"Orphan\", \"nil\"",
                    go_quote(p)
                ),
            ));
        }
    }
    let dry_run: Vec<&str> = opts.dry_run.iter().flatten().map(String::as_str).collect();
    errs.extend(validate_dry_run(&dry_run));
    errs
}

/// Upstream's `ParameterCodec.DecodeParameters` into `DeleteOptions`, used only when the
/// request has no body. `orphanDependents` follows apimachinery's bool conversion: "0" and
/// any case of "false" are false, every other value (including empty) is true.
fn delete_options_from_query(query: &[(String, String)]) -> Result<DeleteOptions, String> {
    let first = |k: &str| query.iter().find(|(n, _)| n == k).map(|(_, v)| v.as_str());
    let dry_run = query_dry_run(query);
    let grace_period_seconds = first("gracePeriodSeconds")
        .map(|v| {
            v.parse::<i64>()
                .map_err(|e| format!("unable to decode query: gracePeriodSeconds {v:?}: {e}"))
        })
        .transpose()?;
    Ok(DeleteOptions {
        propagation_policy: first("propagationPolicy").map(String::from),
        orphan_dependents: first("orphanDependents")
            .map(|v| !(v == "0" || v.eq_ignore_ascii_case("false"))),
        grace_period_seconds,
        preconditions: None,
        dry_run: (!dry_run.is_empty()).then(|| dry_run.into_iter().map(String::from).collect()),
    })
}

/// The JSON body handlers decode `DeleteOptions` from, carrying the query-supplied options.
fn delete_options_body(opts: &DeleteOptions) -> Vec<u8> {
    let mut body = json!({"apiVersion": "v1", "kind": "DeleteOptions"});
    if let Some(p) = &opts.propagation_policy {
        body["propagationPolicy"] = json!(p);
    }
    if let Some(o) = opts.orphan_dependents {
        body["orphanDependents"] = json!(o);
    }
    if let Some(g) = opts.grace_period_seconds {
        body["gracePeriodSeconds"] = json!(g);
    }
    if let Some(d) = &opts.dry_run {
        body["dryRun"] = json!(d);
    }
    body.to_string().into_bytes()
}

/// The pod, service and node proxy routes: their DELETE body and query belong to the
/// backend, not to `DeleteOptions`.
fn is_proxy_path(path: &str) -> bool {
    let segs: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    matches!(
        segs.as_slice(),
        [
            "api",
            "v1",
            "namespaces",
            _,
            "pods" | "services",
            _,
            "proxy",
            ..
        ] | ["api", "v1", "nodes", _, "proxy", ..]
    )
}

/// Resolves a DELETE's effective `DeleteOptions` as upstream's delete handler does: a
/// non-empty body is the options (the query is ignored), an empty body takes them from the
/// query. The result is validated (422 `DeleteOptions`) before any handler runs; options
/// that came from the query are handed on as a JSON body, the one place every delete and
/// deletecollection handler reads them from. An undecodable body is left to the handlers'
/// lenient parse. A non-empty body also makes its `dryRun` authoritative: the query-derived
/// dry-run header is dropped, as upstream never reads the query then.
async fn resolve_delete_options(
    req: axum::http::Request<axum::body::Body>,
    query: &[(String, String)],
) -> Result<axum::http::Request<axum::body::Body>, Box<axum::response::Response>> {
    use axum::response::IntoResponse;
    let (mut parts, body) = req.into_parts();
    let raw = axum::body::to_bytes(body, crate::MAX_BODY_BYTES)
        .await
        .map_err(|e| {
            let over_cap = std::error::Error::source(&e)
                .is_some_and(|s| s.is::<http_body_util::LengthLimitError>());
            Box::new(if over_cap {
                crate::body_budget::too_large(crate::MAX_BODY_BYTES)
            } else {
                crate::status::Status::bad_request(format!("unable to read the request body: {e}"))
                    .into_response()
            })
        })?;
    let from_query = raw.is_empty();
    if !from_query {
        parts
            .headers
            .remove(crate::handlers::json_patch::DRY_RUN_HEADER);
    }
    let opts = if from_query {
        Some(
            delete_options_from_query(query)
                .map_err(|msg| Box::new(crate::status::Status::bad_request(msg).into_response()))?,
        )
    } else {
        crate::util::extract_body_quiet(&raw, crate::util::content_type(&parts.headers))
            .ok()
            .and_then(|b| serde_json::from_slice::<DeleteOptions>(&b).ok())
    };
    let mut out = raw;
    if let Some(opts) = opts {
        let errs = validate_delete_options(&opts);
        if !errs.is_empty() {
            return Err(Box::new(
                crate::status::Status::invalid_options("DeleteOptions", &errs).into_response(),
            ));
        }
        if from_query
            && (opts.propagation_policy.is_some()
                || opts.orphan_dependents.is_some()
                || opts.grace_period_seconds.is_some()
                || opts.dry_run.is_some())
        {
            out = delete_options_body(&opts).into();
            parts.headers.remove(axum::http::header::CONTENT_LENGTH);
            parts.headers.insert(
                axum::http::header::CONTENT_TYPE,
                axum::http::HeaderValue::from_static("application/json"),
            );
        }
    }
    Ok(axum::http::Request::from_parts(
        parts,
        axum::body::Body::from(out),
    ))
}

/// The fieldManager, dryRun and fieldValidation checks shared by upstream's
/// `ValidateCreateOptions`, `ValidateUpdateOptions` and `ValidatePatchOptions`.
fn validate_common_options(query: &[(String, String)]) -> Vec<FieldError> {
    let first = |k: &str| query.iter().find(|(n, _)| n == k).map(|(_, v)| v.as_str());
    let manager = first("fieldManager").unwrap_or_default();
    let mut errs: Vec<FieldError> = Vec::new();
    if manager.len() > FIELD_MANAGER_MAX_LENGTH {
        errs.push((
            "fieldManager".into(),
            "FieldValueTooLong",
            format!("Too long: may not be more than {FIELD_MANAGER_MAX_LENGTH} bytes"),
        ));
    }
    for (i, c) in manager.char_indices() {
        if !go_printable(c) {
            errs.push((
                "fieldManager".into(),
                "FieldValueInvalid",
                format!(
                    "Invalid value: {}: invalid character U+{:04X} (at position {i})",
                    go_quote(manager),
                    c as u32
                ),
            ));
        }
    }
    errs.extend(validate_dry_run(&query_dry_run(query)));
    if let Some(fv) = first("fieldValidation") {
        if !["", "Ignore", "Warn", "Strict"].contains(&fv) {
            errs.push((
                "fieldValidation".into(),
                "FieldValueNotSupported",
                format!(
                    "Unsupported value: {}: supported values: \"\", \"Ignore\", \"Strict\", \"Warn\"",
                    go_quote(fv)
                ),
            ));
        }
    }
    errs
}

/// Resolves `?fieldManager=` once for every kind's write route: validates a patch's options
/// as upstream's `ValidatePatchOptions` does before any handler runs (an unsupported media
/// type is left for the handler's 415, as upstream rejects it first), and forwards the
/// manager as the internal header [`WriteIdentity`] reads, so handlers without a query
/// extractor still record the caller-chosen manager. A client-supplied copy of the header is
/// always discarded.
pub(crate) async fn resolve_field_manager(
    mut req: axum::http::Request<axum::body::Body>,
    next: axum::middleware::Next,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    req.headers_mut().remove(FIELD_MANAGER_HEADER);
    let query = axum::extract::Query::<Vec<(String, String)>>::try_from_uri(req.uri())
        .map(|q| q.0)
        .unwrap_or_default();
    if *req.method() == axum::http::Method::DELETE && !is_proxy_path(req.uri().path()) {
        req = match resolve_delete_options(req, &query).await {
            Ok(req) => req,
            Err(resp) => return *resp,
        };
    }
    let validated = match *req.method() {
        axum::http::Method::PATCH
            if crate::handlers::json_patch::detect_patch_type(req.headers()).is_ok() =>
        {
            let is_apply = req
                .headers()
                .get(axum::http::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .is_some_and(|ct| ct.contains("apply-patch+yaml"));
            Some(("PatchOptions", validate_patch_options(is_apply, &query)))
        }
        axum::http::Method::POST => Some(("CreateOptions", validate_common_options(&query))),
        axum::http::Method::PUT => Some(("UpdateOptions", validate_common_options(&query))),
        _ => None,
    };
    if let Some((kind, errs)) = validated {
        if !errs.is_empty() {
            return crate::status::Status::invalid_options(kind, &errs).into_response();
        }
    }
    let manager = query
        .iter()
        .find(|(n, _)| n == "fieldManager")
        .map(|(_, v)| v.as_str())
        .filter(|m| !m.is_empty());
    if let Some(Ok(v)) = manager.map(axum::http::HeaderValue::from_str) {
        req.headers_mut().insert(FIELD_MANAGER_HEADER, v);
    }
    req.headers_mut().remove(FORCE_HEADER);
    if query.iter().any(|(n, v)| n == "force" && v == "true") {
        req.headers_mut()
            .insert(FORCE_HEADER, axum::http::HeaderValue::from_static("true"));
    }
    let resp = next.run(req).await;
    if resp.status() == axum::http::StatusCode::BAD_REQUEST {
        return Box::pin(crate::util::rewrite_query_rejection(&query, resp)).await;
    }
    resp
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn oversize_delete_body_gets_a_protobuf_413_status_for_a_protobuf_client() {
        use tower::ServiceExt as _;
        let router = axum::Router::new()
            .fallback(|| async { axum::http::StatusCode::OK })
            .layer(axum::middleware::from_fn(resolve_field_manager))
            .layer(axum::middleware::from_fn(
                crate::status_negotiation::negotiate_errors,
            ));
        let req = axum::http::Request::builder()
            .method("DELETE")
            .uri("/api/v1/namespaces/a/configmaps/c")
            .header("accept", "application/vnd.kubernetes.protobuf")
            .body(axum::body::Body::from(vec![
                b'x';
                crate::MAX_BODY_BYTES + 1
            ]))
            .unwrap();
        let resp = router.oneshot(req).await.unwrap();
        crate::status_negotiation::tests::assert_oversize_status_is_protobuf(resp).await;
    }

    fn req<'a>(manager: &'a str) -> Request<'a> {
        Request {
            manager,
            api_version: "apps/v1",
            subresource: None,
            schema: None,
            now: "2026-01-01T00:00:00Z",
        }
    }

    fn deployment(replicas: Option<i64>, port: bool) -> Value {
        let mut container = json!({"name": "nginx", "image": "img"});
        if port {
            container["ports"] = json!([{"containerPort": 80, "protocol": "TCP"}]);
        }
        let mut d = json!({
            "apiVersion": "apps/v1",
            "kind": "Deployment",
            "metadata": {"name": "d", "labels": {"app": "nginx"}},
            "spec": {"template": {"spec": {"containers": [container]}}}
        });
        if let Some(r) = replicas {
            d["spec"]["replicas"] = json!(r);
        }
        d
    }

    fn conflicts_of(e: PlanError) -> Vec<Conflict> {
        match e {
            PlanError::Conflicts(c) => c,
            PlanError::Failed(e) => panic!("plan failed: {e:?}"),
        }
    }

    fn apply(
        live: &mut Value,
        applied: &Value,
        manager: &str,
        force: bool,
    ) -> Result<(), Vec<Conflict>> {
        let plan = plan_apply(live, applied, force, &req(manager)).map_err(conflicts_of)?;
        let mut merged = live.clone();
        crate::patch::strategic_merge_patch_ssa(&mut merged, applied).unwrap();
        plan.remove_dropped_fields(&mut merged);
        plan.record(&mut merged);
        *live = merged;
        Ok(())
    }

    fn hpa_v1(cpu: i64) -> Value {
        json!({
            "apiVersion": "autoscaling/v1", "kind": "HorizontalPodAutoscaler",
            "metadata": {"name": "h", "namespace": "ns"},
            "spec": {
                "scaleTargetRef": {"apiVersion": "apps/v1", "kind": "Deployment", "name": "d"},
                "maxReplicas": 5,
                "targetCPUUtilizationPercentage": cpu
            }
        })
    }

    fn hpa_v2(cpu: i64) -> Value {
        json!({
            "apiVersion": "autoscaling/v2", "kind": "HorizontalPodAutoscaler",
            "metadata": {"name": "h", "namespace": "ns"},
            "spec": {
                "scaleTargetRef": {"apiVersion": "apps/v1", "kind": "Deployment", "name": "d"},
                "maxReplicas": 5,
                "metrics": [{"type": "Resource", "resource": {"name": "cpu",
                    "target": {"type": "Utilization", "averageUtilization": cpu}}}]
            }
        })
    }

    fn hpa_at(live: &Value, version: &str) -> Value {
        let (group, v) = version.split_once('/').unwrap_or(("", version));
        let hub = crate::convert::decode_stored(live.clone())
            .unwrap()
            .unwrap();
        crate::convert::encode(group, live["kind"].as_str().unwrap(), v, &hub).unwrap()
    }

    /// Applies `applied` onto `live` the way a request at `applied`'s version sees it, and
    /// returns the object at that version.
    fn apply_hpa(
        live: &Value,
        applied: &Value,
        manager: &str,
        force: bool,
    ) -> Result<Value, Vec<Conflict>> {
        let version = applied["apiVersion"].as_str().unwrap();
        let mut view = if live.is_null() {
            Value::Null
        } else {
            hpa_at(live, version)
        };
        let r = Request {
            api_version: version,
            ..req(manager)
        };
        let plan = plan_apply(&view, applied, force, &r).map_err(conflicts_of)?;
        if view.is_null() {
            view = applied.clone();
        } else {
            crate::patch::strategic_merge_patch_ssa(&mut view, applied).unwrap();
        }
        plan.remove_dropped_fields(&mut view);
        plan.record(&mut view);
        Ok(view)
    }

    fn owner_paths(obj: &Value, manager: &str) -> PathSet {
        read_managers(obj)
            .into_iter()
            .find(|m| m.name == manager)
            .map(|m| m.set)
            .unwrap_or_default()
    }

    fn entry_at(obj: &Value, manager: &str, api_version: &str) -> Option<Manager> {
        read_managers(obj)
            .into_iter()
            .find(|m| m.name == manager && m.api_version == api_version)
    }

    fn path(parts: &[&str]) -> Path {
        parts.iter().map(|p| p.to_string()).collect()
    }

    /// A v1 and a v2 client both configure the CPU target; if their ownership were compared as
    /// raw paths neither would see the other's field and they would silently overwrite each other.
    #[test]
    fn v2_apply_conflicts_with_the_v1_manager_that_owns_the_cpu_target() {
        let live = apply_hpa(&Value::Null, &hpa_v1(50), "team-a", false).unwrap();
        let err = apply_hpa(&live, &hpa_v2(70), "team-b", false).unwrap_err();
        assert_eq!(err.len(), 1, "{err:?}");
        assert_eq!(err[0].manager, "team-a");
        assert_eq!(err[0].api_version, "autoscaling/v1");
        assert_eq!(err[0].field, ".spec.targetCPUUtilizationPercentage");
    }

    #[test]
    fn v1_apply_conflicts_with_the_v2_manager_that_owns_the_cpu_metric() {
        let live = apply_hpa(&Value::Null, &hpa_v2(50), "team-b", false).unwrap();
        let err = apply_hpa(&live, &hpa_v1(70), "team-a", false).unwrap_err();
        assert_eq!(err.len(), 1, "{err:?}");
        assert_eq!(err[0].manager, "team-b");
        assert_eq!(err[0].api_version, "autoscaling/v2");
        assert_eq!(err[0].field, ".spec.metrics");
    }

    /// Restating the value another version's manager already set is not a conflict.
    #[test]
    fn equal_cpu_target_at_the_other_version_is_no_conflict() {
        let live = apply_hpa(&Value::Null, &hpa_v1(50), "team-a", false).unwrap();
        apply_hpa(&live, &hpa_v2(50), "team-b", false).unwrap();
    }

    /// Forcing takes the CPU target from the v1 manager but must leave its other fields owned,
    /// or a force from one version would wipe a whole team's ownership.
    #[test]
    fn forced_v2_apply_takes_only_the_cpu_target_from_the_v1_manager() {
        let live = apply_hpa(&Value::Null, &hpa_v1(50), "team-a", false).unwrap();
        let live = apply_hpa(&live, &hpa_v2(70), "team-b", true).unwrap();
        let a = entry_at(&live, "team-a", "autoscaling/v1").expect("team-a keeps its v1 entry");
        assert!(
            !a.set
                .contains(&path(&["f:spec", "f:targetCPUUtilizationPercentage"])),
            "{:?}",
            a.set
        );
        assert!(
            a.set.contains(&path(&["f:spec", "f:maxReplicas"])),
            "{:?}",
            a.set
        );
        assert!(
            a.set
                .contains(&path(&["f:spec", "f:scaleTargetRef", "f:name"])),
            "{:?}",
            a.set
        );
        let b = owner_paths(&live, "team-b");
        assert!(b.contains(&path(&["f:spec", "f:metrics"])), "{b:?}");
    }

    fn hpa_v2_with_behavior(cpu: i64) -> Value {
        let mut h = hpa_v2(cpu);
        h["spec"]["behavior"] = json!({"scaleDown": {"stabilizationWindowSeconds": 120}});
        h
    }

    /// A v1 force-apply takes only the CPU target; the v2 manager must keep owning `behavior`
    /// (which v1 can only carry in an annotation) and keep its v2 label, or its next apply
    /// would no longer conflict on, or be able to prune, the field it set.
    #[test]
    fn v1_force_apply_leaves_the_v2_managers_v2_only_fields_and_version_alone() {
        let live = apply_hpa(&Value::Null, &hpa_v2_with_behavior(50), "team-a", false).unwrap();
        let live = apply_hpa(&live, &hpa_v1(70), "team-b", true).unwrap();
        let a = entry_at(&live, "team-a", "autoscaling/v2")
            .expect("team-a stays recorded at autoscaling/v2");
        assert!(
            a.set.contains(&path(&[
                "f:spec",
                "f:behavior",
                "f:scaleDown",
                "f:stabilizationWindowSeconds"
            ])),
            "behavior ownership lost: {:?}",
            a.set
        );
        assert!(
            !a.set.contains(&path(&["f:spec", "f:metrics"])),
            "the forced CPU metric must be taken: {:?}",
            a.set
        );
        assert!(
            read_managers(&live)
                .iter()
                .all(|m| m.name != "team-a" || m.api_version == "autoscaling/v2"),
            "team-a was re-stamped to another version"
        );
    }

    /// A conversion failure at a manager's version must fail the write: skipping that manager
    /// would let a write through that it should have conflicted with or taken fields from.
    #[test]
    fn conversion_error_at_a_managers_version_fails_the_write() {
        let live = apply_hpa(&Value::Null, &hpa_v1(50), "team-a", false).unwrap();
        let mut after = hpa_at(&live, "autoscaling/v2");
        after["spec"]["maxReplicas"] = json!(9);
        let r = Request {
            api_version: "autoscaling/v2",
            ..req("team-b")
        };
        let err = record_update(&json!("not an object"), &mut after, &r).unwrap_err();
        assert_eq!(err.0, axum::http::StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(
            err.1.reason, "Unknown",
            "upstream renders a plain error as reason Unknown, which clients match on"
        );
        assert!(err.1.message.contains("to compare managed fields"));
    }

    /// A manager recorded at a version that is no longer served cannot be compared; upstream
    /// drops it rather than blocking every later write.
    #[test]
    fn manager_at_an_unserved_version_is_dropped_not_fatal() {
        let live = apply_hpa(&Value::Null, &hpa_v2(50), "team-b", false).unwrap();
        let mut stale = live.clone();
        stale["metadata"]["managedFields"][0]["apiVersion"] = json!("autoscaling/v2beta2");
        let live = apply_hpa(&stale, &hpa_v2(70), "team-c", false).unwrap();
        assert!(
            read_managers(&live).iter().all(|m| m.name != "team-b"),
            "the unserved-version manager must be dropped"
        );
    }

    /// Re-applying the same HPA at another version must not read as "dropped the CPU target"
    /// and delete it.
    #[test]
    fn reapplying_at_the_other_version_does_not_remove_equivalent_fields() {
        let live = apply_hpa(&Value::Null, &hpa_v1(50), "team-a", false).unwrap();
        let live = apply_hpa(&live, &hpa_v2(50), "team-a", false).unwrap();
        assert_eq!(
            live["spec"]["metrics"][0]["resource"]["target"]["averageUtilization"],
            50
        );
        let v2 = entry_at(&live, "team-a", "autoscaling/v2").unwrap();
        assert!(v2.set.contains(&path(&["f:spec", "f:metrics"])));
    }

    /// `kubectl apply --field-manager=x` at v1 then at v2 with a new target must succeed: the
    /// applier is one manager across versions and never conflicts with itself, and its single
    /// entry moves to the version of the latest apply.
    #[test]
    fn same_manager_applying_at_another_version_has_no_self_conflict_and_one_entry() {
        let live = apply_hpa(&Value::Null, &hpa_v1(50), "team-a", false).unwrap();
        let live = apply_hpa(&live, &hpa_v2(70), "team-a", false)
            .expect("an applier must not conflict with its own entry at another version");
        assert_eq!(
            live["spec"]["metrics"][0]["resource"]["target"]["averageUtilization"],
            70
        );
        let entries: Vec<_> = read_managers(&live)
            .into_iter()
            .filter(|m| m.name == "team-a" && m.operation == OPERATION_APPLY)
            .collect();
        assert_eq!(entries.len(), 1, "{entries:?}");
        assert_eq!(entries[0].api_version, "autoscaling/v2");
    }

    /// Re-applying at another version without a field the applier sent before must delete it,
    /// otherwise a field stays on the object forever with no manager asking for it.
    #[test]
    fn reapplying_at_another_version_without_a_field_prunes_it() {
        let mut v1 = hpa_v1(50);
        v1["metadata"]["annotations"] = json!({
            "autoscaling.alpha.kubernetes.io/behavior":
                r#"{"ScaleDown":{"StabilizationWindowSeconds":120}}"#
        });
        v1["spec"]["minReplicas"] = json!(2);
        let live = apply_hpa(&Value::Null, &v1, "team-a", false).unwrap();
        let at_v2 = hpa_at(&live, "autoscaling/v2");
        assert_eq!(
            at_v2["spec"]["behavior"]["scaleDown"]["stabilizationWindowSeconds"],
            120
        );
        let live = apply_hpa(&live, &hpa_v2(50), "team-a", false).unwrap();
        assert!(
            live["spec"]["behavior"]["scaleDown"]
                .get("stabilizationWindowSeconds")
                .is_none(),
            "the behavior sent at v1 (an annotation there, spec.behavior here) survived: {live}"
        );
        assert!(live["spec"].get("minReplicas").is_none(), "{live}");
        assert_eq!(live["spec"]["maxReplicas"], 5);
    }

    fn cpu_of(live: &Value) -> Option<i64> {
        let at_v2 = hpa_at(live, "autoscaling/v2");
        at_v2["spec"]["metrics"]
            .as_array()?
            .iter()
            .find(|m| m["resource"]["name"] == "cpu")?["resource"]["target"]["averageUtilization"]
            .as_i64()
    }

    fn hpa_without_cpu(version: &str) -> Value {
        let mut h = if version == "autoscaling/v1" {
            hpa_v1(0)
        } else {
            hpa_v2(0)
        };
        let spec = h["spec"].as_object_mut().unwrap();
        spec.remove("targetCPUUtilizationPercentage");
        spec.remove("metrics");
        h
    }

    fn hpa_with_cpu(version: &str) -> Value {
        if version == "autoscaling/v1" {
            hpa_v1(70)
        } else {
            hpa_v2(70)
        }
    }

    /// The applier gives up a field another manager owns under a different version's name:
    /// dropping it must not delete it, or converting the object back to the owner's version
    /// loses the owner's field. Every combination of the applier's previous and request
    /// version and the owner's version is covered.
    #[test]
    fn dropped_field_survives_when_another_manager_owns_it_at_any_version() {
        const V: [&str; 2] = ["autoscaling/v1", "autoscaling/v2"];
        for previous in V {
            for request in V {
                for owner in V {
                    let live =
                        apply_hpa(&Value::Null, &hpa_with_cpu(previous), "team-a", false).unwrap();
                    let live = apply_hpa(&live, &hpa_with_cpu(owner), "team-b", false).unwrap();
                    let live =
                        apply_hpa(&live, &hpa_without_cpu(request), "team-a", false).unwrap();
                    assert_eq!(
                        cpu_of(&live),
                        Some(70),
                        "previous={previous} request={request} owner={owner}: team-b's CPU \
                         metric was deleted by team-a dropping the equivalent field: {live}"
                    );
                }
            }
        }
    }

    /// A v2 applier that re-applies at v1 without the CPU target keeps the previous 50. A real
    /// kube-apiserver v1.37.3+k3s1 does: converting the pruned object back to v2 re-adds the
    /// default CPU metric, so structured-merge-diff's addBackDanglingItems finds nothing lost.
    /// Resetting to the default 80 would diverge from every real cluster.
    #[test]
    fn v2_applier_dropping_the_cpu_target_at_v1_keeps_the_previous_value_as_upstream_does() {
        let live = apply_hpa(&Value::Null, &hpa_v2(50), "team-a", false).unwrap();
        assert_eq!(cpu_of(&live), Some(50));
        let live = apply_hpa(&live, &hpa_without_cpu("autoscaling/v1"), "team-a", false).unwrap();
        assert_eq!(cpu_of(&live), Some(50), "{live}");
    }

    /// Same as above with another v2 manager present, as on every real cluster (the HPA
    /// controller owns status). Observed 50 on a real kube-apiserver v1.37.3+k3s1.
    #[test]
    fn v2_applier_dropping_the_cpu_target_at_v1_keeps_the_previous_value_beside_another_v2_manager()
    {
        let live = apply_hpa(&Value::Null, &hpa_v2(50), "team-a", false).unwrap();
        let mut other = hpa_without_cpu("autoscaling/v2");
        other["spec"]["behavior"] = json!({"scaleDown": {"stabilizationWindowSeconds": 120}});
        let live = apply_hpa(&live, &other, "team-b", false).unwrap();
        let live = apply_hpa(&live, &hpa_without_cpu("autoscaling/v1"), "team-a", false).unwrap();
        assert_eq!(cpu_of(&live), Some(50), "{live}");
    }

    fn pod_spec(extra: Value) -> Value {
        let mut spec = json!({"containers": [{"name": "c", "image": "busybox"}]});
        for (k, v) in extra.as_object().unwrap() {
            spec[k] = v.clone();
        }
        json!({
            "apiVersion": "apps/v1", "kind": "Deployment",
            "metadata": {"name": "d", "namespace": "ns"},
            "spec": {"selector": {"matchLabels": {"app": "d"}},
                "template": {"metadata": {"labels": {"app": "d"}}, "spec": spec}}
        })
    }

    fn with_strategy(mut d: Value, strategy: Value) -> Value {
        d["spec"]["strategy"] = strategy;
        d
    }

    fn preferred_affinity() -> Value {
        json!({"affinity": {"nodeAffinity": {"preferredDuringSchedulingIgnoredDuringExecution": [
            {"weight": 1, "preference": {"matchExpressions": [{"key": "k", "operator": "Exists"}]}}]}}})
    }

    fn first_apply(body: Value, manager: &str) -> Value {
        let mut live = body.clone();
        plan_apply(&Value::Null, &body, false, &req(manager))
            .unwrap()
            .record(&mut live);
        live
    }

    fn owns_path(obj: &Value, manager: &str, parts: &[&str]) -> bool {
        owner_paths(obj, manager).contains(&path(parts))
    }

    const POD: [&str; 3] = ["f:spec", "f:template", "f:spec"];

    fn pod_path<'a>(tail: &[&'a str]) -> Vec<&'a str> {
        POD.iter().chain(tail).copied().collect()
    }

    /// Oracle k3s v1.37.3+k3s1 (Deployment, no hub): `a` applies
    /// `affinity.nodeAffinity.preferred...`, `b` applies `nodeAffinity: {}`, `a` re-applies
    /// without it. Real result: `affinity: {}` with `nodeAffinity` absent (the emptied map is
    /// nulled), `b` still owns `f:affinity` and `f:nodeAffinity`, `a` owns nothing under them.
    /// An ownership-blind removal of every emptied ancestor would also delete `affinity`, which
    /// `b` owns.
    #[test]
    fn emptied_struct_another_manager_owns_survives_a_drop_oracle_cell1() {
        let mut live = first_apply(pod_spec(preferred_affinity()), "a");
        let empty_node_affinity = pod_spec(json!({"affinity": {"nodeAffinity": {}}}));
        apply(&mut live, &empty_node_affinity, "b", false).unwrap();
        apply(&mut live, &pod_spec(json!({})), "a", false).unwrap();
        let spec = &live["spec"]["template"]["spec"];
        assert_eq!(
            spec["affinity"],
            json!({}),
            "affinity is owned by b and must survive: {live}"
        );
        assert!(
            owns_path(&live, "b", &pod_path(&["f:affinity", "f:nodeAffinity"])),
            "{:?}",
            owner_paths(&live, "b")
        );
        assert!(
            owner_paths(&live, "a")
                .iter()
                .all(|p| !p.iter().any(|e| e == "f:affinity")),
            "a dropped affinity: {:?}",
            owner_paths(&live, "a")
        );
    }

    /// Oracle cell 1 on the Deployment strategy, as the review asked: `rollingUpdate` stays
    /// owned by `b` and `maxSurge` leaves `a`.
    #[test]
    fn rolling_update_another_manager_owns_survives_a_drop_oracle_cell1_deployment() {
        let rolling = |s: Value| with_strategy(pod_spec(json!({})), s);
        let mut live = first_apply(
            rolling(json!({"type": "RollingUpdate", "rollingUpdate": {"maxSurge": 2}})),
            "a",
        );
        apply(
            &mut live,
            &rolling(json!({"type": "RollingUpdate", "rollingUpdate": {}})),
            "b",
            false,
        )
        .unwrap();
        apply(
            &mut live,
            &rolling(json!({"type": "RollingUpdate"})),
            "a",
            false,
        )
        .unwrap();
        assert!(
            owns_path(&live, "b", &["f:spec", "f:strategy", "f:rollingUpdate"]),
            "{live}"
        );
        assert!(
            !owner_paths(&live, "a")
                .iter()
                .any(|p| p.last().is_some_and(|e| e == "f:maxSurge")),
            "a dropped maxSurge: {live}"
        );
        assert!(
            live["spec"]["strategy"]["rollingUpdate"]
                .get("maxSurge")
                .is_none(),
            "{live}"
        );
    }

    /// Oracle cell 2 (k3s v1.37.3+k3s1): a single manager that drops an undefaulted nested
    /// struct loses the whole parent (`affinity` absent, not `{}`).
    #[test]
    fn single_manager_dropping_an_undefaulted_struct_removes_the_whole_parent_oracle_cell2() {
        let mut live = first_apply(pod_spec(preferred_affinity()), "a");
        apply(&mut live, &pod_spec(json!({})), "a", false).unwrap();
        assert!(
            live["spec"]["template"]["spec"].get("affinity").is_none(),
            "{live}"
        );
    }

    /// Oracle cell 3 (k3s v1.37.3+k3s1): the same manager swapping
    /// `nodeAffinity.preferred...` for `nodeAffinity: {}` ends with `affinity: {}`, the emptied
    /// `nodeAffinity` nulled, and still owns both.
    #[test]
    fn same_manager_switching_to_an_explicit_empty_struct_keeps_ownership_oracle_cell3() {
        let mut live = first_apply(pod_spec(preferred_affinity()), "a");
        apply(
            &mut live,
            &pod_spec(json!({"affinity": {"nodeAffinity": {}}})),
            "a",
            false,
        )
        .unwrap();
        assert_eq!(
            live["spec"]["template"]["spec"]["affinity"],
            json!({}),
            "{live}"
        );
        assert!(owns_path(
            &live,
            "a",
            &pod_path(&["f:affinity", "f:nodeAffinity"])
        ));
    }

    fn core_event(extra: Value) -> Value {
        let mut e = json!({
            "apiVersion": "v1", "kind": "Event",
            "metadata": {"name": "e", "namespace": "ns"},
            "involvedObject": {"kind": "ConfigMap", "name": "x", "namespace": "ns", "apiVersion": "v1"},
            "type": "Normal", "reason": "R",
            "eventTime": "2026-01-01T00:00:00.000000Z", "action": "A",
            "reportingComponent": "rc", "reportingInstance": "ri"
        });
        for (k, v) in extra.as_object().unwrap() {
            e[k] = v.clone();
        }
        e
    }

    /// Oracle cell 4a (k3s v1.37.3+k3s1): a core v1 Event applied twice by one manager at v1,
    /// the second without `count`, `message`, `source` and the timestamps, loses them.
    #[test]
    fn core_event_reapplied_at_v1_drops_the_omitted_fields_oracle_cell4a() {
        let full = core_event(json!({
            "message": "M", "source": {"component": "c1"}, "count": 3,
            "firstTimestamp": "2026-01-01T00:00:00Z", "lastTimestamp": "2026-01-01T00:00:00Z"
        }));
        let live = apply_hpa(&Value::Null, &full, "a", false).unwrap();
        let live = apply_hpa(&live, &core_event(json!({})), "a", false).unwrap();
        for gone in ["count", "message", "firstTimestamp", "lastTimestamp"] {
            assert!(live.get(gone).is_none(), "{gone} must be pruned: {live}");
        }
        assert!(live["source"].get("component").is_none(), "{live}");
    }

    /// Oracle cell 4b (k3s v1.37.3+k3s1): a core v1 Event applied, then re-applied by the same
    /// manager at events.k8s.io/v1 without `count`/`message`/`source`: the real apiserver
    /// keeps all of them (`deprecatedCount: 3`, `note: M`, `deprecatedSource`), and `a` ends
    /// with one entry at events.k8s.io/v1.
    #[test]
    fn event_reapplied_at_the_other_group_keeps_what_conversion_maps_back_oracle_cell4b() {
        let full = core_event(json!({
            "message": "M", "source": {"component": "c1"}, "count": 3,
            "firstTimestamp": "2026-01-01T00:00:00Z", "lastTimestamp": "2026-01-01T00:00:00Z"
        }));
        let live = apply_hpa(&Value::Null, &full, "a", false).unwrap();
        let evt = json!({
            "apiVersion": "events.k8s.io/v1", "kind": "Event",
            "metadata": {"name": "e", "namespace": "ns"},
            "eventTime": "2026-01-01T00:00:00.000000Z",
            "regarding": {"kind": "ConfigMap", "name": "x", "namespace": "ns", "apiVersion": "v1"},
            "reportingController": "rc", "reportingInstance": "ri", "action": "A",
            "type": "Normal", "reason": "R"
        });
        let live = apply_hpa(&live, &evt, "a", false).unwrap();
        assert_eq!(live["deprecatedCount"], json!(3), "{live}");
        assert_eq!(live["note"], json!("M"), "{live}");
        assert_eq!(live["deprecatedSource"]["component"], json!("c1"), "{live}");
        let versions: Vec<_> = read_managers(&live)
            .into_iter()
            .map(|m| (m.name, m.api_version))
            .collect();
        assert_eq!(versions, [("a".into(), "events.k8s.io/v1".into())]);
    }

    /// Oracle cell 4c (k3s v1.37.3+k3s1): a manager at core v1 vanishes from managedFields when
    /// another applies at events.k8s.io/v1, because the converter treats the other group's
    /// version as missing; reversed (events then core) the dropped `message` is likewise kept.
    #[test]
    fn cross_group_event_apply_drops_the_other_groups_manager_oracle_cell4c() {
        let full = core_event(json!({"message": "M"}));
        let live = apply_hpa(&Value::Null, &full, "a", false).unwrap();
        let live = apply_hpa(&live, &core_event(json!({"message": "M"})), "b", false).unwrap();
        let evt = json!({
            "apiVersion": "events.k8s.io/v1", "kind": "Event",
            "metadata": {"name": "e", "namespace": "ns"},
            "eventTime": "2026-01-01T00:00:00.000000Z",
            "regarding": {"kind": "ConfigMap", "name": "x", "namespace": "ns", "apiVersion": "v1"},
            "reportingController": "rc", "reportingInstance": "ri", "action": "A",
            "type": "Normal", "reason": "R"
        });
        let live = apply_hpa(&live, &evt, "a", false).unwrap();
        let names: Vec<_> = read_managers(&live).into_iter().map(|m| m.name).collect();
        assert_eq!(names, ["a"], "b's core v1 entry must be dropped: {live}");

        let back = core_event(json!({}));
        let live = apply_hpa(&live, &back, "a", false).unwrap();
        assert_eq!(live["message"], json!("M"), "{live}");
    }

    /// A v1 applier dropping the CPU target at v1 keeps it (observed 50 on a real
    /// kube-apiserver v1.37.3+k3s1): v1 has no way to say "unset", the default re-added on
    /// conversion keeps the metric path in the pruned set.
    #[test]
    fn v1_applier_dropping_the_cpu_target_at_v1_keeps_the_previous_value() {
        let live = apply_hpa(&Value::Null, &hpa_v1(50), "team-a", false).unwrap();
        let live = apply_hpa(&live, &hpa_without_cpu("autoscaling/v1"), "team-a", false).unwrap();
        assert_eq!(cpu_of(&live), Some(50), "{live}");
    }

    /// A v2 applier dropping the CPU metric at v2 ends up on the default 80 (observed on a real
    /// kube-apiserver v1.37.3+k3s1) once the request-version defaults are applied on write,
    /// not on the old value.
    #[test]
    fn v2_applier_dropping_the_cpu_target_at_v2_gets_the_default() {
        let live = apply_hpa(&Value::Null, &hpa_v2(50), "team-a", false).unwrap();
        let mut live =
            apply_hpa(&live, &hpa_without_cpu("autoscaling/v2"), "team-a", false).unwrap();
        crate::convert::default_for_request(
            "autoscaling",
            "v2",
            "horizontalpodautoscalers",
            &mut live,
        );
        assert_eq!(cpu_of(&live), Some(80), "{live}");
    }

    /// The v1 behavior annotation with its policies, as accepted by a real kube-apiserver
    /// v1.37.3+k3s1, is pruned when a v2 apply no longer sends it: behavior is gone and
    /// minReplicas is back at its default of 1.
    #[test]
    fn v1_behavior_annotation_with_policies_is_pruned_by_a_v2_reapply() {
        let mut v1 = hpa_v1(50);
        v1["metadata"]["annotations"] = json!({
            "autoscaling.alpha.kubernetes.io/behavior": r#"{"ScaleDown":{"StabilizationWindowSeconds":120,"Policies":[{"Type":"Percent","Value":100,"PeriodSeconds":15}]}}"#
        });
        v1["spec"]["minReplicas"] = json!(2);
        let live = apply_hpa(&Value::Null, &v1, "team-a", false).unwrap();
        let live = apply_hpa(&live, &hpa_v2(50), "team-a", false).unwrap();
        assert!(live["spec"].get("behavior").is_none(), "{live}");
        assert!(live["spec"].get("minReplicas").is_none(), "{live}");
    }

    /// A v1 applier dropping the CPU target at v2 keeps the metric: f:spec/f:metrics is atomic
    /// and still in the pruned set at v1, so upstream judges nothing lost.
    #[test]
    fn v1_applier_dropping_the_cpu_target_at_v2_keeps_the_metric() {
        let live = apply_hpa(&Value::Null, &hpa_v1(50), "team-a", false).unwrap();
        let live = apply_hpa(&live, &hpa_without_cpu("autoscaling/v2"), "team-a", false).unwrap();
        assert_eq!(cpu_of(&live), Some(50), "{live}");
    }

    /// The lost-field check compares paths, not values, as upstream does: f:spec/f:metrics is
    /// atomic, so an extra metric a v1 annotation carries changes its value but not its path,
    /// and the CPU target must stay at 50 instead of being pruned for a changed value.
    #[test]
    fn v1_applier_dropping_the_cpu_target_keeps_it_when_an_annotation_metric_changes_the_value() {
        let mut v1 = hpa_v1(50);
        v1["metadata"]["annotations"] = json!({
            "autoscaling.alpha.kubernetes.io/metrics":
                r#"[{"type":"Pods","pods":{"metricName":"qps","targetAverageValue":"10"}}]"#
        });
        let live = apply_hpa(&Value::Null, &v1, "team-a", false).unwrap();
        let mut other = hpa_without_cpu("autoscaling/v2");
        other["spec"]["behavior"] = json!({"scaleDown": {"stabilizationWindowSeconds": 120}});
        let live = apply_hpa(&live, &other, "team-b", false).unwrap();
        let live = apply_hpa(&live, &hpa_without_cpu("autoscaling/v2"), "team-a", false).unwrap();
        assert_eq!(cpu_of(&live), Some(50), "{live}");
    }

    /// A v1 and a v2 view of the same write conflict with the other manager only; the
    /// applier's own earlier entry must not be in the conflict set.
    #[test]
    fn applier_at_another_version_still_conflicts_with_other_managers() {
        let live = apply_hpa(&Value::Null, &hpa_v1(50), "team-a", false).unwrap();
        let live = apply_hpa(&live, &hpa_v2(50), "team-b", false).unwrap();
        let err = apply_hpa(&live, &hpa_v2(70), "team-a", false).unwrap_err();
        assert!(err.iter().all(|c| c.manager == "team-b"), "{err:?}");
        assert!(!err.is_empty());
    }

    /// An update at v1 that changes the CPU target takes it from the v2 apply manager that owns
    /// the CPU metric, so that manager's next apply reports the conflict.
    #[test]
    fn v1_update_takes_the_cpu_metric_from_the_v2_apply_manager() {
        let live = apply_hpa(&Value::Null, &hpa_v2(50), "team-b", false).unwrap();
        let before = hpa_at(&live, "autoscaling/v1");
        let mut after = before.clone();
        after["spec"]["targetCPUUtilizationPercentage"] = json!(90);
        let r = Request {
            api_version: "autoscaling/v1",
            ..req("kubectl-edit")
        };
        record_update(&before, &mut after, &r).unwrap();
        assert!(!owner_paths(&after, "team-b").contains(&path(&["f:spec", "f:metrics"])));
        assert!(owner_paths(&after, "kubectl-edit")
            .contains(&path(&["f:spec", "f:targetCPUUtilizationPercentage"])));
    }

    /// kubectl and every GitOps tool read ownership back from managedFields; the encoding
    /// must match upstream byte-for-byte or they see phantom diffs.
    #[test]
    fn applied_fields_serialize_to_upstream_fields_v1() {
        let pod = json!({
            "apiVersion": "v1", "kind": "Pod", "metadata": {"name": "p"},
            "spec": {"containers": [{"name": "test-container", "image": "test-image"}]}
        });
        let fv1 = to_fields_v1(&extract(&pod, None).set);
        assert_eq!(
            fv1.to_string(),
            r#"{"f:spec":{"f:containers":{"k:{\"name\":\"test-container\"}":{".":{},"f:image":{},"f:name":{}}}}}"#
        );
        let svc = json!({
            "apiVersion": "v1", "kind": "Service", "metadata": {"name": "s"},
            "spec": {"ports": [{"port": 8080, "protocol": "UDP"}]}
        });
        assert_eq!(
            to_fields_v1(&extract(&svc, None).set).to_string(),
            r#"{"f:spec":{"f:ports":{"k:{\"port\":8080,\"protocol\":\"UDP\"}":{".":{},"f:port":{},"f:protocol":{}}}}}"#
        );
    }

    #[test]
    fn fields_v1_round_trips() {
        let set = extract(&deployment(Some(3), true), None).set;
        assert_eq!(parse_fields_v1(&to_fields_v1(&set)), set);
    }

    /// A manager that stops applying a field it owns must lose that field, or removed
    /// config lingers on the object forever.
    #[test]
    fn dropping_an_owned_field_removes_it() {
        let mut live = json!({});
        apply(&mut live, &deployment(Some(3), true), "a", false).unwrap();
        assert!(get_at(&live, &["f:spec".into(), "f:replicas".into()]).is_some());

        apply(&mut live, &deployment(None, false), "a", false).unwrap();
        assert!(
            live["spec"].get("replicas").is_none(),
            "owned replicas must be removed"
        );
        let ctr = &live["spec"]["template"]["spec"]["containers"][0];
        assert!(
            ctr.get("ports").is_none(),
            "owned port list entry must be removed: {ctr}"
        );
    }

    /// Fields another manager also owns are shared, so one manager dropping them must not
    /// delete them out from under the other.
    #[test]
    fn dropping_a_co_owned_field_keeps_it() {
        let mut live = json!({});
        apply(&mut live, &deployment(Some(3), false), "a", false).unwrap();
        apply(&mut live, &deployment(Some(3), false), "b", false).unwrap();
        apply(&mut live, &deployment(None, false), "a", false).unwrap();
        assert_eq!(live["spec"]["replicas"], 3);
    }

    /// Applying a different value for a field someone else owns must be refused, or two
    /// tools silently overwrite each other's config.
    #[test]
    fn applying_over_another_managers_value_conflicts_until_forced() {
        let mut live = json!({});
        apply(&mut live, &deployment(Some(3), false), "a", false).unwrap();
        let conflicts = apply(&mut live, &deployment(Some(5), false), "b", false).unwrap_err();
        assert_eq!(conflicts.len(), 1);
        assert_eq!(conflicts[0].field, ".spec.replicas");
        assert_eq!(conflicts[0].manager, "a");
        assert_eq!(
            live["spec"]["replicas"], 3,
            "a refused apply must not change the object"
        );

        apply(&mut live, &deployment(Some(5), false), "b", true).unwrap();
        assert_eq!(live["spec"]["replicas"], 5);
        let owners: Vec<_> = read_managers(&live)
            .into_iter()
            .filter(|m| {
                m.set
                    .contains(&vec!["f:spec".to_string(), "f:replicas".to_string()])
            })
            .map(|m| m.name)
            .collect();
        assert_eq!(owners, ["b"], "force must move ownership, not share it");
    }

    /// A non-apply write that changes a field takes it from the applier, so the applier's
    /// next apply of the old value conflicts instead of silently reverting the write.
    #[test]
    fn an_update_takes_ownership_and_conflicts_with_the_next_apply() {
        let mut live = json!({});
        apply(&mut live, &deployment(Some(3), false), "a", false).unwrap();
        let before = live.clone();
        live["spec"]["replicas"] = json!(5);
        record_update(&before, &mut live, &req("kubectl-patch")).unwrap();

        let conflicts = apply(&mut live, &deployment(Some(3), false), "a", false).unwrap_err();
        assert_eq!(conflicts.len(), 1);
        assert_eq!(conflicts[0].manager, "kubectl-patch");
    }

    /// Re-applying an identical manifest must not touch managedFields: a changing timestamp
    /// would bump resourceVersion and wake every watcher on a no-op apply.
    #[test]
    fn identical_reapply_leaves_managed_fields_untouched() {
        let mut live = json!({});
        apply(&mut live, &deployment(Some(3), false), "a", false).unwrap();
        let first = live["metadata"]["managedFields"].clone();
        let plan = plan_apply(
            &live,
            &deployment(Some(3), false),
            false,
            &Request {
                now: "2030-01-01T00:00:00Z",
                ..req("a")
            },
        )
        .unwrap();
        plan.record(&mut live);
        assert_eq!(live["metadata"]["managedFields"], first);
    }

    fn with_ports(ports: Value) -> Value {
        let mut d = deployment(Some(1), false);
        d["spec"]["template"]["spec"]["containers"][0]["ports"] = ports;
        d
    }

    fn ports_of(live: &Value) -> Value {
        live["spec"]["template"]["spec"]["containers"][0]["ports"].clone()
    }

    fn dns_ports() -> Value {
        json!([
            {"containerPort": 53, "protocol": "TCP"},
            {"containerPort": 53, "protocol": "UDP"}
        ])
    }

    /// A DNS pod serves 53/TCP and 53/UDP. Keying ports on containerPort alone collapsed them
    /// into one item and a re-apply deleted the whole list; both protocols must be items.
    #[test]
    fn same_port_number_on_two_protocols_is_two_items_and_survives_reapply() {
        let mut live = json!({});
        apply(&mut live, &with_ports(dns_ports()), "a", false).unwrap();
        assert_eq!(ports_of(&live), dns_ports());
        apply(&mut live, &with_ports(dns_ports()), "a", false).unwrap();
        assert_eq!(ports_of(&live), dns_ports(), "DNS shape must round-trip");
    }

    /// Dropping one of two ports removes that item only; it must never delete the list.
    #[test]
    fn dropping_one_port_removes_only_that_item_in_both_orders() {
        let tcp = json!([{"containerPort": 53, "protocol": "TCP"}]);
        let mut live = json!({});
        apply(&mut live, &with_ports(dns_ports()), "a", false).unwrap();
        apply(&mut live, &with_ports(tcp.clone()), "a", false).unwrap();
        assert_eq!(ports_of(&live), tcp, "only the UDP item may be removed");

        let mut live = json!({});
        apply(&mut live, &with_ports(tcp.clone()), "a", false).unwrap();
        apply(&mut live, &with_ports(dns_ports()), "a", false).unwrap();
        assert_eq!(ports_of(&live), dns_ports());
    }

    /// A port without `protocol` is the TCP port: spelling the default out must not look like
    /// a different item (which would delete and re-add it).
    #[test]
    fn omitted_protocol_is_the_same_item_as_tcp() {
        let implicit = json!([{"containerPort": 80}]);
        let explicit = json!([{"containerPort": 80, "protocol": "TCP"}]);
        let mut live = json!({});
        apply(&mut live, &with_ports(implicit), "a", false).unwrap();
        apply(&mut live, &with_ports(explicit.clone()), "a", false).unwrap();
        assert_eq!(ports_of(&live).as_array().unwrap().len(), 1);
    }

    /// A list recorded as one atomic field (older ownership) that is now applied as keyed
    /// items is still applied: the transition must not delete it.
    #[test]
    fn atomic_to_keyed_ownership_transition_does_not_delete_the_list() {
        let mut live = json!({});
        apply(&mut live, &with_ports(dns_ports()), "a", false).unwrap();
        let mut managers = read_managers(&live);
        let ports_field: Path = ["f:spec", "f:template", "f:spec", "f:containers"]
            .iter()
            .map(|s| s.to_string())
            .chain([r#"k:{"name":"nginx"}"#.to_string(), "f:ports".to_string()])
            .collect();
        managers[0].set.retain(|p| !p.starts_with(&ports_field));
        managers[0].set.insert(ports_field);
        write_managers(&mut live, &managers);

        apply(&mut live, &with_ports(dns_ports()), "a", false).unwrap();
        assert_eq!(ports_of(&live), dns_ports());
    }

    /// The reverse: items previously owned individually, the list now applied as one atomic
    /// field (a CRD that changed its list type). The new list is the applied state; pruning
    /// the old items out of it would wipe the list.
    #[test]
    fn keyed_to_atomic_ownership_transition_does_not_delete_the_list() {
        let schema = |list_type: &str| {
            json!({"properties": {"spec": {"properties": {"items": {
                "type": "array",
                "x-kubernetes-list-type": list_type,
                "x-kubernetes-list-map-keys": ["name"]
            }}}}})
        };
        let body = json!({"apiVersion": "x/v1", "kind": "X", "metadata": {"name": "o"},
            "spec": {"items": [{"name": "a"}, {"name": "b"}]}});
        let keyed = schema("map");
        let atomic = schema("atomic");
        let request = |s: &'static Value| Request {
            schema: Some(s),
            ..req("a")
        };
        let keyed: &'static Value = Box::leak(Box::new(keyed));
        let atomic: &'static Value = Box::leak(Box::new(atomic));

        let mut live = body.clone();
        plan_apply(&Value::Null, &body, false, &request(keyed))
            .unwrap()
            .record(&mut live);
        let plan = plan_apply(&live, &body, false, &request(atomic)).unwrap();
        assert!(
            plan.removals.is_empty(),
            "nothing is dropped: {:?}",
            plan.removals
        );
    }

    /// A scale-subresource (or any subresource) write is attributed to its writer, so an
    /// applier that later drops the field does not delete a value another actor set.
    #[test]
    fn subresource_write_co_owns_so_a_later_apply_that_drops_the_field_keeps_it() {
        let mut live = json!({});
        apply(&mut live, &deployment(Some(3), false), "applier", false).unwrap();
        let before = live.clone();
        live["spec"]["replicas"] = json!(5);
        let scale = Request {
            subresource: Some("scale"),
            ..req("hpa")
        };
        record_update(&before, &mut live, &scale).unwrap();

        apply(&mut live, &deployment(None, false), "applier", false).unwrap();
        assert_eq!(live["spec"]["replicas"], 5);
    }

    /// A PUT body carries no managedFields; recording it must keep existing ownership rather
    /// than wiping it, and attribute only what the PUT changed.
    #[test]
    fn put_without_managed_fields_keeps_ownership_and_attributes_its_changes() {
        let mut live = json!({});
        apply(&mut live, &deployment(Some(3), false), "applier", false).unwrap();
        let before = live.clone();
        let mut put = before.clone();
        put["metadata"]
            .as_object_mut()
            .unwrap()
            .remove("managedFields");
        put["spec"]["replicas"] = json!(7);
        record_update(&before, &mut put, &req("kubectl-edit")).unwrap();

        let managers = read_managers(&put);
        assert!(
            managers.iter().any(|m| m.name == "applier"),
            "applier ownership kept"
        );
        let editor = managers.iter().find(|m| m.name == "kubectl-edit").unwrap();
        assert!(editor
            .set
            .contains(&vec!["f:spec".to_string(), "f:replicas".to_string()]));
    }

    /// Client-supplied managedFields: `[{}]` resets ownership (upstream's documented way to
    /// clear it), and a patch that carries managedFields is still attributed to its manager.
    #[test]
    fn managed_fields_reset_clears_other_managers_and_changes_are_still_recorded() {
        let mut live = json!({});
        apply(&mut live, &deployment(Some(3), false), "applier", false).unwrap();
        let before = live.clone();
        live["metadata"]["managedFields"] = json!([{}]);
        live["spec"]["replicas"] = json!(9);
        record_update(&before, &mut live, &req("resetter")).unwrap();

        let managers = read_managers(&live);
        assert_eq!(
            managers.len(),
            1,
            "reset drops every previous manager: {managers:?}"
        );
        assert_eq!(managers[0].name, "resetter");
    }

    /// A subresource write must ignore managedFields in its body (upstream decodeLiveOrNew):
    /// otherwise a status/scale writer could forge ownership of arbitrary fields.
    #[test]
    fn subresource_write_ignores_client_supplied_managed_fields() {
        let mut live = json!({});
        apply(&mut live, &deployment(Some(3), false), "applier", false).unwrap();
        let before = live.clone();
        live["metadata"]["managedFields"] = json!([]);
        record_update(
            &before,
            &mut live,
            &Request {
                subresource: Some("status"),
                ..req("kubelet")
            },
        )
        .unwrap();
        assert!(read_managers(&live).iter().any(|m| m.name == "applier"));
    }

    #[test]
    fn manager_defaults_to_user_agent_product() {
        assert_eq!(request_manager(Some("m"), Some("kubectl/v1")), "m");
        assert_eq!(
            request_manager(None, Some("e2e.test/v1.37 (linux)")),
            "e2e.test"
        );
        assert_eq!(request_manager(Some(""), None), "unknown");
    }

    mod routed {
        use super::*;
        use axum::{body::Body, http::Request};
        use tower::ServiceExt as _;

        async fn patch(
            content_type: &str,
            uri: &str,
            forged_header: bool,
        ) -> (axum::http::StatusCode, Value, Option<String>) {
            let seen = std::sync::Arc::new(std::sync::Mutex::new(None));
            let seen2 = seen.clone();
            let app = axum::Router::new()
                .route(
                    "/x",
                    axum::routing::patch(move |h: axum::http::HeaderMap| async move {
                        *seen2.lock().unwrap() = h
                            .get(FIELD_MANAGER_HEADER)
                            .and_then(|v| v.to_str().ok())
                            .map(String::from);
                        "ok"
                    }),
                )
                .layer(axum::middleware::from_fn(resolve_field_manager));
            let mut b = Request::builder()
                .method("PATCH")
                .uri(uri)
                .header("content-type", content_type);
            if forged_header {
                b = b.header(FIELD_MANAGER_HEADER, "forged");
            }
            let resp = app.oneshot(b.body(Body::empty()).unwrap()).await.unwrap();
            let status = resp.status();
            let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
                .await
                .unwrap();
            let seen = seen.lock().unwrap().clone();
            (
                status,
                serde_json::from_slice(&bytes).unwrap_or_default(),
                seen,
            )
        }

        const APPLY: &str = "application/apply-patch+yaml";

        /// A controller that forgets `?fieldManager=` on an apply must be told so, with
        /// upstream's exact status, instead of silently becoming the "unknown" manager.
        #[tokio::test]
        async fn apply_without_field_manager_is_rejected_like_upstream() {
            for uri in ["/x", "/x?fieldManager=", "/x?force=true"] {
                let (status, body, _) = patch(APPLY, uri, false).await;
                assert_eq!(status, 422, "{uri}: {body}");
                assert_eq!(body["reason"], "Invalid", "{uri}");
                assert_eq!(
                    body["message"],
                    "PatchOptions.meta.k8s.io \"\" is invalid: fieldManager: Required value: \
                     is required for apply patch",
                    "{uri}"
                );
                assert_eq!(body["details"]["causes"][0]["field"], "fieldManager");
                assert_eq!(body["details"]["causes"][0]["reason"], "FieldValueRequired");
            }
        }

        const MERGE: &str = "application/merge-patch+json";

        /// `?force` on a merge patch is a client bug upstream refuses; accepting it hides
        /// that a controller believes a non-apply patch can take field ownership.
        #[tokio::test]
        async fn force_on_non_apply_patch_is_rejected_like_upstream() {
            for ct in [
                MERGE,
                "application/strategic-merge-patch+json",
                "application/json-patch+json",
            ] {
                for q in ["force=true", "force=false"] {
                    let (status, body, _) = patch(ct, &format!("/x?{q}"), false).await;
                    assert_eq!(status, 422, "{ct} ?{q}: {body}");
                    assert_eq!(
                        body["message"],
                        "PatchOptions.meta.k8s.io \"\" is invalid: force: Forbidden: may not \
                         be specified for non-apply patch"
                    );
                    assert_eq!(body["details"]["group"], "meta.k8s.io");
                    assert_eq!(body["details"]["kind"], "PatchOptions");
                    assert!(body["details"].get("name").is_none());
                    assert_eq!(
                        body["details"]["causes"][0]["reason"],
                        "FieldValueForbidden"
                    );
                    assert_eq!(body["details"]["causes"][0]["field"], "force");
                }
            }
            let (status, _, _) = patch(APPLY, "/x?fieldManager=m&force=true", false).await;
            assert_eq!(status, 200, "force is valid for apply");
        }

        /// u7s serves no CBOR apply; it must reach the handler's 415 rather than be
        /// mistaken for apply or masked as a 422 by `force`.
        #[tokio::test]
        async fn unsupported_media_type_is_left_to_the_handler() {
            let (status, _, _) =
                patch("application/apply-patch+cbor", "/x?force=true", false).await;
            assert_eq!(
                status, 200,
                "validation must not pre-empt the handler's 415"
            );
            let mut h = axum::http::HeaderMap::new();
            h.insert(
                axum::http::header::CONTENT_TYPE,
                axum::http::HeaderValue::from_static("application/apply-patch+cbor"),
            );
            assert_eq!(
                crate::handlers::json_patch::detect_patch_type(&h)
                    .unwrap_err()
                    .0,
                axum::http::StatusCode::UNSUPPORTED_MEDIA_TYPE
            );
        }

        /// A manager over 128 bytes would bloat every managedFields entry it owns.
        #[tokio::test]
        async fn overlong_field_manager_is_rejected_like_upstream() {
            let uri = format!("/x?fieldManager={}", "a".repeat(129));
            let (status, body, _) = patch(MERGE, &uri, false).await;
            assert_eq!(status, 422);
            assert_eq!(
                body["message"],
                "PatchOptions.meta.k8s.io \"\" is invalid: fieldManager: Too long: may not be \
                 more than 128 bytes"
            );
            assert_eq!(body["details"]["causes"][0]["reason"], "FieldValueTooLong");
            let uri = format!("/x?fieldManager={}", "a".repeat(128));
            assert_eq!(patch(MERGE, &uri, false).await.0, 200);
        }

        /// A control character in the manager would corrupt logs and managedFields output.
        #[tokio::test]
        async fn unprintable_field_manager_is_rejected_like_upstream() {
            let (status, body, _) = patch(MERGE, "/x?fieldManager=a%07b", false).await;
            assert_eq!(status, 422);
            assert_eq!(
                body["message"],
                "PatchOptions.meta.k8s.io \"\" is invalid: fieldManager: Invalid value: \
                 \"a\\ab\": invalid character U+0007 (at position 1)"
            );
            assert_eq!(body["details"]["causes"][0]["reason"], "FieldValueInvalid");
            assert_eq!(body["details"]["causes"][0]["field"], "fieldManager");
        }

        /// Only `All` is a real dry run; any other value must not silently become a write.
        #[tokio::test]
        async fn unsupported_dry_run_value_is_rejected_like_upstream() {
            let (status, body, _) = patch(MERGE, "/x?dryRun=All&dryRun=None", false).await;
            assert_eq!(status, 422);
            assert_eq!(
                body["message"],
                "PatchOptions.meta.k8s.io \"\" is invalid: dryRun: Unsupported value: \
                 [\"All\",\"None\"]: supported values: \"All\""
            );
            assert_eq!(
                body["details"]["causes"][0]["reason"],
                "FieldValueNotSupported"
            );
            assert_eq!(patch(MERGE, "/x?dryRun=All", false).await.0, 200);
        }

        /// A typo such as `fieldValidation=strict` must fail loudly, not skip validation.
        #[tokio::test]
        async fn unsupported_field_validation_value_is_rejected_like_upstream() {
            let (status, body, _) = patch(MERGE, "/x?fieldValidation=strict", false).await;
            assert_eq!(status, 422);
            assert_eq!(
                body["message"],
                "PatchOptions.meta.k8s.io \"\" is invalid: fieldValidation: Unsupported value: \
                 \"strict\": supported values: \"\", \"Ignore\", \"Strict\", \"Warn\""
            );
            assert_eq!(body["details"]["causes"][0]["field"], "fieldValidation");
            for ok in ["", "Ignore", "Warn", "Strict"] {
                let uri = format!("/x?fieldValidation={ok}");
                assert_eq!(patch(MERGE, &uri, false).await.0, 200, "{ok}");
            }
        }

        /// Several bad options are reported together, as upstream's aggregate does.
        #[tokio::test]
        async fn several_bad_options_are_aggregated() {
            let (status, body, _) = patch(MERGE, "/x?force=true&dryRun=x", false).await;
            assert_eq!(status, 422);
            assert_eq!(body["details"]["causes"].as_array().unwrap().len(), 2);
            assert!(body["message"]
                .as_str()
                .unwrap()
                .contains("is invalid: [force: Forbidden"));
        }

        /// Only PATCH carries PatchOptions.
        #[tokio::test]
        async fn non_patch_requests_are_not_validated() {
            let app = axum::Router::new()
                .route("/x", axum::routing::put(|| async { "ok" }))
                .layer(axum::middleware::from_fn(resolve_field_manager));
            let resp = app
                .oneshot(
                    Request::builder()
                        .method("PUT")
                        .uri("/x?force=true")
                        .header("content-type", "application/json")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), 200);
        }

        async fn send(method: &str, uri: &str) -> (axum::http::StatusCode, Value) {
            let app = axum::Router::new()
                .route(
                    "/x",
                    axum::routing::post(|| async { "ok" })
                        .put(|| async { "ok" })
                        .delete(|| async { "ok" }),
                )
                .layer(axum::middleware::from_fn(resolve_field_manager));
            let resp = app
                .oneshot(
                    Request::builder()
                        .method(method)
                        .uri(uri)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            let status = resp.status();
            let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
                .await
                .unwrap();
            (status, serde_json::from_slice(&bytes).unwrap_or_default())
        }

        const CREATE_UPDATE: [(&str, &str); 2] =
            [("POST", "CreateOptions"), ("PUT", "UpdateOptions")];

        /// A bad fieldManager/dryRun/fieldValidation on a create or update must be refused
        /// with the kind-specific upstream Status, not silently written with a corrupt
        /// manager or as a real write instead of a dry run.
        #[tokio::test]
        async fn create_and_update_options_are_validated_like_upstream() {
            let long = format!("/x?fieldManager={}", "a".repeat(129));
            let cases = [
                (
                    long.as_str(),
                    "fieldManager: Too long: may not be more than 128 bytes".to_string(),
                    "FieldValueTooLong",
                ),
                (
                    "/x?fieldManager=a%07b",
                    "fieldManager: Invalid value: \"a\\ab\": invalid character U+0007 (at position 1)"
                        .to_string(),
                    "FieldValueInvalid",
                ),
                (
                    "/x?dryRun=None",
                    "dryRun: Unsupported value: [\"None\"]: supported values: \"All\"".to_string(),
                    "FieldValueNotSupported",
                ),
                (
                    "/x?fieldValidation=strict",
                    "fieldValidation: Unsupported value: \"strict\": supported values: \"\", \
                     \"Ignore\", \"Strict\", \"Warn\""
                        .to_string(),
                    "FieldValueNotSupported",
                ),
            ];
            for (method, kind) in CREATE_UPDATE {
                for (uri, tail, reason) in &cases {
                    let (status, body) = send(method, uri).await;
                    assert_eq!(status, 422, "{method} {uri}: {body}");
                    assert_eq!(
                        body["message"],
                        format!("{kind}.meta.k8s.io \"\" is invalid: {tail}"),
                        "{method} {uri}"
                    );
                    assert_eq!(body["details"]["kind"], kind);
                    assert_eq!(body["details"]["causes"][0]["reason"], *reason);
                }
            }
        }

        /// Create/update have no apply semantics: an empty manager is defaulted from the
        /// user agent, `force` is ignored, and valid options reach the handler untouched.
        #[tokio::test]
        async fn valid_create_and_update_options_are_unaffected() {
            for (method, _) in CREATE_UPDATE {
                for uri in [
                    "/x",
                    "/x?fieldManager=",
                    "/x?force=true",
                    "/x?dryRun=All&fieldValidation=Strict&fieldManager=kubectl-edit",
                    "/x?fieldManager=%E2%82%AC%20caf%C3%A9",
                ] {
                    assert_eq!(send(method, uri).await.0, 200, "{method} {uri}");
                }
            }
            let at_limit = format!("/x?fieldManager={}", "a".repeat(128));
            assert_eq!(send("POST", &at_limit).await.0, 200);
        }

        /// Go's `unicode.IsPrint` rejects format characters; a zero-width space or soft
        /// hyphen would make two visually identical managers distinct owners.
        #[tokio::test]
        async fn format_characters_in_field_manager_are_rejected_like_go() {
            for (method, kind) in CREATE_UPDATE {
                for (q, cp) in [("a%E2%80%8Bb", "U+200B"), ("a%C2%ADb", "U+00AD")] {
                    let (status, body) = send(method, &format!("/x?fieldManager={q}")).await;
                    assert_eq!(status, 422, "{method} {cp}");
                    assert!(
                        body["message"]
                            .as_str()
                            .unwrap()
                            .contains(&format!("invalid character {cp} (at position 1)")),
                        "{kind}: {body}"
                    );
                }
            }
            let (status, _, _) = patch(MERGE, "/x?fieldManager=a%E2%80%8Bb", false).await;
            assert_eq!(status, 422, "PATCH shares the check");
        }

        #[test]
        fn go_printable_matches_go_unicode_is_print() {
            for c in [
                'a',
                'Z',
                '0',
                ' ',
                '~',
                '€',
                'é',
                '中',
                '\u{1F600}',
                '\u{301}',
            ] {
                assert!(go_printable(c), "{c:?} is printable in Go");
            }
            for c in [
                '\u{0}',
                '\u{7}',
                '\u{7f}',
                '\u{85}',
                '\u{A0}',
                '\u{AD}',
                '\u{200B}',
                '\u{2028}',
                '\u{3000}',
                '\u{E000}',
                '\u{378}',
                '\u{FFFF}',
                '\u{10FFFF}',
            ] {
                assert!(!go_printable(c), "{c:?} is not printable in Go");
            }
        }

        /// `kubectl delete --dry-run` typos and bogus propagation policies must fail loudly
        /// on DELETE as they do on every other write, not silently become a real delete.
        #[tokio::test]
        async fn delete_options_are_validated_like_upstream() {
            let (status, body) = send("DELETE", "/x?dryRun=None").await;
            assert_eq!(status, 422, "{body}");
            assert_eq!(
                body["message"],
                "DeleteOptions.meta.k8s.io \"\" is invalid: dryRun: Unsupported value: \
                 [\"None\"]: supported values: \"All\""
            );
            assert_eq!(body["details"]["kind"], "DeleteOptions");

            let (status, body) = send("DELETE", "/x?propagationPolicy=Bogus").await;
            assert_eq!(status, 422, "{body}");
            assert_eq!(
                body["message"],
                "DeleteOptions.meta.k8s.io \"\" is invalid: propagationPolicy: Unsupported \
                 value: \"Bogus\": supported values: \"Foreground\", \"Background\", \
                 \"Orphan\", \"nil\""
            );

            let (status, body) = send(
                "DELETE",
                "/x?propagationPolicy=Orphan&orphanDependents=true",
            )
            .await;
            assert_eq!(status, 422, "{body}");
            assert_eq!(
                body["message"],
                "DeleteOptions.meta.k8s.io \"\" is invalid: propagationPolicy: Invalid value: \
                 \"Orphan\": orphanDependents and deletionPropagation cannot be both set"
            );
            assert_eq!(body["details"]["causes"][0]["reason"], "FieldValueInvalid");

            for ok in [
                "/x",
                "/x?dryRun=All",
                "/x?propagationPolicy=Foreground",
                "/x?propagationPolicy=Background&gracePeriodSeconds=0",
                "/x?orphanDependents=false",
            ] {
                assert_eq!(send("DELETE", ok).await.0, 200, "{ok}");
            }
        }

        /// Sends a DELETE through the middleware to a handler that echoes the body and
        /// content type it receives, as every delete handler would see them.
        async fn delete_echo(
            uri: &str,
            content_type: Option<&str>,
            body: Vec<u8>,
        ) -> (axum::http::StatusCode, Value, Option<String>) {
            let seen = std::sync::Arc::new(std::sync::Mutex::new(None));
            let seen2 = seen.clone();
            let app = axum::Router::new()
                .route(
                    "/x",
                    axum::routing::delete(
                        move |h: axum::http::HeaderMap, b: axum::body::Bytes| async move {
                            *seen2.lock().unwrap() = h
                                .get("content-type")
                                .and_then(|v| v.to_str().ok())
                                .map(String::from);
                            b
                        },
                    ),
                )
                .layer(axum::middleware::from_fn(resolve_field_manager));
            let mut b = Request::builder().method("DELETE").uri(uri);
            if let Some(ct) = content_type {
                b = b.header("content-type", ct);
            }
            let resp = app
                .oneshot(b.body(Body::from(body)).unwrap())
                .await
                .unwrap();
            let status = resp.status();
            let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
                .await
                .unwrap();
            let ct = seen.lock().unwrap().clone();
            (
                status,
                serde_json::from_slice(&bytes).unwrap_or_default(),
                ct,
            )
        }

        /// An invalid DeleteOptions body must be refused like the query form: kubectl and
        /// client-go send options in the body, so a bad dryRun or policy there would
        /// otherwise run a real (or cascading) delete the caller did not ask for.
        #[tokio::test]
        async fn delete_options_body_is_validated_like_upstream() {
            let cases = [
                (
                    json!({"dryRun": ["None"]}),
                    "dryRun: Unsupported value: [\"None\"]: supported values: \"All\"",
                ),
                (
                    json!({"propagationPolicy": "Bogus"}),
                    "propagationPolicy: Unsupported value: \"Bogus\": supported values: \
                     \"Foreground\", \"Background\", \"Orphan\", \"nil\"",
                ),
                (
                    json!({"propagationPolicy": "Orphan", "orphanDependents": false}),
                    "propagationPolicy: Invalid value: \"Orphan\": orphanDependents and \
                     deletionPropagation cannot be both set",
                ),
            ];
            for (opts, cause) in cases {
                let (status, body, _) = delete_echo(
                    "/x",
                    Some("application/json"),
                    opts.to_string().into_bytes(),
                )
                .await;
                assert_eq!(status, 422, "{opts}: {body}");
                assert_eq!(
                    body["message"],
                    format!("DeleteOptions.meta.k8s.io \"\" is invalid: {cause}"),
                    "{opts}"
                );
                assert_eq!(body["details"]["kind"], "DeleteOptions");
            }
        }

        /// Validation must also see protobuf bodies, which is what kubectl and client-go
        /// actually send; a JSON-only check would pass every real client through.
        #[tokio::test]
        async fn protobuf_delete_options_body_is_validated() {
            // Payloads here are all under 128 bytes, so every length is a one-byte varint.
            fn ld(field: u8, payload: &[u8]) -> Vec<u8> {
                let mut out = vec![(field << 3) | 2, payload.len() as u8];
                out.extend_from_slice(payload);
                out
            }
            let delete_options = ld(5, b"None"); // DeleteOptions.dryRun
            let mut type_meta = ld(1, b"v1");
            type_meta.extend(ld(2, b"DeleteOptions"));
            let mut unknown = ld(1, &type_meta);
            unknown.extend(ld(2, &delete_options));
            let mut envelope = vec![0x6b, 0x38, 0x73, 0x00];
            envelope.extend(unknown);
            let (status, body, _) =
                delete_echo("/x", Some("application/vnd.kubernetes.protobuf"), envelope).await;
            assert_eq!(status, 422, "{body}");
            assert_eq!(body["details"]["kind"], "DeleteOptions");
        }

        /// Upstream decodes the query only when the body is empty: a body (even `{}`) wins
        /// outright, so a bad query beside it is ignored and a good query cannot override it.
        #[tokio::test]
        async fn delete_options_body_takes_precedence_over_query_like_upstream() {
            let (status, _, ct) = delete_echo(
                "/x?propagationPolicy=Bogus&dryRun=None",
                Some("application/json"),
                b"{}".to_vec(),
            )
            .await;
            assert_eq!(status, 200, "a non-empty body makes the query irrelevant");
            assert_eq!(ct.as_deref(), Some("application/json"));

            let (status, echoed, _) = delete_echo(
                "/x?propagationPolicy=Orphan",
                Some("application/json"),
                br#"{"propagationPolicy":"Background"}"#.to_vec(),
            )
            .await;
            assert_eq!(status, 200);
            assert_eq!(
                echoed,
                json!({"propagationPolicy": "Background"}),
                "the body must reach the handler untouched, not merged with the query"
            );
        }

        /// A `?propagationPolicy=` / `?orphanDependents=` / `?dryRun=All` on a bodyless
        /// DELETE must reach the handlers (which only read the body), or `kubectl delete
        /// --cascade=orphan`-style raw requests silently cascade or really delete.
        #[tokio::test]
        async fn delete_query_options_reach_handlers_as_a_json_body() {
            let (status, echoed, ct) =
                delete_echo("/x?propagationPolicy=Orphan&dryRun=All", None, Vec::new()).await;
            assert_eq!(status, 200);
            assert_eq!(ct.as_deref(), Some("application/json"));
            assert_eq!(echoed["propagationPolicy"], "Orphan");
            assert_eq!(echoed["dryRun"], json!(["All"]));
            assert!(echoed.get("orphanDependents").is_none());

            for (value, want) in [
                ("false", false),
                ("0", false),
                ("FALSE", false),
                ("true", true),
                ("", true),
            ] {
                let (_, echoed, _) =
                    delete_echo(&format!("/x?orphanDependents={value}"), None, Vec::new()).await;
                assert_eq!(
                    echoed["orphanDependents"], want,
                    "orphanDependents={value:?}"
                );
            }
        }

        /// A plain delete without options must not grow a synthetic body, or handlers that
        /// treat "no body" as "no explicit propagation intent" would see one.
        #[tokio::test]
        async fn delete_without_options_is_passed_through_unchanged() {
            for uri in ["/x", "/x?unrelated=1"] {
                let (status, echoed, ct) = delete_echo(uri, None, Vec::new()).await;
                assert_eq!(status, 200, "{uri}");
                assert_eq!(echoed, Value::Null, "{uri}: body must stay empty");
                assert_eq!(ct, None, "{uri}");
            }
        }

        /// `kubectl delete --grace-period=N --raw`-style requests carry the period only in the
        /// query; the handlers read DeleteOptions from the body alone, so dropping it here
        /// silently turns a forced `0` into the default grace period.
        #[tokio::test]
        async fn delete_query_grace_period_reaches_handlers_and_a_body_wins() {
            for (value, want) in [("0", 0), ("30", 30), ("-1", -1)] {
                let (status, echoed, _) =
                    delete_echo(&format!("/x?gracePeriodSeconds={value}"), None, Vec::new()).await;
                assert_eq!(status, 200);
                assert_eq!(
                    echoed["gracePeriodSeconds"], want,
                    "?gracePeriodSeconds={value}"
                );
            }
            let (_, echoed, _) = delete_echo(
                "/x?gracePeriodSeconds=5",
                Some("application/json"),
                br#"{"gracePeriodSeconds":9}"#.to_vec(),
            )
            .await;
            assert_eq!(
                echoed["gracePeriodSeconds"], 9,
                "a body suppresses the query"
            );
        }

        /// A non-numeric period is the client's mistake (400), not a silent default.
        #[tokio::test]
        async fn delete_query_grace_period_that_is_not_an_integer_is_400() {
            let (status, _, _) = delete_echo("/x?gracePeriodSeconds=soon", None, Vec::new()).await;
            assert_eq!(status, 400);
        }

        /// Mirrors the delete handlers' dry-run decision (`body.is_dry_run() || header`)
        /// behind the same layer order as the real router.
        async fn handler_dry_runs(uri: &str, body: &str) -> bool {
            let app = axum::Router::new()
                .route(
                    "/x",
                    axum::routing::delete(
                        |h: axum::http::HeaderMap, b: axum::body::Bytes| async move {
                            let opts: DeleteOptions =
                                serde_json::from_slice(&b).unwrap_or_default();
                            let dry = opts.is_dry_run()
                                || crate::handlers::json_patch::is_dry_run_header(&h);
                            dry.to_string()
                        },
                    ),
                )
                .layer(axum::middleware::from_fn(resolve_field_manager))
                .layer(axum::middleware::from_fn(
                    crate::handlers::json_patch::inject_dry_run_header,
                ));
            let resp = app
                .oneshot(
                    Request::builder()
                        .method("DELETE")
                        .uri(uri)
                        .header("content-type", "application/json")
                        .body(Body::from(body.to_owned()))
                        .unwrap(),
                )
                .await
                .unwrap();
            let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
                .await
                .unwrap();
            bytes.as_ref() == b"true"
        }

        /// Upstream ignores the query once a body is present, so a body that says "really
        /// delete" must not be turned into a dry run by `?dryRun=All` (the caller would
        /// believe the object is gone), and a body dryRun must still dry-run.
        #[tokio::test]
        async fn body_dry_run_is_authoritative_over_query_dry_run() {
            assert!(
                !handler_dry_runs("/x?dryRun=All", r#"{"dryRun":[]}"#).await,
                "body without dryRun must really delete despite ?dryRun=All"
            );
            assert!(handler_dry_runs("/x", r#"{"dryRun":["All"]}"#).await);
            assert!(
                handler_dry_runs("/x?dryRun=All", "").await,
                "a bodyless ?dryRun=All must still dry-run"
            );
        }

        /// Proxied DELETEs carry the backend's own body and query: decoding them as
        /// DeleteOptions would 422 a valid backend request or inject a JSON body into it.
        #[tokio::test]
        async fn proxied_delete_reaches_the_backend_unchanged() {
            let app =
                axum::Router::new()
                    .route(
                        "/api/v1/namespaces/{ns}/services/{name}/proxy/{*p}",
                        axum::routing::delete(
                            |h: axum::http::HeaderMap,
                             uri: axum::http::Uri,
                             b: axum::body::Bytes| async move {
                                format!(
                                    "{}|{}|{}",
                                    uri.query().unwrap_or_default(),
                                    h.get("content-type")
                                        .and_then(|v| v.to_str().ok())
                                        .unwrap_or(""),
                                    String::from_utf8_lossy(&b)
                                )
                            },
                        ),
                    )
                    .layer(axum::middleware::from_fn(resolve_field_manager));
            for (uri, ct, body) in [
                (
                    "/api/v1/namespaces/d/services/s/proxy/a?propagationPolicy=Bogus&dryRun=None",
                    "text/plain",
                    r#"{"dryRun":["None"]}"#,
                ),
                (
                    "/api/v1/namespaces/d/services/s/proxy/a?propagationPolicy=Orphan",
                    "",
                    "",
                ),
            ] {
                let mut b = Request::builder().method("DELETE").uri(uri);
                if !ct.is_empty() {
                    b = b.header("content-type", ct);
                }
                let resp = app
                    .clone()
                    .oneshot(b.body(Body::from(body)).unwrap())
                    .await
                    .unwrap();
                assert_eq!(resp.status(), 200, "{uri}");
                let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
                    .await
                    .unwrap();
                let query = uri.split_once('?').unwrap().1;
                assert_eq!(
                    String::from_utf8_lossy(&bytes),
                    format!("{query}|{ct}|{body}")
                );
            }
        }

        /// An oversized DELETE body is the client's size error (413), distinct from a
        /// failed read (400), so callers know whether to shrink the body or retry.
        #[tokio::test]
        async fn oversized_delete_body_is_413() {
            let (status, _, _) = delete_echo(
                "/x",
                Some("application/json"),
                vec![b' '; crate::MAX_BODY_BYTES + 1],
            )
            .await;
            assert_eq!(status, 413);
        }

        #[test]
        fn proxy_paths_are_recognised_exactly() {
            for p in [
                "/api/v1/namespaces/d/pods/p/proxy",
                "/api/v1/namespaces/d/pods/p/proxy/x/y",
                "/api/v1/namespaces/d/services/s/proxy/",
                "/api/v1/nodes/n/proxy/metrics",
            ] {
                assert!(is_proxy_path(p), "{p}");
            }
            for p in [
                "/api/v1/namespaces/d/configmaps/proxy",
                "/api/v1/namespaces/d/pods/proxy",
                "/api/v1/namespaces/d/pods",
            ] {
                assert!(!is_proxy_path(p), "{p}");
            }
        }

        /// Upstream's `req.URL.Query()` drops malformed pairs and the option types have no
        /// field whose conversion can fail, so odd query strings are not an error there;
        /// they must not become one here.
        #[tokio::test]
        async fn malformed_query_pairs_are_tolerated_like_upstream() {
            for method in ["POST", "PUT"] {
                for uri in ["/x?%FF&&=&a", "/x?fieldManager=%FF", "/x?=x&;"] {
                    assert_eq!(send(method, uri).await.0, 200, "{method} {uri}");
                }
            }
        }

        /// Only apply requires it: merge patches fall back to the user agent, as upstream.
        #[tokio::test]
        async fn non_apply_patch_and_named_apply_pass_through_with_the_manager_forwarded() {
            let (status, _, seen) = patch(APPLY, "/x?fieldManager=gitops", false).await;
            assert_eq!(status, 200);
            assert_eq!(seen.as_deref(), Some("gitops"));
            let (status, _, seen) = patch("application/merge-patch+json", "/x", false).await;
            assert_eq!(status, 200);
            assert_eq!(seen, None);
        }

        /// The forwarding header is internal: a client-sent copy would let it name any
        /// manager regardless of `?fieldManager=`.
        #[tokio::test]
        async fn client_supplied_forwarding_header_is_discarded() {
            let (_, _, seen) = patch("application/merge-patch+json", "/x", true).await;
            assert_eq!(seen, None);
            let (_, _, seen) = patch(APPLY, "/x?fieldManager=real", true).await;
            assert_eq!(seen.as_deref(), Some("real"));
        }

        /// A client that forges `x-u7s-force` must not be able to take fields from other
        /// managers without `?force=true`; only the query string may set it.
        #[tokio::test]
        async fn client_supplied_force_header_is_discarded() {
            async fn force_seen(uri: &str, forged: bool) -> Option<String> {
                let seen = std::sync::Arc::new(std::sync::Mutex::new(None));
                let seen2 = seen.clone();
                let app = axum::Router::new()
                    .route(
                        "/x",
                        axum::routing::patch(move |h: axum::http::HeaderMap| async move {
                            *seen2.lock().unwrap() = h
                                .get(FORCE_HEADER)
                                .and_then(|v| v.to_str().ok())
                                .map(String::from);
                            "ok"
                        }),
                    )
                    .layer(axum::middleware::from_fn(resolve_field_manager));
                let mut b = Request::builder()
                    .method("PATCH")
                    .uri(uri)
                    .header("content-type", APPLY);
                if forged {
                    b = b.header(FORCE_HEADER, "true");
                }
                app.oneshot(b.body(Body::empty()).unwrap()).await.unwrap();
                let v = seen.lock().unwrap().clone();
                v
            }
            assert_eq!(force_seen("/x?fieldManager=m", true).await, None);
            assert_eq!(
                force_seen("/x?fieldManager=m&force=true", false)
                    .await
                    .as_deref(),
                Some("true")
            );
        }

        /// The layer is installed on the real router, so every kind's apply route is covered.
        #[tokio::test]
        async fn real_router_rejects_apply_without_field_manager() {
            let state = crate::handlers::test_support::make_state();
            let app = crate::build_router(state).layer(axum::Extension(crate::auth::UserInfo {
                username: "admin".into(),
                ..Default::default()
            }));
            let resp = app
                .oneshot(
                    Request::builder()
                        .method("PATCH")
                        .uri("/api/v1/namespaces/default")
                        .header("content-type", APPLY)
                        .body(Body::from("metadata: {}"))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), 422);
        }
    }

    /// CRD `spec.m` is `additionalProperties: {x: string, z: string default "dz"}`: `m`'s keys
    /// are map keys, `x` and `z` are declared fields.
    fn map_crd_schema() -> &'static Value {
        Box::leak(Box::new(json!({"type": "object", "properties": {"spec": {
            "type": "object",
            "properties": {
                "n": {"type": "string"},
                "s": {"type": "object", "additionalProperties": {"type": "string"}},
                "pu": {"type": "object", "x-kubernetes-preserve-unknown-fields": true},
                "np": {"type": "object"},
                "wrap": {"type": "object", "properties": {
                    "inner": {"type": "object", "x-kubernetes-preserve-unknown-fields": true}
                }},
                "m": {"type": "object", "additionalProperties": {
                    "type": "object",
                    "properties": {
                        "x": {"type": "string"},
                        "z": {"type": "string", "default": "dz"}
                    }
                }}
            }
        }}})))
    }

    fn widget(spec: Value) -> Value {
        json!({"apiVersion": "o.test/v1", "kind": "Widget", "metadata": {"name": "w"}, "spec": spec})
    }

    /// Apply as the CR handler does (request schema = the CRD schema), then default `z` the way
    /// the apiserver's post-merge defaulting does: unowned by any manager.
    fn crd_apply(live: &mut Value, spec: Value, manager: &str) {
        crd_try_apply(live, spec, manager).unwrap();
    }

    fn crd_try_apply(live: &mut Value, spec: Value, manager: &str) -> Result<(), Vec<Conflict>> {
        let applied = widget(spec);
        let r = Request {
            api_version: "o.test/v1",
            schema: Some(map_crd_schema()),
            ..req(manager)
        };
        let plan = plan_apply(live, &applied, false, &r).map_err(conflicts_of)?;
        let mut merged = if live.is_null() {
            applied.clone()
        } else {
            let mut m = live.clone();
            crate::patch::strategic_merge_patch_for_cr(&mut m, &applied, Some(map_crd_schema()))
                .unwrap();
            m
        };
        plan.remove_dropped_fields(&mut merged);
        plan.record(&mut merged);
        if let Some(m) = merged["spec"]["m"].as_object_mut() {
            for entry in m.values_mut().filter_map(Value::as_object_mut) {
                entry.entry("z").or_insert(json!("dz"));
            }
        }
        *live = merged;
        Ok(())
    }

    const M: [&str; 2] = ["f:spec", "f:m"];

    fn m_path<'a>(tail: &[&'a str]) -> Vec<&'a str> {
        M.iter().chain(tail).copied().collect()
    }

    /// Oracle k3s v1.37.3+k3s1, cell (a): `a` applies `m.k1.x`, `k1.z` is defaulted, `a`
    /// re-applies `m.k1: {}`. Real result: `m.k1 = {z: dz}`, `a` owns `f:k1` alone. Treating
    /// the map key `k1` as a named field would remove `k1` whole, taking the default with it.
    #[test]
    fn crd_map_entry_keeps_its_default_when_the_applier_drops_a_field_oracle_cell_a() {
        let mut live = Value::Null;
        crd_apply(&mut live, json!({"m": {"k1": {"x": "1"}}}), "a");
        crd_apply(&mut live, json!({"m": {"k1": {}}}), "a");
        assert_eq!(live["spec"]["m"], json!({"k1": {"z": "dz"}}), "{live}");
        assert!(owns_path(&live, "a", &m_path(&["f:k1"])), "{live}");
        assert!(!owns_path(&live, "a", &m_path(&["f:k1", "f:x"])), "{live}");
    }

    /// `EnsureNamedFieldsAreMembers` consults the schema: an ancestor that is an
    /// `additionalProperties` key is not a named field, so it is not removed with its child.
    /// Ownership recorded without the key itself (`f:k1` as a bare ancestor of `f:x`, as an
    /// older record has it) must lose only `x` when `a` stops applying it; `k1` and its
    /// default stay. Mechanism test: not an oracle cell.
    #[test]
    fn crd_map_key_that_is_only_an_ancestor_is_not_a_named_field() {
        let mut live = Value::Null;
        crd_apply(&mut live, json!({"m": {"k1": {"x": "1"}}}), "a");
        let mut managers = read_managers(&live);
        managers[0].set.remove(&path(&m_path(&["f:k1"])));
        write_managers(&mut live, &managers);
        crd_apply(&mut live, json!({"m": {"k2": {"x": "2"}}}), "a");
        assert_eq!(
            live["spec"]["m"],
            json!({"k1": {"z": "dz"}, "k2": {"x": "2", "z": "dz"}}),
            "{live}"
        );
    }

    /// Oracle cell (a, whole map dropped): `a` re-applies without `m`; the map and its defaulted
    /// entry are removed because `a` owned `k1`.
    #[test]
    fn crd_map_dropped_whole_removes_its_entries_oracle_cell_a_whole() {
        let mut live = Value::Null;
        crd_apply(&mut live, json!({"m": {"k1": {"x": "1"}}}), "a");
        crd_apply(&mut live, json!({"n": "1"}), "a");
        assert!(live["spec"]["m"].is_null(), "m removed: {live}");
        assert_eq!(live["spec"]["n"], "1");
    }

    /// Oracle cell (b): `b` owns `m.k1.z` (set to `bz`); `a` drops `m` entirely. Real result:
    /// `m.k1 = {z: bz}` stays and `b` keeps `z`; another manager's field is never removed.
    #[test]
    fn crd_map_entry_field_owned_by_another_manager_survives_oracle_cell_b() {
        let mut live = Value::Null;
        crd_apply(&mut live, json!({"m": {"k1": {"x": "1"}}}), "a");
        crd_apply(&mut live, json!({"m": {"k1": {"z": "bz"}}}), "b");
        crd_apply(&mut live, json!({"n": "1"}), "a");
        assert_eq!(live["spec"]["m"], json!({"k1": {"z": "bz"}}), "{live}");
        assert!(owns_path(&live, "b", &m_path(&["f:k1", "f:z"])), "{live}");
    }

    /// Oracle cell (b2): as (b) but `a` re-applies `m.k1: {}`. Real result: `m.k1 = {z: bz}`,
    /// `a` owns `f:k1`, `b` still owns `z`.
    #[test]
    fn crd_map_entry_kept_by_applier_beside_another_managers_field_oracle_cell_b2() {
        let mut live = Value::Null;
        crd_apply(&mut live, json!({"m": {"k1": {"x": "1"}}}), "a");
        crd_apply(&mut live, json!({"m": {"k1": {"z": "bz"}}}), "b");
        crd_apply(&mut live, json!({"m": {"k1": {}}}), "a");
        assert_eq!(live["spec"]["m"], json!({"k1": {"z": "bz"}}), "{live}");
        assert!(owns_path(&live, "a", &m_path(&["f:k1"])), "{live}");
        assert!(owns_path(&live, "b", &m_path(&["f:k1", "f:z"])), "{live}");
    }

    /// Oracle cell (c): `a` applies `k1.x` and `k2.x`, then only `k2.x`. Real result: `k1` is
    /// gone whole (including its default), `k2 = {x: 2, z: dz}` stays.
    #[test]
    fn crd_map_key_dropped_by_its_applier_is_removed_whole_oracle_cell_c() {
        let mut live = Value::Null;
        crd_apply(
            &mut live,
            json!({"m": {"k1": {"x": "1"}, "k2": {"x": "2"}}}),
            "a",
        );
        crd_apply(&mut live, json!({"m": {"k2": {"x": "2"}}}), "a");
        assert_eq!(
            live["spec"]["m"],
            json!({"k2": {"x": "2", "z": "dz"}}),
            "{live}"
        );
    }

    /// Oracle cell (d), built-in control (no schema): a ConfigMap's labels, dropping one key.
    /// Real result: `labels = {l2: 2}`, `a` owns `f:l2`.
    #[test]
    fn built_in_string_map_drops_only_the_removed_key_oracle_cell_d() {
        let cm = |labels: Value| {
            json!({"apiVersion": "v1", "kind": "ConfigMap",
                "metadata": {"name": "c", "labels": labels}})
        };
        let mut live = first_apply(cm(json!({"l1": "1", "l2": "2"})), "a");
        let second = cm(json!({"l2": "2"}));
        apply(&mut live, &second, "a", false).unwrap();
        assert_eq!(live["metadata"]["labels"], json!({"l2": "2"}), "{live}");
        assert!(owns_path(&live, "a", &["f:metadata", "f:labels", "f:l2"]));
        assert!(!owns_path(&live, "a", &["f:metadata", "f:labels", "f:l1"]));
    }

    /// Oracle k3s v1.37.3+k3s1, cell (e): `b` applies ConfigMap `labels: {app: x}`, `a` applies
    /// `labels: {}` without force. Real result: no conflict, `labels = {app: x}`, `a` owns
    /// `f:labels`. An empty granular map changes nothing, so it cannot conflict.
    #[test]
    fn empty_labels_over_another_managers_labels_is_not_a_conflict_oracle_cell_e() {
        let cm = |labels: Value| {
            json!({"apiVersion": "v1", "kind": "ConfigMap",
                "metadata": {"name": "c", "labels": labels}})
        };
        let mut live = first_apply(cm(json!({"app": "x"})), "b");
        apply(&mut live, &cm(json!({})), "a", false).expect("no conflict");
        assert_eq!(live["metadata"]["labels"], json!({"app": "x"}), "{live}");
        assert!(owns_path(&live, "a", &["f:metadata", "f:labels"]), "{live}");
    }

    /// Oracle cell (f1): CRD `additionalProperties: string` map, `b` applies `s: {a: b}`, `a`
    /// applies `s: {}` without force. Real result: no conflict, `s = {a: b}`, `a` owns `f:s`,
    /// `b` owns `f:s.f:a` (no `.`).
    #[test]
    fn crd_string_map_applied_empty_over_another_managers_entries_is_not_a_conflict_oracle_cell_f1()
    {
        let mut live = Value::Null;
        crd_apply(&mut live, json!({"s": {"a": "b"}}), "b");
        crd_try_apply(&mut live, json!({"s": {}}), "a").expect("no conflict");
        assert_eq!(live["spec"]["s"], json!({"a": "b"}), "{live}");
        assert!(owns_path(&live, "a", &["f:spec", "f:s"]), "{live}");
        assert!(owns_path(&live, "b", &["f:spec", "f:s", "f:a"]), "{live}");
        assert!(!owns_path(&live, "b", &["f:spec", "f:s"]), "{live}");
    }

    /// Oracle cell (f2) control: `a` applies `s: {a: c}` over `b`'s `{a: b}`. Real result:
    /// conflict with `b` on `.spec.s.a`.
    #[test]
    fn crd_string_map_value_change_conflicts_with_its_owner_oracle_cell_f2() {
        let mut live = Value::Null;
        crd_apply(&mut live, json!({"s": {"a": "b"}}), "b");
        let err = crd_try_apply(&mut live, json!({"s": {"a": "c"}}), "a").unwrap_err();
        assert_eq!(err.len(), 1, "{err:?}");
        assert_eq!(
            (err[0].manager.as_str(), err[0].field.as_str()),
            ("b", ".spec.s.a")
        );
    }

    /// Oracle cell (g1): `pu` is `x-kubernetes-preserve-unknown-fields`. `a` applies
    /// `pu: {a: {b: 1}}`, then `pu: {a: {}}`. Real managedFields after step 1: `f:a` carries `.`
    /// and `f:b`; after step 2 `f:a` alone. Real object after step 2: `pu = {a: null}` (the
    /// emptied map is nulled, not removed).
    #[test]
    fn preserve_unknown_subtree_marks_each_object_as_a_member_oracle_cell_g1() {
        let mut live = Value::Null;
        crd_apply(&mut live, json!({"pu": {"a": {"b": 1}}}), "a");
        let a = ["f:spec", "f:pu", "f:a"];
        assert!(owns_path(&live, "a", &a), "`.` marker on f:a: {live}");
        assert!(owns_path(&live, "a", &["f:spec", "f:pu", "f:a", "f:b"]));
        assert!(!owns_path(&live, "a", &["f:spec", "f:pu"]), "{live}");
        crd_apply(&mut live, json!({"pu": {"a": {}}}), "a");
        assert_eq!(live["spec"]["pu"], json!({"a": null}), "{live}");
        assert!(owns_path(&live, "a", &a), "{live}");
        assert!(!owns_path(&live, "a", &["f:spec", "f:pu", "f:a", "f:b"]));
    }

    /// Oracle cell (g2): `a` applies `pu: {a: {b: 1}}`, then drops `pu`. Real result: `pu` gone.
    #[test]
    fn preserve_unknown_subtree_dropped_whole_is_removed_oracle_cell_g2() {
        let mut live = Value::Null;
        crd_apply(&mut live, json!({"pu": {"a": {"b": 1}}}), "a");
        crd_apply(&mut live, json!({"n": "1"}), "a");
        assert!(live["spec"]["pu"].is_null(), "{live}");
    }

    /// Oracle cell (g3): the same under a declared property (`wrap.inner`): `inner = {a: null}`
    /// after `a` re-applies `inner: {a: {}}`, `a` owns `f:inner.f:a`.
    #[test]
    fn preserve_unknown_subtree_beneath_a_declared_field_behaves_alike_oracle_cell_g3() {
        let mut live = Value::Null;
        crd_apply(&mut live, json!({"wrap": {"inner": {"a": {"b": 1}}}}), "a");
        let a = ["f:spec", "f:wrap", "f:inner", "f:a"];
        assert!(owns_path(&live, "a", &a), "{live}");
        crd_apply(&mut live, json!({"wrap": {"inner": {"a": {}}}}), "a");
        assert_eq!(live["spec"]["wrap"]["inner"], json!({"a": null}), "{live}");
        assert!(owns_path(&live, "a", &a), "{live}");
    }

    /// Oracle cell (g4): a `type: object` field with no `properties` and no preserve flag is
    /// pruned to `{}`, yet managedFields still record `f:a` with `.` and `f:b`, and after
    /// `a` re-applies `np: {a: {}}` only `f:a`.
    #[test]
    fn schemaless_object_records_ownership_though_pruned_oracle_cell_g4() {
        let mut live = Value::Null;
        crd_apply(&mut live, json!({"np": {"a": {"b": 1}}}), "a");
        let a = ["f:spec", "f:np", "f:a"];
        assert!(owns_path(&live, "a", &a), "{live}");
        assert!(owns_path(&live, "a", &["f:spec", "f:np", "f:a", "f:b"]));
        crd_apply(&mut live, json!({"np": {"a": {}}}), "a");
        assert!(owns_path(&live, "a", &a), "{live}");
        assert!(!owns_path(&live, "a", &["f:spec", "f:np", "f:a", "f:b"]));
    }

    /// Oracle cell (g5): `a` applies `pu.a.b`, `b` applies `pu.a.c`, `a` re-applies `pu.a: {}`.
    /// Real result: `pu = {a: {c: 2}}`; `a` owns `f:a`; `b` keeps `f:a` (with `.`) and `f:c`.
    #[test]
    fn preserve_unknown_field_of_another_manager_survives_a_drop_oracle_cell_g5() {
        let mut live = Value::Null;
        crd_apply(&mut live, json!({"pu": {"a": {"b": 1}}}), "a");
        crd_apply(&mut live, json!({"pu": {"a": {"c": 2}}}), "b");
        crd_apply(&mut live, json!({"pu": {"a": {}}}), "a");
        assert_eq!(live["spec"]["pu"], json!({"a": {"c": 2}}), "{live}");
        let a = ["f:spec", "f:pu", "f:a"];
        assert!(owns_path(&live, "a", &a), "{live}");
        assert!(owns_path(&live, "b", &a), "{live}");
        assert!(owns_path(&live, "b", &["f:spec", "f:pu", "f:a", "f:c"]));
        assert!(!owns_path(&live, "a", &["f:spec", "f:pu", "f:a", "f:b"]));
    }

    /// Oracle cell (h): Deployment pod-template `nodeSelector` is an atomic map. `b` applies
    /// `{a: b}`, `a` applies `{}` without force. Real result: conflict with `b` on
    /// `.spec.template.spec.nodeSelector`, object unchanged. u7s models no atomic map (built-in
    /// or CRD `x-kubernetes-map-type: atomic`): `b` owns `f:nodeSelector.f:a`, not the map, so
    /// nothing conflicts. Same before and after the empty-map change.
    #[test]
    #[ignore = "atomic maps are not modelled; known divergence"]
    fn empty_node_selector_conflicts_with_the_manager_that_owns_it_oracle_cell_h() {
        let mut live = first_apply(pod_spec(json!({"nodeSelector": {"a": "b"}})), "b");
        let err = apply(
            &mut live,
            &pod_spec(json!({"nodeSelector": {}})),
            "a",
            false,
        )
        .expect_err("atomic map replaced by {}");
        assert_eq!(err.len(), 1, "{err:?}");
        assert_eq!(err[0].field, ".spec.template.spec.nodeSelector");
    }
}
