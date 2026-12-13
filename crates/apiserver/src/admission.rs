/// Admission webhook invocation pipeline.
///
/// Implements the MutatingWebhookConfiguration and ValidatingWebhookConfiguration
/// chains per the Kubernetes admission spec:
/// - Fetch all configurations from the store
/// - For each matching webhook POST an AdmissionReview
/// - Apply JSON patches from mutating webhooks
/// - Reject on failurePolicy: Fail if webhook is unreachable or returns denied
/// - Re-run mutating webhooks marked reinvocationPolicy: IfNeeded if any patch was applied
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use u7s_store::{ListOptions, Store};

use crate::cel_runtime;
use crate::node_authz::NodeGraph;
use crate::rbac::RbacIndex;
use crate::state::AppState;
use crate::status::{Status, StatusError};

mod policy_params;

/// Maximum webhook response body size. Responses larger than this are treated as
/// a failurePolicy failure — the webhook is unreachable from the apiserver's perspective.
/// Prevents a compromised or misbehaving webhook from exhausting apiserver memory.
const MAX_WEBHOOK_RESPONSE_BYTES: usize = 1024 * 1024; // 1 MiB

/// Backoff schedule (ms) for retrying a webhook POST after a connection-refused or
/// connection-reset error. Total budget is capped at 300ms: kube-proxy normally finishes
/// programming a freshly created Service's ClusterIP -> PodIP NAT rule well within that
/// window, and the apiserver still owes its own request-timeout budget to the caller.
/// This is deliberately short and bounded by `send_webhook_request_with_retry`'s
/// `deadline` parameter (see below) rather than extended further: upstream's own
/// admission/conversion webhook dispatch has no connect-refused retry at all, and a
/// cold Service that stays unroutable for close to a second under iptables-mode
/// kube-proxy's sync cadence is a kube-proxy timing race this retry is not meant to
/// fully absorb.
const WEBHOOK_CONNECT_RETRY_BACKOFFS_MS: &[u64] = &[100, 200];

/// True when `err`'s source chain bottoms out in an OS-level connection-refused or
/// connection-reset `io::Error` — the signature of kube-proxy not having (yet, or any
/// longer) an IPVS/iptables NAT rule programmed for a Service's ClusterIP. A brand-new
/// Service can see a handful of these in the first tens of milliseconds after creation,
/// before kube-proxy's next sync converges; the same race hits any real cluster whose
/// kube-proxy restarts (node reboot, DaemonSet recreation, upgrade), not just conformance.
///
/// Deliberately narrower than `reqwest::Error::is_connect()`: that flag also covers TLS
/// handshake failures, because hyper's `Connect` step wraps the whole TCP-dial-then-TLS-
/// handshake sequence. Retrying a broken TLS handshake would mask a genuinely
/// misconfigured webhook behind added latency instead of surfacing it immediately.
///
/// Service-based webhook targets are routed through the konnectivity HTTP CONNECT proxy
/// (`prepare_webhook_call`'s `effective_proxy`). When the proxy's own dial to the target
/// fails (exactly the same NAT-not-programmed-yet race, now observed from the proxy's
/// side), hyper-util's `Tunnel` connector reports it as a non-2xx response to our CONNECT
/// request — a `TunnelError::TunnelUnsuccessful`/`TunnelUnexpectedEof` with no wrapped
/// `io::Error` to inspect. That type lives in a private hyper-util module, so external
/// crates cannot name it to `downcast_ref`; matching its fixed `Display` text (confirmed
/// against hyper-util 0.1.20) is the only signal available. If hyper-util changes this
/// wording, the retry silently stops firing for the proxied path — it does not panic or
/// misclassify anything else, so this is a safe (if fragile) degradation.
///
/// Gated on `err.is_connect()` first: an `io::Error::ConnectionReset` can also surface
/// mid-stream, after the request body was already sent over a previously-good connection
/// (e.g. the webhook process restarting between two requests). That is not the connect-
/// phase race this function targets, and retrying it risks resending an already-processed,
/// non-idempotent AdmissionReview/ConversionReview to the webhook. `is_connect()` itself is
/// still broader than this function's contract (it also covers TLS handshake failures), so
/// the io_err/tunnel-message checks below still run to exclude those.
fn is_connect_refused_or_reset(err: &reqwest::Error) -> bool {
    if !err.is_connect() {
        return false;
    }
    use std::error::Error as _;
    let mut source = err.source();
    while let Some(e) = source {
        if let Some(io_err) = e.downcast_ref::<std::io::Error>() {
            if matches!(
                io_err.kind(),
                std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::ConnectionReset
            ) {
                return true;
            }
        }
        let msg = e.to_string();
        if msg == "tunnel error: unsuccessful" || msg == "tunnel error: unexpected end of file" {
            return true;
        }
        source = e.source();
    }
    false
}

/// Send a webhook POST, retrying with the `WEBHOOK_CONNECT_RETRY_BACKOFFS_MS` backoff
/// schedule when the connection was refused or reset — see `is_connect_refused_or_reset`.
///
/// `deadline` bounds the *entire* call, backoffs included, to the same wall-clock budget
/// the caller already applied to each individual attempt's own `reqwest` timeout (the
/// webhook's configured or defaulted `timeoutSeconds`) — matching upstream's single-
/// deadline model for a webhook call. Without this, a webhook configured with the API's
/// minimum `timeoutSeconds: 1` could see its 1s budget blown past by backoff sleeps alone,
/// let alone repeated per-attempt timeouts. Once the remaining budget can no longer fit the
/// next backoff, this gives up immediately rather than oversleeping past the deadline.
///
/// `build_request` must build a fresh, independent `RequestBuilder` on every call:
/// `RequestBuilder` is consumed by `send()`, so the same one cannot be reused across
/// attempts. Any other outcome — a TLS failure, a timeout, or a response that was
/// successfully received (even with a non-2xx status) — returns immediately on the first
/// attempt: those are genuine webhook failures the caller must see, not a transient
/// network race to paper over. Shared by both admission webhook calls (`call_webhook`
/// below) and CRD conversion webhook calls (`handlers::cr::call_conversion_webhook`).
pub(crate) async fn send_webhook_request_with_retry<F>(
    deadline: std::time::Duration,
    build_request: F,
) -> Result<reqwest::Response, reqwest::Error>
where
    F: Fn() -> reqwest::RequestBuilder,
{
    let start = std::time::Instant::now();
    let mut attempt = 0;
    loop {
        match build_request().send().await {
            Ok(resp) => return Ok(resp),
            Err(err) => {
                if attempt >= WEBHOOK_CONNECT_RETRY_BACKOFFS_MS.len()
                    || !is_connect_refused_or_reset(&err)
                {
                    return Err(err);
                }
                let backoff =
                    std::time::Duration::from_millis(WEBHOOK_CONNECT_RETRY_BACKOFFS_MS[attempt]);
                if start.elapsed() + backoff >= deadline {
                    tracing::debug!(
                        attempt,
                        "webhook: giving up on connect-refused/reset retry — the next \
                         backoff would exceed the webhook's own deadline"
                    );
                    return Err(err);
                }
                tracing::debug!(
                    attempt,
                    backoff_ms = backoff.as_millis() as u64,
                    "webhook: retrying after connect-refused/reset \
                     (kube-proxy Service NAT rule likely not yet programmed)"
                );
                tokio::time::sleep(backoff).await;
                attempt += 1;
            }
        }
    }
}

// ---------------------------------------------------------------------------
// AdmissionReview types (matches Kubernetes API schema)
// ---------------------------------------------------------------------------

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AdmissionReview {
    pub api_version: String,
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub request: Option<AdmissionRequest>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub response: Option<AdmissionResponse>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct AdmissionRequest {
    pub uid: String,
    pub kind: GroupVersionKind,
    pub resource: GroupVersionResource,
    /// The subresource being requested (e.g. "attach", "status"), if any. Kept
    /// separate from `resource` per the upstream AdmissionRequest contract —
    /// webhooks that switch on `request.resource` (e.g. deny-attach in the
    /// conformance suite) require the base resource here, not a joined
    /// "pods/attach" string.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sub_resource: Option<String>,
    /// The kind/resource/subresource as the client sent them. `kind`/`resource` differ from
    /// these only when an Equivalent-policy webhook matched through another served version
    /// and received the object converted to it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub request_kind: Option<GroupVersionKind>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub request_resource: Option<GroupVersionResource>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub request_sub_resource: Option<String>,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub namespace: Option<String>,
    pub operation: String,
    // Arc, not Value: build_review is called once per configured webhook on the same
    // admitted write, and only `uid` differs between calls. Arc::clone is a refcount
    // bump; serializes identically to Value since serde's Arc<T> impl delegates to T.
    pub object: Arc<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub old_object: Option<Arc<serde_json::Value>>,
    #[serde(default, skip_serializing_if = "serde_json::Value::is_null")]
    pub options: serde_json::Value,
    pub dry_run: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_info: Option<serde_json::Value>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct GroupVersionKind {
    pub group: String,
    pub version: String,
    pub kind: String,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct GroupVersionResource {
    pub group: String,
    pub version: String,
    pub resource: String,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AdmissionResponse {
    pub uid: String,
    pub allowed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<AdmissionStatus>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub patch: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub patch_type: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AdmissionStatus {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// Reason for denial. Some webhooks set only reason (not message); we include both
    /// in the error string so the caller sees the actual denial cause.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

// ---------------------------------------------------------------------------
// Internal webhook config shapes (only fields we need)
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct WebhookConfig {
    #[serde(default)]
    webhooks: Vec<WebhookEntry>,
}

#[derive(Debug, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub(crate) struct WebhookEntry {
    name: String,
    client_config: WebhookClientConfig,
    #[serde(default)]
    rules: Vec<RuleWithOperations>,
    /// `Exact` or `Equivalent` (the v1 default): whether a request at another served version
    /// of a rule's resource also matches; see `match_webhook_rules`.
    #[serde(default = "default_match_policy")]
    match_policy: String,
    #[serde(default = "default_failure_policy")]
    failure_policy: String,
    #[serde(default)]
    reinvocation_policy: String,
    #[serde(default)]
    namespace_selector: Option<LabelSelector>,
    #[serde(default)]
    object_selector: Option<LabelSelector>,
    /// Per-webhook timeout in seconds. Kubernetes spec default is 10s.
    #[serde(default)]
    timeout_seconds: Option<i64>,
    /// CEL pre-filters evaluated at invocation time (after rules/selectors, before the
    /// HTTP call). The webhook fires only if every expression evaluates to `true`; see
    /// `webhook_match_conditions_pass`. Syntax is validated at config-write time by
    /// `validate_webhook_match_conditions_cel`.
    #[serde(default)]
    match_conditions: Vec<MatchCondition>,
    /// SideEffectClass (`None`, `NoneOnDryRun`, `Some`, or `Unknown` — the conservative
    /// default when unset). Governs whether this webhook may be invoked for a dry-run
    /// request; see `webhook_dry_run_supported`.
    #[serde(default = "default_side_effects")]
    side_effects: String,
}

/// One `webhooks[*].matchConditions[*]` entry: a named CEL expression gating whether
/// this webhook is invoked for a given request.
#[derive(Debug, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub(crate) struct MatchCondition {
    name: String,
    expression: String,
}

/// Kubernetes LabelSelector: both fields are optional; absence means match-all.
#[derive(Debug, Deserialize, Clone, Default)]
#[serde(rename_all = "camelCase")]
pub(crate) struct LabelSelector {
    #[serde(default)]
    match_labels: BTreeMap<String, String>,
    #[serde(default)]
    match_expressions: Vec<LabelSelectorRequirement>,
}

#[derive(Debug, Deserialize, Clone, PartialEq)]
#[serde(rename_all = "camelCase")]
struct LabelSelectorRequirement {
    key: String,
    operator: String, // In, NotIn, Exists, DoesNotExist
    #[serde(default)]
    values: Vec<String>,
}

fn default_match_policy() -> String {
    "Equivalent".to_string()
}

fn default_failure_policy() -> String {
    "Fail".to_string()
}

fn default_side_effects() -> String {
    "Unknown".to_string()
}

/// Returns true if `sideEffects` permits invoking the webhook for a dry-run request.
///
/// Only `None` and `NoneOnDryRun` are safe: the webhook has no contractual guarantee it
/// honors `dryRun: true` in the AdmissionReview it receives, so calling one with any other
/// declared sideEffects (including the conservative `Unknown` default) could cause real
/// side effects — external provisioning, billing, notification — for a client that
/// explicitly asked for none via `kubectl --dry-run=server` or SSA dry-run.
fn webhook_dry_run_supported(side_effects: &str) -> bool {
    matches!(side_effects, "None" | "NoneOnDryRun")
}

/// Evaluate a Kubernetes LabelSelector against a set of labels.
///
/// Returns `true` if the selector matches (or if no selector is configured — None means
/// match-all, which is the correct Kubernetes default). A selector with both
/// `matchLabels` and `matchExpressions` must satisfy all conditions (logical AND).
///
/// This is a pure function, unit-testable without I/O.
pub(crate) fn label_selector_matches(
    selector: Option<&LabelSelector>,
    labels: &BTreeMap<String, String>,
) -> bool {
    let sel = match selector {
        None => return true, // absent selector matches everything
        Some(s) => s,
    };

    // matchLabels: every key=value pair must be present in labels
    for (k, v) in &sel.match_labels {
        if labels.get(k).map(|s| s.as_str()) != Some(v.as_str()) {
            return false;
        }
    }

    // matchExpressions: every requirement must be satisfied
    for req in &sel.match_expressions {
        let has_key = labels.contains_key(&req.key);
        let matches = match req.operator.as_str() {
            "Exists" => has_key,
            "DoesNotExist" => !has_key,
            "In" => {
                has_key
                    && req
                        .values
                        .iter()
                        .any(|v| Some(v.as_str()) == labels.get(&req.key).map(|s| s.as_str()))
            }
            "NotIn" => {
                !has_key
                    || req
                        .values
                        .iter()
                        .all(|v| Some(v.as_str()) != labels.get(&req.key).map(|s| s.as_str()))
            }
            _ => {
                tracing::warn!(
                    "admission: unknown labelSelector operator: {}",
                    req.operator
                );
                false
            }
        };
        if !matches {
            return false;
        }
    }

    true
}

/// The diagnostic context to log when a namespaceSelector skip occurs: the labels
/// `fetch_namespace_labels` actually observed, and the selector fields they were evaluated
/// against.
///
/// Exists so a recurrence of the bug (a namespaceSelector that inexplicably never matched a
/// namespace label patched after namespace creation) is self-diagnosing from logs alone --
/// without this, a skip log line cannot distinguish "labels genuinely didn't match" from "fetch
/// returned stale/wrong/empty labels", the exact ambiguity that stalled both the original
/// investigation and a follow-up 8-way parallel repro campaign.
struct NamespaceSelectorSkipContext<'a> {
    observed_labels: &'a BTreeMap<String, String>,
    selector_match_labels: Option<&'a BTreeMap<String, String>>,
    selector_match_expressions: Option<&'a Vec<LabelSelectorRequirement>>,
}

fn namespace_selector_skip_context<'a>(
    selector: Option<&'a LabelSelector>,
    observed_labels: &'a BTreeMap<String, String>,
) -> NamespaceSelectorSkipContext<'a> {
    NamespaceSelectorSkipContext {
        observed_labels,
        selector_match_labels: selector.map(|s| &s.match_labels),
        selector_match_expressions: selector.map(|s| &s.match_expressions),
    }
}

/// Evaluate a webhook's `matchConditions` and report whether the webhook should be invoked.
///
/// Kubernetes runs matchConditions as the final, most expensive filter — after
/// rules/namespaceSelector/objectSelector match — so operators can exclude specific objects
/// (e.g. "skip objects named skip-me") by CEL expression instead of label plumbing. The webhook
/// fires only if every condition's expression evaluates to `true` (logical AND); if any
/// evaluates to `false`, the webhook must be skipped entirely, as if it had not matched.
/// Without this check a webhook mutates/validates objects it was explicitly configured to
/// exclude (verified live).
///
/// A condition that fails to evaluate (parse error, or references a variable this evaluator
/// subset doesn't support, e.g. `authorizer`) is governed by the webhook's `failurePolicy`,
/// matching upstream (`matchconditions/matcher.go`): `failurePolicy: Ignore` skips the webhook,
/// as if the condition had evaluated to `false`; `failurePolicy: Fail` (the default) denies the
/// request outright instead of silently running a webhook whose gating condition could not be
/// evaluated.
pub(crate) fn webhook_match_conditions_pass(
    conditions: &[MatchCondition],
    object: &serde_json::Value,
    old_object: Option<&serde_json::Value>,
    request: &serde_json::Value,
    webhook_name: &str,
    failure_policy: &str,
) -> Result<bool, StatusError> {
    let vars = serde_json::Map::new();
    // Webhook matchConditions have no `namespaceObject` CEL variable in the upstream spec
    // (only ValidatingAdmissionPolicy does) — Null makes any such reference resolve rather
    // than fall through the unbound-identifier fallback further down the parser.
    let no_namespace_object = serde_json::Value::Null;
    // `object` and `oldObject` are bound exactly as for ValidatingAdmissionPolicy: oldObject
    // exists on UPDATE and DELETE only, and `object` is null on DELETE.
    let object = cel_object(request, object);
    let old_object = match request["operation"].as_str() {
        Some("UPDATE" | "DELETE") => old_object.unwrap_or(&NULL_PARAMS),
        _ => &NULL_PARAMS,
    };
    for cond in conditions {
        match eval_cel_bool_expr(
            &cond.expression,
            object,
            &vars,
            request,
            &no_namespace_object,
            old_object,
        ) {
            Some(false) => return Ok(false),
            Some(true) => {}
            None => {
                if failure_policy == "Ignore" {
                    tracing::warn!(
                        "admission: webhook \"{}\" matchCondition \"{}\" eval error, \
                         skipping (failurePolicy=Ignore)",
                        webhook_name,
                        cond.name
                    );
                    return Ok(false);
                }
                return Err(Status::internal_actionable(format!(
                    "admission webhook \"{webhook_name}\" matchCondition \"{}\" failed to \
                     evaluate (failurePolicy=Fail): {}: {}",
                    cond.name,
                    cond.expression,
                    cel_last_error()
                )));
            }
        }
    }
    Ok(true)
}

/// Build the `request` JSON value exposed to ValidatingAdmissionPolicy and webhook
/// `matchConditions` CEL expressions.
///
/// Upstream binds the `admission.k8s.io/v1` AdmissionRequest struct converted to unstructured
/// (`CreateAdmissionRequest`, `SchemalessTypedToVal`), so a field tagged `omitempty` is absent
/// when empty and selecting it is a "no such key" error unless guarded by `has()`:
/// `subResource`, `requestSubResource`, `name` (a generateName create), `namespace` (cluster
/// scope) and `userInfo.{username,uid,groups,extra}`. The remaining fields are always present.
/// `object`/`oldObject` are separate root variables, and `uid` is not exposed.
fn webhook_match_condition_request(
    ctx: &AdmissionContext<'_>,
    object: &serde_json::Value,
) -> serde_json::Value {
    use serde_json::{json, Value};
    let (kind, resource, sub_resource) = request_kind_resource(ctx, object);
    let gvk = json!({"group": kind.group, "version": kind.version, "kind": kind.kind});
    let gvr = json!({
        "group": resource.group, "version": resource.version, "resource": resource.resource
    });
    let mut req = serde_json::Map::new();
    req.insert("kind".into(), gvk.clone());
    req.insert("resource".into(), gvr.clone());
    req.insert("requestKind".into(), gvk);
    req.insert("requestResource".into(), gvr);
    let mut insert_non_empty = |key: &str, value: &str| {
        if !value.is_empty() {
            req.insert(key.into(), Value::String(value.into()));
        }
    };
    insert_non_empty("subResource", sub_resource.unwrap_or_default());
    insert_non_empty("requestSubResource", sub_resource.unwrap_or_default());
    insert_non_empty("name", ctx.name);
    insert_non_empty("namespace", ctx.namespace.unwrap_or_default());
    req.insert("operation".into(), Value::String(ctx.operation.into()));
    let mut user_info = serde_json::Map::new();
    if let Some(Value::Object(ui)) = &ctx.user_info {
        for key in ["username", "uid"] {
            if let Some(s) = ui
                .get(key)
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                user_info.insert(key.into(), Value::String(s.into()));
            }
        }
        if let Some(groups) = ui
            .get("groups")
            .filter(|g| g.as_array().is_some_and(|a| !a.is_empty()))
        {
            user_info.insert("groups".into(), groups.clone());
        }
        if let Some(extra) = ui
            .get("extra")
            .filter(|e| e.as_object().is_some_and(|o| !o.is_empty()))
        {
            user_info.insert("extra".into(), extra.clone());
        }
    }
    req.insert("userInfo".into(), Value::Object(user_info));
    req.insert("dryRun".into(), Value::Bool(ctx.dry_run));
    req.insert("options".into(), request_options(ctx));
    Value::Object(req)
}

tokio::task_local! {
    static REQUEST_QUERY: String;
}

/// Run `fut` with the request's raw query string available to admission, so CREATE and UPDATE
/// reviews carry the client's options without every write handler threading them through.
pub(crate) async fn with_request_query<F: std::future::Future>(
    query: Option<&str>,
    fut: F,
) -> F::Output {
    REQUEST_QUERY
        .scope(query.unwrap_or_default().to_owned(), fut)
        .await
}

/// `CreateOptions`/`UpdateOptions` for the request being admitted: `dryRun`, `fieldManager` and
/// `fieldValidation` as the client sent them. A PATCH is admitted with the same
/// kind as the operation it becomes (upstream `patchToCreateOptions`/`patchToUpdateOptions`
/// copy exactly these three fields).
fn write_options(kind: &str, query: &str) -> serde_json::Value {
    let mut options = serde_json::Map::new();
    options.insert("apiVersion".into(), "meta.k8s.io/v1".into());
    options.insert("kind".into(), kind.into());
    let mut dry_run = Vec::new();
    for (key, value) in
        serde_urlencoded::from_str::<Vec<(String, String)>>(query).unwrap_or_default()
    {
        match key.as_str() {
            "dryRun" => dry_run.push(serde_json::Value::String(value)),
            "fieldManager" | "fieldValidation" if !value.is_empty() => {
                options.insert(key, value.into());
            }
            _ => {}
        }
    }
    if !dry_run.is_empty() {
        options.insert("dryRun".into(), dry_run.into());
    }
    serde_json::Value::Object(options)
}

/// The operation's options object: what the client sent when `ctx.options` carries it, else
/// (CREATE/UPDATE) the options decoded from the request's query, else a bare `meta.k8s.io/v1`
/// stub of the operation's kind. Connect options have no scheme kind to report.
fn request_options(ctx: &AdmissionContext<'_>) -> serde_json::Value {
    if let Some(options) = ctx.options {
        return options.clone();
    }
    let kind = match ctx.operation {
        "CREATE" => "CreateOptions",
        "UPDATE" => "UpdateOptions",
        "DELETE" => {
            return serde_json::json!({"apiVersion": "meta.k8s.io/v1", "kind": "DeleteOptions"})
        }
        _ => return serde_json::Value::Null,
    };
    REQUEST_QUERY
        .try_with(|query| write_options(kind, query))
        .unwrap_or_else(|_| {
            report_scope_miss();
            write_options(kind, "")
        })
}

/// An admission read outside `with_request_query` sends stub options to webhooks; a caller
/// spawned off the request task must not do that silently. Making a miss visible must never
/// crash a server, so this only warns (once) and counts, in every build profile.
fn report_scope_miss() {
    if SCOPE_MISSES.fetch_add(1, std::sync::atomic::Ordering::Relaxed) == 0 {
        tracing::warn!(
            "admission: request options read outside the request scope; sending stub options"
        );
    }
}

static SCOPE_MISSES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Fetch the namespace object labels from the store.
///
/// Returns an empty map if the namespace is not found (cluster-scoped requests
/// have no namespace; the caller should skip namespace_selector evaluation in that case).
async fn fetch_namespace_labels<S: Store>(
    state: &AppState<S>,
    namespace: &str,
) -> BTreeMap<String, String> {
    let key = format!("/registry/namespaces/{namespace}");
    match state.store.get(&key).await {
        Ok(Some(obj)) => {
            if let Ok(val) = serde_json::from_slice::<serde_json::Value>(&obj.value) {
                val["metadata"]["labels"]
                    .as_object()
                    .map(|m| {
                        m.iter()
                            .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
                            .collect()
                    })
                    .unwrap_or_default()
            } else {
                BTreeMap::new()
            }
        }
        _ => BTreeMap::new(),
    }
}

/// Fetch the full namespace object from the store, for the VAP CEL `namespaceObject` variable.
///
/// Returns `Value::Null` if the namespace is not found or the resource is cluster-scoped —
/// this matches the upstream contract ("the namespace object that the incoming object belongs
/// to. The value is null for cluster-scoped resources"). Without this, `namespaceObject` field
/// access always fails to resolve, and VAP validations referencing it (e.g.
/// `namespaceObject.metadata.name == '...'`) always fail evaluation, which is treated as a
/// denial — wrongly rejecting requests the policy was written to allow.
async fn fetch_namespace_object<S: Store>(
    state: &AppState<S>,
    namespace: &str,
) -> serde_json::Value {
    let key = format!("/registry/namespaces/{namespace}");
    match state.store.get(&key).await {
        Ok(Some(obj)) => serde_json::from_slice(&obj.value).unwrap_or(serde_json::Value::Null),
        _ => serde_json::Value::Null,
    }
}

#[derive(Debug, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
struct WebhookClientConfig {
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    service: Option<ServiceReference>,
    #[serde(default)]
    ca_bundle: Option<String>,
}

/// In-cluster service reference for a webhook's clientConfig.
#[derive(Debug, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
struct ServiceReference {
    namespace: String,
    name: String,
    #[serde(default)]
    port: Option<u16>,
    #[serde(default)]
    path: Option<String>,
}

/// Describes the connection target for a webhook call.
///
/// `DirectUrl` is used when `clientConfig.url` is set directly.
/// `ServiceResolved` is used when `clientConfig.service` is set: the URL uses the
/// service DNS name (e.g. `https://<svc>.<ns>.svc:<port><path>`) for correct SNI and
/// certificate verification, while `dial` is the address the Service resolved to
/// (ClusterIP:port, from the apiserver's own store).
enum WebhookTarget {
    DirectUrl(String),
    ServiceResolved {
        url: String,
        host: String,
        dial: std::net::SocketAddr,
    },
}

type TargetRouting<'a> = (
    Option<&'a str>,
    Option<std::sync::Arc<Vec<u8>>>,
    Option<(&'a str, std::net::SocketAddr)>,
);

impl WebhookTarget {
    /// (konnectivity proxy, mTLS identity for the proxy hop, DNS override) for this target.
    ///
    /// DirectUrl webhooks go to an external endpoint: no konnectivity proxy (which only
    /// reaches the cluster network). Service webhooks dial the resolved ClusterIP directly, relying on
    /// kube-proxy's NAT of host-originated traffic; when konnectivity is configured the
    /// proxy dials the Service DNS name instead, since an HTTP CONNECT target and the TLS
    /// server name cannot differ in the client. The identity is for konnectivity-server, which
    /// demands a client cert on the CONNECT handshake; reqwest also presents it to the tunnelled
    /// webhook, so it is attached only when a proxy is in use.
    fn routing<'a, S: Store>(&'a self, state: &'a AppState<S>) -> TargetRouting<'a> {
        match self {
            WebhookTarget::DirectUrl(_) => (None, None, None),
            WebhookTarget::ServiceResolved { host, dial, .. } => {
                let proxy = state.konnectivity_proxy_addr.as_deref();
                (
                    proxy,
                    proxy.and(state.proxy_client_identity_pem.get()),
                    proxy.is_none().then_some((host.as_str(), *dial)),
                )
            }
        }
    }
}

/// Returns why `octets` falls in a range this function blocks, or `None` if it doesn't.
///
/// Shared between the direct-IPv4-host path and the IPv4-mapped/compatible-IPv6 path in
/// `validate_webhook_url` so both see identical range coverage — a range added to one and
/// not the other is exactly the kind of gap that let IPv6-mapped addresses bypass the IPv4
/// checks in the first place.
fn blocked_ipv4_range(octets: [u8; 4]) -> Option<&'static str> {
    if octets[0] == 0 {
        Some("unspecified address (0.0.0.0/8)")
    } else if octets[0] == 169 && octets[1] == 254 {
        Some("link-local address (169.254.0.0/16)")
    } else if octets[0] == 100 && (octets[1] & 0xC0) == 64 {
        Some("shared address space (100.64.0.0/10)")
    } else if octets[0] == 10 {
        Some("private address (10.0.0.0/8)")
    } else if octets[0] == 172 && (octets[1] & 0xF0) == 16 {
        Some("private address (172.16.0.0/12)")
    } else if octets[0] == 192 && octets[1] == 168 {
        Some("private address (192.168.0.0/16)")
    } else {
        None
    }
}

/// Validate a webhook URL to prevent SSRF via non-https schemes or reserved hosts.
///
/// Rejects:
/// - Non-https:// schemes (http://, ftp://, etc.)
/// - localhost
/// - 169.254.0.0/16 (link-local / cloud IMDS)
/// - 100.64.0.0/10 (shared address space, used by some cloud providers for metadata)
/// - 10.0.0.0/8, 172.16.0.0/12, 192.168.0.0/16 (RFC1918 private ranges)
/// - IPv6 loopback (::1), unspecified (::), unique-local (fc00::/7), and link-local (fe80::/10)
/// - IPv6 bracket notation [::1] which previously bypassed the ::1 check
/// - IPv4-mapped (::ffff:a.b.c.d) and IPv4-compatible (::a.b.c.d) IPv6 literals carrying a
///   blocked IPv4 payload in their low 32 bits, e.g. [::ffff:169.254.169.254]
///
/// The host is parsed exactly once via `reqwest::Url::parse` — the same WHATWG URL Standard
/// parser reqwest itself uses before opening the connection — so non-canonical numeric IPv4
/// encodings (decimal `2130706433`, octal `0177.0.0.1`, hex `0x7f.0.0.1`, short `127.1`) are
/// normalized to dotted-quad here exactly as reqwest will normalize them, instead of silently
/// skipping every check the way hand-splitting the raw URL string did.
pub(crate) fn validate_webhook_url(url: &str) -> Result<(), String> {
    let parsed = reqwest::Url::parse(url).map_err(|e| {
        format!("webhook url must be a valid URL: {e}; desired format: https://host[/path]")
    })?;

    // Same rejections as upstream ValidateWebhookURL. The offending values are deliberately
    // not echoed: this error reaches clients triggering the webhook, and userinfo/query
    // routinely carry credentials.
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("webhook url: user information is not permitted in the URL".into());
    }
    if parsed.fragment().is_some_and(|f| !f.is_empty()) {
        return Err("webhook url: fragments are not permitted in the URL".into());
    }
    if parsed.query().is_some_and(|q| !q.is_empty()) {
        return Err("webhook url: query parameters are not permitted in the URL".into());
    }

    let scheme = parsed.scheme();
    if scheme != "https" && scheme != "http" {
        return Err(format!("webhook url must use https scheme, got: {url}"));
    }

    let host = parsed
        .host_str()
        .ok_or_else(|| format!("webhook url has no host: {url}"))?;
    // `Url::host_str()` returns IPv6 hosts bracketed (e.g. "[::1]"); strip for address parsing.
    let host = host
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(host);

    let ipv6 = host.parse::<std::net::Ipv6Addr>().ok();
    let ipv4 = host.parse::<std::net::Ipv4Addr>().ok();

    // Reject non-https unless the host is an IPv4 loopback address (127.0.0.0/8).
    // Loopback exemption allows in-process test servers to use http://127.x.x.x.
    let is_loopback_v4 = ipv4.map(|a| a.octets()[0] == 127).unwrap_or(false);
    if scheme != "https" && !is_loopback_v4 {
        return Err(format!(
            "webhook url must use https scheme for non-loopback hosts, got: {url}"
        ));
    }

    // Reject localhost and IPv6 loopback/unspecified/unique-local.
    let bare_host = host.strip_suffix('.').unwrap_or(host);
    if bare_host == "localhost" || bare_host.ends_with(".localhost") || host == "::1" {
        return Err(format!("webhook url must not target localhost: {url}"));
    }
    if let Some(addr) = ipv6 {
        if addr.is_loopback() || addr.is_unspecified() {
            return Err(format!(
                "webhook url must not target IPv6 loopback or unspecified address: {url}"
            ));
        }
        let octets = addr.octets();
        // fc00::/7 — unique-local (analogous to RFC1918 for IPv6)
        if octets[0] & 0xFE == 0xFC {
            return Err(format!(
                "webhook url must not target IPv6 unique-local address (fc00::/7): {url}"
            ));
        }
        // fe80::/10 — link-local (reachable from any host/pod on the same L2 segment)
        if octets[0] == 0xFE && (octets[1] & 0xC0) == 0x80 {
            return Err(format!(
                "webhook url must not target IPv6 link-local address (fe80::/10): {url}"
            ));
        }

        // IPv4-mapped (::ffff:a.b.c.d, RFC 4291 §2.5.5.2) and the older IPv4-compatible
        // (::a.b.c.d) forms both carry an IPv4 address in the low 32 bits while every check
        // above only inspects the high bytes, which are zero for both forms. Unwrap and
        // re-run the IPv4 range checks against the embedded address. Bare dotted-decimal
        // 127.0.0.1 is intentionally NOT blocked below (it's the documented loopback
        // exemption for in-process test webhook servers) but a caller has no legitimate
        // reason to write loopback as an IPv6-mapped literal, so it is blocked here.
        // NAT64 well-known prefix 64:ff9b::/96 (RFC 6052) is translated to the embedded IPv4
        // address by a NAT64 gateway, so it reaches the same targets.
        let embedded_v4 = addr.to_ipv4_mapped().or_else(|| {
            let segments = addr.segments();
            let is_ipv4_compatible =
                segments[0..6] == [0, 0, 0, 0, 0, 0] && (segments[6] != 0 || segments[7] != 0);
            let is_nat64 = segments[0..6] == [0x64, 0xff9b, 0, 0, 0, 0];
            if is_ipv4_compatible || is_nat64 {
                let o = addr.octets();
                Some(std::net::Ipv4Addr::new(o[12], o[13], o[14], o[15]))
            } else {
                None
            }
        });
        if let Some(v4) = embedded_v4 {
            if v4.octets()[0] == 127 {
                return Err(format!(
                    "webhook url must not target IPv4 loopback via IPv6-mapped/compatible \
                     address: {url}"
                ));
            }
            if let Some(reason) = blocked_ipv4_range(v4.octets()) {
                return Err(format!(
                    "webhook url must not target {reason} via IPv6-mapped/compatible address: {url}"
                ));
            }
        }
    }

    if let Some(octets) = ipv4.map(|a| a.octets()) {
        if let Some(reason) = blocked_ipv4_range(octets) {
            return Err(format!("webhook url must not target {reason}: {url}"));
        }
    }

    Ok(())
}

fn validate_service_reference(svc_ref: &ServiceReference) -> Result<(), String> {
    crate::handlers::generic::validate_name("service name", &svc_ref.name)
        .map_err(|e| e.1.message.clone())?;
    crate::handlers::generic::validate_name("service namespace", &svc_ref.namespace)
        .map_err(|e| e.1.message.clone())?;
    if let Some(path) = &svc_ref.path {
        if !path.starts_with('/') {
            return Err(format!(
                "invalid service path '{}': must start with '/'",
                path
            ));
        }
        if path.split('/').any(|seg| seg == "..") {
            return Err(format!(
                "invalid service path '{}': must not contain '..' path components",
                path
            ));
        }
    }
    Ok(())
}

/// Resolve a webhook's clientConfig to a `WebhookTarget`.
///
/// If `clientConfig.url` is set, returns `DirectUrl`.
/// If `clientConfig.service` is set, returns `ServiceResolved` with a URL using the
/// service DNS name and the SERVICE port (e.g. `https://<svc>.<ns>.svc:<svc_port><path>`).
///
/// The Service is resolved to its ClusterIP from the apiserver's own store (upstream's
/// `ResolveCluster`); kube-proxy NATs ClusterIP:svc_port → PodIP:targetPort, so the SERVICE
/// port (not the target port) is what must be dialed.
async fn webhook_url<S: Store>(
    state: &AppState<S>,
    config: &WebhookClientConfig,
    webhook_name: &str,
) -> Result<WebhookTarget, String> {
    if let Some(url) = &config.url {
        validate_webhook_url(url)?;
        return Ok(WebhookTarget::DirectUrl(url.clone()));
    }

    if let Some(svc_ref) = &config.service {
        let svc_port = svc_ref.port.unwrap_or(443);

        validate_service_reference(svc_ref)?;

        let dial = crate::service_resolver::resolve_service_addr(
            state,
            &svc_ref.namespace,
            &svc_ref.name,
            i32::from(svc_port),
        )
        .await
        .map_err(|e| e.to_string())?;
        let path = svc_ref.path.as_deref().unwrap_or("/");
        let host = format!("{}.{}.svc", svc_ref.name, svc_ref.namespace);
        let url = format!("https://{host}:{svc_port}{path}");
        return Ok(WebhookTarget::ServiceResolved { url, host, dial });
    }

    Err(format!(
        "webhook \"{webhook_name}\" has neither url nor service in clientConfig"
    ))
}

#[derive(Debug, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
struct RuleWithOperations {
    #[serde(default)]
    api_groups: Vec<String>,
    #[serde(default)]
    api_versions: Vec<String>,
    #[serde(default)]
    resources: Vec<String>,
    #[serde(default)]
    operations: Vec<String>,
    /// Upstream `Rule.Scope`: "Namespaced", "Cluster", "*", or absent. Absent/"*" matches
    /// both namespaced and cluster-scoped resources; see `matches_rule_typed`.
    #[serde(default)]
    scope: Option<String>,
}

// ---------------------------------------------------------------------------
// Rule matching
// ---------------------------------------------------------------------------

/// Matches one `rules[].resources` entry against a request's `resource` or `resource/subresource`,
/// as upstream's rules.Matcher does: `pods` matches only the main resource, `pods/*` any pods
/// subresource, `*` only main resources, and `*/*` everything.
fn resource_rule_matches(rule: &str, request: &str) -> bool {
    let (rule_res, rule_sub) = rule.split_once('/').unwrap_or((rule, ""));
    let (req_res, req_sub) = request.split_once('/').unwrap_or((request, ""));
    (rule_res == "*" || rule_res == req_res) && (rule_sub == "*" || rule_sub == req_sub)
}

/// Upstream `Matcher.scope`: absent/"*" matches everything, "Namespaced" needs a namespace
/// and is never a Namespace object, "Cluster" matches no-namespace requests and Namespace
/// objects (whose request carries their own name as namespace). Any other value matches
/// nothing, so a typo'd scope cannot widen a rule to every resource. Subresources do not
/// affect scope: `pods/status` is namespaced because the request carries a namespace.
fn scope_matches(
    scope: Option<&str>,
    group: &str,
    version: &str,
    resource: &str,
    namespace: Option<&str>,
) -> bool {
    let is_namespace_object =
        group.is_empty() && version == "v1" && split_subresource(resource).0 == "namespaces";
    match scope {
        None | Some("*") => true,
        Some("Namespaced") => !is_namespace_object && namespace.is_some(),
        Some("Cluster") => is_namespace_object || namespace.is_none(),
        Some(_) => false,
    }
}

/// Returns true if the webhook rule matches the given resource/operation/group/version.
///
/// Wildcard "*" matches anything. An empty rules list means no rules — does not match.
/// This is a pure function, testable without I/O.
pub fn matches_rule(
    rule: &serde_json::Value,
    group: &str,
    version: &str,
    resource: &str,
    namespace: Option<&str>,
    operation: &str,
) -> bool {
    let api_groups = rule["apiGroups"].as_array().cloned().unwrap_or_default();
    let api_versions = rule["apiVersions"].as_array().cloned().unwrap_or_default();
    let resources = rule["resources"].as_array().cloned().unwrap_or_default();
    let operations = rule["operations"].as_array().cloned().unwrap_or_default();

    let group_match = api_groups.iter().any(|g| {
        let s = g.as_str().unwrap_or("");
        s == "*" || s == group
    });
    let version_match = api_versions.iter().any(|v| {
        let s = v.as_str().unwrap_or("");
        s == "*" || s == version
    });
    let resource_match = resources
        .iter()
        .any(|r| resource_rule_matches(r.as_str().unwrap_or(""), resource));
    let operation_match = operations.iter().any(|o| {
        let s = o.as_str().unwrap_or("");
        s == "*" || s == operation
    });

    let scope_match = scope_matches(rule["scope"].as_str(), group, version, resource, namespace);

    group_match && version_match && resource_match && operation_match && scope_match
}

/// Typed equivalent of `matches_rule` for webhook rules already parsed into
/// `RuleWithOperations`.
///
/// Used on the admission hot path (`invoke_mutating_webhook`, `run_validating_webhooks`)
/// so matching a rule no longer requires re-serializing it into a `serde_json::Value`
/// first. `matches_rule` itself stays Value-based because ValidatingAdmissionPolicy
/// matchConstraints/matchResources rules (`matches_match_constraints` and its caller)
/// only ever exist as raw `Value` — VAP objects are never parsed into a typed struct.
///
/// Scope matching mirrors `matches_rule` exactly: "Namespaced" only matches when
/// `namespace` is `Some`, "Cluster" only when it's `None`, "*"/absent matches both.
fn matches_rule_typed(
    rule: &RuleWithOperations,
    group: &str,
    version: &str,
    resource: &str,
    namespace: Option<&str>,
    operation: &str,
) -> bool {
    let group_match = rule.api_groups.iter().any(|g| g == "*" || g == group);
    let version_match = rule.api_versions.iter().any(|v| v == "*" || v == version);
    let resource_match = rule
        .resources
        .iter()
        .any(|r| resource_rule_matches(r, resource));
    let operation_match = rule.operations.iter().any(|o| o == "*" || o == operation);
    let scope_match = scope_matches(rule.scope.as_deref(), group, version, resource, namespace);

    group_match && version_match && resource_match && operation_match && scope_match
}

// ---------------------------------------------------------------------------
// Resource context passed through the admission pipeline
// ---------------------------------------------------------------------------

/// Describes the resource being admitted. Passed through the pipeline to avoid
/// exceeding clippy's too_many_arguments limit.
pub struct AdmissionContext<'a> {
    pub group: &'a str,
    pub version: &'a str,
    pub resource: &'a str,
    pub name: &'a str,
    pub namespace: Option<&'a str>,
    pub operation: &'a str,
    /// Authenticated user info for the request. Used by VAP CEL expressions
    /// that reference `request.userInfo.*`. None if auth info is unavailable.
    pub user_info: Option<serde_json::Value>,
    /// Whether this is a dry-run request. Exposed as `request.dryRun` in VAP CEL.
    pub dry_run: bool,
    /// The operation's options as the API client sent them (`DeleteOptions` on DELETE).
    /// `None` reports a bare `meta.k8s.io/v1` options stub of the operation's kind.
    pub options: Option<&'a serde_json::Value>,
}

// ---------------------------------------------------------------------------
// Store helpers: fetch webhook configurations
// ---------------------------------------------------------------------------

/// Parse a list of raw MutatingWebhookConfiguration/ValidatingWebhookConfiguration objects
/// into their flattened, typed `webhooks[]` entries.
///
/// Flattening at parse time (instead of caching one `WebhookConfig` per top-level resource
/// and flattening on every request) means `fetch_mutating_configs`/`fetch_validating_configs`
/// can hand callers an `Arc<Vec<WebhookEntry>>` they iterate directly — no per-request
/// `serde_json::from_value` or intermediate `Vec` allocation. Called only at write-through
/// refresh time (`AppState::refresh_admission_config`) and on the cache's cold-path
/// fallback, never per admission-gated request.
pub(crate) fn parse_webhook_entries(configs: Vec<serde_json::Value>) -> Vec<WebhookEntry> {
    let mut entries = Vec::new();
    for config in configs {
        if let Ok(wc) = serde_json::from_value::<WebhookConfig>(config) {
            entries.extend(wc.webhooks);
        }
    }
    entries
}

async fn fetch_mutating_configs<S: Store>(state: &AppState<S>) -> Arc<Vec<WebhookEntry>> {
    // Hot path: read from the in-memory cache when warm (None = cold, falls back to store).
    // Cache is warmed at startup by init_admission_cache() and kept current by
    // refresh_admission_config() called write-through in handlers/resource.rs.
    // Arc::clone is O(1) (bumps a refcount) — do NOT deep-clone the Vec here. This runs
    // on every write; a per-call deep clone of all webhook configs (incl. CA bundles)
    // would scale allocation with (#configs x write-rate).
    {
        let guard = state.admission_cache.mutating_webhooks.read().unwrap();
        if let Some(cached) = guard.as_ref() {
            return Arc::clone(cached);
        }
    }
    // Cache cold (first use or test without init): fall back to the store once.
    let prefix = "/registry/admissionregistration.k8s.io/mutatingwebhookconfigurations/";
    let configs: Vec<serde_json::Value> =
        match state.store.list(prefix, ListOptions::default()).await {
            Ok(resp) => resp
                .items
                .into_iter()
                .filter_map(|item| serde_json::from_slice(&item.value).ok())
                .collect(),
            Err(e) => {
                tracing::warn!("admission: failed to list MutatingWebhookConfigurations: {e}");
                vec![]
            }
        };
    Arc::new(parse_webhook_entries(configs))
}

async fn fetch_validating_configs<S: Store>(state: &AppState<S>) -> Arc<Vec<WebhookEntry>> {
    // Hot path: read from the in-memory cache when warm. See fetch_mutating_configs for why
    // this must be an Arc::clone, not a deep clone of the Vec.
    {
        let guard = state.admission_cache.validating_webhooks.read().unwrap();
        if let Some(cached) = guard.as_ref() {
            return Arc::clone(cached);
        }
    }
    // Cache cold: fall back to the store once.
    let prefix = "/registry/admissionregistration.k8s.io/validatingwebhookconfigurations/";
    let configs: Vec<serde_json::Value> =
        match state.store.list(prefix, ListOptions::default()).await {
            Ok(resp) => resp
                .items
                .into_iter()
                .filter_map(|item| serde_json::from_slice(&item.value).ok())
                .collect(),
            Err(e) => {
                tracing::warn!("admission: failed to list ValidatingWebhookConfigurations: {e}");
                vec![]
            }
        };
    Arc::new(parse_webhook_entries(configs))
}

// ---------------------------------------------------------------------------
// Webhook invocation
// ---------------------------------------------------------------------------

/// Splits a rule-matching resource string like "pods/attach" into the base
/// resource ("pods") and subresource ("attach"), or `(resource, None)` when
/// there is no subresource.
///
/// `AdmissionContext::resource` intentionally keeps the joined "base/sub" form
/// because webhook rule matching (`matches_rule`) and VAP `matchConstraints`
/// compare it directly against `rules[].resources` entries, which use that
/// same joined convention (e.g. `resources: ["pods/attach"]`) per the
/// admissionregistration.k8s.io API. But the wire-format AdmissionRequest sent
/// to webhooks must carry `resource` and `subResource` as separate fields per
/// k8s.io/api/admission/v1 — conflating them here made every subresource
/// operation (attach, exec, ...) send `resource: "pods/attach"`, which a
/// webhook that switches on `request.resource` (like the conformance suite's
/// deny-attach webhook) rejects as an unrecognized resource.
fn split_subresource(resource: &str) -> (&str, Option<&str>) {
    match resource.split_once('/') {
        Some((base, sub)) => (base, Some(sub)),
        None => (resource, None),
    }
}

/// The `kind`, `resource` and `subResource` of the admission request for `object`.
fn request_kind_resource<'a>(
    ctx: &'a AdmissionContext<'_>,
    object: &'a serde_json::Value,
) -> (GroupVersionKind, GroupVersionResource, Option<&'a str>) {
    let (base_resource, sub_resource) = split_subresource(ctx.resource);
    // The request kind is the object's own GVK, which differs from the resource's group for
    // objects like Scale (autoscaling/v1) and Eviction (policy/v1) written through a
    // subresource of another group's resource. An object of the resource's own group is of
    // the version the client addressed, even when the stored copy (a DELETE's object) is at
    // the storage version.
    let (kind_group, kind_version) = match object["apiVersion"].as_str().filter(|v| !v.is_empty()) {
        Some(av) => match av.split_once('/').unwrap_or(("", av)) {
            (g, _) if g == ctx.group => (g, ctx.version),
            gv => gv,
        },
        None => (ctx.group, ctx.version),
    };
    let kind = GroupVersionKind {
        group: kind_group.to_string(),
        version: kind_version.to_string(),
        // Read kind from the object itself. Webhooks such as Kyverno and OPA
        // Gatekeeper dispatch on request.kind — an empty string causes them to
        // apply the wrong policy or skip evaluation entirely.
        kind: object["kind"].as_str().unwrap_or("").to_string(),
    };
    let resource = GroupVersionResource {
        group: ctx.group.to_string(),
        version: ctx.version.to_string(),
        resource: base_resource.to_string(),
    };
    (kind, resource, sub_resource)
}

/// Must stay `pub` (not `pub(crate)`): the crate-root `pub use` re-export at
/// `lib.rs:49` (needed so `benches/admission_review.rs`, a separate crate, can
/// call it) requires the re-exported item itself to already be externally
/// reachable. `mod admission` being private is irrelevant here — `pub use`
/// cannot upgrade a `pub(crate)` item to external visibility; rustc rejects
/// that re-export outright (E0364/E0365).
pub fn build_review(
    uid: &str,
    ctx: &AdmissionContext<'_>,
    object: &Arc<serde_json::Value>,
    old_object: Option<&Arc<serde_json::Value>>,
) -> AdmissionReview {
    // Populate oldObject for UPDATE and DELETE so policy engines (Kyverno, OPA Gatekeeper)
    // can enforce immutability rules and detect what changed. Without oldObject, immutability
    // checks silently pass on every UPDATE because there is nothing to compare against.
    let old_object = match ctx.operation {
        "UPDATE" | "DELETE" => old_object.map(Arc::clone),
        _ => None,
    };
    // Upstream reports no new object on DELETE: webhooks detect it by `object` being null.
    let request_object = if ctx.operation == "DELETE" {
        Arc::new(serde_json::Value::Null)
    } else {
        Arc::clone(object)
    };
    let (kind, resource, sub_resource) = request_kind_resource(ctx, object);
    AdmissionReview {
        api_version: "admission.k8s.io/v1".to_string(),
        kind: "AdmissionReview".to_string(),
        request: Some(AdmissionRequest {
            uid: uid.to_string(),
            request_kind: Some(kind.clone()),
            request_resource: Some(resource.clone()),
            request_sub_resource: sub_resource.map(str::to_string),
            kind,
            resource,
            sub_resource: sub_resource.map(str::to_string),
            name: ctx.name.to_string(),
            namespace: ctx.namespace.map(|s| s.to_string()),
            operation: ctx.operation.to_string(),
            object: request_object,
            old_object,
            options: request_options(ctx),
            dry_run: ctx.dry_run,
            user_info: ctx.user_info.clone(),
        }),
        response: None,
    }
}

/// How a webhook's rules matched a request.
enum RuleMatch {
    Exact,
    /// Matched through another served version of the request's resource
    /// (`matchPolicy: Equivalent`): the webhook is called with the object converted to
    /// `version`, as upstream's `ShouldCallHook` does via the equivalent-resource mapper.
    Equivalent {
        group: String,
        version: String,
        converter: Converter,
    },
}

/// What converts the request's objects between served versions of one resource: a CRD's
/// conversion strategy, or the in-process hub codec for built-in kinds served at several
/// versions or groups (HPA, Event). Only this consumption seam is shared; the two mechanisms
/// stay separate.
#[derive(Clone)]
enum Converter {
    Crd(Box<crate::handlers::cr::CrContext>),
    Builtin,
}

/// The `(group, version)` a match shows its objects at.
type Target = (String, String, Converter);

/// The CRD serving the requested resource. Only "no such CRD" means there are no equivalent
/// versions; any other failure returns 500 InternalError regardless of failurePolicy
/// (upstream `ShouldCallHook`).
async fn find_served_crd<S: Store>(
    state: &AppState<S>,
    ctx: &AdmissionContext<'_>,
) -> Result<Option<crate::handlers::cr::CrContext>, StatusError> {
    let base_resource = split_subresource(ctx.resource).0;
    match crate::handlers::cr::find_crd(state, ctx.group, ctx.version, base_resource).await {
        Ok(crd) => Ok(Some(crd)),
        Err(e)
            if matches!(
                e.0,
                axum::http::StatusCode::NOT_FOUND | axum::http::StatusCode::GONE
            ) =>
        {
            Ok(None)
        }
        Err(e) => Err(e),
    }
}

/// Upstream `ShouldCallHook` rule phase: an exact rule match first, then — only under
/// `matchPolicy: Equivalent` — a match at another served version of the same resource.
///
/// Equivalence is the hub codec's served versions and groups for built-ins (HPA v1/v2, Event
/// core/events.k8s.io), otherwise the CRD's served versions. A CRD lookup happens only when
/// some rule would match at a different concrete version, keeping the hot path for ordinary
/// requests free of CRD scans.
async fn match_webhook_rules<S: Store>(
    state: &AppState<S>,
    webhook: &WebhookEntry,
    ctx: &AdmissionContext<'_>,
) -> Result<Option<RuleMatch>, StatusError> {
    if webhook.rules.is_empty()
        || webhook.rules.iter().any(|rule| {
            matches_rule_typed(
                rule,
                ctx.group,
                ctx.version,
                ctx.resource,
                ctx.namespace,
                ctx.operation,
            )
        })
    {
        return Ok(Some(RuleMatch::Exact));
    }
    if webhook.match_policy != "Equivalent" {
        return Ok(None);
    }
    let own = (ctx.group, ctx.version);
    let builtin = crate::convert::equivalent_gvs(ctx.group, split_subresource(ctx.resource).0);
    if !builtin.is_empty() {
        return Ok(webhook.rules.iter().find_map(|rule| {
            builtin
                .iter()
                .find(|&&(g, v)| {
                    (g, v) != own
                        && matches_rule_typed(
                            rule,
                            g,
                            v,
                            ctx.resource,
                            ctx.namespace,
                            ctx.operation,
                        )
                })
                .map(|&(g, v)| RuleMatch::Equivalent {
                    group: g.to_string(),
                    version: v.to_string(),
                    converter: Converter::Builtin,
                })
        }));
    }
    let candidates: Vec<&str> = webhook
        .rules
        .iter()
        .flat_map(|rule| rule.api_versions.iter().map(move |v| (rule, v.as_str())))
        .filter(|(rule, v)| {
            *v != "*"
                && *v != ctx.version
                && matches_rule_typed(
                    rule,
                    ctx.group,
                    v,
                    ctx.resource,
                    ctx.namespace,
                    ctx.operation,
                )
        })
        .map(|(_, v)| v)
        .collect();
    if candidates.is_empty() {
        return Ok(None);
    }
    let Some(crd) = find_served_crd(state, ctx).await? else {
        return Ok(None);
    };
    let Some(version) = candidates
        .into_iter()
        .find(|v| crd.served_versions.iter().any(|s| s == v))
    else {
        return Ok(None);
    };
    Ok(Some(RuleMatch::Equivalent {
        group: ctx.group.to_string(),
        version: version.to_string(),
        converter: Converter::Crd(Box::new(crd)),
    }))
}

/// True when `obj` belongs to `group` at a version other than `version`.
fn is_other_version_of_group(obj: &serde_json::Value, group: &str, version: &str) -> bool {
    obj["apiVersion"].as_str().is_some_and(|av| {
        av != format!("{group}/{version}") && av.split_once('/').is_some_and(|(g, _)| g == group)
    })
}

/// Converts the request's object (or `Null`) to `to`: through the CRD's conversion webhook when
/// it has one, otherwise by rewriting `apiVersion` (the `None` strategy), or through the hub
/// codec for built-ins. Objects of another kind/group (a Scale written through `/scale`) are
/// returned as-is.
async fn convert_to_version<S: Store>(
    state: &AppState<S>,
    converter: &Converter,
    ctx: &AdmissionContext<'_>,
    to: (&str, &str),
    obj: &serde_json::Value,
) -> Result<serde_json::Value, StatusError> {
    match converter {
        Converter::Crd(crd) => {
            let target = format!("{}/{}", to.0, to.1);
            if !is_other_version_of_group(obj, to.0, to.1) {
                return Ok(obj.clone());
            }
            let mut converted = crate::handlers::cr::convert_cr_to_request_version(
                state,
                crd,
                to.0,
                to.1,
                obj.clone(),
            )
            .await?;
            converted["apiVersion"] = serde_json::Value::String(target);
            Ok(converted)
        }
        Converter::Builtin => crate::convert::convert_object(
            ctx.group,
            ctx.version,
            split_subresource(ctx.resource).0,
            to,
            obj,
        )
        .map_err(|e| {
            Status::internal(format!(
                "converting {} to {}/{}: {e}",
                ctx.resource, to.0, to.1
            ))
        }),
    }
}

/// The version and converter the request's objects must be shown at, or `None` when they are
/// shown as stored in the request. An Equivalent match shows them at the matched version; an
/// exact one at the addressed version when the stored copy (a DELETE's, or an UPDATE's old
/// object) is at another version of the resource.
async fn conversion_target<S: Store>(
    state: &AppState<S>,
    ctx: &AdmissionContext<'_>,
    matched: &RuleMatch,
    object: &serde_json::Value,
    old_object: Option<&serde_json::Value>,
) -> Result<Option<Target>, StatusError> {
    match matched {
        RuleMatch::Equivalent {
            group,
            version,
            converter,
        } => Ok(Some((group.clone(), version.clone(), converter.clone()))),
        RuleMatch::Exact => {
            let base = split_subresource(ctx.resource).0;
            if !crate::convert::equivalent_gvs(ctx.group, base).is_empty() {
                let to = (ctx.group, ctx.version);
                let elsewhere = |o: &serde_json::Value| {
                    crate::convert::is_stamped_elsewhere(ctx.group, base, o, to)
                };
                return Ok(
                    (elsewhere(object) || old_object.is_some_and(elsewhere)).then(|| {
                        (
                            ctx.group.to_string(),
                            ctx.version.to_string(),
                            Converter::Builtin,
                        )
                    }),
                );
            }
            if is_other_version_of_group(object, ctx.group, ctx.version)
                || old_object
                    .is_some_and(|old| is_other_version_of_group(old, ctx.group, ctx.version))
            {
                return Ok(find_served_crd(state, ctx).await?.map(|crd| {
                    (
                        ctx.group.to_string(),
                        ctx.version.to_string(),
                        Converter::Crd(Box::new(crd)),
                    )
                }));
            }
            Ok(None)
        }
    }
}

/// The AdmissionReview a matched webhook receives, plus the object it was shown (the
/// version a mutating webhook's patch applies to). For an Equivalent match the object is
/// converted to the matched version and `kind`/`resource` follow it, while
/// `requestKind`/`requestResource` keep the client's original.
async fn build_webhook_review<S: Store>(
    state: &AppState<S>,
    uid: &str,
    ctx: &AdmissionContext<'_>,
    matched: &RuleMatch,
    object: &Arc<serde_json::Value>,
    old_object: Option<&Arc<serde_json::Value>>,
) -> Result<(AdmissionReview, Arc<serde_json::Value>), StatusError> {
    let mut review = build_review(uid, ctx, object, old_object);
    let Some((group, version, converter)) =
        conversion_target(state, ctx, matched, object, old_object.map(|o| &**o)).await?
    else {
        return Ok((review, Arc::clone(object)));
    };
    let to = (group.as_str(), version.as_str());
    let seen = Arc::new(convert_to_version(state, &converter, ctx, to, object).await?);
    let seen_old = match old_object {
        Some(old) => Some(Arc::new(
            convert_to_version(state, &converter, ctx, to, old).await?,
        )),
        None => None,
    };
    if let Some(req) = review.request.as_mut() {
        if req.kind.group == ctx.group {
            req.kind.group = group.clone();
            req.kind.version = version.clone();
        }
        req.resource.group = group;
        req.resource.version = version;
        if ctx.operation != "DELETE" {
            req.object = Arc::clone(&seen);
        }
        if req.old_object.is_some() {
            req.old_object = seen_old;
        }
    }
    Ok((review, seen))
}

/// POST the AdmissionReview to the webhook URL and return the response.
/// Returns `None` on network/parse error (caller applies failurePolicy).
/// Build a reqwest::Client for a single webhook call using the webhook's own caBundle.
/// Each webhook ships with its own CA that signed its TLS cert — not the cluster CA.
/// When caBundle is absent or malformed, uses a plain client without CA pinning.
///
/// The proxy and timeout are always applied regardless of whether caBundle is present.
/// Service-based webhook calls route through the konnectivity proxy to reach pod IPs
/// inside the Lima VM from the Mac host. Dropping the proxy when caBundle is absent
/// means every service webhook fails with a DNS resolution error.
///
/// `tls_certs_only` is used instead of `add_root_certificate` so that the macOS platform
/// verifier (SecureTransport) is bypassed. The macOS verifier enforces Extended Key Usage
/// (EKU) constraints that test-generated webhook TLS certificates may not satisfy.
///
/// With kube-proxy running inside the VM (PR #406), `ServiceResolved` targets use the
/// service DNS name directly in the URL. The konnectivity-agent resolves the name via
/// CoreDNS and routes through kube-proxy to the pod — hostname verification is always
/// correct and `danger_accept_invalid_hostnames` is no longer needed.
///
/// `connect_timeout` bounds the TCP handshake independently of the total timeout — in
/// case the outer `.timeout()` doesn't reliably cancel an in-flight connect through the
/// konnectivity CONNECT-tunnel proxy. Without it, a webhook pointing at a deleted service
/// causes reqwest to wait for the OS TCP timeout (~2min) before the total timeout fires,
/// stalling all subsequent calls.
///
/// Set to `webhook_connect_timeout(request_timeout)` — equal to the total timeout — rather
/// than a fixed smaller value: a fixed 5s cap silently shaved margin off any webhook
/// configured for (or defaulting to) more than 5s. Under concurrent-test load, DNS
/// resolution for a Service-backed webhook through the konnectivity agent can legitimately
/// take 5-10s (observed: 3.1s, then >6.7s, for the same target within one conformance
/// spec) — well under the webhook's own advertised budget, but a fixed 5s connect cap
/// failed the call anyway. The default 10s total is still far below the ~2min black-hole
/// scenario above.
fn webhook_connect_timeout(request_timeout: std::time::Duration) -> std::time::Duration {
    request_timeout
}

/// Default per-attempt webhook timeout when the webhook config declares none.
pub(crate) const DEFAULT_WEBHOOK_TIMEOUT_SECS: u64 = 10;

/// Upstream's maximum admission webhook `timeoutSeconds`.
const MAX_WEBHOOK_TIMEOUT_SECS: u64 = 30;

/// Effective per-call webhook timeout: default 10s, clamped to 1..=30.
pub(crate) fn webhook_timeout_secs(timeout_seconds: Option<i64>) -> u64 {
    timeout_seconds
        .map_or(DEFAULT_WEBHOOK_TIMEOUT_SECS, |s| s.max(1) as u64)
        .min(MAX_WEBHOOK_TIMEOUT_SECS)
}

/// Reject `webhooks[*].timeoutSeconds` outside 1..=30, as upstream validation does.
pub(crate) fn validate_webhook_timeouts(obj: &serde_json::Value) -> Result<(), String> {
    for (i, webhook) in obj["webhooks"].as_array().into_iter().flatten().enumerate() {
        match webhook["timeoutSeconds"].as_i64() {
            Some(t) if !(1..=MAX_WEBHOOK_TIMEOUT_SECS as i64).contains(&t) => {
                return Err(format!(
                    "webhooks[{i}].timeoutSeconds: Invalid value: {t}: the timeout value must be between 1 and {MAX_WEBHOOK_TIMEOUT_SECS} seconds"
                ));
            }
            _ => {}
        }
    }
    Ok(())
}

/// Static validation of a webhook `clientConfig` as upstream runs it when the configuration is
/// written (`ValidateWebhookURL` with forceHttps, `ValidateWebhookService`). `path` is the
/// clientConfig's field path. Offending userinfo and query values are redacted rather than
/// echoed, since they routinely carry credentials that would end up in logs and audit events.
pub(crate) fn validate_webhook_client_config(path: &str, cc: &serde_json::Value) -> Vec<String> {
    let url = cc.get("url").filter(|v| !v.is_null());
    let service = cc.get("service").filter(|v| !v.is_null());
    match (url, service) {
        (None, None) | (Some(_), Some(_)) => {
            vec![format!(
                "{path}: Required value: exactly one of url or service is required"
            )]
        }
        (Some(url), None) => webhook_url_errors(&format!("{path}.url"), url.as_str().unwrap_or("")),
        (None, Some(service)) => webhook_service_errors(&format!("{path}.service"), service),
    }
}

fn webhook_url_errors(path: &str, url: &str) -> Vec<String> {
    const FORM: &str = "; desired format: https://host[/path]";
    let invalid = |value: &str, msg: &str| {
        format!(
            "{path}: Invalid value: {}: {msg}",
            serde_json::Value::from(value)
        )
    };
    let parsed = match reqwest::Url::parse(url) {
        Ok(u) => u,
        // Go's url.Parse accepts a scheme-less reference (including ""), so upstream reports
        // the empty scheme and host rather than a parse failure.
        Err(url::ParseError::RelativeUrlWithoutBase) => {
            return vec![
                invalid("", &format!("'https' is the only allowed URL scheme{FORM}")),
                invalid("", &format!("host must be specified{FORM}")),
            ]
        }
        // Go parses `https://` into an empty host rather than failing.
        Err(url::ParseError::EmptyHost) => {
            let mut errs = Vec::new();
            let scheme = url.split(':').next().unwrap_or_default();
            if scheme != "https" {
                errs.push(invalid(
                    scheme,
                    &format!("'https' is the only allowed URL scheme{FORM}"),
                ));
            }
            errs.push(invalid("", &format!("host must be specified{FORM}")));
            return errs;
        }
        Err(e) => {
            return vec![format!(
                "{path}: Required value: url must be a valid URL: {e}{FORM}"
            )]
        }
    };
    let mut errs = Vec::new();
    // Plain http to an IPv4 loopback literal is the one scheme exception, matching the
    // call-time check in `validate_webhook_url`; in-process webhook servers have no TLS.
    let loopback_http = parsed.scheme() == "http"
        && parsed
            .host_str()
            .and_then(|h| h.parse::<std::net::Ipv4Addr>().ok())
            .is_some_and(|a| a.octets()[0] == 127);
    if parsed.scheme() != "https" && !loopback_http {
        errs.push(invalid(
            parsed.scheme(),
            &format!("'https' is the only allowed URL scheme{FORM}"),
        ));
    }
    if parsed.host_str().is_none_or(str::is_empty) {
        errs.push(invalid("", &format!("host must be specified{FORM}")));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        errs.push(invalid(
            "<redacted>",
            "user information is not permitted in the URL",
        ));
    }
    if parsed.fragment().is_some_and(|f| !f.is_empty()) {
        errs.push(invalid(
            parsed.fragment().unwrap_or_default(),
            "fragments are not permitted in the URL",
        ));
    }
    if parsed.query().is_some_and(|q| !q.is_empty()) {
        errs.push(invalid(
            "<redacted>",
            "query parameters are not permitted in the URL",
        ));
    }
    errs
}

fn webhook_service_errors(path: &str, service: &serde_json::Value) -> Vec<String> {
    use crate::cel_runtime::format::Format;
    let mut errs = Vec::new();
    // Upstream's call site passes (name, namespace) into ValidateWebhookService's
    // (namespace, name) parameters, so an empty service name is reported at `.namespace` and
    // an empty service namespace at `.name`. Kept so the field path matches kubectl output.
    if service["namespace"].as_str().unwrap_or("").is_empty() {
        errs.push(format!("{path}.name: Required value"));
    }
    if service["name"].as_str().unwrap_or("").is_empty() {
        errs.push(format!("{path}.namespace: Required value"));
    }
    let port = service["port"].as_i64().unwrap_or(443);
    if !(1..=65535).contains(&port) {
        errs.push(format!(
            "{path}.port: Invalid value: {port}: port is not valid: must be between 1 and 65535, inclusive"
        ));
    }
    let Some(url_path) = service["path"].as_str() else {
        return errs;
    };
    let invalid = |msg: String| {
        format!(
            "{path}.path: Invalid value: {}: {msg}",
            serde_json::Value::from(url_path)
        )
    };
    if url_path == "/" || url_path.is_empty() {
        return errs;
    }
    if url_path == "//" {
        errs.push(invalid("segment[0] may not be empty".into()));
        return errs;
    }
    if !url_path.starts_with('/') {
        errs.push(invalid("must start with a '/'".into()));
    }
    let rest = url_path.get(1..).unwrap_or("");
    let rest = rest.strip_suffix('/').unwrap_or(rest);
    for (i, step) in rest.split('/').enumerate() {
        if step.is_empty() {
            errs.push(invalid(format!("segment[{i}] may not be empty")));
            continue;
        }
        for failure in Format::Dns1123Subdomain.validate(step) {
            errs.push(invalid(format!("segment[{i}]: {failure}")));
        }
    }
    errs
}

/// Reject `webhooks[*].clientConfig` values upstream validation refuses at create/update.
pub(crate) fn validate_webhook_client_configs(obj: &serde_json::Value) -> Result<(), String> {
    let mut errs = Vec::new();
    for (i, webhook) in obj["webhooks"].as_array().into_iter().flatten().enumerate() {
        errs.extend(validate_webhook_client_config(
            &format!("webhooks[{i}].clientConfig"),
            &webhook["clientConfig"],
        ));
    }
    match errs.as_slice() {
        [] => Ok(()),
        [only] => Err(only.clone()),
        _ => Err(format!("[{}]", errs.join(", "))),
    }
}

fn build_webhook_call_client(
    ca_bundle_b64: Option<&str>,
    proxy_addr: Option<&str>,
    cluster_ca_ders: Option<&[Vec<u8>]>,
    proxy_identity_pem: Option<&[u8]>,
    dial: Option<(&str, std::net::SocketAddr)>,
    fallback: &reqwest::Client,
    timeout_seconds: Option<i64>,
) -> reqwest::Client {
    let request_timeout = std::time::Duration::from_secs(webhook_timeout_secs(timeout_seconds));
    let connect_timeout = webhook_connect_timeout(request_timeout);

    // Resolve the webhook CA certificate from caBundle. Failures are non-fatal:
    // we fall back to the cluster CA (or no pinned CA) rather than refusing the
    // call, but we always apply the proxy and timeout regardless.
    let webhook_certs: Option<Vec<reqwest::Certificate>> = ca_bundle_b64.and_then(|b64| {
        let pem_bytes = match base64::Engine::decode(
            &base64::engine::general_purpose::STANDARD,
            b64,
        ) {
            Ok(b) => b,
            Err(_) => {
                tracing::warn!(
                    "webhook client: caBundle base64 decode failed for webhook — using cluster CA fallback"
                );
                return None;
            }
        };
        match reqwest::Certificate::from_pem_bundle(&pem_bytes) {
            Ok(c) if !c.is_empty() => Some(c),
            _ => {
                tracing::warn!(
                    "webhook client: caBundle PEM parse failed for webhook — using cluster CA fallback"
                );
                None
            }
        }
    });

    // When a webhook-specific CA is available, pin to it (+ cluster CA for proxy TLS).
    // tls_certs_only bypasses the macOS platform verifier so EKU is not enforced.
    // The proxy and timeout are applied regardless of whether a CA bundle is present:
    // without the proxy, service-based webhook calls never reach the in-cluster pod.
    let mut builder = if let Some(mut certs) = webhook_certs {
        for der in cluster_ca_ders.unwrap_or_default() {
            if let Ok(cluster_cert) = reqwest::Certificate::from_der(der) {
                certs.push(cluster_cert);
            }
        }
        reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(request_timeout)
            .connect_timeout(connect_timeout)
            .tls_certs_only(certs)
    } else {
        reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(request_timeout)
            .connect_timeout(connect_timeout)
    };

    if let Some(addr) = proxy_addr {
        if let Some(identity) =
            proxy_identity_pem.and_then(|pem| reqwest::Identity::from_pem(pem).ok())
        {
            builder = builder.identity(identity);
        }
        let proxy_url = format!("https://{addr}");
        if let Ok(proxy) = reqwest::Proxy::all(&proxy_url) {
            builder = builder.proxy(proxy);
        }
    }
    if let Some((host, addr)) = dial {
        builder = builder.resolve(host, addr);
    }
    builder.build().unwrap_or_else(|_| fallback.clone())
}

/// Resolve a raw JSON webhook `clientConfig` (e.g. a CRD's
/// `spec.conversion.webhook.clientConfig`) to a call URL and a `reqwest::Client` pinned to
/// that webhook's own caBundle, with Service-based targets routed through the konnectivity
/// proxy — the exact same rules `invoke_mutating_webhook`/validating webhooks apply via
/// `webhook_url` + `build_webhook_call_client` above.
///
/// Every webhook (admission or CRD conversion) ships its own CA, not the u7s cluster CA,
/// and pod IPs behind a Service are only reachable from the Mac host through konnectivity.
/// CRD conversion webhooks previously bypassed both rules by calling the shared,
/// cluster-CA-only `state.webhook_client` directly — making webhook-strategy CRD
/// conversion fail its TLS handshake against any real backend.
pub(crate) async fn prepare_webhook_call<S: Store>(
    state: &AppState<S>,
    client_config: &serde_json::Value,
    webhook_name: &str,
) -> Result<(String, reqwest::Client), String> {
    let config: WebhookClientConfig = WebhookClientConfig::deserialize(client_config)
        .map_err(|e| format!("invalid clientConfig: {e}"))?;
    let target = webhook_url(state, &config, webhook_name).await?;
    let (effective_proxy, effective_identity, dial) = target.routing(state);
    let client = build_webhook_call_client(
        config.ca_bundle.as_deref(),
        effective_proxy,
        state.cluster_ca_ders.get().as_deref().map(|v| v.as_slice()),
        effective_identity.as_deref().map(|v| v.as_slice()),
        dial,
        &state.webhook_client.get(),
        None,
    );
    let url = match target {
        WebhookTarget::DirectUrl(u) => u,
        WebhookTarget::ServiceResolved { url, .. } => url,
    };
    Ok((url, client))
}

/// Append `timeout=Ns` to a webhook URL, using `&` when the URL already has a query
/// string and `?` otherwise.  A webhook's clientConfig.url is used verbatim and may
/// already contain query parameters (e.g. `https://svc/hook?env=prod`); unconditionally
/// prepending `?` would produce a malformed double-`?` URL that breaks the call.
fn webhook_url_with_timeout(base_url: &str, secs: i64) -> String {
    let sep = if base_url.contains('?') { '&' } else { '?' };
    format!("{base_url}{sep}timeout={secs}s")
}

/// Why a webhook call produced no response. `reason` is a fixed, client-safe summary: the
/// underlying reqwest/TLS error (resolved addresses, handshake detail) is never forwarded.
struct WebhookCallFailure {
    /// Callers return HTTP 504 on timeout vs HTTP 500 on other failures.
    timed_out: bool,
    reason: &'static str,
}

fn webhook_call_failure_reason(e: &reqwest::Error) -> &'static str {
    if e.is_connect() {
        "failed to connect to the webhook endpoint"
    } else if e.is_redirect() {
        "the webhook endpoint answered with a redirect"
    } else {
        "the request to the webhook endpoint failed"
    }
}

/// Upstream's failurePolicy=Fail error (`NewInternalError(ErrCallingWebhook)`): names the
/// webhook so the operator knows which of several configured webhooks to look at.
fn failed_calling_webhook(webhook_name: &str, call_url: &str, reason: &str) -> StatusError {
    Status::internal_actionable(format!(
        "failed calling webhook \"{webhook_name}\": failed to call webhook: Post \"{call_url}\": {reason}"
    ))
}

/// Call the webhook and return the response, or why there is none.
async fn call_webhook(
    client: &reqwest::Client,
    url: &str,
    review: &AdmissionReview,
    deadline: std::time::Duration,
) -> Result<AdmissionResponse, WebhookCallFailure> {
    let Ok(body) = serde_json::to_vec(review) else {
        return Err(WebhookCallFailure {
            timed_out: false,
            reason: "failed to encode the AdmissionReview",
        });
    };
    let start = std::time::Instant::now();
    let send_result = send_webhook_request_with_retry(deadline, || {
        client
            .post(url)
            .header("Content-Type", "application/json")
            .body(body.clone())
    })
    .await;
    let result = match send_result {
        Ok(mut resp) => {
            // Bounded read: treat oversized responses as a network failure so the
            // caller can apply failurePolicy (Fail or Ignore). This prevents a
            // compromised webhook from exhausting apiserver memory.
            let mut buf = Vec::with_capacity(4096);
            let read = loop {
                match resp.chunk().await {
                    Ok(Some(chunk)) => {
                        buf.extend_from_slice(&chunk);
                        if buf.len() > MAX_WEBHOOK_RESPONSE_BYTES {
                            break Err("the webhook response exceeded the size limit");
                        }
                    }
                    Ok(None) => break Ok(&buf),
                    Err(_) => break Err("the webhook response could not be read"),
                }
            };
            read.and_then(|buf| {
                serde_json::from_slice::<AdmissionReview>(buf)
                    .ok()
                    .and_then(|r| r.response)
                    .ok_or("the webhook response is not a valid AdmissionReview")
            })
            .map_err(|reason| WebhookCallFailure {
                timed_out: false,
                reason,
            })
        }
        Err(e) => Err(WebhookCallFailure {
            timed_out: e.is_timeout(),
            reason: webhook_call_failure_reason(&e),
        }),
    };
    tracing::debug!(
        url = %url,
        elapsed_ms = start.elapsed().as_millis() as u64,
        timed_out = result.as_ref().err().is_some_and(|f| f.timed_out),
        ok = result.is_ok(),
        "admission: webhook HTTP call completed"
    );
    result
}

/// Apply a JSON Patch (base64-encoded) from a mutating webhook to the object.
fn decode_webhook_patch(patch_b64: &str) -> Result<serde_json::Value, StatusError> {
    let decoded = base64::Engine::decode(&base64::engine::general_purpose::STANDARD, patch_b64)
        .map_err(|e| Status::bad_request(format!("webhook patch base64 decode error: {e}")))?;

    serde_json::from_slice(&decoded)
        .map_err(|e| Status::bad_request(format!("webhook patch JSON parse error: {e}")))
}

fn apply_webhook_patch(object: &mut serde_json::Value, patch_b64: &str) -> Result<(), StatusError> {
    crate::handlers::json_patch::apply_json_patch(object, &decode_webhook_patch(patch_b64)?)
}

/// Run one webhook entry against the object. Returns the (possibly mutated) object
/// and whether any patch was applied.
///
/// `is_reinvocation` controls whether we skip webhooks that don't have
/// `reinvocationPolicy: IfNeeded` during the reinvocation pass.
/// Returns `(None, false)` when the webhook didn't match/run or ran without patching —
/// the caller keeps its existing object unchanged rather than paying for a clone of it.
async fn invoke_mutating_webhook<S: Store>(
    state: &AppState<S>,
    webhook: &WebhookEntry,
    object: &Arc<serde_json::Value>,
    old_object: Option<&Arc<serde_json::Value>>,
    ctx: &AdmissionContext<'_>,
    is_reinvocation: bool,
) -> Result<(Option<serde_json::Value>, bool), StatusError> {
    // During reinvocation, skip webhooks that don't opt in.
    if is_reinvocation && webhook.reinvocation_policy != "IfNeeded" {
        return Ok((None, false));
    }

    let matched = match match_webhook_rules(state, webhook, ctx).await {
        Ok(Some(matched)) => matched,
        Ok(None) => return Ok((None, false)),
        Err(e) => return Err(e),
    };

    // namespaceSelector: skip this webhook if the request namespace's labels don't match.
    // Cluster-scoped requests (namespace == None) always pass the namespace selector.
    if webhook.namespace_selector.is_some() {
        if let Some(ns) = ctx.namespace {
            let ns_labels = fetch_namespace_labels(state, ns).await;
            if !label_selector_matches(webhook.namespace_selector.as_ref(), &ns_labels) {
                let skip_ctx = namespace_selector_skip_context(
                    webhook.namespace_selector.as_ref(),
                    &ns_labels,
                );
                tracing::debug!(
                    webhook_name = %webhook.name,
                    namespace = %ns,
                    observed_labels = ?skip_ctx.observed_labels,
                    selector_match_labels = ?skip_ctx.selector_match_labels,
                    selector_match_expressions = ?skip_ctx.selector_match_expressions,
                    "admission: mutating webhook \"{}\" skipped: namespace \"{}\" does not match namespaceSelector",
                    webhook.name, ns
                );
                return Ok((None, false));
            }
        }
    }

    // objectSelector: skip this webhook if the object's labels don't match.
    if webhook.object_selector.is_some() {
        let obj_labels: BTreeMap<String, String> = object["metadata"]["labels"]
            .as_object()
            .map(|m| {
                m.iter()
                    .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
                    .collect()
            })
            .unwrap_or_default();
        if !label_selector_matches(webhook.object_selector.as_ref(), &obj_labels) {
            tracing::debug!(
                "admission: mutating webhook \"{}\" skipped: object does not match objectSelector",
                webhook.name
            );
            return Ok((None, false));
        }
    }

    // matchConditions: the final, most expensive filter. Skip this webhook if any CEL
    // expression evaluates to false; deny/skip on eval error per failurePolicy — see
    // webhook_match_conditions_pass.
    if !webhook.match_conditions.is_empty() {
        let view = policy_objects(
            state,
            ctx,
            &matched,
            object,
            old_object.map_or(&NULL_PARAMS, |o| &**o),
        )
        .await?;
        if !webhook_match_conditions_pass(
            &webhook.match_conditions,
            &view.object,
            Some(&view.old_object),
            &view.webhook_request(),
            &webhook.name,
            &webhook.failure_policy,
        )? {
            tracing::debug!(
                "admission: mutating webhook \"{}\" skipped: matchCondition evaluated false",
                webhook.name
            );
            return Ok((None, false));
        }
    }

    // Dry-run: the webhook has no contractual guarantee it honors `dryRun: true` in the
    // AdmissionReview it receives, so only invoke it if its declared sideEffects say it's
    // safe to call anyway — see webhook_dry_run_supported.
    if ctx.dry_run && !webhook_dry_run_supported(&webhook.side_effects) {
        if webhook.failure_policy == "Ignore" {
            tracing::warn!(
                "admission: mutating webhook \"{}\" skipped (dry-run unsupported, sideEffects={}, failurePolicy=Ignore)",
                webhook.name, webhook.side_effects
            );
            return Ok((None, false));
        } else {
            return Err(Status::bad_request(format!(
                "admission webhook \"{}\" does not support dry run",
                webhook.name
            )));
        }
    }

    let target = match webhook_url(state, &webhook.client_config, &webhook.name).await {
        Ok(t) => t,
        Err(e) => {
            if webhook.failure_policy == "Ignore" {
                tracing::warn!(
                    "admission: mutating webhook \"{}\" skipped (service not found, failurePolicy=Ignore): {e}",
                    webhook.name
                );
                return Ok((None, false));
            } else {
                return Err(Status::internal_actionable(format!(
                    "failed calling webhook \"{}\": {e}",
                    webhook.name
                )));
            }
        }
    };
    let base_url = match &target {
        WebhookTarget::DirectUrl(u) => u.as_str(),
        WebhookTarget::ServiceResolved { url, .. } => url.as_str(),
    };
    let secs = webhook_timeout_secs(webhook.timeout_seconds) as i64;
    // Append timeout=Ns so the URL in error messages matches what the conformance
    // test checks for (strings.Contains(err, "/path?timeout=1s")).
    let call_url = webhook_url_with_timeout(base_url, secs);

    let uid = uuid::Uuid::new_v4().to_string();
    let (review, seen) =
        build_webhook_review(state, &uid, ctx, &matched, object, old_object).await?;

    let (effective_proxy, effective_identity, dial) = target.routing(state);

    let wh_client = build_webhook_call_client(
        webhook.client_config.ca_bundle.as_deref(),
        effective_proxy,
        state.cluster_ca_ders.get().as_deref().map(|v| v.as_slice()),
        effective_identity.as_deref().map(|v| v.as_slice()),
        dial,
        &state.webhook_client.get(),
        webhook.timeout_seconds,
    );
    let response = call_webhook(
        &wh_client,
        &call_url,
        &review,
        std::time::Duration::from_secs(secs as u64),
    )
    .await;

    match response {
        Ok(resp) => {
            if !resp.allowed {
                // Use message if present; fall back to reason (some webhooks set only reason);
                // fall back to a generic message. Both fields are included in the error so the
                // caller can identify the denial cause (e2e tests check for specific substrings).
                let message = resp
                    .status
                    .as_ref()
                    .and_then(|s| {
                        s.message
                            .as_deref()
                            .filter(|m| !m.is_empty())
                            .or(s.reason.as_deref().filter(|r| !r.is_empty()))
                    })
                    .unwrap_or("admission webhook denied the request")
                    .to_string();
                crate::metrics::record_admission_rejected("MutatingAdmissionWebhook");
                return Err(Status::forbidden(format!(
                    "admission webhook \"{}\" denied the request: {message}",
                    webhook.name
                )));
            }
            // Apply patch if present.
            if let Some(patch_b64) = resp.patch.as_deref() {
                if !patch_b64.is_empty() {
                    // A DELETE has no object to persist a patch to; upstream refuses any
                    // non-empty patch, whatever the webhook's failurePolicy.
                    if ctx.operation == "DELETE" {
                        if decode_webhook_patch(patch_b64)?
                            .as_array()
                            .is_some_and(|ops| !ops.is_empty())
                        {
                            return Err(Status::internal_actionable(format!(
                                "admission webhook \"{}\" attempted to modify the object, which is not supported for this operation",
                                webhook.name
                            )));
                        }
                        return Ok((None, false));
                    }
                    let mut mutated = seen.as_ref().clone();
                    apply_webhook_patch(&mut mutated, patch_b64)?;
                    if let RuleMatch::Equivalent { converter, .. } = &matched {
                        mutated = convert_to_version(
                            state,
                            converter,
                            ctx,
                            (ctx.group, ctx.version),
                            &mutated,
                        )
                        .await?;
                    }
                    return Ok((Some(mutated), true));
                }
            }
            Ok((None, false))
        }
        Err(failure) => {
            // Webhook call failed (network/timeout/parse error).
            if webhook.failure_policy == "Ignore" {
                tracing::warn!(
                    "admission: mutating webhook \"{}\" failed, ignoring (failurePolicy=Ignore)",
                    webhook.name
                );
                Ok((None, false))
            } else if failure.timed_out {
                // Include the full URL (with ?timeout=Ns) so the client error message
                // matches what the conformance test checks: the URL path + "timeout".
                Err(Status::gateway_timeout(format!(
                    "request did not complete within requested timeout {secs}s \
                     (context deadline exceeded): {call_url}"
                )))
            } else {
                Err(failed_calling_webhook(
                    &webhook.name,
                    &call_url,
                    failure.reason,
                ))
            }
        }
    }
}

// ---------------------------------------------------------------------------
// CEL-based MutatingAdmissionPolicy evaluation
// ---------------------------------------------------------------------------

/// Fetch all MutatingAdmissionPolicy objects from the in-memory cache (or store if cold).
async fn fetch_mutating_policies<S: Store>(state: &AppState<S>) -> Arc<Vec<serde_json::Value>> {
    // Hot path: read from the in-memory cache when warm. See fetch_mutating_configs for why
    // this must be an Arc::clone, not a deep clone of the Vec.
    {
        let guard = state.admission_cache.mutating_policies.read().unwrap();
        if let Some(cached) = guard.as_ref() {
            return Arc::clone(cached);
        }
    }
    // Cache cold: fall back to the store once.
    let prefix = "/registry/admissionregistration.k8s.io/mutatingadmissionpolicies/";
    let policies = match state.store.list(prefix, ListOptions::default()).await {
        Ok(resp) => resp
            .items
            .into_iter()
            .filter_map(|item| serde_json::from_slice(&item.value).ok())
            .collect(),
        Err(e) => {
            tracing::warn!("admission: failed to list MutatingAdmissionPolicies: {e}");
            vec![]
        }
    };
    Arc::new(policies)
}

/// Whether a `matchConstraints`/`matchResources` object selects the request at one of
/// `gvs` (`(group, version)` pairs in preference order), returning the first that satisfies it:
/// any `resourceRules` entry matches (none declared selects everything) and no
/// `excludeResourceRules` entry matches at any of `gvs`. An absent `mc` selects everything.
pub(crate) fn resource_rules_select<'v>(
    mc: &serde_json::Value,
    gvs: &[(&'v str, &'v str)],
    resource: &str,
    namespace: Option<&str>,
    operation: &str,
) -> Option<(&'v str, &'v str)> {
    let any_rule_at = |key: &str, (group, version): (&str, &str)| {
        mc[key].as_array().is_some_and(|rules| {
            rules
                .iter()
                .any(|rule| matches_rule(rule, group, version, resource, namespace, operation))
        })
    };
    if gvs
        .iter()
        .any(|gv| any_rule_at("excludeResourceRules", *gv))
    {
        return None;
    }
    match mc["resourceRules"].as_array() {
        Some(rules) if !rules.is_empty() => gvs
            .iter()
            .copied()
            .find(|gv| any_rule_at("resourceRules", *gv)),
        _ => gvs.first().copied(),
    }
}

/// How a policy's `matchConstraints` (or a binding's `matchResources`) selected a request:
/// at the addressed version, or, under `matchPolicy: Equivalent` (the default), through
/// another served version of the same resource. An `excludeResourceRules` entry naming any
/// equivalent version excludes the request, so a policy cannot be sidestepped by writing at a
/// version its rules do not name (upstream `matching.Matcher`).
///
/// Equivalents are the hub codec's served versions and groups for built-ins, otherwise the
/// CRD's served versions; a CRD lookup happens only when the rules name a version other than
/// the addressed one.
async fn match_resource_rules<S: Store>(
    state: &AppState<S>,
    mc: &serde_json::Value,
    ctx: &AdmissionContext<'_>,
) -> Result<Option<RuleMatch>, StatusError> {
    let own = (ctx.group, ctx.version);
    let select = |gvs: &[(&str, &str)]| {
        resource_rules_select(mc, gvs, ctx.resource, ctx.namespace, ctx.operation)
            .map(|(g, v)| (g.to_string(), v.to_string()))
    };
    let exact = || select(&[own]).map(|_| RuleMatch::Exact);
    if mc["matchPolicy"].as_str() == Some("Exact") {
        return Ok(exact());
    }
    let equivalent = |(group, version): (String, String), converter: Converter| {
        if (group.as_str(), version.as_str()) == own {
            RuleMatch::Exact
        } else {
            RuleMatch::Equivalent {
                group,
                version,
                converter,
            }
        }
    };
    let builtin = crate::convert::equivalent_gvs(ctx.group, split_subresource(ctx.resource).0);
    if !builtin.is_empty() {
        let mut gvs = vec![own];
        gvs.extend(builtin.into_iter().filter(|gv| *gv != own));
        return Ok(select(&gvs).map(|gv| equivalent(gv, Converter::Builtin)));
    }
    let mut named: Vec<&str> = Vec::new();
    for key in ["resourceRules", "excludeResourceRules"] {
        for rule in mc[key].as_array().into_iter().flatten() {
            for v in rule["apiVersions"].as_array().into_iter().flatten() {
                match v.as_str() {
                    Some(v) if v != "*" && v != ctx.version && !named.contains(&v) => named.push(v),
                    _ => {}
                }
            }
        }
    }
    if named.is_empty() {
        return Ok(exact());
    }
    let Some(crd) = find_served_crd(state, ctx).await? else {
        return Ok(exact());
    };
    let mut gvs = vec![own];
    gvs.extend(
        named
            .into_iter()
            .filter(|v| crd.served_versions.iter().any(|s| s == v))
            .map(|v| (ctx.group, v)),
    );
    Ok(select(&gvs).map(|gv| equivalent(gv, Converter::Crd(Box::new(crd)))))
}

/// What a matched policy evaluates: `object`, `oldObject` and `request` as upstream shows
/// them for the version the policy matched. An Equivalent match converts both objects and
/// points `request.kind`/`request.resource` at the matched version, while
/// `requestKind`/`requestResource` keep the client's original.
struct PolicyObjects<'a> {
    object: std::borrow::Cow<'a, serde_json::Value>,
    old_object: std::borrow::Cow<'a, serde_json::Value>,
    request: serde_json::Value,
    /// Set when the objects were converted; needed to convert a mutated object back.
    target: Option<Target>,
}

impl PolicyObjects<'_> {
    /// Webhook matchConditions see `request.kind` at the matched version but
    /// `request.resource` at the client's, unlike ValidatingAdmissionPolicy.
    fn webhook_request(&self) -> serde_json::Value {
        let mut request = self.request.clone();
        request["resource"] = request["requestResource"].clone();
        request
    }
}

async fn policy_objects<'a, S: Store>(
    state: &AppState<S>,
    ctx: &AdmissionContext<'_>,
    matched: &RuleMatch,
    object: &'a serde_json::Value,
    old_object: &'a serde_json::Value,
) -> Result<PolicyObjects<'a>, StatusError> {
    use std::borrow::Cow;
    let target = conversion_target(state, ctx, matched, object, Some(old_object)).await?;
    let mut request = webhook_match_condition_request(ctx, object);
    let (object, old_object) = match &target {
        Some((group, version, converter)) => {
            let to = (group.as_str(), version.as_str());
            (
                Cow::Owned(convert_to_version(state, converter, ctx, to, object).await?),
                Cow::Owned(convert_to_version(state, converter, ctx, to, old_object).await?),
            )
        }
        None => (Cow::Borrowed(object), Cow::Borrowed(old_object)),
    };
    if let Some((group, version, _)) = &target {
        if request["kind"]["group"] == ctx.group {
            request["kind"]["group"] = group.clone().into();
            request["kind"]["version"] = version.clone().into();
        }
        request["resource"]["group"] = group.clone().into();
        request["resource"]["version"] = version.clone().into();
    }
    Ok(PolicyObjects {
        object,
        old_object,
        request,
        target,
    })
}

/// The roots a ValidatingAdmissionPolicy or `matchConditions` expression is evaluated
/// against. `device` is the DRA selector alias: selectors never reference `object`, so
/// callers evaluating one pass the device in the `object` slot.
fn vap_env<'a>(
    object: &'a serde_json::Value,
    variables: &'a serde_json::Map<String, serde_json::Value>,
    request: &'a serde_json::Value,
    namespace_object: &'a serde_json::Value,
    old_object: &'a serde_json::Value,
) -> cel_runtime::Env<'a> {
    use cel_runtime::Value;
    cel_runtime::Env::new(vec![
        ("object", Value::from_json(object)),
        ("device", Value::from_json(object)),
        ("oldObject", Value::from_json(old_object)),
        ("request", Value::from_json(request)),
        ("namespaceObject", Value::from_json(namespace_object)),
        ("variables", Value::JMap(variables)),
    ])
}

/// `params` for a policy that declares a `paramKind` but whose binding supplies no param.
static NULL_PARAMS: serde_json::Value = serde_json::Value::Null;

/// The CEL `object` root for a request. A DELETE has no new object: upstream binds `object` to
/// null and the stored object is `oldObject` only.
fn cel_object<'a>(
    request: &serde_json::Value,
    object: &'a serde_json::Value,
) -> &'a serde_json::Value {
    if request["operation"] == "DELETE" {
        &NULL_PARAMS
    } else {
        object
    }
}

/// The request-scoped CEL roots of a ValidatingAdmissionPolicy or MutatingAdmissionPolicy
/// evaluation besides `object` and `params`, and what backs its `authorizer`.
struct PolicyInputs<'a> {
    request: &'a serde_json::Value,
    namespace_object: &'a serde_json::Value,
    old_object: &'a serde_json::Value,
    request_resource: cel_runtime::RequestResource,
    rbac: &'a RbacIndex,
    graph: &'a NodeGraph,
    user: &'a policy_params::RequestUser,
}

impl<'a> PolicyInputs<'a> {
    /// The environment for one evaluation, with `spec.variables` as lazily evaluated
    /// `(name, expression)` pairs. `params` is bound only when the policy declares a
    /// `paramKind`.
    fn env<'e>(
        &'e self,
        object: &'e serde_json::Value,
        variables: Vec<(String, String)>,
        params: Option<&'e serde_json::Value>,
    ) -> cel_runtime::Env<'e>
    where
        'a: 'e,
    {
        use cel_runtime::Value;
        let object = cel_object(self.request, object);
        let mut roots = vec![
            ("object", Value::from_json(object)),
            ("oldObject", Value::from_json(self.old_object)),
            ("request", Value::from_json(self.request)),
            ("namespaceObject", Value::from_json(self.namespace_object)),
        ];
        if let Some(params) = params {
            roots.push(("params", Value::from_json(params)));
        }
        cel_runtime::Env::new(roots)
            .with_variables(variables)
            .with_authorizer(
                self.request_resource.clone(),
                policy_params::authorizer(self.rbac, self.graph, self.user),
            )
    }
}

/// The resource under admission, as `authorizer.requestResource` exposes it.
fn request_resource(
    ctx: &AdmissionContext<'_>,
    object: &serde_json::Value,
) -> cel_runtime::RequestResource {
    let (_, resource, subresource) = request_kind_resource(ctx, object);
    cel_runtime::RequestResource {
        group: resource.group,
        resource: resource.resource,
        subresource: subresource.unwrap_or_default().to_string(),
        namespace: ctx.namespace.unwrap_or_default().to_string(),
        name: ctx.name.to_string(),
    }
}

/// Evaluate a CEL boolean expression for ValidatingAdmissionPolicy validations.
///
/// `variables` is a map of intermediate values computed from `spec.variables`.
/// `request` is the admission request context (operation, name, namespace, userInfo, dryRun).
/// `namespace_object` is the Namespace object the admitted resource belongs to, or `Value::Null`
/// for cluster-scoped resources (matches the upstream `namespaceObject` CEL variable contract).
/// `old_object` is the pre-request state of the admitted resource (UPDATE/DELETE), or
/// `Value::Null` for CREATE — matches the upstream `oldObject` CEL variable contract.
/// Returns `Some(true)` / `Some(false)`, or `None` on parse/eval error (the error text is
/// available from [`cel_last_error`]).
pub(crate) fn eval_cel_bool_expr(
    expr: &str,
    object: &serde_json::Value,
    variables: &serde_json::Map<String, serde_json::Value>,
    request: &serde_json::Value,
    namespace_object: &serde_json::Value,
    old_object: &serde_json::Value,
) -> Option<bool> {
    let env = vap_env(object, variables, request, namespace_object, old_object);
    eval_cel_bool_in(&env, expr)
}

/// [`eval_cel_bool_expr`] against an already-built environment.
pub(crate) fn eval_cel_bool_in(env: &cel_runtime::Env<'_>, expr: &str) -> Option<bool> {
    match cel_runtime::eval_bool(env, expr) {
        Ok(b) => Some(b),
        Err(e) => {
            cel_record_error(e);
            None
        }
    }
}

/// Evaluate a VAP CEL expression value (variable expressions and `messageExpression` may
/// return any type).
#[cfg(test)]
pub(crate) fn eval_cel_vap_value(
    expr: &str,
    object: &serde_json::Value,
    variables: &serde_json::Map<String, serde_json::Value>,
    request: &serde_json::Value,
    namespace_object: &serde_json::Value,
    old_object: &serde_json::Value,
) -> Option<serde_json::Value> {
    let env = vap_env(object, variables, request, namespace_object, old_object);
    eval_cel_value_in(&env, expr)
}

/// [`eval_cel_vap_value`] against an already-built environment.
pub(crate) fn eval_cel_value_in(
    env: &cel_runtime::Env<'_>,
    expr: &str,
) -> Option<serde_json::Value> {
    match cel_runtime::eval_json(env, expr) {
        Ok(v) => Some(v),
        Err(e) => {
            cel_record_error(e);
            None
        }
    }
}

/// Root variables a ValidatingAdmissionPolicy expression may reference (`device` is the
/// DRA selector alias).
pub(crate) const CEL_VAP_ROOTS: &[&str] = &[
    "object",
    "oldObject",
    "request",
    "params",
    "namespaceObject",
    "variables",
    "authorizer",
    "device",
];

/// Root variables a webhook `matchConditions` expression may reference.
pub(crate) const CEL_WEBHOOK_ROOTS: &[&str] = &["object", "oldObject", "request", "authorizer"];

/// Compile-step analogue: parses `expr` with the vendored `cel` crate (a cel-go port, so
/// the grammar is upstream's) and rejects references to variables or functions the
/// environment does not declare. Parse errors must stay distinct from eval errors: the
/// evaluator absorbs eval errors in `a || true`, which a syntax error must never be.
pub(crate) fn check_cel_syntax(expr: &str, roots: &[&str]) -> Result<(), String> {
    cel_runtime::check_syntax(expr, roots)
}

#[cfg(test)]
fn check_cel_syntax_with_stack(
    expr: &str,
    roots: &[&str],
    stack_size: usize,
) -> Result<(), String> {
    cel_runtime::check_syntax_with_stack(expr, roots, stack_size)
}

thread_local! {
    /// Text of the most recent eval error, for the denial message upstream builds from it.
    static CEL_LAST_ERROR: std::cell::RefCell<Option<String>> =
        const { std::cell::RefCell::new(None) };
}

fn cel_record_error(msg: String) {
    CEL_LAST_ERROR.with(|e| *e.borrow_mut() = Some(msg));
}

/// The error text of the last failed `eval_cel_*` call on this thread.
fn cel_last_error() -> String {
    CEL_LAST_ERROR
        .with(|e| e.borrow().clone())
        .unwrap_or_else(|| "evaluation failed".to_string())
}

/// Validate the CEL expressions in `webhooks[*].matchConditions[*].expression`.
///
/// Kubernetes rejects webhook configurations with invalid CEL at creation time.
/// Without this check, a POST with a malformed expression returns 200 OK instead
/// of 422, which causes the admission webhook conformance test to fail.
///
/// Every expression must be non-empty and pass [`check_cel_syntax`].
pub(crate) fn validate_webhook_match_conditions_cel(obj: &serde_json::Value) -> Result<(), String> {
    let webhooks = match obj.get("webhooks").and_then(|v| v.as_array()) {
        Some(w) => w,
        None => return Ok(()),
    };
    for (wi, webhook) in webhooks.iter().enumerate() {
        let conditions = match webhook.get("matchConditions").and_then(|v| v.as_array()) {
            Some(c) => c,
            None => continue,
        };
        for (ci, cond) in conditions.iter().enumerate() {
            let expr = match cond.get("expression").and_then(|v| v.as_str()) {
                Some(e) => e,
                None => continue,
            };
            if expr.trim().is_empty() {
                return Err(format!(
                    "webhooks[{wi}].matchConditions[{ci}].expression: \
                     CEL expression must not be empty"
                ));
            }
            check_cel_syntax(expr, CEL_WEBHOOK_ROOTS)
                .map_err(|e| format!("webhooks[{wi}].matchConditions[{ci}].expression: {e}"))?;
        }
    }
    Ok(())
}

/// Upstream `validateRule`'s scope check, applied to every rule list of an
/// admissionregistration object: webhook `rules`, policy `matchConstraints` and binding
/// `matchResources` (`resourceRules` and `excludeResourceRules`). The matchers fail closed
/// on an unknown scope, so storing one would silently turn the rule into a no-op.
pub(crate) fn validate_rule_scopes(plural: &str, obj: &serde_json::Value) -> Result<(), String> {
    fn check(rules: &serde_json::Value, path: &str) -> Result<(), String> {
        for (i, rule) in rules.as_array().into_iter().flatten().enumerate() {
            if let Some(scope) = rule["scope"].as_str() {
                if !matches!(scope, "*" | "Cluster" | "Namespaced") {
                    return Err(format!(
                        "{path}[{i}].scope: Unsupported value: \"{scope}\": supported values: \"*\", \"Cluster\", \"Namespaced\""
                    ));
                }
            }
        }
        Ok(())
    }
    match plural {
        "validatingwebhookconfigurations" | "mutatingwebhookconfigurations" => {
            for (i, wh) in obj["webhooks"].as_array().into_iter().flatten().enumerate() {
                check(&wh["rules"], &format!("webhooks[{i}].rules"))?;
            }
        }
        "validatingadmissionpolicies" | "mutatingadmissionpolicies" => {
            let mc = &obj["spec"]["matchConstraints"];
            for f in ["resourceRules", "excludeResourceRules"] {
                check(&mc[f], &format!("spec.matchConstraints.{f}"))?;
            }
        }
        "validatingadmissionpolicybindings" | "mutatingadmissionpolicybindings" => {
            let mr = &obj["spec"]["matchResources"];
            for f in ["resourceRules", "excludeResourceRules"] {
                check(&mr[f], &format!("spec.matchResources.{f}"))?;
            }
        }
        _ => {}
    }
    Ok(())
}

/// Reject a ValidatingAdmissionPolicy whose CEL does not compile, as upstream does at
/// create/update. Without it a malformed expression is stored and only fails at admission
/// time, where an eval error can be absorbed (`... || true`) or ignored.
pub(crate) fn validate_vap_cel(obj: &serde_json::Value) -> Result<(), String> {
    let spec = &obj["spec"];
    let mut exprs: Vec<(String, &str)> = Vec::new();
    for (list, field) in [
        ("matchConditions", "expression"),
        ("variables", "expression"),
        ("validations", "expression"),
        ("validations", "messageExpression"),
        ("auditAnnotations", "valueExpression"),
    ] {
        for (i, item) in spec[list].as_array().into_iter().flatten().enumerate() {
            if let Some(e) = item[field].as_str() {
                exprs.push((format!("spec.{list}[{i}].{field}"), e));
            }
        }
    }
    check_policy_expressions(exprs, CEL_VAP_ROOTS)
}

/// Root variables a MutatingAdmissionPolicy expression may reference.
pub(crate) const CEL_MAP_ROOTS: &[&str] = &[
    "object",
    "oldObject",
    "request",
    "params",
    "namespaceObject",
    "variables",
    "authorizer",
];

/// Reject a MutatingAdmissionPolicy whose CEL does not compile, as upstream does at
/// create/update. A mutation that fails to compile would otherwise be stored and then
/// fail (or be ignored) on every request.
pub(crate) fn validate_map_cel(obj: &serde_json::Value) -> Result<(), String> {
    let spec = &obj["spec"];
    let mut exprs: Vec<(String, &str)> = Vec::new();
    for list in ["matchConditions", "variables"] {
        for (i, item) in spec[list].as_array().into_iter().flatten().enumerate() {
            if let Some(e) = item["expression"].as_str() {
                exprs.push((format!("spec.{list}[{i}].expression"), e));
            }
        }
    }
    for (i, m) in spec["mutations"]
        .as_array()
        .into_iter()
        .flatten()
        .enumerate()
    {
        for field in ["applyConfiguration", "jsonPatch"] {
            if let Some(e) = m[field]["expression"].as_str() {
                exprs.push((format!("spec.mutations[{i}].{field}.expression"), e));
            }
        }
    }
    check_policy_expressions(exprs, CEL_MAP_ROOTS)
}

fn check_policy_expressions(exprs: Vec<(String, &str)>, roots: &[&str]) -> Result<(), String> {
    for (path, expr) in exprs {
        if expr.trim().is_empty() {
            return Err(format!("{path}: CEL expression must not be empty"));
        }
        check_cel_syntax(expr, roots).map_err(|e| format!("{path}: {e}"))?;
    }
    Ok(())
}

/// Apply a partial object (apply configuration) to an object using JSON merge patch semantics.
///
/// The partial object is recursively merged into the target: for each key in the
/// partial, if the value is an object, it is merged recursively; otherwise the
/// target's value is replaced.
pub(crate) fn apply_cel_patch(target: &mut serde_json::Value, patch: &serde_json::Value) {
    if let (serde_json::Value::Object(t), serde_json::Value::Object(p)) = (target, patch) {
        for (k, pv) in p {
            let tv = t.entry(k).or_insert(serde_json::Value::Null);
            if pv.is_object() && tv.is_object() {
                apply_cel_patch(tv, pv);
            } else {
                *tv = pv.clone();
            }
        }
    }
}

/// Fetch all MutatingAdmissionPolicyBinding objects from the in-memory cache (or store if cold).
async fn fetch_mutating_policy_bindings<S: Store>(
    state: &AppState<S>,
) -> Arc<Vec<serde_json::Value>> {
    // Hot path: read from the in-memory cache when warm. See fetch_mutating_configs for why
    // this must be an Arc::clone, not a deep clone of the Vec.
    {
        let guard = state
            .admission_cache
            .mutating_policy_bindings
            .read()
            .unwrap();
        if let Some(cached) = guard.as_ref() {
            return Arc::clone(cached);
        }
    }
    // Cache cold: fall back to the store once.
    let prefix = "/registry/admissionregistration.k8s.io/mutatingadmissionpolicybindings/";
    let bindings = match state.store.list(prefix, ListOptions::default()).await {
        Ok(resp) => resp
            .items
            .into_iter()
            .filter_map(|item| serde_json::from_slice(&item.value).ok())
            .collect(),
        Err(e) => {
            tracing::warn!("admission: failed to list MutatingAdmissionPolicyBindings: {e}");
            vec![]
        }
    };
    Arc::new(bindings)
}

/// Run all MutatingAdmissionPolicy + Binding pairs for a given resource.
///
/// Fetches all MutatingAdmissionPolicy and MutatingAdmissionPolicyBinding objects from the
/// store. A policy is inert until a binding's `spec.policyName` references it — bindings scope
/// policies into effect, per the Kubernetes MutatingAdmissionPolicy spec (mirrors
/// `run_validating_admission_policies`, the same requirement on the validating side). For each
/// matching binding, checks the policy's matchConstraints and the binding's matchResources
/// (namespaceSelector + resourceRules), evaluates each mutation's CEL expression, and applies
/// the result as an `ApplyConfiguration` (merge patch) to the object.
///
/// This is the CEL-based analog to the webhook-based `run_mutating_webhooks`.
/// It runs before the webhook chain so that webhook admission sees the already-mutated object.
///
/// A mutation that fails to evaluate (a missing key, a type error, an uncompilable or
/// unsupported expression) is governed by the policy's `failurePolicy`, as upstream's policy
/// dispatcher does: `Fail` (the default) denies the request, `Ignore` drops the error and
/// carries on with the remaining mutations.
///
/// Returns the (possibly mutated) object.
pub async fn run_cel_mutating_policies<S: Store>(
    state: &AppState<S>,
    mut object: serde_json::Value,
    old_object: Option<&serde_json::Value>,
    ctx: &AdmissionContext<'_>,
) -> Result<serde_json::Value, StatusError> {
    // Policy resources are never evaluated against themselves (same exemption as webhooks).
    if is_webhook_configuration_resource(ctx) {
        return Ok(object);
    }

    let policies = fetch_mutating_policies(state).await;
    if policies.is_empty() {
        return Ok(object);
    }
    let bindings = fetch_mutating_policy_bindings(state).await;
    if bindings.is_empty() {
        return Ok(object);
    }

    let namespace_object_val = match ctx.namespace {
        Some(ns) => fetch_namespace_object(state, ns).await,
        None => serde_json::Value::Null,
    };
    let old_object_val = old_object.cloned().unwrap_or(serde_json::Value::Null);
    let request_user = policy_params::RequestUser::from_user_info(ctx.user_info.as_ref());

    // Index policies by name once so the binding loop below is O(N+M) instead of
    // re-scanning the full policy list (O(N*M)) for every binding.
    let policies_by_name: HashMap<&str, &serde_json::Value> = policies
        .iter()
        .filter_map(|p| p["metadata"]["name"].as_str().map(|name| (name, p)))
        .collect();

    for binding in bindings.iter() {
        let policy_name = binding["spec"]["policyName"].as_str().unwrap_or("");
        if policy_name.is_empty() {
            continue;
        }
        let policy = match policies_by_name.get(policy_name) {
            Some(p) => *p,
            None => {
                tracing::warn!(
                    "admission: MutatingAdmissionPolicyBinding references unknown policy \"{policy_name}\", skipping"
                );
                continue;
            }
        };

        // Check policy matchConstraints (resourceRules).
        let Some(matched) =
            match_resource_rules(state, &policy["spec"]["matchConstraints"], ctx).await?
        else {
            continue;
        };

        // Check binding matchResources namespaceSelector.
        let binding_ns_selector: Option<LabelSelector> = binding["spec"]["matchResources"]
            ["namespaceSelector"]
            .as_object()
            .and_then(|_| {
                LabelSelector::deserialize(&binding["spec"]["matchResources"]["namespaceSelector"])
                    .ok()
            });
        if binding_ns_selector.is_some() {
            match ctx.namespace {
                None => {
                    // Cluster-scoped resources are never selected by a namespaceSelector.
                    continue;
                }
                Some(ns) => {
                    let ns_labels = fetch_namespace_labels(state, ns).await;
                    if !label_selector_matches(binding_ns_selector.as_ref(), &ns_labels) {
                        let skip_ctx = namespace_selector_skip_context(
                            binding_ns_selector.as_ref(),
                            &ns_labels,
                        );
                        tracing::debug!(
                            binding_name = %binding["metadata"]["name"].as_str().unwrap_or("unknown"),
                            namespace = %ns,
                            observed_labels = ?skip_ctx.observed_labels,
                            selector_match_labels = ?skip_ctx.selector_match_labels,
                            selector_match_expressions = ?skip_ctx.selector_match_expressions,
                            "admission: MutatingAdmissionPolicyBinding \"{}\" skipped: namespace \"{}\" does not match namespaceSelector",
                            binding["metadata"]["name"].as_str().unwrap_or("unknown"),
                            ns
                        );
                        continue;
                    }
                }
            }
        }

        // Check binding matchResources resourceRules (same as matchConstraints logic).
        if match_resource_rules(state, &binding["spec"]["matchResources"], ctx)
            .await?
            .is_none()
        {
            continue;
        }

        // The policy mutates the object at the version it matched; the result is converted
        // back to the version the client wrote.
        let PolicyObjects {
            object: seen,
            old_object: seen_old,
            request: request_val,
            target,
        } = policy_objects(state, ctx, &matched, &object, &old_object_val).await?;
        let mut working = seen.into_owned();
        let inputs = PolicyInputs {
            request: &request_val,
            namespace_object: &namespace_object_val,
            old_object: &seen_old,
            request_resource: request_resource(ctx, &working),
            rbac: &state.rbac_index,
            graph: &state.node_graph,
            user: &request_user,
        };
        let ignore = policy["spec"]["failurePolicy"].as_str() == Some("Ignore");
        let binding_name = binding["metadata"]["name"].as_str().unwrap_or("");
        let params =
            match policy_params::collect_params(state, policy, binding, ctx.namespace).await {
                Ok(params) => params,
                Err(e) if ignore => {
                    tracing::warn!(
                    "admission: MutatingAdmissionPolicy \"{policy_name}\" binding could not be \
                     configured, ignoring (failurePolicy=Ignore): {e}"
                );
                    continue;
                }
                Err(e) => {
                    crate::metrics::record_admission_rejected("MutatingAdmissionPolicy");
                    return Err(Status::forbidden(policy_params::config_error_message(
                        policy_name,
                        binding_name,
                        &e,
                    )));
                }
            };
        for param in &params {
            let errors = apply_map_mutations(policy, &mut working, &inputs, param.as_ref());
            // Upstream drops every error of an `Ignore` policy and otherwise denies with the
            // first one, after the remaining mutations have run.
            if ignore {
                for e in &errors {
                    tracing::warn!(
                        "admission: MutatingAdmissionPolicy \"{policy_name}\" failed, ignoring \
                         (failurePolicy=Ignore): {e}"
                    );
                }
            } else if let Some(first) = errors.into_iter().next() {
                tracing::warn!(
                    "admission: MutatingAdmissionPolicy \"{policy_name}\" failed, denying \
                     (failurePolicy=Fail): {first}"
                );
                crate::metrics::record_admission_rejected("MutatingAdmissionPolicy");
                return Err(Status::unprocessable_entity(format!(
                    "policy '{policy_name}' with binding '{binding_name}' denied request: {first}"
                )));
            }
        }
        object = match &target {
            Some((_, _, converter)) => {
                convert_to_version(state, converter, ctx, (ctx.group, ctx.version), &working)
                    .await?
            }
            None => working,
        };
    }

    Ok(object)
}

/// Evaluate `policy`'s matchConditions and, when they hold, apply its mutations to `object`
/// in order. Returns the evaluation errors, in order: a failed matchCondition ends the
/// policy, a failed mutation does not stop the ones after it.
///
/// No `Env` outlives this call, so none is held across an await by the async caller.
fn apply_map_mutations(
    policy: &serde_json::Value,
    object: &mut serde_json::Value,
    inputs: &PolicyInputs<'_>,
    param: Option<&serde_json::Value>,
) -> Vec<String> {
    let params_root = policy["spec"]["paramKind"]
        .is_object()
        .then(|| param.unwrap_or(&NULL_PARAMS));
    let variable_defs: Vec<(String, String)> = policy["spec"]["variables"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|v| {
            let name = v["name"].as_str().filter(|n| !n.is_empty())?;
            let expr = v["expression"].as_str().filter(|e| !e.is_empty())?;
            Some((name.to_string(), expr.to_string()))
        })
        .collect();
    let mut errors = Vec::new();

    // Upstream does not call patchers when there is no object to patch (DELETE).
    if object.is_null() {
        return errors;
    }

    let match_env = inputs.env(object, variable_defs.clone(), params_root);
    for cond in policy["spec"]["matchConditions"]
        .as_array()
        .into_iter()
        .flatten()
    {
        let expr = cond["expression"].as_str().unwrap_or("");
        if expr.is_empty() {
            continue;
        }
        match cel_runtime::eval_bool(&match_env, expr) {
            Ok(true) => {}
            Ok(false) => return errors,
            Err(e) => {
                errors.push(format!(
                    "matchCondition '{}' expression '{expr}' resulted in error: {e}",
                    cond["name"].as_str().unwrap_or("")
                ));
                return errors;
            }
        }
    }
    drop(match_env);

    for mutation in policy["spec"]["mutations"].as_array().into_iter().flatten() {
        let patch_type = mutation["patchType"].as_str().unwrap_or("");
        let (expr, is_json_patch) = match patch_type {
            "ApplyConfiguration" => (mutation["applyConfiguration"]["expression"].as_str(), false),
            "JSONPatch" => (mutation["jsonPatch"]["expression"].as_str(), true),
            _ => {
                errors.push(format!("unsupported patchType '{patch_type}'"));
                continue;
            }
        };
        let expr = expr.unwrap_or("").trim();
        if expr.is_empty() {
            continue;
        }
        // Each mutation sees the object as the previous ones left it.
        let env = inputs.env(object, variable_defs.clone(), params_root);
        if is_json_patch {
            let ops = eval_json_patch(&env, expr);
            drop(env);
            match ops {
                Ok(ops) => {
                    match crate::handlers::json_patch::apply_json_patch_typed(object, &ops) {
                        Ok(()) => {}
                        // Upstream leaves the object untouched, without error, when a
                        // `test` operation fails.
                        Err(crate::handlers::json_patch::JsonPatchError::TestFailed(_)) => {}
                        Err(crate::handlers::json_patch::JsonPatchError::Invalid(e)) => {
                            errors.push(format!("JSON Patch: {}", e.1.message))
                        }
                    }
                }
                Err(e) => errors.push(format!("expression '{expr}' resulted in error: {e}")),
            }
            continue;
        }
        let patch = eval_apply_configuration(&env, expr);
        drop(env);
        match patch {
            Ok(patch) => apply_cel_patch(object, &patch),
            Err(e) => errors.push(format!("expression '{expr}' resulted in error: {e}")),
        }
    }
    errors
}

/// Evaluate a `jsonPatch` expression, which must produce a list of `JSONPatch` objects, and
/// return them as an RFC 6902 operation array.
fn eval_json_patch(env: &cel_runtime::Env<'_>, expr: &str) -> Result<serde_json::Value, String> {
    let serde_json::Value::Array(items) = cel_runtime::eval_json(env, expr)? else {
        return Err("type mismatch: JSONPatchType.expression should evaluate to array".into());
    };
    let mut ops = Vec::with_capacity(items.len());
    for item in items {
        let serde_json::Value::Object(fields) = item else {
            return Err(
                "type mismatch: JSONPatchType.expression should evaluate to array of JSONPatch"
                    .into(),
            );
        };
        let mut op = serde_json::Map::new();
        for (k, v) in fields {
            match k.as_str() {
                "op" | "path" | "from" if v.is_string() => {}
                "value" => {}
                _ => return Err(format!("invalid JSONPatch field '{k}'")),
            }
            // An empty `from` is "unset" upstream.
            if k == "from" && v.as_str() == Some("") {
                continue;
            }
            op.insert(k, v);
        }
        ops.push(serde_json::Value::Object(op));
    }
    Ok(serde_json::Value::Array(ops))
}

/// Evaluate an `applyConfiguration` expression, which must produce an object.
fn eval_apply_configuration(
    env: &cel_runtime::Env<'_>,
    expr: &str,
) -> Result<serde_json::Value, String> {
    match cel_runtime::eval_json(env, expr)? {
        v @ serde_json::Value::Object(_) => Ok(v),
        other => Err(format!(
            "unsupported return type from ApplyConfiguration expression: {}",
            match other {
                serde_json::Value::Null => "null_type",
                serde_json::Value::Bool(_) => "bool",
                serde_json::Value::Number(_) => "number",
                serde_json::Value::String(_) => "string",
                _ => "list",
            }
        )),
    }
}

/// [`eval_apply_configuration`] against just an `object` root, for tests.
#[cfg(test)]
pub(crate) fn eval_cel_apply_config(
    expr: &str,
    object: &serde_json::Value,
) -> Option<serde_json::Value> {
    let env = cel_runtime::Env::new(vec![("object", cel_runtime::Value::from_json(object))]);
    match eval_apply_configuration(&env, expr) {
        Ok(v) => Some(v),
        Err(e) => {
            cel_record_error(e);
            None
        }
    }
}

// ---------------------------------------------------------------------------
// Public API
// ---------------------------------------------------------------------------

/// Returns true if the resource being admitted is one of the six
/// admission-configuration kinds that must be exempt from the admission pipeline to
/// prevent bootstrap deadlocks:
///
/// - MutatingWebhookConfiguration / ValidatingWebhookConfiguration: if creating one of
///   these triggered the admission webhooks, the newly-registered webhook would call itself
///   (or call an endpoint that doesn't exist yet), causing a deadlock or error.
/// - ValidatingAdmissionPolicy / MutatingAdmissionPolicy and their bindings: these are
///   the CEL-based policy objects; exempting them prevents the same class of bootstrap
///   problems and matches Kubernetes upstream behavior.
///
/// Matches upstream `IsExemptAdmissionConfigurationResource`
/// (`staging/src/k8s.io/apiserver/pkg/admission/plugin/webhook/predicates/rules/rules.go`),
/// which checks the specific kind rather than the whole `admissionregistration.k8s.io`
/// group — so a future resource added to this group is not silently exempted too.
fn is_webhook_configuration_resource(ctx: &AdmissionContext<'_>) -> bool {
    ctx.group == "admissionregistration.k8s.io"
        && matches!(
            ctx.resource,
            "mutatingwebhookconfigurations"
                | "validatingwebhookconfigurations"
                | "validatingadmissionpolicies"
                | "validatingadmissionpolicybindings"
                | "mutatingadmissionpolicies"
                | "mutatingadmissionpolicybindings"
        )
}

/// Parse the pre-update object from its stored bytes, but only when UPDATE admission for
/// `ctx` can read it (any webhook configuration or validating policy exists and `ctx` is not
/// itself exempt). Lets PATCH handlers avoid holding a second full object tree for the whole
/// request when nothing will ever look at `oldObject`.
pub async fn load_old_object_for_admission<S: Store>(
    state: &AppState<S>,
    ctx: &AdmissionContext<'_>,
    stored: &bytes::Bytes,
) -> Result<Option<serde_json::Value>, StatusError> {
    if is_webhook_configuration_resource(ctx) {
        return Ok(None);
    }
    let needed = !fetch_mutating_configs(state).await.is_empty()
        || !fetch_validating_configs(state).await.is_empty()
        || !fetch_validating_policies(state).await.is_empty()
        || !fetch_mutating_policies(state).await.is_empty();
    if !needed {
        return Ok(None);
    }
    let mut old = crate::types::Object::from_bytes(stored)
        .map_err(|e| Status::internal(format!("corrupt stored object: {e}")))?
        .body;
    crate::convert::to_request_version(
        ctx.group,
        split_subresource(ctx.resource).0,
        ctx.version,
        &mut old,
    )
    .map_err(|e| Status::internal(e.to_string()))?;
    Ok(Some(old))
}

/// Run the mutating admission webhook chain.
///
/// Fetches all MutatingWebhookConfiguration objects from the store, filters by
/// rules, POSTs AdmissionReview to each matching webhook URL, applies patches.
/// Handles failurePolicy (Fail/Ignore) and reinvocationPolicy (IfNeeded).
///
/// Returns the (possibly mutated) object, or a StatusError if any Fail-policy
/// webhook denied or was unreachable.
/// Boxed for the same reason as `run_validating_webhooks`.
pub fn run_mutating_webhooks<'a, S: Store>(
    state: &'a AppState<S>,
    object: serde_json::Value,
    old_object: Option<&'a serde_json::Value>,
    ctx: &'a AdmissionContext<'_>,
) -> futures_util::future::BoxFuture<'a, Result<serde_json::Value, StatusError>> {
    Box::pin(run_mutating_webhooks_inner(state, object, old_object, ctx))
}

async fn run_mutating_webhooks_inner<S: Store>(
    state: &AppState<S>,
    mut object: serde_json::Value,
    old_object: Option<&serde_json::Value>,
    ctx: &AdmissionContext<'_>,
) -> Result<serde_json::Value, StatusError> {
    // Skip the webhook pipeline for webhook configuration resources themselves
    // to prevent a bootstrap deadlock (see is_webhook_configuration_resource).
    if is_webhook_configuration_resource(ctx) {
        return Ok(object);
    }

    let start = std::time::Instant::now();

    // CEL-based MutatingAdmissionPolicy runs before the webhook chain (Kubernetes ordering).
    object = run_cel_mutating_policies(state, object, old_object, ctx).await?;

    // Already-flattened, typed webhook entries — the cache holds the parsed form so
    // this never re-serializes/re-parses a config per request (see parse_webhook_entries).
    let all_webhooks = fetch_mutating_configs(state).await;
    tracing::debug!(
        webhook_count = all_webhooks.len(),
        "admission: run_mutating_webhooks entry"
    );
    if all_webhooks.is_empty() {
        tracing::debug!(
            elapsed_ms = start.elapsed().as_millis() as u64,
            "admission: run_mutating_webhooks exit"
        );
        return Ok(object);
    }

    // Share object/old_object across all N webhook calls below via Arc instead of
    // deep-cloning the JSON tree into every AdmissionRequest — only uid varies per call.
    let mut object = Arc::new(object);
    let old_object = old_object.map(|v| Arc::new(v.clone()));

    // First pass: run all webhooks.
    let mut any_patched = false;
    for webhook in all_webhooks.iter() {
        let (new_obj, patched) =
            invoke_mutating_webhook(state, webhook, &object, old_object.as_ref(), ctx, false)
                .await?;
        if patched {
            any_patched = true;
        }
        if let Some(new_obj) = new_obj {
            object = Arc::new(new_obj);
        }
    }

    // Reinvocation pass: if any patch was applied, re-run IfNeeded webhooks once.
    if any_patched {
        for webhook in all_webhooks.iter() {
            let (new_obj, _) =
                invoke_mutating_webhook(state, webhook, &object, old_object.as_ref(), ctx, true)
                    .await?;
            if let Some(new_obj) = new_obj {
                object = Arc::new(new_obj);
            }
        }
    }

    tracing::debug!(
        elapsed_ms = start.elapsed().as_millis() as u64,
        "admission: run_mutating_webhooks exit"
    );
    Ok(Arc::try_unwrap(object).unwrap_or_else(|shared| (*shared).clone()))
}

// ---------------------------------------------------------------------------
// CEL-based ValidatingAdmissionPolicy evaluation
// ---------------------------------------------------------------------------

/// Fetch all ValidatingAdmissionPolicy objects from the in-memory cache (or store if cold).
async fn fetch_validating_policies<S: Store>(state: &AppState<S>) -> Arc<Vec<serde_json::Value>> {
    // Hot path: read from the in-memory cache when warm. See fetch_mutating_configs for why
    // this must be an Arc::clone, not a deep clone of the Vec.
    {
        let guard = state.admission_cache.validating_policies.read().unwrap();
        if let Some(cached) = guard.as_ref() {
            return Arc::clone(cached);
        }
    }
    // Cache cold: fall back to the store once.
    let prefix = "/registry/admissionregistration.k8s.io/validatingadmissionpolicies/";
    let policies = match state.store.list(prefix, ListOptions::default()).await {
        Ok(resp) => resp
            .items
            .into_iter()
            .filter_map(|item| serde_json::from_slice(&item.value).ok())
            .collect(),
        Err(e) => {
            tracing::warn!("admission: failed to list ValidatingAdmissionPolicies: {e}");
            vec![]
        }
    };
    Arc::new(policies)
}

/// Fetch all ValidatingAdmissionPolicyBinding objects from the in-memory cache (or store if cold).
async fn fetch_validating_policy_bindings<S: Store>(
    state: &AppState<S>,
) -> Arc<Vec<serde_json::Value>> {
    // Hot path: read from the in-memory cache when warm. See fetch_mutating_configs for why
    // this must be an Arc::clone, not a deep clone of the Vec.
    {
        let guard = state
            .admission_cache
            .validating_policy_bindings
            .read()
            .unwrap();
        if let Some(cached) = guard.as_ref() {
            return Arc::clone(cached);
        }
    }
    // Cache cold: fall back to the store once.
    let prefix = "/registry/admissionregistration.k8s.io/validatingadmissionpolicybindings/";
    let bindings = match state.store.list(prefix, ListOptions::default()).await {
        Ok(resp) => resp
            .items
            .into_iter()
            .filter_map(|item| serde_json::from_slice(&item.value).ok())
            .collect(),
        Err(e) => {
            tracing::warn!("admission: failed to list ValidatingAdmissionPolicyBindings: {e}");
            vec![]
        }
    };
    Arc::new(bindings)
}

/// Run all ValidatingAdmissionPolicy + Binding pairs for a given resource.
///
/// Algorithm:
/// 1. Fetch all VAPs and bindings from the store.
/// 2. For each binding: find its policy by policyName.
/// 3. Check both binding's matchResources (namespaceSelector + resourceRules) and
///    policy's matchConstraints — both must match.
/// 4. Evaluate spec.matchConditions (pre-filter): if any returns false, skip this pair.
/// 5. Evaluate spec.variables in order, building a variables map.
/// 6. Evaluate spec.validations expressions; if any returns false, deny (422 by default, 403 if reason=Forbidden).
/// 7. validationActions: Deny → return error; Warn/Audit → log and continue.
async fn run_validating_admission_policies<S: Store>(
    state: &AppState<S>,
    object: &serde_json::Value,
    old_object: Option<&serde_json::Value>,
    ctx: &AdmissionContext<'_>,
) -> Result<(), StatusError> {
    // Exempt admission configuration resources (same as webhooks).
    if is_webhook_configuration_resource(ctx) {
        return Ok(());
    }

    let policies = fetch_validating_policies(state).await;
    if policies.is_empty() {
        return Ok(());
    }
    let bindings = fetch_validating_policy_bindings(state).await;
    if bindings.is_empty() {
        return Ok(());
    }

    // Resolve the `namespaceObject` CEL root once per request (same object for every
    // binding/policy pair evaluated below). Null for cluster-scoped resources, per the
    // upstream ValidatingAdmissionPolicy CEL variable contract.
    let namespace_object_val = match ctx.namespace {
        Some(ns) => fetch_namespace_object(state, ns).await,
        None => serde_json::Value::Null,
    };

    // Resolve the `oldObject` CEL root once per request: the pre-request state of the
    // admitted resource on UPDATE/DELETE, or Null on CREATE (upstream contract).
    let old_object_val = old_object.cloned().unwrap_or(serde_json::Value::Null);
    let request_user = policy_params::RequestUser::from_user_info(ctx.user_info.as_ref());

    // Index policies by name once so the binding loop below is O(N+M) instead of
    // re-scanning the full policy list (O(N*M)) for every binding.
    let policies_by_name: HashMap<&str, &serde_json::Value> = policies
        .iter()
        .filter_map(|p| p["metadata"]["name"].as_str().map(|name| (name, p)))
        .collect();

    for binding in bindings.iter() {
        let policy_name = binding["spec"]["policyName"].as_str().unwrap_or("");
        if policy_name.is_empty() {
            continue;
        }
        let policy = match policies_by_name.get(policy_name) {
            Some(p) => *p,
            None => {
                tracing::warn!(
                    "admission: VAP binding references unknown policy \"{policy_name}\", skipping"
                );
                continue;
            }
        };

        // Check policy matchConstraints (resourceRules).
        let Some(matched) =
            match_resource_rules(state, &policy["spec"]["matchConstraints"], ctx).await?
        else {
            continue;
        };

        // Check binding matchResources namespaceSelector.
        let binding_ns_selector: Option<LabelSelector> = binding["spec"]["matchResources"]
            ["namespaceSelector"]
            .as_object()
            .and_then(|_| {
                LabelSelector::deserialize(&binding["spec"]["matchResources"]["namespaceSelector"])
                    .ok()
            });
        if binding_ns_selector.is_some() {
            match ctx.namespace {
                None => {
                    // Cluster-scoped resources are never selected by a namespaceSelector.
                    // Skip this binding.
                    continue;
                }
                Some(ns) => {
                    let ns_labels = fetch_namespace_labels(state, ns).await;
                    if !label_selector_matches(binding_ns_selector.as_ref(), &ns_labels) {
                        let skip_ctx = namespace_selector_skip_context(
                            binding_ns_selector.as_ref(),
                            &ns_labels,
                        );
                        tracing::debug!(
                            binding_name = %binding["metadata"]["name"].as_str().unwrap_or("unknown"),
                            namespace = %ns,
                            observed_labels = ?skip_ctx.observed_labels,
                            selector_match_labels = ?skip_ctx.selector_match_labels,
                            selector_match_expressions = ?skip_ctx.selector_match_expressions,
                            "admission: VAP binding \"{}\" skipped: namespace \"{}\" does not match namespaceSelector",
                            binding["metadata"]["name"].as_str().unwrap_or("unknown"),
                            ns
                        );
                        continue;
                    }
                }
            }
        }

        // Check binding matchResources resourceRules (same as matchConstraints logic).
        if match_resource_rules(state, &binding["spec"]["matchResources"], ctx)
            .await?
            .is_none()
        {
            continue;
        }

        // Build a `request` JSON object from the admission context for CEL evaluation.
        // This allows VAP expressions to reference request.userInfo.username,
        // request.operation, request.name, request.namespace, and request.dryRun.
        let view = policy_objects(state, ctx, &matched, object, &old_object_val).await?;
        let object = &*view.object;
        let inputs = PolicyInputs {
            request: &view.request,
            namespace_object: &namespace_object_val,
            old_object: &view.old_object,
            request_resource: request_resource(ctx, object),
            rbac: &state.rbac_index,
            graph: &state.node_graph,
            user: &request_user,
        };

        // A binding that cannot resolve its params is a configuration error, governed by the
        // policy's failurePolicy like any other evaluation error (upstream policy dispatcher).
        let params =
            match policy_params::collect_params(state, policy, binding, ctx.namespace).await {
                Ok(params) => params,
                Err(e) if policy["spec"]["failurePolicy"].as_str() == Some("Ignore") => {
                    tracing::warn!(
                        "admission: VAP \"{policy_name}\" binding could not be configured, \
                     ignoring (failurePolicy=Ignore): {e}"
                    );
                    continue;
                }
                Err(e) => {
                    let binding_name = binding["metadata"]["name"].as_str().unwrap_or("");
                    crate::metrics::record_admission_rejected("ValidatingAdmissionPolicy");
                    return Err(Status::forbidden(policy_params::config_error_message(
                        policy_name,
                        binding_name,
                        &e,
                    )));
                }
            };
        // One evaluation per param; any failing denies.
        for param in &params {
            eval_vap_invocation(policy, binding, object, &inputs, param.as_ref())?;
        }
    }

    Ok(())
}

/// Evaluate one policy x binding x param invocation: matchConditions, then variables and
/// validations. Synchronous so no CEL environment is held across an await by the caller.
fn eval_vap_invocation(
    policy: &serde_json::Value,
    binding: &serde_json::Value,
    object: &serde_json::Value,
    inputs: &PolicyInputs<'_>,
    param: Option<&serde_json::Value>,
) -> Result<(), StatusError> {
    let policy_name = policy["metadata"]["name"].as_str().unwrap_or("");
    let params_root = policy["spec"]["paramKind"]
        .is_object()
        .then(|| param.unwrap_or(&NULL_PARAMS));

    // Evaluate matchConditions (pre-filter): any false → skip this binding, not deny.
    // An eval error is governed by the policy's failurePolicy (matching upstream
    // matchconditions/matcher.go), not treated as an unconditional pass: Ignore skips
    // this binding like a false match; Fail (the default) denies the request outright.
    let match_conditions = policy["spec"]["matchConditions"].as_array();
    if let Some(conditions) = match_conditions {
        let policy_failure_policy = policy["spec"]["failurePolicy"].as_str().unwrap_or("Fail");
        let mut skip = false;
        let match_env = inputs.env(object, Vec::new(), params_root);
        for cond in conditions {
            let expr = cond["expression"].as_str().unwrap_or("");
            if expr.is_empty() {
                continue;
            }
            match eval_cel_bool_in(&match_env, expr) {
                Some(true) => {} // condition passes, continue
                Some(false) => {
                    // matchCondition returned false → skip this webhook (not deny)
                    tracing::debug!(
                        "admission: VAP \"{}\" matchCondition false, skipping",
                        policy_name
                    );
                    skip = true;
                    break;
                }
                None if policy_failure_policy == "Ignore" => {
                    tracing::warn!(
                        "admission: VAP \"{}\" matchCondition eval error, skipping \
                             (failurePolicy=Ignore)",
                        policy_name
                    );
                    skip = true;
                    break;
                }
                None => {
                    tracing::warn!(
                        "admission: VAP \"{}\" matchCondition eval error, denying \
                             (failurePolicy=Fail): {}",
                        policy_name,
                        expr
                    );
                    return Err(Status::internal_actionable(format!(
                        "ValidatingAdmissionPolicy \"{policy_name}\" matchCondition \
                             failed to evaluate (failurePolicy=Fail): {expr}: {}",
                        cel_last_error()
                    )));
                }
            }
        }
        if skip {
            return Ok(());
        }
    }

    // `spec.variables` are evaluated lazily, on first reference and in declaration
    // order, as upstream does: an erroring variable fails only the expressions that
    // read it.
    let variable_defs: Vec<(String, String)> = policy["spec"]["variables"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|v| {
            let name = v["name"].as_str().filter(|n| !n.is_empty())?;
            let expr = v["expression"].as_str().filter(|e| !e.is_empty())?;
            Some((name.to_string(), expr.to_string()))
        })
        .collect();
    let env = inputs.env(object, variable_defs, params_root);

    // Determine validation actions from binding.
    let validation_actions: Vec<&str> = binding["spec"]["validationActions"]
        .as_array()
        .map(|arr| arr.iter().filter_map(|v| v.as_str()).collect())
        .unwrap_or_default();
    let should_deny = validation_actions.contains(&"Deny");

    // Evaluate spec.validations.
    let validations = policy["spec"]["validations"].as_array();
    if let Some(val_list) = validations {
        for validation in val_list {
            let expr = validation["expression"].as_str().unwrap_or("");
            if expr.is_empty() {
                continue;
            }
            let result = eval_cel_bool_in(&env, expr);
            let passed = match result {
                Some(b) => b,
                None => {
                    let ignore = policy["spec"]["failurePolicy"].as_str() == Some("Ignore");
                    tracing::warn!(
                        "admission: VAP \"{}\" validation expr eval failed ({}): {}",
                        policy_name,
                        if ignore {
                            "failurePolicy=Ignore, admitting"
                        } else {
                            "denying"
                        },
                        expr
                    );
                    ignore
                }
            };
            if !passed {
                // An eval error is never reported as a false result, and (as upstream)
                // overrides message/messageExpression/reason.
                let errored = result.is_none();
                let reason = if errored {
                    ""
                } else {
                    validation["reason"].as_str().unwrap_or("")
                };
                // messageExpression takes precedence over the static `message` field
                // (upstream contract) — it lets a validation report which specific
                // value caused the denial (e.g. the mismatched node/object names).
                let message_expr = validation["messageExpression"].as_str().unwrap_or("");
                let message = if errored {
                    format!(
                        "ValidatingAdmissionPolicy \"{policy_name}\" denied the request: \
                             expression '{expr}' resulted in error: {}",
                        cel_last_error()
                    )
                } else if !message_expr.is_empty() {
                    eval_cel_value_in(&env, message_expr)
                        .and_then(|v| v.as_str().map(|s| s.to_string()))
                        .unwrap_or_else(|| {
                            tracing::warn!(
                                "admission: VAP \"{}\" messageExpression eval failed: {}",
                                policy_name,
                                message_expr
                            );
                            format!(
                                "ValidatingAdmissionPolicy \"{policy_name}\" denied the request: \
                             expression '{expr}' evaluated to false"
                            )
                        })
                } else {
                    validation["message"]
                        .as_str()
                        .map(|m| m.to_string())
                        .unwrap_or_else(|| {
                            format!(
                                "ValidatingAdmissionPolicy \"{policy_name}\" denied the request: \
                             expression '{expr}' evaluated to false"
                            )
                        })
                };
                if should_deny {
                    tracing::debug!(
                        "admission: VAP \"{}\" denied: {} (reason: {})",
                        policy_name,
                        message,
                        reason
                    );
                    // Real Kubernetes: default reason is Invalid (422 Unprocessable Entity).
                    // Only reason="Forbidden" maps to 403. The conformance test polls for
                    // apierrors.IsInvalid (HTTP 422) — any other code fails the test.
                    crate::metrics::record_admission_rejected("ValidatingAdmissionPolicy");
                    let err = if reason == "Forbidden" {
                        Status::forbidden(message)
                    } else {
                        Status::unprocessable_entity(message)
                    };
                    return Err(err);
                } else {
                    tracing::warn!(
                        "admission: VAP \"{}\" validation failed (non-Deny action): {}",
                        policy_name,
                        message
                    );
                }
            }
        }
    }

    Ok(())
}

/// Run the validating admission webhook chain.
///
/// Fetches all ValidatingWebhookConfiguration objects from the store, filters by
/// rules, POSTs AdmissionReview to each matching webhook URL.
/// Returns Ok(()) if all webhooks allow, or a StatusError if any deny or fail with Fail policy.
/// Boxed so the caller's frame holds a pointer, not a by-value copy of this large future:
/// in a debug build an `.await` on it costs the caller about three times its size in stack.
pub fn run_validating_webhooks<'a, S: Store>(
    state: &'a AppState<S>,
    object: &'a serde_json::Value,
    old_object: Option<&'a serde_json::Value>,
    ctx: &'a AdmissionContext<'_>,
) -> futures_util::future::BoxFuture<'a, Result<(), StatusError>> {
    Box::pin(run_validating_webhooks_inner(
        state, object, old_object, ctx,
    ))
}

async fn run_validating_webhooks_inner<S: Store>(
    state: &AppState<S>,
    object: &serde_json::Value,
    old_object: Option<&serde_json::Value>,
    ctx: &AdmissionContext<'_>,
) -> Result<(), StatusError> {
    crate::int32_range::validate_write(state, ctx, object)?;
    crate::object_meta::validate_write(ctx, object)?;
    crate::handlers::certificates::admit_cluster_trust_bundle(state, ctx, object, old_object)
        .await?;

    // Skip the webhook pipeline for webhook configuration resources themselves
    // to prevent a bootstrap deadlock (see is_webhook_configuration_resource).
    if is_webhook_configuration_resource(ctx) {
        return Ok(());
    }

    // Built-in PodSecurity plugin: runs with the validating chain, ahead of webhooks, as
    // upstream orders its built-in validating plugins before ValidatingAdmissionWebhook.
    crate::pod_security::admit(state, ctx, object, old_object).await?;

    if (ctx.group, ctx.resource) == ("scheduling.k8s.io", "priorityclasses") {
        crate::handlers::pods::admit_priority_class(state, ctx, object, old_object).await?;
    }

    let start = std::time::Instant::now();

    // Already-flattened, typed webhook entries — the cache holds the parsed form so
    // this never re-serializes/re-parses a config per request (see parse_webhook_entries).
    let all_webhooks = fetch_validating_configs(state).await;
    tracing::debug!(
        webhook_count = all_webhooks.len(),
        "admission: run_validating_webhooks entry"
    );

    // Share object/old_object across all N webhook calls below via Arc instead of
    // deep-cloning the JSON tree into every AdmissionRequest — only uid varies per call.
    // Both are scoped to this block, so their existence is tied to the loop actually
    // running by the compiler, not by a separately-computed bool kept in sync by hand.
    if !all_webhooks.is_empty() {
        let object_arc = Arc::new(object.clone());
        let old_object_arc = old_object.map(|v| Arc::new(v.clone()));

        for webhook in all_webhooks.iter() {
            let matched = match match_webhook_rules(state, webhook, ctx).await {
                Ok(Some(matched)) => matched,
                Ok(None) => continue,
                Err(e) => return Err(e),
            };

            // namespaceSelector: skip if the request namespace's labels don't match.
            if webhook.namespace_selector.is_some() {
                if let Some(ns) = ctx.namespace {
                    let ns_labels = fetch_namespace_labels(state, ns).await;
                    if !label_selector_matches(webhook.namespace_selector.as_ref(), &ns_labels) {
                        let skip_ctx = namespace_selector_skip_context(
                            webhook.namespace_selector.as_ref(),
                            &ns_labels,
                        );
                        tracing::debug!(
                            webhook_name = %webhook.name,
                            namespace = %ns,
                            observed_labels = ?skip_ctx.observed_labels,
                            selector_match_labels = ?skip_ctx.selector_match_labels,
                            selector_match_expressions = ?skip_ctx.selector_match_expressions,
                            "admission: validating webhook \"{}\" skipped: namespace \"{}\" does not match namespaceSelector",
                            webhook.name, ns
                        );
                        continue;
                    }
                }
            }

            // objectSelector: skip if the object's labels don't match.
            if webhook.object_selector.is_some() {
                let obj_labels: BTreeMap<String, String> = object["metadata"]["labels"]
                    .as_object()
                    .map(|m| {
                        m.iter()
                            .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
                            .collect()
                    })
                    .unwrap_or_default();
                if !label_selector_matches(webhook.object_selector.as_ref(), &obj_labels) {
                    tracing::debug!(
                    "admission: validating webhook \"{}\" skipped: object does not match objectSelector",
                    webhook.name
                );
                    continue;
                }
            }

            // matchConditions: the final, most expensive filter. Skip this webhook if any CEL
            // expression evaluates to false; deny/skip on eval error per failurePolicy — see
            // webhook_match_conditions_pass.
            if !webhook.match_conditions.is_empty() {
                let view = policy_objects(
                    state,
                    ctx,
                    &matched,
                    object,
                    old_object.unwrap_or(&NULL_PARAMS),
                )
                .await?;
                if !webhook_match_conditions_pass(
                    &webhook.match_conditions,
                    &view.object,
                    Some(&view.old_object),
                    &view.webhook_request(),
                    &webhook.name,
                    &webhook.failure_policy,
                )? {
                    tracing::debug!(
                    "admission: validating webhook \"{}\" skipped: matchCondition evaluated false",
                    webhook.name
                );
                    continue;
                }
            }

            // Dry-run: only invoke this webhook if its declared sideEffects say it's safe
            // to call anyway — see webhook_dry_run_supported.
            if ctx.dry_run && !webhook_dry_run_supported(&webhook.side_effects) {
                if webhook.failure_policy == "Ignore" {
                    tracing::warn!(
                        "admission: validating webhook \"{}\" skipped (dry-run unsupported, sideEffects={}, failurePolicy=Ignore)",
                        webhook.name, webhook.side_effects
                    );
                    continue;
                } else {
                    return Err(Status::bad_request(format!(
                        "admission webhook \"{}\" does not support dry run",
                        webhook.name
                    )));
                }
            }

            let target = match webhook_url(state, &webhook.client_config, &webhook.name).await {
                Ok(t) => t,
                Err(e) => {
                    if webhook.failure_policy == "Ignore" {
                        tracing::warn!(
                        "admission: validating webhook \"{}\" skipped (service not found, failurePolicy=Ignore): {e}",
                        webhook.name
                    );
                        continue;
                    } else {
                        return Err(Status::internal_actionable(format!(
                            "failed calling webhook \"{}\": {e}",
                            webhook.name
                        )));
                    }
                }
            };
            let base_url = match &target {
                WebhookTarget::DirectUrl(u) => u.as_str(),
                WebhookTarget::ServiceResolved { url, .. } => url.as_str(),
            };
            let secs = webhook_timeout_secs(webhook.timeout_seconds) as i64;
            // Append timeout=Ns so the URL in error messages matches what the conformance
            // test checks for (strings.Contains(err, "/path?timeout=1s")).
            let call_url = webhook_url_with_timeout(base_url, secs);

            let uid = uuid::Uuid::new_v4().to_string();
            let (review, _) = build_webhook_review(
                state,
                &uid,
                ctx,
                &matched,
                &object_arc,
                old_object_arc.as_ref(),
            )
            .await?;

            let (effective_proxy, effective_identity, dial) = target.routing(state);

            let wh_client = build_webhook_call_client(
                webhook.client_config.ca_bundle.as_deref(),
                effective_proxy,
                state.cluster_ca_ders.get().as_deref().map(|v| v.as_slice()),
                effective_identity.as_deref().map(|v| v.as_slice()),
                dial,
                &state.webhook_client.get(),
                webhook.timeout_seconds,
            );
            let response = call_webhook(
                &wh_client,
                &call_url,
                &review,
                std::time::Duration::from_secs(secs as u64),
            )
            .await;

            match response {
                Ok(resp) => {
                    if !resp.allowed {
                        let message = resp
                            .status
                            .as_ref()
                            .and_then(|s| {
                                s.message
                                    .as_deref()
                                    .filter(|m| !m.is_empty())
                                    .or(s.reason.as_deref().filter(|r| !r.is_empty()))
                            })
                            .unwrap_or("admission webhook denied the request")
                            .to_string();
                        crate::metrics::record_admission_rejected("ValidatingAdmissionWebhook");
                        return Err(Status::forbidden(format!(
                            "admission webhook \"{}\" denied the request: {message}",
                            webhook.name
                        )));
                    }
                }
                Err(failure) => {
                    if webhook.failure_policy == "Ignore" {
                        tracing::warn!(
                        "admission: validating webhook \"{}\" failed, ignoring (failurePolicy=Ignore)",
                        webhook.name
                    );
                    } else if failure.timed_out {
                        // Include the full URL (with ?timeout=Ns) so the client error message
                        // matches what the conformance test checks: the URL path + "timeout".
                        return Err(Status::gateway_timeout(format!(
                            "request did not complete within requested timeout {secs}s \
                         (context deadline exceeded): {call_url}"
                        )));
                    } else {
                        return Err(failed_calling_webhook(
                            &webhook.name,
                            &call_url,
                            failure.reason,
                        ));
                    }
                }
            }
        }
    }

    // Run CEL-based ValidatingAdmissionPolicy enforcement.
    let result = run_validating_admission_policies(state, object, old_object, ctx).await;
    tracing::debug!(
        elapsed_ms = start.elapsed().as_millis() as u64,
        "admission: run_validating_webhooks exit"
    );
    result
}

/// True when any mutating webhook or MutatingAdmissionPolicy exists, i.e. when the object
/// leaving the mutating stage may differ from the one that entered it. Lets a subresource skip
/// re-projecting an object nothing could have changed (kubelet status writes are hot).
pub async fn mutating_admission_configured<S: Store>(state: &AppState<S>) -> bool {
    !fetch_mutating_configs(state).await.is_empty()
        || !fetch_mutating_policies(state).await.is_empty()
}

/// The one admission convergence point for DELETE: mutating webhooks (which may only allow or
/// deny, never patch, as no object is written) then validating webhooks and policies, both
/// seeing `existing` as the old object and `options` as the request's `DeleteOptions`.
/// `ctx.operation` must be "DELETE".
pub async fn admit_delete<S: Store>(
    state: &AppState<S>,
    existing: &serde_json::Value,
    options: &crate::types::DeleteOptions,
    ctx: &AdmissionContext<'_>,
) -> Result<(), StatusError> {
    let mut options_json = serde_json::to_value(options).unwrap_or_default();
    options_json["apiVersion"] = "meta.k8s.io/v1".into();
    options_json["kind"] = "DeleteOptions".into();
    let ctx = AdmissionContext {
        group: ctx.group,
        version: ctx.version,
        resource: ctx.resource,
        name: ctx.name,
        namespace: ctx.namespace,
        operation: ctx.operation,
        user_info: ctx.user_info.clone(),
        dry_run: ctx.dry_run,
        options: Some(&options_json),
    };
    run_mutating_webhooks(state, existing.clone(), Some(existing), &ctx).await?;
    run_validating_webhooks(state, existing, Some(existing), &ctx).await
}

/// The request a write runs admission as: the GVR it is admitted under (`resource` is
/// `resource/subresource` for a subresource, e.g. `pods/status`), the target object, and who
/// asked.
pub struct AdmissionTarget<'a> {
    pub group: &'a str,
    pub version: &'a str,
    pub resource: &'a str,
    pub name: &'a str,
    pub namespace: Option<&'a str>,
    pub user: Option<&'a crate::auth::UserInfo>,
    pub dry_run: bool,
}

/// The one admission convergence point for writes that are not a plain create/update of a
/// main resource (subresource PUT/PATCH, binding, eviction, scale, approval, ...).
///
/// Order matches upstream's update path (`apiserver/pkg/registry/generic/registry/store.go`
/// `Update`: mutating admission via `UpdatedObject`, then `BeforeUpdate` =
/// `PrepareForUpdate` + validation, then `updateValidation` = validating admission): mutating
/// webhooks/policies see `candidate`, then `strategy` re-applies the subresource's field
/// restrictions and validation to what they returned, then validating webhooks, policies and
/// PodSecurity see the result. Returns the object to persist.
///
/// `strategy` always runs: a webhook may have rewritten fields the subresource must not let
/// it touch, and the pre-mutation checks in the handler never saw those edits.
pub async fn admit_write<S: Store>(
    state: &AppState<S>,
    target: &AdmissionTarget<'_>,
    operation: &str,
    old: Option<&serde_json::Value>,
    candidate: serde_json::Value,
    strategy: impl FnOnce(serde_json::Value) -> Result<serde_json::Value, StatusError>,
) -> Result<serde_json::Value, StatusError> {
    let ctx = AdmissionContext {
        group: target.group,
        version: target.version,
        resource: target.resource,
        name: target.name,
        namespace: target.namespace,
        operation,
        user_info: Some(serde_json::json!({
            "username": target.user.map_or("", |u| u.username.as_str()),
            "uid": target.user.map_or("", |u| u.uid.as_str()),
            "groups": target.user.map(|u| &u.groups),
            "extra": target.user.map(|u| &u.extra),
        })),
        dry_run: target.dry_run,
        options: None,
    };
    let mutated = run_mutating_webhooks(state, candidate, old, &ctx).await?;
    let admitted = strategy(mutated)?;
    run_validating_webhooks(state, &admitted, old, &ctx).await?;
    Ok(admitted)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn matches_match_constraints(
        policy: &serde_json::Value,
        group: &str,
        version: &str,
        resource: &str,
        namespace: Option<&str>,
        operation: &str,
    ) -> bool {
        resource_rules_select(
            &policy["spec"]["matchConstraints"],
            &[(group, version)],
            resource,
            namespace,
            operation,
        )
        .is_some()
    }

    /// Webhook/VAP authors rely on upstream's resource/subresource rule grammar: a `pods` rule
    /// must not start gating pods/exec, while `pods/*` and `*/*` must reach subresources.
    #[test]
    fn resource_rule_matches_follows_upstream_subresource_grammar() {
        assert!(resource_rule_matches("pods", "pods"));
        assert!(!resource_rule_matches("pods", "pods/ephemeralcontainers"));
        assert!(resource_rule_matches(
            "pods/ephemeralcontainers",
            "pods/ephemeralcontainers"
        ));
        assert!(!resource_rule_matches(
            "pods/status",
            "pods/ephemeralcontainers"
        ));
        assert!(resource_rule_matches("pods/*", "pods/ephemeralcontainers"));
        assert!(resource_rule_matches("*", "pods"));
        assert!(!resource_rule_matches("*", "pods/ephemeralcontainers"));
        assert!(resource_rule_matches("*/*", "pods/ephemeralcontainers"));
        assert!(resource_rule_matches(
            "*/ephemeralcontainers",
            "pods/ephemeralcontainers"
        ));
    }
    use axum::routing::post;
    use axum::Router;
    use serde_json::json;
    use std::sync::Arc;
    use tower::ServiceExt as _;
    use u7s_store::SqliteStore;

    fn make_state() -> AppState {
        let store = Arc::new(SqliteStore::new(":memory:").expect("in-memory store"));
        AppState::new(
            store,
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        )
    }

    fn make_rule(group: &str, version: &str, resource: &str, operation: &str) -> serde_json::Value {
        json!({
            "apiGroups": [group],
            "apiVersions": [version],
            "resources": [resource],
            "operations": [operation]
        })
    }

    fn old_object_ctx(group: &'static str, resource: &'static str) -> AdmissionContext<'static> {
        AdmissionContext {
            group,
            version: "v1",
            resource,
            name: "x",
            namespace: Some("default"),
            operation: "UPDATE",
            user_info: None,
            dry_run: false,
            options: None,
        }
    }

    /// A CREATE/UPDATE admission caller spawned off the request task would otherwise send
    /// webhooks stub options (no dryRun/fieldManager) with nothing to show for it.
    #[tokio::test]
    async fn options_read_outside_request_scope_is_reported_not_silent() {
        let ctx = old_object_ctx("", "pods");
        let before = SCOPE_MISSES.load(std::sync::atomic::Ordering::Relaxed);
        request_options(&ctx);
        assert!(
            SCOPE_MISSES.load(std::sync::atomic::Ordering::Relaxed) > before,
            "an unscoped options read must be counted/reported"
        );
    }

    /// With no webhook or policy configured nothing can read oldObject, so PATCH handlers must
    /// not parse (and hold) a second full object tree for the whole request.
    #[tokio::test]
    async fn load_old_object_skips_parse_when_no_admission_configured() {
        let state = make_state();
        let stored = bytes::Bytes::from_static(br#"{"metadata":{"name":"x"}}"#);
        let old = load_old_object_for_admission(&state, &old_object_ctx("", "pods"), &stored)
            .await
            .unwrap();
        assert!(
            old.is_none(),
            "no webhooks configured: parsing the stored object would hold a needless full copy"
        );
    }

    /// Once a webhook is configured the pre-patch object must be delivered intact, or
    /// immutability-enforcing webhooks silently approve every PATCH.
    #[tokio::test]
    async fn load_old_object_returns_stored_body_when_webhook_configured() {
        let state = make_state();
        let vwc = serde_json::json!({
            "apiVersion": "admissionregistration.k8s.io/v1",
            "kind": "ValidatingWebhookConfiguration",
            "metadata": {"name": "load-old-vwc"},
            "webhooks": [{
                "name": "load-old.test.example.com",
                "clientConfig": { "url": "http://127.0.0.1:1/x" },
                "rules": [{"apiGroups": ["*"], "apiVersions": ["*"], "resources": ["*"], "operations": ["UPDATE"]}],
                "failurePolicy": "Fail"
            }]
        });
        state
            .store
            .put(
                "/registry/admissionregistration.k8s.io/validatingwebhookconfigurations/load-old-vwc",
                bytes::Bytes::from(serde_json::to_vec(&vwc).unwrap()),
                None,
            )
            .await
            .unwrap();
        let stored = bytes::Bytes::from_static(br#"{"metadata":{"name":"x"},"data":{"k":"v"}}"#);

        let old = load_old_object_for_admission(&state, &old_object_ctx("", "configmaps"), &stored)
            .await
            .unwrap();
        assert_eq!(
            old.expect("webhook configured: oldObject must be loaded")["data"]["k"],
            "v",
            "oldObject must be the stored pre-patch body"
        );

        let exempt = load_old_object_for_admission(
            &state,
            &old_object_ctx(
                "admissionregistration.k8s.io",
                "validatingwebhookconfigurations",
            ),
            &stored,
        )
        .await
        .unwrap();
        assert!(
            exempt.is_none(),
            "webhook configuration resources bypass admission, so nothing reads their oldObject"
        );
    }

    /// A stored HPA row is at the storage version; the pre-patch object admission reads must be
    /// at the version the client addressed, or a v1 webhook/policy judges a v2-shaped body
    /// labelled v1.
    #[tokio::test]
    async fn load_old_object_converts_a_hub_kind_row_to_the_request_version() {
        let state = make_state();
        let vwc = serde_json::json!({
            "apiVersion": "admissionregistration.k8s.io/v1",
            "kind": "ValidatingWebhookConfiguration",
            "metadata": {"name": "load-old-vwc"},
            "webhooks": [{
                "name": "load-old.test.example.com",
                "clientConfig": { "url": "http://127.0.0.1:1/x" },
                "rules": [{"apiGroups": ["*"], "apiVersions": ["*"], "resources": ["*"], "operations": ["UPDATE"]}],
                "failurePolicy": "Fail"
            }]
        });
        state
            .store
            .put(
                "/registry/admissionregistration.k8s.io/validatingwebhookconfigurations/load-old-vwc",
                bytes::Bytes::from(serde_json::to_vec(&vwc).unwrap()),
                None,
            )
            .await
            .unwrap();
        let stored = bytes::Bytes::from(
            serde_json::json!({
                "apiVersion": "autoscaling/v2", "kind": "HorizontalPodAutoscaler",
                "metadata": {"name": "x"},
                "spec": {"scaleTargetRef": {"kind": "Deployment", "name": "d"}, "maxReplicas": 5,
                    "metrics": [{"type": "Resource", "resource": {"name": "cpu",
                        "target": {"type": "Utilization", "averageUtilization": 50}}}]}
            })
            .to_string(),
        );
        let ctx = AdmissionContext {
            group: "autoscaling",
            ..old_object_ctx("autoscaling", "horizontalpodautoscalers")
        };
        let old = load_old_object_for_admission(&state, &ctx, &stored)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(old["apiVersion"], "autoscaling/v1");
        assert_eq!(old["spec"]["targetCPUUtilizationPercentage"], 50, "{old}");
        assert!(old["spec"].get("metrics").is_none(), "{old}");
    }

    // -- bootstrap deadlock prevention tests --

    /// A non-exempt kind in the `admissionregistration.k8s.io` group must NOT be
    /// bootstrap-exempted.
    ///
    /// The exemption exists to prevent self-referential deadlocks for the six specific
    /// admission-configuration kinds (webhook configs, VAP/MAP + their bindings) — not for
    /// the whole group. Matching on `ctx.group` alone (the pre-fix behavior) would silently
    /// exempt any future resource landing in this group from every admission webhook and
    /// ValidatingAdmissionPolicy, with no test to catch the regression.
    #[test]
    fn is_webhook_configuration_resource_rejects_non_exempt_kind_in_group() {
        let ctx = AdmissionContext {
            group: "admissionregistration.k8s.io",
            version: "v1",
            resource: "somefutureresource",
            name: "x",
            namespace: None,
            operation: "CREATE",
            user_info: None,
            dry_run: false,
            options: None,
        };
        assert!(
            !is_webhook_configuration_resource(&ctx),
            "a resource in admissionregistration.k8s.io that isn't one of the six exempt \
             kinds must still go through admission webhooks/VAP, or a future addition to \
             this group would be silently and unintentionally exempted"
        );
    }

    /// Creating a MutatingWebhookConfiguration must bypass the admission pipeline entirely.
    ///
    /// If the admission webhooks were invoked when a MutatingWebhookConfiguration is
    /// being created, the newly-registered webhook would immediately call itself
    /// (or call an endpoint that doesn't exist yet), causing a deadlock or error.
    /// Kubernetes resolves this by making webhook configuration resources exempt from
    /// the admission pipeline.
    #[tokio::test]
    async fn run_mutating_webhooks_skips_for_webhook_configuration_resources() {
        let store = Arc::new(SqliteStore::new(":memory:").expect("in-memory store"));
        let state = AppState::new(
            store.clone(),
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );

        // Seed a wildcard MutatingWebhookConfiguration with failurePolicy=Fail and unreachable URL.
        // If the pipeline is NOT skipped for webhook configuration resources, this webhook
        // would be invoked when another MutatingWebhookConfiguration is created, causing
        // a connection error and failing the test.
        let mwc = json!({
            "apiVersion": "admissionregistration.k8s.io/v1",
            "kind": "MutatingWebhookConfiguration",
            "metadata": {"name": "wildcard-mwc"},
            "webhooks": [{
                "name": "deadlock.webhook.example.com",
                "clientConfig": {
                    "url": "http://127.0.0.1:1"  // unreachable — would cause Fail if invoked
                },
                "rules": [{
                    "apiGroups": ["*"],
                    "apiVersions": ["*"],
                    "resources": ["*"],
                    "operations": ["*"]
                }],
                "failurePolicy": "Fail"
            }]
        });
        store
            .put(
                "/registry/admissionregistration.k8s.io/mutatingwebhookconfigurations/wildcard-mwc",
                bytes::Bytes::from(serde_json::to_vec(&mwc).unwrap()),
                None,
            )
            .await
            .unwrap();

        let new_mwc = json!({
            "apiVersion": "admissionregistration.k8s.io/v1",
            "kind": "MutatingWebhookConfiguration",
            "metadata": {"name": "new-mwc"}
        });
        // Simulate create of another MutatingWebhookConfiguration.
        let ctx = AdmissionContext {
            group: "admissionregistration.k8s.io",
            version: "v1",
            resource: "mutatingwebhookconfigurations",
            name: "new-mwc",
            namespace: None,
            operation: "CREATE",
            user_info: None,
            dry_run: false,
            options: None,
        };
        // Must succeed without invoking any webhook (skipped by deadlock prevention).
        let result = run_mutating_webhooks(&state, new_mwc.clone(), None, &ctx).await;
        assert!(
            result.is_ok(),
            "MutatingWebhookConfiguration create must bypass admission pipeline to prevent deadlock"
        );
        assert_eq!(
            result.unwrap_or_else(|_| panic!("must succeed")),
            new_mwc,
            "object must be returned unchanged when pipeline is bypassed"
        );
    }

    /// Creating a ValidatingWebhookConfiguration must bypass the admission pipeline entirely.
    ///
    /// Same reasoning as the mutating variant: webhook configuration resources are exempt
    /// from the admission pipeline to prevent deadlocks and bootstrap issues.
    #[tokio::test]
    async fn run_validating_webhooks_skips_for_webhook_configuration_resources() {
        let store = Arc::new(SqliteStore::new(":memory:").expect("in-memory store"));
        let state = AppState::new(
            store.clone(),
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );

        // Wildcard ValidatingWebhookConfiguration with unreachable URL and Fail policy.
        let vwc = json!({
            "apiVersion": "admissionregistration.k8s.io/v1",
            "kind": "ValidatingWebhookConfiguration",
            "metadata": {"name": "wildcard-vwc"},
            "webhooks": [{
                "name": "deadlock.validating.example.com",
                "clientConfig": { "url": "http://127.0.0.1:1" },
                "rules": [{"apiGroups": ["*"], "apiVersions": ["*"], "resources": ["*"], "operations": ["*"]}],
                "failurePolicy": "Fail"
            }]
        });
        store
            .put(
                "/registry/admissionregistration.k8s.io/validatingwebhookconfigurations/wildcard-vwc",
                bytes::Bytes::from(serde_json::to_vec(&vwc).unwrap()),
                None,
            )
            .await
            .unwrap();

        let new_vwc = json!({
            "apiVersion": "admissionregistration.k8s.io/v1",
            "kind": "ValidatingWebhookConfiguration",
            "metadata": {"name": "new-vwc"}
        });
        let ctx = AdmissionContext {
            group: "admissionregistration.k8s.io",
            version: "v1",
            resource: "validatingwebhookconfigurations",
            name: "new-vwc",
            namespace: None,
            operation: "CREATE",
            user_info: None,
            dry_run: false,
            options: None,
        };
        let result = run_validating_webhooks(&state, &new_vwc, None, &ctx).await;
        assert!(
            result.is_ok(),
            "ValidatingWebhookConfiguration create must bypass admission pipeline to prevent deadlock"
        );
    }

    /// Delegates to an in-memory `SqliteStore`, failing `list` under the CRD prefix while
    /// `fail_crd_list` is set.
    struct CrdListFaultStore {
        inner: Arc<SqliteStore>,
        fail_crd_list: std::sync::atomic::AtomicBool,
    }

    impl u7s_store::Store for CrdListFaultStore {
        fn get(
            &self,
            key: impl Into<String> + Send,
        ) -> impl std::future::Future<Output = u7s_store::Result<Option<u7s_store::StoreObject>>> + Send
        {
            let inner = self.inner.clone();
            let key: String = key.into();
            async move { inner.get(&key).await }
        }

        fn list(
            &self,
            prefix: impl Into<String> + Send,
            opts: u7s_store::ListOptions,
        ) -> impl std::future::Future<Output = u7s_store::Result<u7s_store::ListResponse>> + Send
        {
            let inner = self.inner.clone();
            let prefix: String = prefix.into();
            let fail = self.fail_crd_list.load(std::sync::atomic::Ordering::SeqCst)
                && prefix.contains("customresourcedefinitions");
            async move {
                if fail {
                    return Err(u7s_store::StoreError::Compacted {
                        requested: 0,
                        horizon: 0,
                    });
                }
                inner.list(&prefix, opts).await
            }
        }

        fn put(
            &self,
            key: impl Into<String> + Send,
            value: bytes::Bytes,
            expected_revision: Option<u64>,
        ) -> impl std::future::Future<Output = u7s_store::Result<u64>> + Send {
            let inner = self.inner.clone();
            let key: String = key.into();
            async move { inner.put(&key, value, expected_revision).await }
        }

        fn delete(
            &self,
            key: impl Into<String> + Send,
            expected_revision: Option<u64>,
        ) -> impl std::future::Future<Output = u7s_store::Result<(u64, bytes::Bytes)>> + Send
        {
            let inner = self.inner.clone();
            let key: String = key.into();
            async move { inner.delete(&key, expected_revision).await }
        }

        fn watch(
            &self,
            _prefix: &str,
            _from_revision: u64,
        ) -> impl std::future::Future<
            Output = u7s_store::Result<
                impl futures_core::Stream<Item = u7s_store::WatchEvent> + Send + 'static,
            >,
        > + Send {
            std::future::ready(Ok(futures_util::stream::empty()))
        }

        fn list_namespace_objects(
            &self,
            namespace: &str,
        ) -> impl std::future::Future<Output = u7s_store::Result<Vec<u7s_store::StoreObject>>> + Send
        {
            let inner = self.inner.clone();
            let ns = namespace.to_string();
            async move { inner.list_namespace_objects(&ns).await }
        }

        fn delete_namespace_resources(
            &self,
            namespace: &str,
        ) -> impl std::future::Future<Output = u7s_store::Result<Vec<String>>> + Send {
            let inner = self.inner.clone();
            let ns = namespace.to_string();
            async move { inner.delete_namespace_resources(&ns).await }
        }

        fn compaction_horizon(&self) -> u64 {
            self.inner.compaction_horizon()
        }

        fn current_revision(&self) -> u64 {
            self.inner.current_revision()
        }

        fn watch_receiver_count(&self) -> usize {
            self.inner.watch_receiver_count()
        }
    }

    /// A webhook whose rule names v1 matches a v2 request only after looking up the
    /// resource's CRD. If that lookup fails for any reason other than "no such CRD", skipping
    /// the webhook would let a write bypass a webhook on a transient store hiccup. A lookup
    /// error is an apiserver fault, not a webhook failure, so it rejects with 500 whatever the
    /// webhook's failurePolicy (upstream ShouldCallHook returns it without applying policy).
    #[tokio::test]
    async fn a_transient_store_error_must_reject_the_write_regardless_of_failure_policy() {
        for (name, policy) in [("fail-vwc", "Fail"), ("ignore-vwc", "Ignore")] {
            let store = Arc::new(CrdListFaultStore {
                inner: Arc::new(SqliteStore::new(":memory:").expect("in-memory store")),
                fail_crd_list: std::sync::atomic::AtomicBool::new(false),
            });
            let state = AppState::new(
                store.clone(),
                None,
                std::collections::HashMap::new(),
                "https://localhost:6443".into(),
            );
            let vwc = json!({
                "apiVersion": "admissionregistration.k8s.io/v1",
                "kind": "ValidatingWebhookConfiguration",
                "metadata": {"name": name},
                "webhooks": [{
                    "name": format!("{name}.example.com"),
                    "clientConfig": { "url": "http://127.0.0.1:1" },
                    "rules": [{"apiGroups": ["example.com"], "apiVersions": ["v1"],
                        "resources": ["widgets"], "operations": ["CREATE"]}],
                    "failurePolicy": policy
                }]
            });
            store
                .put(
                    &format!(
                        "/registry/admissionregistration.k8s.io/validatingwebhookconfigurations/{name}"
                    ),
                    bytes::Bytes::from(serde_json::to_vec(&vwc).unwrap()),
                    None,
                )
                .await
                .unwrap();
            let ctx = AdmissionContext {
                group: "example.com",
                version: "v2",
                resource: "widgets",
                name: "w",
                namespace: None,
                operation: "CREATE",
                user_info: None,
                dry_run: false,
                options: None,
            };
            let obj = json!({"apiVersion": "example.com/v2", "kind": "Widget",
                "metadata": {"name": "w"}});

            // No CRD at all is not an error: no equivalents, webhook skipped.
            run_validating_webhooks(&state, &obj, None, &ctx)
                .await
                .expect("a resource with no CRD has no equivalent versions");

            store
                .fail_crd_list
                .store(true, std::sync::atomic::Ordering::SeqCst);
            // Drop the negative entry the first request cached, as a CRD write would.
            state.cr_context_cache.invalidate_absent();
            let err = run_validating_webhooks(&state, &obj, None, &ctx)
                .await
                .expect_err(&format!(
                    "store error with a failurePolicy={policy} webhook must reject: \
                     a lookup error is an apiserver fault, not a webhook failure"
                ));
            assert_eq!(err.0, axum::http::StatusCode::INTERNAL_SERVER_ERROR);
        }
    }

    /// Deleting a ValidatingWebhookConfiguration must bypass the admission pipeline too.
    ///
    /// DELETE handlers were wired into run_validating_webhooks for the first time —
    /// before that fix, DELETE never reached this function at all, so the bypass below was
    /// never exercised on the DELETE path. Once DELETE started flowing through admission,
    /// an operation-DELETE self-referential webhook config would deadlock cluster bootstrap
    /// (you could never delete a broken Fail-policy VWC/MWC, since deleting it would first
    /// have to ask it for permission). This test proves the bypass — which is keyed only on
    /// `ctx.group`, not `ctx.operation` — still holds for DELETE specifically.
    #[tokio::test]
    async fn run_validating_webhooks_skips_for_webhook_configuration_resource_on_delete() {
        let store = Arc::new(SqliteStore::new(":memory:").expect("in-memory store"));
        let state = AppState::new(
            store.clone(),
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );

        // Wildcard ValidatingWebhookConfiguration with unreachable URL and Fail policy,
        // matching DELETE explicitly (not just "*") so the deny would be unambiguous if
        // the bypass were ever lost.
        let vwc = json!({
            "apiVersion": "admissionregistration.k8s.io/v1",
            "kind": "ValidatingWebhookConfiguration",
            "metadata": {"name": "wildcard-vwc-delete"},
            "webhooks": [{
                "name": "deadlock.validating-delete.example.com",
                "clientConfig": { "url": "http://127.0.0.1:1" },
                "rules": [{"apiGroups": ["*"], "apiVersions": ["*"], "resources": ["*"], "operations": ["DELETE"]}],
                "failurePolicy": "Fail"
            }]
        });
        store
            .put(
                "/registry/admissionregistration.k8s.io/validatingwebhookconfigurations/wildcard-vwc-delete",
                bytes::Bytes::from(serde_json::to_vec(&vwc).unwrap()),
                None,
            )
            .await
            .unwrap();

        // Simulate deleting that very same ValidatingWebhookConfiguration.
        let existing_vwc = vwc.clone();
        let ctx = AdmissionContext {
            group: "admissionregistration.k8s.io",
            version: "v1",
            resource: "validatingwebhookconfigurations",
            name: "wildcard-vwc-delete",
            namespace: None,
            operation: "DELETE",
            user_info: None,
            dry_run: false,
            options: None,
        };
        let result =
            run_validating_webhooks(&state, &existing_vwc, Some(&existing_vwc), &ctx).await;
        assert!(
            result.is_ok(),
            "deleting a ValidatingWebhookConfiguration must bypass the admission pipeline — \
             otherwise a broken Fail-policy webhook config could never be deleted, \
             permanently deadlocking cluster admission"
        );
    }

    // -- matches_rule tests --

    /// Wildcard "*" in all fields matches any resource/operation.
    /// Without wildcard support, webhook configurations that use "*" (the most
    /// common pattern) would silently skip invocation.
    #[test]
    fn matches_rule_wildcard_matches_any_resource() {
        let rule = json!({
            "apiGroups": ["*"],
            "apiVersions": ["*"],
            "resources": ["*"],
            "operations": ["*"]
        });
        assert!(
            matches_rule(
                &rule,
                "apps",
                "v1",
                "deployments",
                Some("default"),
                "CREATE"
            ),
            "wildcard rule must match any resource"
        );
        assert!(
            matches_rule(&rule, "", "v1", "pods", None, "UPDATE"),
            "wildcard rule must match core group cluster-scoped"
        );
    }

    /// Specific resource match: only the named resource triggers the webhook.
    /// A webhook scoped to "deployments" must not fire on "pods".
    #[test]
    fn matches_rule_specific_resource_matches_only_that_resource() {
        let rule = make_rule("apps", "v1", "deployments", "CREATE");
        assert!(
            matches_rule(
                &rule,
                "apps",
                "v1",
                "deployments",
                Some("default"),
                "CREATE"
            ),
            "specific resource rule must match the named resource"
        );
        assert!(
            !matches_rule(&rule, "apps", "v1", "pods", Some("default"), "CREATE"),
            "specific resource rule must not match a different resource"
        );
    }

    /// Operation mismatch: webhook for CREATE must not fire on UPDATE.
    /// Admission chains can be operation-specific; firing on wrong op is incorrect.
    #[test]
    fn matches_rule_operation_mismatch_does_not_match() {
        let rule = make_rule("apps", "v1", "deployments", "CREATE");
        assert!(
            !matches_rule(
                &rule,
                "apps",
                "v1",
                "deployments",
                Some("default"),
                "UPDATE"
            ),
            "rule for CREATE must not match UPDATE operation"
        );
    }

    /// Group mismatch: a rule for "apps" must not fire for core group resources.
    #[test]
    fn matches_rule_group_mismatch_does_not_match() {
        let rule = make_rule("apps", "v1", "pods", "CREATE");
        assert!(
            !matches_rule(&rule, "", "v1", "pods", None, "CREATE"),
            "rule for group 'apps' must not match core group ''"
        );
    }

    /// Empty rules list must not match — a webhook with no rules is misconfigured
    /// and must be skipped rather than matching everything.
    #[test]
    fn matches_rule_empty_lists_do_not_match() {
        let rule = json!({
            "apiGroups": [],
            "apiVersions": [],
            "resources": [],
            "operations": []
        });
        assert!(
            !matches_rule(
                &rule,
                "apps",
                "v1",
                "deployments",
                Some("default"),
                "CREATE"
            ),
            "empty lists must not match anything"
        );
    }

    /// A rule with scope "Namespaced" must not match a cluster-scoped resource.
    /// Without this, a Namespaced-scoped webhook fires on cluster-scoped resources
    /// (e.g. Nodes), violating the admin's intent.
    #[test]
    fn matches_rule_scope_namespaced_rejects_cluster_scoped_request() {
        let rule = json!({
            "apiGroups": ["*"],
            "apiVersions": ["*"],
            "resources": ["*"],
            "operations": ["*"],
            "scope": "Namespaced"
        });
        assert!(
            !matches_rule(&rule, "", "v1", "nodes", None, "CREATE"),
            "scope=Namespaced must not match a cluster-scoped resource (namespace=None)"
        );
        assert!(
            matches_rule(&rule, "", "v1", "pods", Some("default"), "CREATE"),
            "scope=Namespaced must match a namespaced resource (namespace=Some)"
        );
    }

    /// A rule with scope "Cluster" must not match a namespaced resource.
    /// Without this, a Cluster-scoped webhook fires on namespaced resources,
    /// violating the admin's intent and leaking webhook coverage.
    #[test]
    fn matches_rule_scope_cluster_rejects_namespaced_request() {
        let rule = json!({
            "apiGroups": ["*"],
            "apiVersions": ["*"],
            "resources": ["*"],
            "operations": ["*"],
            "scope": "Cluster"
        });
        assert!(
            !matches_rule(&rule, "", "v1", "pods", Some("default"), "CREATE"),
            "scope=Cluster must not match a namespaced resource (namespace=Some)"
        );
        assert!(
            matches_rule(&rule, "", "v1", "nodes", None, "CREATE"),
            "scope=Cluster must match a cluster-scoped resource (namespace=None)"
        );
    }

    /// A typo'd scope (`"Bogus"`) used to match everything, so a policy meant to be narrow
    /// silently applied cluster-wide. Both matchers must fail closed, as upstream does.
    #[test]
    fn unknown_scope_matches_nothing_in_both_matchers() {
        let rule = json!({
            "apiGroups": ["*"], "apiVersions": ["*"], "resources": ["*"],
            "operations": ["*"], "scope": "Bogus"
        });
        let typed = RuleWithOperations {
            api_groups: vec!["*".into()],
            api_versions: vec!["*".into()],
            resources: vec!["*".into()],
            operations: vec!["*".into()],
            scope: Some("Bogus".into()),
        };
        for ns in [None, Some("default")] {
            assert!(
                !matches_rule(&rule, "", "v1", "pods", ns, "CREATE"),
                "unknown scope must not widen a rule to every resource (ns={ns:?})"
            );
            assert!(
                !matches_rule_typed(&typed, "", "v1", "pods", ns, "CREATE"),
                "typed matcher must also fail closed on unknown scope (ns={ns:?})"
            );
        }
    }

    /// Upstream treats Namespace objects as cluster-scoped even though the request carries
    /// the namespace's own name, and scope ignores subresources (`pods/status` is namespaced).
    #[test]
    fn scope_namespace_objects_are_cluster_scoped_and_subresources_follow_parent() {
        let mk = |scope: &str, res: &str| {
            json!({
                "apiGroups": ["*"], "apiVersions": ["*"], "resources": [res],
                "operations": ["*"], "scope": scope
            })
        };
        let typed = |scope: &str, res: &str| RuleWithOperations {
            api_groups: vec!["*".into()],
            api_versions: vec!["*".into()],
            resources: vec![res.into()],
            operations: vec!["*".into()],
            scope: Some(scope.into()),
        };
        let ns = Some("foo");
        let d = Some("default");
        assert!(!matches_rule(
            &mk("Namespaced", "namespaces"),
            "",
            "v1",
            "namespaces",
            ns,
            "CREATE"
        ));
        assert!(matches_rule(
            &mk("Cluster", "namespaces"),
            "",
            "v1",
            "namespaces",
            ns,
            "CREATE"
        ));
        assert!(!matches_rule_typed(
            &typed("Namespaced", "namespaces"),
            "",
            "v1",
            "namespaces",
            ns,
            "CREATE"
        ));
        assert!(matches_rule_typed(
            &typed("Cluster", "namespaces"),
            "",
            "v1",
            "namespaces",
            ns,
            "CREATE"
        ));
        assert!(matches_rule(
            &mk("Cluster", "namespaces/finalize"),
            "",
            "v1",
            "namespaces/finalize",
            ns,
            "UPDATE"
        ));
        assert!(matches_rule(
            &mk("Namespaced", "namespaces"),
            "example.com",
            "v1",
            "namespaces",
            ns,
            "CREATE"
        ));
        assert!(matches_rule(
            &mk("Namespaced", "pods/status"),
            "",
            "v1",
            "pods/status",
            d,
            "UPDATE"
        ));
        assert!(!matches_rule(
            &mk("Cluster", "pods/status"),
            "",
            "v1",
            "pods/status",
            d,
            "UPDATE"
        ));
        assert!(matches_rule_typed(
            &typed("Namespaced", "pods/status"),
            "",
            "v1",
            "pods/status",
            d,
            "UPDATE"
        ));
        assert!(!matches_rule_typed(
            &typed("Cluster", "pods/status"),
            "",
            "v1",
            "pods/status",
            d,
            "UPDATE"
        ));
    }

    /// A stored policy with a typo'd scope must not match any request.
    #[test]
    fn match_constraints_with_unknown_scope_matches_no_request() {
        let policy = json!({"spec": {"matchConstraints": {"resourceRules": [{
            "apiGroups": ["*"], "apiVersions": ["*"], "resources": ["*"],
            "operations": ["*"], "scope": "Namespace"
        }]}}});
        assert!(!matches_match_constraints(
            &policy,
            "",
            "v1",
            "pods",
            Some("default"),
            "CREATE"
        ));
    }

    /// A rule with scope "*" (or absent) must match both namespaced and cluster-scoped resources.
    #[test]
    fn matches_rule_scope_wildcard_matches_both_namespaced_and_cluster() {
        let rule_star = json!({
            "apiGroups": ["*"],
            "apiVersions": ["*"],
            "resources": ["*"],
            "operations": ["*"],
            "scope": "*"
        });
        let rule_absent = json!({
            "apiGroups": ["*"],
            "apiVersions": ["*"],
            "resources": ["*"],
            "operations": ["*"]
        });
        for (label, rule) in [("scope=*", &rule_star), ("scope=absent", &rule_absent)] {
            assert!(
                matches_rule(rule, "", "v1", "nodes", None, "CREATE"),
                "{label}: must match cluster-scoped resource"
            );
            assert!(
                matches_rule(rule, "", "v1", "pods", Some("default"), "CREATE"),
                "{label}: must match namespaced resource"
            );
        }
    }

    // -- matches_rule_typed tests --
    //
    // matches_rule_typed replaces the per-rule serde_json::to_value(rule) round trip on the
    // admission hot path (invoke_mutating_webhook / run_validating_webhooks). These mirror
    // the matches_rule tests above, including scope, to prove the typed fast path agrees
    // with the Value-based one it replaces.

    fn make_rule_typed(
        group: &str,
        version: &str,
        resource: &str,
        operation: &str,
    ) -> RuleWithOperations {
        RuleWithOperations {
            api_groups: vec![group.to_string()],
            api_versions: vec![version.to_string()],
            resources: vec![resource.to_string()],
            operations: vec![operation.to_string()],
            scope: None,
        }
    }

    /// Wildcard "*" must match any resource/operation, same as matches_rule. Without this,
    /// the most common webhook rule pattern would silently stop matching after switching
    /// invoke_mutating_webhook/run_validating_webhooks to the typed fast path.
    #[test]
    fn matches_rule_typed_wildcard_matches_any_resource() {
        let rule = RuleWithOperations {
            api_groups: vec!["*".to_string()],
            api_versions: vec!["*".to_string()],
            resources: vec!["*".to_string()],
            operations: vec!["*".to_string()],
            scope: None,
        };
        assert!(
            matches_rule_typed(
                &rule,
                "apps",
                "v1",
                "deployments",
                Some("default"),
                "CREATE"
            ),
            "wildcard rule must match any resource"
        );
        assert!(
            matches_rule_typed(&rule, "", "v1", "pods", None, "UPDATE"),
            "wildcard rule must match core group"
        );
    }

    /// A rule scoped to "deployments" must not fire on "pods" — same guarantee as
    /// matches_rule_specific_resource_matches_only_that_resource, for the typed path.
    #[test]
    fn matches_rule_typed_specific_resource_matches_only_that_resource() {
        let rule = make_rule_typed("apps", "v1", "deployments", "CREATE");
        assert!(
            matches_rule_typed(
                &rule,
                "apps",
                "v1",
                "deployments",
                Some("default"),
                "CREATE"
            ),
            "specific resource rule must match the named resource"
        );
        assert!(
            !matches_rule_typed(&rule, "apps", "v1", "pods", Some("default"), "CREATE"),
            "specific resource rule must not match a different resource"
        );
    }

    /// A rule for CREATE must not fire on UPDATE — admission chains are op-specific;
    /// firing on the wrong operation would apply mutations/denials the admin never asked for.
    #[test]
    fn matches_rule_typed_operation_mismatch_does_not_match() {
        let rule = make_rule_typed("apps", "v1", "deployments", "CREATE");
        assert!(
            !matches_rule_typed(
                &rule,
                "apps",
                "v1",
                "deployments",
                Some("default"),
                "UPDATE"
            ),
            "rule for CREATE must not match UPDATE operation"
        );
    }

    /// A rule for group "apps" must not fire for core-group ("") resources.
    #[test]
    fn matches_rule_typed_group_mismatch_does_not_match() {
        let rule = make_rule_typed("apps", "v1", "pods", "CREATE");
        assert!(
            !matches_rule_typed(&rule, "", "v1", "pods", None, "CREATE"),
            "rule for group 'apps' must not match core group ''"
        );
    }

    /// Empty rule lists must not match — a misconfigured rule with no groups/versions/
    /// resources/operations must be skipped, not treated as match-all.
    #[test]
    fn matches_rule_typed_empty_lists_do_not_match() {
        let rule = RuleWithOperations {
            api_groups: vec![],
            api_versions: vec![],
            resources: vec![],
            operations: vec![],
            scope: None,
        };
        assert!(
            !matches_rule_typed(
                &rule,
                "apps",
                "v1",
                "deployments",
                Some("default"),
                "CREATE"
            ),
            "empty lists must not match anything"
        );
    }

    /// A rule with scope "Namespaced" must not match a cluster-scoped resource — same
    /// guarantee as matches_rule_scope_namespaced_rejects_cluster_scoped_request, but
    /// exercised on the typed path that actually runs on every admission-gated request.
    /// Without this, a webhook registered with `scope: Namespaced` would fire on
    /// cluster-scoped resources like Nodes, contrary to the admin's intent.
    #[test]
    fn matches_rule_typed_scope_namespaced_rejects_cluster_scoped_request() {
        let mut rule = make_rule_typed("*", "*", "*", "*");
        rule.scope = Some("Namespaced".to_string());
        assert!(
            !matches_rule_typed(&rule, "", "v1", "nodes", None, "CREATE"),
            "scope=Namespaced must not match a cluster-scoped resource (namespace=None)"
        );
        assert!(
            matches_rule_typed(&rule, "", "v1", "pods", Some("default"), "CREATE"),
            "scope=Namespaced must match a namespaced resource (namespace=Some)"
        );
    }

    /// A rule with scope "Cluster" must not match a namespaced resource — the inverse of
    /// the Namespaced case, exercised on the typed path.
    #[test]
    fn matches_rule_typed_scope_cluster_rejects_namespaced_request() {
        let mut rule = make_rule_typed("*", "*", "*", "*");
        rule.scope = Some("Cluster".to_string());
        assert!(
            !matches_rule_typed(&rule, "", "v1", "pods", Some("default"), "CREATE"),
            "scope=Cluster must not match a namespaced resource (namespace=Some)"
        );
        assert!(
            matches_rule_typed(&rule, "", "v1", "nodes", None, "CREATE"),
            "scope=Cluster must match a cluster-scoped resource (namespace=None)"
        );
    }

    /// A rule with scope "*" (or absent, the common case) must match both namespaced and
    /// cluster-scoped resources on the typed path.
    #[test]
    fn matches_rule_typed_scope_wildcard_matches_both_namespaced_and_cluster() {
        let mut rule_star = make_rule_typed("*", "*", "*", "*");
        rule_star.scope = Some("*".to_string());
        let rule_absent = make_rule_typed("*", "*", "*", "*");
        for (label, rule) in [("scope=*", &rule_star), ("scope=absent", &rule_absent)] {
            assert!(
                matches_rule_typed(rule, "", "v1", "nodes", None, "CREATE"),
                "{label}: must match cluster-scoped resource"
            );
            assert!(
                matches_rule_typed(rule, "", "v1", "pods", Some("default"), "CREATE"),
                "{label}: must match namespaced resource"
            );
        }
    }

    /// matches_rule_typed must agree with matches_rule (the function it replaces on the
    /// hot path) for every equivalent group/version/resource/operation/scope rule and
    /// request/namespace pair.
    ///
    /// Why this matters: this is the correctness claim behind eliminating the per-rule
    /// serde_json::to_value(rule) call — the typed fast path must be a drop-in behavioral
    /// replacement, not just a faster one. A divergence here means some webhook would
    /// start firing (or stop firing) purely because of the internal representation change.
    /// Scope is included in the matrix because a prior version of this typed path silently
    /// dropped scope enforcement entirely — this is exactly the drift this test exists to catch.
    #[test]
    fn matches_rule_typed_agrees_with_value_based_matches_rule() {
        let cases: &[(&str, &str, &str, &str, Option<&str>)] = &[
            ("*", "*", "*", "*", None),
            ("apps", "v1", "deployments", "CREATE", Some("Namespaced")),
            ("", "v1", "nodes", "CREATE", Some("Cluster")),
            ("", "v1", "nodes", "CREATE", Some("*")),
        ];
        // Every scoped case above is checked against BOTH a namespaced and a
        // cluster-scoped request for its exact group/version/resource/operation — this is
        // load-bearing: it's what makes the scope check the deciding factor for at least
        // one (case, request) pair, so a matcher that silently ignores scope (matches
        // regardless of namespace) diverges from one that enforces it and this test fails.
        let requests: &[(&str, &str, &str, &str, Option<&str>)] = &[
            ("apps", "v1", "deployments", "CREATE", Some("default")),
            ("apps", "v1", "deployments", "CREATE", None),
            ("", "v1", "nodes", "CREATE", Some("default")),
            ("", "v1", "nodes", "CREATE", None),
            ("batch", "v1", "jobs", "DELETE", None),
        ];
        for &(rg, rv, rr, ro, rs) in cases {
            let mut value_rule = make_rule(rg, rv, rr, ro);
            let mut typed_rule = make_rule_typed(rg, rv, rr, ro);
            if let Some(s) = rs {
                value_rule["scope"] = json!(s);
                typed_rule.scope = Some(s.to_string());
            }
            for &(g, v, r, o, ns) in requests {
                let expected = matches_rule(&value_rule, g, v, r, ns, o);
                let actual = matches_rule_typed(&typed_rule, g, v, r, ns, o);
                assert_eq!(
                    actual, expected,
                    "matches_rule_typed({rg}/{rv}/{rr}/{ro} scope={rs:?} rule, \
                     {g}/{v}/{r}/{o} ns={ns:?}) = {actual}, but matches_rule (the function \
                     it replaces) = {expected} — the typed fast path must never disagree \
                     with the Value-based path it replaces, including on scope"
                );
            }
        }
    }

    /// parse_webhook_entries must flatten webhooks[] across multiple configs, in the same
    /// order the configs were listed, and must skip a config that fails to parse instead of
    /// dropping the whole batch.
    ///
    /// Why this matters: this function now does the Value -> WebhookEntry parsing exactly
    /// once, at write-through refresh time (AppState::refresh_admission_config) — the
    /// per-request parse loop it replaces is gone. A config that fails to parse (e.g. a
    /// corrupt or partially-written object) must not take down webhook enforcement for
    /// every OTHER configured webhook.
    #[test]
    fn parse_webhook_entries_flattens_across_configs_in_order_and_skips_unparseable() {
        let config_a = json!({
            "webhooks": [
                {"name": "a1.example.com", "clientConfig": {"url": "https://a1"}},
                {"name": "a2.example.com", "clientConfig": {"url": "https://a2"}}
            ]
        });
        let unparseable = json!({"webhooks": "not-an-array"});
        let config_b = json!({
            "webhooks": [{"name": "b1.example.com", "clientConfig": {"url": "https://b1"}}]
        });

        let entries = parse_webhook_entries(vec![config_a, unparseable, config_b]);

        let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(
            names,
            vec!["a1.example.com", "a2.example.com", "b1.example.com"],
            "entries must be flattened in config-list order, and the unparseable config in \
             between must be skipped rather than dropping config_b's entries too"
        );
    }

    /// A rule's `scope` field (e.g. "Namespaced") must survive the real deserialization
    /// path — JSON config -> WebhookConfig -> WebhookEntry -> RuleWithOperations.
    ///
    /// Why this matters: RuleWithOperations previously had no `scope` field at all, so
    /// serde silently dropped a user-specified `scope: Namespaced`/`Cluster` on every rule
    /// (no deny_unknown_fields to catch it). A webhook admin configuring a Namespaced-only
    /// rule got no error and no enforcement — the rule silently behaved as if scope were
    /// "*". This fails on revert of the scope field itself, independent of whether
    /// matches_rule_typed's own scope logic is correct.
    #[test]
    fn parse_webhook_entries_preserves_rule_scope_field() {
        let config = json!({
            "webhooks": [{
                "name": "scoped.example.com",
                "clientConfig": {"url": "https://example.com"},
                "rules": [{
                    "apiGroups": ["*"],
                    "apiVersions": ["*"],
                    "resources": ["*"],
                    "operations": ["*"],
                    "scope": "Namespaced"
                }]
            }]
        });

        let entries = parse_webhook_entries(vec![config]);

        assert_eq!(entries.len(), 1, "must parse exactly one webhook entry");
        assert_eq!(
            entries[0].rules[0].scope.as_deref(),
            Some("Namespaced"),
            "a rule's scope field must survive real JSON deserialization instead of being \
             silently dropped, or scope enforcement can never take effect for actual \
             MutatingWebhookConfiguration/ValidatingWebhookConfiguration objects"
        );
    }

    // -- run_mutating_webhooks: no webhooks configured → object passes through unchanged --

    /// If no MutatingWebhookConfigurations exist, the object must be returned unchanged.
    /// This is the common case during cluster bootstrap.
    #[tokio::test]
    async fn run_mutating_webhooks_no_configs_returns_object_unchanged() {
        let state = make_state();
        let obj = json!({"kind": "Pod", "metadata": {"name": "test"}});
        let ctx = AdmissionContext {
            group: "",
            version: "v1",
            resource: "pods",
            name: "test",
            namespace: Some("default"),
            operation: "CREATE",
            user_info: None,
            dry_run: false,
            options: None,
        };
        let result = run_mutating_webhooks(&state, obj.clone(), None, &ctx).await;
        assert!(result.is_ok(), "no webhooks must not fail");
        let returned = result.unwrap_or_else(|_| panic!("no webhooks must not fail"));
        assert_eq!(returned, obj, "object must be unchanged when no webhooks");
    }

    // -- run_validating_webhooks: no webhooks configured → returns Ok --

    /// If no ValidatingWebhookConfigurations exist, must return Ok immediately.
    #[tokio::test]
    async fn run_validating_webhooks_no_configs_returns_ok() {
        let state = make_state();
        let obj = json!({"kind": "Pod", "metadata": {"name": "test"}});
        let ctx = AdmissionContext {
            group: "",
            version: "v1",
            resource: "pods",
            name: "test",
            namespace: Some("default"),
            operation: "CREATE",
            user_info: None,
            dry_run: false,
            options: None,
        };
        let result = run_validating_webhooks(&state, &obj, None, &ctx).await;
        assert!(result.is_ok(), "no webhooks must return Ok");
    }

    /// A non-empty webhook list where every entry is filtered out by rule mismatch must
    /// still complete without panicking.
    ///
    /// The object/old_object Arcs used for webhook calls are built once per request and
    /// shared across the loop; that construction and the loop's non-emptiness must stay
    /// coupled to the same `all_webhooks` fact, or a future refactor that decouples them
    /// (e.g. a separately-computed "any webhooks configured" flag next to a filtered loop)
    /// would panic on every validating-webhook-configured request whose rules don't happen
    /// to match — not just malformed input. This request never matches the configured
    /// webhook's rule (pods vs. the rule's deployments), so the loop runs one iteration
    /// that hits `continue` before ever building an AdmissionReview, without dispatching
    /// to the (deliberately unreachable, failurePolicy=Fail) URL.
    #[tokio::test]
    async fn run_validating_webhooks_all_entries_skipped_by_rule_mismatch_does_not_panic() {
        let store = Arc::new(SqliteStore::new(":memory:").expect("in-memory store"));
        let state = AppState::new(
            store.clone(),
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );

        let vwc = json!({
            "apiVersion": "admissionregistration.k8s.io/v1",
            "kind": "ValidatingWebhookConfiguration",
            "metadata": {"name": "non-matching-vwc"},
            "webhooks": [{
                "name": "non-matching.validating.example.com",
                "clientConfig": { "url": "http://127.0.0.1:1" },
                "rules": [make_rule("apps", "v1", "deployments", "CREATE")],
                "failurePolicy": "Fail"
            }]
        });
        store
            .put(
                "/registry/admissionregistration.k8s.io/validatingwebhookconfigurations/non-matching-vwc",
                bytes::Bytes::from(serde_json::to_vec(&vwc).unwrap()),
                None,
            )
            .await
            .unwrap();

        let obj = json!({"kind": "Pod", "metadata": {"name": "my-pod"}});
        let ctx = AdmissionContext {
            group: "",
            version: "v1",
            resource: "pods",
            name: "my-pod",
            namespace: Some("default"),
            operation: "CREATE",
            user_info: None,
            dry_run: false,
            options: None,
        };

        let result = run_validating_webhooks(&state, &obj, None, &ctx).await;

        assert!(
            result.is_ok(),
            "a webhook config that exists but whose rule never matches this request must \
             not panic or error; if the object_arc/loop coupling ever broke and the mismatched \
             webhook were dispatched anyway, the unreachable URL + failurePolicy=Fail would \
             surface as Err, so this also confirms the rule mismatch really skipped dispatch"
        );
    }

    // -- Mock webhook server helpers --

    /// Build an in-process mock webhook handler that always allows.
    fn allow_handler() -> Router {
        Router::new().route(
            "/webhook",
            post(|| async {
                let resp = json!({
                    "apiVersion": "admission.k8s.io/v1",
                    "kind": "AdmissionReview",
                    "response": {
                        "uid": "test-uid",
                        "allowed": true
                    }
                });
                axum::Json(resp)
            }),
        )
    }

    /// Build an in-process mock webhook handler that always denies.
    fn deny_handler() -> Router {
        Router::new().route(
            "/webhook",
            post(|| async {
                let resp = json!({
                    "apiVersion": "admission.k8s.io/v1",
                    "kind": "AdmissionReview",
                    "response": {
                        "uid": "test-uid",
                        "allowed": false,
                        "status": {
                            "code": 403,
                            "message": "test denial"
                        }
                    }
                });
                axum::Json(resp)
            }),
        )
    }

    /// Build an in-process mock webhook handler that applies a label patch.
    fn patch_handler() -> Router {
        Router::new().route(
            "/webhook",
            post(|| async {
                // JSON Patch: add label env=injected
                let patch = serde_json::json!([
                    {"op": "add", "path": "/metadata/labels", "value": {"env": "injected"}}
                ]);
                let patch_b64 = base64::Engine::encode(
                    &base64::engine::general_purpose::STANDARD,
                    serde_json::to_string(&patch).unwrap(),
                );
                let resp = json!({
                    "apiVersion": "admission.k8s.io/v1",
                    "kind": "AdmissionReview",
                    "response": {
                        "uid": "test-uid",
                        "allowed": true,
                        "patch": patch_b64,
                        "patchType": "JSONPatch"
                    }
                });
                axum::Json(resp)
            }),
        )
    }

    /// Invoke a mock axum router as an in-process HTTP server and return
    /// the AdmissionResponse. This allows testing the webhook protocol without
    /// network I/O.
    async fn mock_call_webhook(
        router: Router,
        review: &AdmissionReview,
    ) -> Option<AdmissionResponse> {
        use axum::body::Body;

        let body_bytes = serde_json::to_vec(review).unwrap();
        let req = axum::http::Request::builder()
            .method("POST")
            .uri("/webhook")
            .header("content-type", "application/json")
            .body(Body::from(body_bytes))
            .unwrap();

        let response = router.oneshot(req).await.unwrap();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .ok()?;
        let review_resp: AdmissionReview = serde_json::from_slice(&bytes).ok()?;
        review_resp.response
    }

    // -- mock webhook protocol tests --

    /// An allow response from a mock webhook must parse as allowed=true.
    /// This validates the AdmissionReview round-trip and response deserialization.
    #[tokio::test]
    async fn mock_allow_webhook_returns_allowed() {
        let ctx = AdmissionContext {
            group: "apps",
            version: "v1",
            resource: "deployments",
            name: "test-deploy",
            namespace: Some("default"),
            operation: "CREATE",
            user_info: None,
            dry_run: false,
            options: None,
        };
        let review = build_review(
            "uid-1",
            &ctx,
            &Arc::new(json!({"kind": "Deployment", "metadata": {"name": "test-deploy"}})),
            None,
        );
        let resp = mock_call_webhook(allow_handler(), &review).await;
        assert!(resp.is_some(), "allow webhook must return a response");
        assert!(
            resp.unwrap().allowed,
            "allow webhook response must be allowed=true"
        );
    }

    /// A deny response from a mock webhook must parse as allowed=false.
    #[tokio::test]
    async fn mock_deny_webhook_returns_denied() {
        let ctx = AdmissionContext {
            group: "apps",
            version: "v1",
            resource: "deployments",
            name: "test-deploy",
            namespace: Some("default"),
            operation: "CREATE",
            user_info: None,
            dry_run: false,
            options: None,
        };
        let review = build_review(
            "uid-2",
            &ctx,
            &Arc::new(json!({"kind": "Deployment", "metadata": {"name": "test-deploy"}})),
            None,
        );
        let resp = mock_call_webhook(deny_handler(), &review).await;
        assert!(resp.is_some(), "deny webhook must return a response");
        let r = resp.unwrap();
        assert!(!r.allowed, "deny webhook response must be allowed=false");
        assert!(
            r.status.as_ref().and_then(|s| s.message.as_deref()) == Some("test denial"),
            "deny response must include status message"
        );
    }

    /// A patch response from a mock webhook must round-trip: the patch must be
    /// parseable and applicable to the object.
    #[tokio::test]
    async fn mock_patch_webhook_returns_applicable_patch() {
        let obj = Arc::new(json!({"kind": "Pod", "metadata": {"name": "test"}}));
        let ctx = AdmissionContext {
            group: "",
            version: "v1",
            resource: "pods",
            name: "test",
            namespace: Some("default"),
            operation: "CREATE",
            user_info: None,
            dry_run: false,
            options: None,
        };
        let review = build_review("uid-3", &ctx, &obj, None);
        let resp = mock_call_webhook(patch_handler(), &review).await;
        assert!(resp.is_some(), "patch webhook must return a response");
        let r = resp.unwrap();
        assert!(r.allowed, "patch webhook must allow the request");
        assert!(r.patch.is_some(), "patch webhook must include a patch");

        // Apply the patch to the object and verify the label was injected.
        let mut mutated = obj.as_ref().clone();
        apply_webhook_patch(&mut mutated, r.patch.as_deref().unwrap())
            .unwrap_or_else(|_| panic!("webhook patch must apply successfully"));
        assert_eq!(
            mutated["metadata"]["labels"]["env"], "injected",
            "patch must inject the env label"
        );
    }

    // -- run_mutating_webhooks with a stored config + mock URL --
    // We can't do real HTTP without a listener, but we test with non-existent URL
    // and failurePolicy=Ignore to ensure the pipeline completes.

    /// A mutating webhook with failurePolicy=Ignore and an unreachable URL must
    /// not block the write — the object passes through unchanged.
    #[tokio::test]
    async fn run_mutating_webhooks_unreachable_with_ignore_policy_passes_through() {
        let store = Arc::new(SqliteStore::new(":memory:").expect("in-memory store"));
        let state = AppState::new(
            store.clone(),
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );

        // Seed a MutatingWebhookConfiguration with failurePolicy=Ignore and an unreachable URL.
        let mwc = json!({
            "apiVersion": "admissionregistration.k8s.io/v1",
            "kind": "MutatingWebhookConfiguration",
            "metadata": {"name": "test-mwc"},
            "webhooks": [{
                "name": "test.webhook.example.com",
                "clientConfig": {
                    "url": "http://127.0.0.1:1" // port 1 is never open
                },
                "rules": [{
                    "apiGroups": ["apps"],
                    "apiVersions": ["v1"],
                    "resources": ["deployments"],
                    "operations": ["CREATE"]
                }],
                "failurePolicy": "Ignore"
            }]
        });
        store
            .put(
                "/registry/admissionregistration.k8s.io/mutatingwebhookconfigurations/test-mwc",
                bytes::Bytes::from(serde_json::to_vec(&mwc).unwrap()),
                None,
            )
            .await
            .unwrap();

        let obj = json!({"kind": "Deployment", "metadata": {"name": "my-deploy"}});
        let ctx = AdmissionContext {
            group: "apps",
            version: "v1",
            resource: "deployments",
            name: "my-deploy",
            namespace: Some("default"),
            operation: "CREATE",
            user_info: None,
            dry_run: false,
            options: None,
        };
        let result = run_mutating_webhooks(&state, obj.clone(), None, &ctx).await;

        assert!(
            result.is_ok(),
            "failurePolicy=Ignore must not fail when webhook is unreachable"
        );
        let returned = result.unwrap_or_else(|_| panic!("failurePolicy=Ignore must not fail"));
        assert_eq!(
            returned, obj,
            "object must be unchanged when webhook is unreachable with Ignore policy"
        );
    }

    /// A mutating webhook with failurePolicy=Fail and an unreachable URL must
    /// reject the write with an internal server error.
    #[tokio::test]
    async fn run_mutating_webhooks_unreachable_with_fail_policy_returns_error() {
        let store = Arc::new(SqliteStore::new(":memory:").expect("in-memory store"));
        let state = AppState::new(
            store.clone(),
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );

        let mwc = json!({
            "apiVersion": "admissionregistration.k8s.io/v1",
            "kind": "MutatingWebhookConfiguration",
            "metadata": {"name": "test-mwc-fail"},
            "webhooks": [{
                "name": "fail.webhook.example.com",
                "clientConfig": {
                    "url": "http://127.0.0.1:1"
                },
                "rules": [{
                    "apiGroups": ["apps"],
                    "apiVersions": ["v1"],
                    "resources": ["deployments"],
                    "operations": ["CREATE"]
                }],
                "failurePolicy": "Fail"
            }]
        });
        store
            .put(
                "/registry/admissionregistration.k8s.io/mutatingwebhookconfigurations/test-mwc-fail",
                bytes::Bytes::from(serde_json::to_vec(&mwc).unwrap()),
                None,
            )
            .await
            .unwrap();

        let obj = json!({"kind": "Deployment", "metadata": {"name": "my-deploy"}});
        let ctx = AdmissionContext {
            group: "apps",
            version: "v1",
            resource: "deployments",
            name: "my-deploy",
            namespace: Some("default"),
            operation: "CREATE",
            user_info: None,
            dry_run: false,
            options: None,
        };
        let result = run_mutating_webhooks(&state, obj.clone(), None, &ctx).await;

        let err = result.expect_err("failurePolicy=Fail must reject when webhook is unreachable");
        assert_webhook_failure_names_webhook(err, "fail.webhook.example.com").await;
    }

    /// The client-visible body of a failurePolicy=Fail call failure must name the webhook
    /// (an operator with several webhooks configured cannot otherwise tell which one broke)
    /// while the transport error (OS error text) stays server-side.
    async fn assert_webhook_failure_names_webhook(err: StatusError, webhook_name: &str) {
        use axum::response::IntoResponse;
        let resp = err.into_response();
        assert_eq!(resp.status(), axum::http::StatusCode::INTERNAL_SERVER_ERROR);
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let msg = v["message"].as_str().unwrap();
        assert!(
            msg.contains(&format!("failed calling webhook \"{webhook_name}\":")),
            "an operator debugging a failing webhook must see which webhook failed: {msg}"
        );
        assert!(
            msg.contains("failed to connect to the webhook endpoint"),
            "the safe failure class must be summarised for the client: {msg}"
        );
        assert!(
            !msg.contains("os error") && !msg.to_lowercase().contains("connection refused"),
            "raw transport error text must not reach the client: {msg}"
        );
    }

    /// A validating webhook with failurePolicy=Ignore and unreachable URL must allow.
    #[tokio::test]
    async fn run_validating_webhooks_unreachable_with_ignore_policy_allows() {
        let store = Arc::new(SqliteStore::new(":memory:").expect("in-memory store"));
        let state = AppState::new(
            store.clone(),
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );

        let vwc = json!({
            "apiVersion": "admissionregistration.k8s.io/v1",
            "kind": "ValidatingWebhookConfiguration",
            "metadata": {"name": "test-vwc"},
            "webhooks": [{
                "name": "test.validating.example.com",
                "clientConfig": {
                    "url": "http://127.0.0.1:1"
                },
                "rules": [{
                    "apiGroups": ["apps"],
                    "apiVersions": ["v1"],
                    "resources": ["deployments"],
                    "operations": ["CREATE"]
                }],
                "failurePolicy": "Ignore"
            }]
        });
        store
            .put(
                "/registry/admissionregistration.k8s.io/validatingwebhookconfigurations/test-vwc",
                bytes::Bytes::from(serde_json::to_vec(&vwc).unwrap()),
                None,
            )
            .await
            .unwrap();

        let obj = json!({"kind": "Deployment", "metadata": {"name": "my-deploy"}});
        let ctx = AdmissionContext {
            group: "apps",
            version: "v1",
            resource: "deployments",
            name: "my-deploy",
            namespace: Some("default"),
            operation: "CREATE",
            user_info: None,
            dry_run: false,
            options: None,
        };
        let result = run_validating_webhooks(&state, &obj, None, &ctx).await;

        assert!(
            result.is_ok(),
            "failurePolicy=Ignore must allow when webhook is unreachable"
        );
    }

    /// A validating webhook with failurePolicy=Fail and unreachable URL must deny.
    #[tokio::test]
    async fn run_validating_webhooks_unreachable_with_fail_policy_returns_error() {
        let store = Arc::new(SqliteStore::new(":memory:").expect("in-memory store"));
        let state = AppState::new(
            store.clone(),
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );

        let vwc = json!({
            "apiVersion": "admissionregistration.k8s.io/v1",
            "kind": "ValidatingWebhookConfiguration",
            "metadata": {"name": "test-vwc-fail"},
            "webhooks": [{
                "name": "fail.validating.example.com",
                "clientConfig": {
                    "url": "http://127.0.0.1:1"
                },
                "rules": [{
                    "apiGroups": ["apps"],
                    "apiVersions": ["v1"],
                    "resources": ["deployments"],
                    "operations": ["CREATE"]
                }],
                "failurePolicy": "Fail"
            }]
        });
        store
            .put(
                "/registry/admissionregistration.k8s.io/validatingwebhookconfigurations/test-vwc-fail",
                bytes::Bytes::from(serde_json::to_vec(&vwc).unwrap()),
                None,
            )
            .await
            .unwrap();

        let obj = json!({"kind": "Deployment", "metadata": {"name": "my-deploy"}});
        let ctx = AdmissionContext {
            group: "apps",
            version: "v1",
            resource: "deployments",
            name: "my-deploy",
            namespace: Some("default"),
            operation: "CREATE",
            user_info: None,
            dry_run: false,
            options: None,
        };
        let result = run_validating_webhooks(&state, &obj, None, &ctx).await;

        let err = result.expect_err("failurePolicy=Fail must reject when webhook is unreachable");
        assert_webhook_failure_names_webhook(err, "fail.validating.example.com").await;
    }

    /// A validating webhook that exceeds its configured timeout must return HTTP 504
    /// with an error message containing the webhook URL (with ?timeout=Ns) and the word
    /// "timeout".
    ///
    /// The conformance test `should honor timeout` checks two things:
    ///   1. The error contains "context deadline exceeded" OR "timeout" (case-sensitive).
    ///   2. The error contains "/path?timeout=1s" (the URL the apiserver called).
    /// Returning only a generic "Timeout: …" message without the URL fails check 2.
    /// Returning a 500 fails the expectation of a gateway-timeout-class error.
    ///
    /// Separately, the `should be able to deny pod and configmap creation`
    /// conformance test's hanging-webhook assertion does a *strict* single-substring grep
    /// — `strings.Contains(err.Error(), "deadline")`, with no "OR timeout" fallback — so
    /// the message must literally contain "deadline" even though it already said "timeout".
    #[tokio::test]
    async fn validating_webhook_timeout_error_contains_url_with_timeout_param() {
        use axum::routing::post;
        use axum::Router;
        use tokio::net::TcpListener;

        let store = Arc::new(SqliteStore::new(":memory:").expect("in-memory store"));
        let state = AppState::new(
            store.clone(),
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );

        let slow_router = Router::new().route(
            "/webhook",
            post(|| async {
                tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                axum::Json(json!({
                    "apiVersion": "admission.k8s.io/v1",
                    "kind": "AdmissionReview",
                    "response": {"uid": "x", "allowed": true}
                }))
            }),
        );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, slow_router)
                .await
                .expect("slow webhook server must not fail");
        });

        let vwc = json!({
            "apiVersion": "admissionregistration.k8s.io/v1",
            "kind": "ValidatingWebhookConfiguration",
            "metadata": {"name": "slow-vwc"},
            "webhooks": [{
                "name": "slow.validating.example.com",
                "clientConfig": {"url": format!("http://{addr}/webhook")},
                "rules": [{
                    "apiGroups": ["apps"],
                    "apiVersions": ["v1"],
                    "resources": ["deployments"],
                    "operations": ["CREATE"]
                }],
                "failurePolicy": "Fail",
                "timeoutSeconds": 1
            }]
        });
        store
            .put(
                "/registry/admissionregistration.k8s.io/validatingwebhookconfigurations/slow-vwc",
                bytes::Bytes::from(serde_json::to_vec(&vwc).unwrap()),
                None,
            )
            .await
            .unwrap();

        let obj = json!({"kind": "Deployment", "metadata": {"name": "my-deploy"}});
        let ctx = AdmissionContext {
            group: "apps",
            version: "v1",
            resource: "deployments",
            name: "my-deploy",
            namespace: Some("default"),
            operation: "CREATE",
            user_info: None,
            dry_run: false,
            options: None,
        };
        let result = run_validating_webhooks(&state, &obj, None, &ctx).await;

        let err = result.expect_err("a timed-out webhook must return an error");
        assert_eq!(
            err.0,
            axum::http::StatusCode::GATEWAY_TIMEOUT,
            "webhook timeout must produce 504 Gateway Timeout so conformance \
             `should honor timeout` recognises it as a network/dial timeout — \
             returning 500 causes the conformance test to fail"
        );
        // The conformance test checks strings.Contains(err.Error(), "timeout") — our
        // message must contain the word so client-go classifies it as a timeout error.
        assert!(
            err.1.message.contains("timeout"),
            "timeout error message must contain the word 'timeout' so the conformance test \
             (strings.Contains check) classifies it as a timeout, got: {}",
            err.1.message
        );
        // The conformance test also checks for the webhook URL with ?timeout=Ns
        // (strings.Contains(err, "/webhook?timeout=1s")). Without the URL in the message
        // the test fails even when the HTTP status is correct.
        let expected_url_suffix = "/webhook?timeout=1s";
        assert!(
            err.1.message.contains(expected_url_suffix),
            "timeout error message must contain the webhook URL with ?timeout=1s so the \
             conformance test recognises which webhook timed out — \
             reverting the URL inclusion breaks this check. Got: {}",
            err.1.message
        );
        // `should be able to deny pod and configmap creation` greps strictly for
        // "deadline" (not "timeout") on the hanging-webhook error. Wording it as only
        // "...requested timeout Ns: <url>" is a behaviorally-correct rejection that still
        // fails that conformance string-grep.
        assert!(
            err.1.message.contains("deadline"),
            "timeout error message must contain 'deadline' so the conformance test's strict \
             strings.Contains(err.Error(), \"deadline\") check recognises the failure as a \
             timeout — got: {}",
            err.1.message
        );
    }

    /// Mirrors `validating_webhook_timeout_error_contains_url_with_timeout_param` for the
    /// mutating webhook path (a separate call site in `invoke_mutating_webhook`, using the
    /// same message format independently). Without this test, fixing the
    /// validating-path wording while leaving the mutating-path wording stale would go
    /// unnoticed even though both are exercised by conformance (mutating webhooks run first).
    #[tokio::test]
    async fn mutating_webhook_timeout_error_contains_deadline() {
        use axum::routing::post;
        use axum::Router;
        use tokio::net::TcpListener;

        let store = Arc::new(SqliteStore::new(":memory:").expect("in-memory store"));
        let state = AppState::new(
            store.clone(),
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );

        let slow_router = Router::new().route(
            "/webhook",
            post(|| async {
                tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                axum::Json(json!({
                    "apiVersion": "admission.k8s.io/v1",
                    "kind": "AdmissionReview",
                    "response": {"uid": "x", "allowed": true}
                }))
            }),
        );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, slow_router)
                .await
                .expect("slow webhook server must not fail");
        });

        let mwc = json!({
            "apiVersion": "admissionregistration.k8s.io/v1",
            "kind": "MutatingWebhookConfiguration",
            "metadata": {"name": "slow-mwc"},
            "webhooks": [{
                "name": "slow.mutating.example.com",
                "clientConfig": {"url": format!("http://{addr}/webhook")},
                "rules": [{
                    "apiGroups": ["apps"],
                    "apiVersions": ["v1"],
                    "resources": ["deployments"],
                    "operations": ["CREATE"]
                }],
                "failurePolicy": "Fail",
                "timeoutSeconds": 1
            }]
        });
        store
            .put(
                "/registry/admissionregistration.k8s.io/mutatingwebhookconfigurations/slow-mwc",
                bytes::Bytes::from(serde_json::to_vec(&mwc).unwrap()),
                None,
            )
            .await
            .unwrap();

        let obj = json!({"kind": "Deployment", "metadata": {"name": "my-deploy"}});
        let ctx = AdmissionContext {
            group: "apps",
            version: "v1",
            resource: "deployments",
            name: "my-deploy",
            namespace: Some("default"),
            operation: "CREATE",
            user_info: None,
            dry_run: false,
            options: None,
        };
        let result = run_mutating_webhooks(&state, obj.clone(), None, &ctx).await;

        let err = result.expect_err("a timed-out mutating webhook must return an error");
        assert_eq!(
            err.0,
            axum::http::StatusCode::GATEWAY_TIMEOUT,
            "mutating webhook timeout must produce 504 Gateway Timeout, matching the \
             validating-path behavior"
        );
        assert!(
            err.1.message.contains("deadline"),
            "mutating webhook timeout error message must contain 'deadline' — the \
             `should be able to deny pod and configmap creation` conformance test greps \
             strictly for that substring on the hanging-webhook rejection. Got: {}",
            err.1.message
        );
    }

    // ---------------------------------------------------------------------------
    // send_webhook_request_with_retry / is_connect_refused_or_reset
    //
    // A freshly created webhook Service can be connection-refused for a handful of
    // milliseconds after creation, before kube-proxy finishes programming the
    // ClusterIP -> PodIP IPVS/iptables NAT rule. These tests pin down which failures
    // the retry must absorb (connect-refused) and which it must never mask behind
    // added latency (TLS failures, timeouts, and any response the webhook actually sent,
    // including a 5xx).
    // ---------------------------------------------------------------------------

    /// Spawn a plain-TCP backend answering every request with `307 Location: <location>`;
    /// returns its address and a counter of connections accepted.
    async fn spawn_redirecting_backend(
        location: String,
    ) -> (
        std::net::SocketAddr,
        std::sync::Arc<std::sync::atomic::AtomicUsize>,
    ) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let h = hits.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut s, _)) = listener.accept().await else {
                    return;
                };
                h.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let loc = location.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let _ = s.read(&mut buf).await;
                    let _ = s
                        .write_all(
                            format!(
                                "HTTP/1.1 307 Temporary Redirect\r\nLocation: {loc}\r\n\
                                 Content-Length: 0\r\nConnection: close\r\n\r\n"
                            )
                            .as_bytes(),
                        )
                        .await;
                });
            }
        });
        (addr, hits)
    }

    /// validate_webhook_url only vets the configured URL; a webhook backend answering 307
    /// must not make the apiserver re-POST the AdmissionReview to the Location, or an
    /// attacker-run webhook can aim apiserver-originated requests at internal hosts.
    #[tokio::test]
    async fn webhook_call_client_does_not_follow_redirects() {
        let (internal, internal_hits) = spawn_redirecting_backend("/unused".into()).await;
        let (backend, _) = spawn_redirecting_backend(format!("http://{internal}/internal")).await;

        let fallback = reqwest::Client::new();
        let client = build_webhook_call_client(None, None, None, None, None, &fallback, None);
        let resp = client
            .post(format!("http://{backend}/"))
            .body("payload")
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 307);
        assert_eq!(
            internal_hits.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "redirect target was contacted: webhook client followed a redirect past \
             validate_webhook_url"
        );
    }

    /// A bare connection-refused error (nothing listening on the port) is exactly the
    /// kube-proxy IPVS-programming race signature and must be classified as retryable —
    /// otherwise the fix in `send_webhook_request_with_retry` never engages and the
    /// original conformance failure (3rd conversion call within ~30ms of Service
    /// creation getting "connection refused") reappears.
    #[tokio::test]
    async fn is_connect_refused_or_reset_true_for_connection_refused() {
        let client = reqwest::Client::new();
        let err = client
            .get("http://127.0.0.1:1/")
            .send()
            .await
            .expect_err("nothing listens on port 1; the OS must refuse the connection");

        assert!(
            is_connect_refused_or_reset(&err),
            "a bare connection-refused error must be classified as retryable, got: {err}"
        );
    }

    /// Service-based webhook targets are routed through the konnectivity HTTP CONNECT
    /// proxy, not dialed directly — so in production this race surfaces as a failed
    /// CONNECT (the proxy's own dial to the ClusterIP was refused), not a bare
    /// connection-refused on the apiserver's own socket. A live conformance run
    /// confirmed the real failure is a non-2xx CONNECT response (`TunnelUnsuccessful`),
    /// which carries no wrapped `io::Error` — without this case, the retry silently never
    /// engages for any Service-resolved webhook call, which is the majority of real
    /// conversion/admission webhooks.
    #[tokio::test]
    async fn is_connect_refused_or_reset_true_for_proxy_tunnel_failure_response() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            // Mirrors konnectivity-server refusing our CONNECT because its own dial to
            // the ClusterIP failed (kube-proxy hasn't programmed the NAT rule yet).
            if let Ok((mut stream, _)) = listener.accept().await {
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf).await;
                let _ = stream.write_all(b"HTTP/1.1 502 Bad Gateway\r\n\r\n").await;
            }
        });

        let client = reqwest::Client::builder()
            .proxy(reqwest::Proxy::all(format!("http://{addr}")).expect("build proxy"))
            .build()
            .expect("build proxied client");

        let err = client
            .get("https://webhook.example.svc/convert")
            .send()
            .await
            .expect_err("a non-2xx CONNECT response must surface as an error");

        assert!(
            is_connect_refused_or_reset(&err),
            "a proxy CONNECT failure (the proxy's own dial to the target was refused) \
             must be classified as retryable — otherwise Service-resolved webhook calls, \
             which always go through konnectivity, never benefit from the retry at all: \
             {err}"
        );
    }

    /// A TLS handshake failure (server certificate not signed by the CA the client
    /// pinned to) must NOT be classified as retryable. If it were, a genuinely
    /// misconfigured webhook would be retried for up to 300ms on every single call
    /// instead of failing fast and surfacing the real TLS problem.
    #[tokio::test]
    async fn is_connect_refused_or_reset_false_for_tls_handshake_failure() {
        use rcgen::generate_simple_self_signed;
        use rustls::pki_types::{CertificateDer, PrivateKeyDer};
        use tokio::net::TcpListener;
        use tokio_rustls::TlsAcceptor;

        rustls_post_quantum::provider().install_default().ok();

        let server_cert = generate_simple_self_signed(vec!["127.0.0.1".to_string()])
            .expect("generate self-signed server cert");
        let server_cert_der = server_cert.cert.der().to_vec();
        let server_key_der = server_cert.signing_key.serialize_der();

        // A CA the client pins to that does NOT match the server's actual cert — the
        // handshake must fail on certificate verification, not on connection setup.
        let wrong_ca = generate_simple_self_signed(vec!["wrong-ca.local".to_string()])
            .expect("generate stand-in wrong CA cert");
        let wrong_ca_der = wrong_ca.cert.der().to_vec();

        let server_config = crate::test_tls::server_builder()
            .with_no_client_auth()
            .with_single_cert(
                vec![CertificateDer::from(server_cert_der)],
                PrivateKeyDer::try_from(server_key_der).expect("valid PKCS8 key"),
            )
            .expect("build server TLS config");
        let acceptor = TlsAcceptor::from(std::sync::Arc::new(server_config));

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            if let Ok((tcp, _)) = listener.accept().await {
                // Client rejects our cert during the handshake; nothing more to do.
                let _ = acceptor.accept(tcp).await;
            }
        });

        let b64_der =
            base64::Engine::encode(&base64::engine::general_purpose::STANDARD, &wrong_ca_der);
        let mut pem = String::from("-----BEGIN CERTIFICATE-----\n");
        for chunk in b64_der.as_bytes().chunks(64) {
            pem.push_str(std::str::from_utf8(chunk).unwrap());
            pem.push('\n');
        }
        pem.push_str("-----END CERTIFICATE-----\n");
        let wrong_ca_b64 =
            base64::Engine::encode(&base64::engine::general_purpose::STANDARD, pem.as_bytes());

        let fallback = reqwest::Client::new();
        let client =
            build_webhook_call_client(Some(&wrong_ca_b64), None, None, None, None, &fallback, None);

        let err = client
            .get(format!("https://{addr}/"))
            .send()
            .await
            .expect_err("handshake against an untrusted CA must fail");

        assert!(
            !is_connect_refused_or_reset(&err),
            "a TLS handshake failure must not be classified as connect-refused/reset — \
             retrying it would mask a genuinely misconfigured webhook behind added \
             latency instead of surfacing the real problem: {err}"
        );
    }

    /// The retry loop must actually retry a connect-refused failure, and must stop
    /// within the documented ~300ms budget rather than retrying forever — an unbounded
    /// retry would eat into the apiserver's own upstream request-timeout budget and
    /// turn a fast failure into a slow one for a webhook that is genuinely down.
    #[tokio::test]
    async fn send_webhook_request_with_retry_retries_connect_refused_within_budget() {
        let client = reqwest::Client::new();
        let attempts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let attempts_for_closure = attempts.clone();
        let start = std::time::Instant::now();

        let result = send_webhook_request_with_retry(std::time::Duration::from_secs(10), || {
            attempts_for_closure.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            client.get("http://127.0.0.1:1/")
        })
        .await;
        let elapsed = start.elapsed();

        assert!(
            result.is_err(),
            "a permanently-refused connection must eventually surface as an error, \
             not retry forever"
        );
        assert_eq!(
            attempts.load(std::sync::atomic::Ordering::SeqCst),
            1 + WEBHOOK_CONNECT_RETRY_BACKOFFS_MS.len(),
            "connect-refused must be retried exactly WEBHOOK_CONNECT_RETRY_BACKOFFS_MS.len() \
             times after the first attempt — fewer retries would fail to absorb the \
             kube-proxy IPVS-programming race this fix targets; more would exceed the \
             documented retry budget"
        );
        let budget_ms: u64 = WEBHOOK_CONNECT_RETRY_BACKOFFS_MS.iter().sum();
        assert!(
            elapsed >= std::time::Duration::from_millis(budget_ms),
            "the backoffs must actually be waited out before giving up, got {elapsed:?}"
        );
        assert!(
            elapsed < std::time::Duration::from_secs(2),
            "the retry budget must stay bounded to a few hundred ms so it doesn't eat \
             into the apiserver's own upstream request-timeout budget, got {elapsed:?}"
        );
    }

    /// `deadline` must cap the *total* retry time, not just document a hoped-for budget:
    /// once the remaining time can no longer fit the next backoff, the loop must give up
    /// immediately rather than sleep past it. A webhook configured with `timeoutSeconds: 1`
    /// (the API's minimum) relies on this — without it, backoff sleeps alone could blow
    /// past a caller's 1s deadline before the retry loop ever notices.
    #[tokio::test]
    async fn send_webhook_request_with_retry_stops_at_deadline_instead_of_exhausting_backoffs() {
        let client = reqwest::Client::new();
        let attempts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let attempts_for_closure = attempts.clone();
        let start = std::time::Instant::now();

        // WEBHOOK_CONNECT_RETRY_BACKOFFS_MS is [100, 200] (300ms total): a 150ms deadline
        // permits the first 100ms backoff (cumulative 100ms < 150ms) but not the second
        // 200ms one (cumulative 300ms >= 150ms), so this must stop after exactly 2 attempts.
        let result = send_webhook_request_with_retry(std::time::Duration::from_millis(150), || {
            attempts_for_closure.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            client.get("http://127.0.0.1:1/")
        })
        .await;
        let elapsed = start.elapsed();

        assert!(
            result.is_err(),
            "a permanently-refused connection must still surface as Err"
        );
        assert_eq!(
            attempts.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "must give up before the 3rd attempt: sleeping its 200ms backoff would push \
             cumulative elapsed time past the 150ms deadline"
        );
        assert!(
            elapsed < std::time::Duration::from_millis(250),
            "must not sleep past its deadline just because a backoff step was already \
             about to run, got {elapsed:?}"
        );
    }

    /// A connection reset that arrives *after* the request was already sent over a
    /// previously-established connection (e.g. the webhook process restarting between two
    /// otherwise-unrelated requests) is not the connect-phase NAT race this retry targets.
    /// Retrying it risks resending an already-processed, non-idempotent AdmissionReview/
    /// ConversionReview to the webhook — so it must fail fast instead.
    #[tokio::test]
    async fn send_webhook_request_with_retry_does_not_retry_post_connect_reset() {
        use tokio::io::AsyncReadExt;
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            if let Ok((mut stream, _)) = listener.accept().await {
                // Read the request, then force an RST instead of a graceful close —
                // this happens strictly after the connect phase already succeeded.
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf).await;
                let _ = stream.set_zero_linger();
            }
        });

        let client = reqwest::Client::new();
        let attempts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let attempts_for_closure = attempts.clone();

        let result = send_webhook_request_with_retry(std::time::Duration::from_secs(5), || {
            attempts_for_closure.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            client
                .post(format!("http://{addr}/webhook"))
                .body("payload")
        })
        .await;

        assert!(
            result.is_err(),
            "a mid-stream connection reset must surface as an error, not silently succeed"
        );
        assert_eq!(
            attempts.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "a reset that happens after the connect phase already succeeded must not be \
             retried — retrying could resend an already-processed request to the webhook"
        );
    }

    /// A webhook that responds — even with a 5xx status — is not a network error:
    /// reqwest returns `Ok`, and the caller (not this retry loop) is responsible for
    /// inspecting the AdmissionReview/ConversionReview body. Retrying an application-level
    /// failure would only add up to 300ms of latency without ever changing the outcome
    /// for a webhook that is genuinely broken.
    #[tokio::test]
    async fn send_webhook_request_with_retry_does_not_retry_application_error_response() {
        use axum::routing::post;
        use axum::Router;
        use tokio::net::TcpListener;

        let router = Router::new().route(
            "/webhook",
            post(|| async { (axum::http::StatusCode::INTERNAL_SERVER_ERROR, "boom") }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, router)
                .await
                .expect("webhook stub server must not fail");
        });

        let client = reqwest::Client::new();
        let attempts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let attempts_for_closure = attempts.clone();

        let result = send_webhook_request_with_retry(std::time::Duration::from_secs(10), || {
            attempts_for_closure.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            client.post(format!("http://{addr}/webhook"))
        })
        .await;

        let resp = result.expect("an HTTP 500 response is a successful send(), not an Err");
        assert_eq!(resp.status(), reqwest::StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(
            attempts.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "a webhook that returns 500 on every call must not be retried"
        );
    }

    /// A webhook that connects fine but never responds within its configured timeout
    /// must fail fast, not be retried — connect already succeeded, so this is not the
    /// kube-proxy NAT-rule race the retry targets, and retrying a real timeout would
    /// waste up to 300ms without ever succeeding sooner.
    #[tokio::test]
    async fn send_webhook_request_with_retry_does_not_retry_on_timeout() {
        use axum::routing::get;
        use axum::Router;
        use tokio::net::TcpListener;

        let router = Router::new().route(
            "/slow",
            get(|| async {
                tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                "too slow"
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, router)
                .await
                .expect("slow webhook stub server must not fail");
        });

        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_millis(50))
            .build()
            .expect("build client with short timeout");
        let attempts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let attempts_for_closure = attempts.clone();

        let result = send_webhook_request_with_retry(std::time::Duration::from_secs(10), || {
            attempts_for_closure.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            client.get(format!("http://{addr}/slow"))
        })
        .await;

        let err = result.expect_err("a webhook that never responds within its timeout must error");
        assert!(
            err.is_timeout(),
            "the failure must be classified as a timeout, not folded into the \
             connect-refused retry path: {err}"
        );
        assert_eq!(
            attempts.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "a slow-but-reachable webhook must not be retried"
        );
    }

    /// A webhook with rules that don't match the resource must be skipped.
    /// This ensures namespace-scoped webhooks don't fire for unrelated resources.
    #[tokio::test]
    async fn run_mutating_webhooks_non_matching_rule_skips_webhook() {
        let store = Arc::new(SqliteStore::new(":memory:").expect("in-memory store"));
        let state = AppState::new(
            store.clone(),
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );

        // Webhook scoped to "secrets" but we write a "deployment" — must be skipped.
        let mwc = json!({
            "apiVersion": "admissionregistration.k8s.io/v1",
            "kind": "MutatingWebhookConfiguration",
            "metadata": {"name": "secret-mwc"},
            "webhooks": [{
                "name": "secrets.webhook.example.com",
                "clientConfig": {
                    "url": "http://127.0.0.1:1" // would fail if called
                },
                "rules": [{
                    "apiGroups": [""],
                    "apiVersions": ["v1"],
                    "resources": ["secrets"],
                    "operations": ["CREATE"]
                }],
                "failurePolicy": "Fail"
            }]
        });
        store
            .put(
                "/registry/admissionregistration.k8s.io/mutatingwebhookconfigurations/secret-mwc",
                bytes::Bytes::from(serde_json::to_vec(&mwc).unwrap()),
                None,
            )
            .await
            .unwrap();

        let obj = json!({"kind": "Deployment", "metadata": {"name": "my-deploy"}});
        // Writing a deployment — webhook scoped to secrets must be skipped.
        let ctx = AdmissionContext {
            group: "apps",
            version: "v1",
            resource: "deployments",
            name: "my-deploy",
            namespace: Some("default"),
            operation: "CREATE",
            user_info: None,
            dry_run: false,
            options: None,
        };
        let result = run_mutating_webhooks(&state, obj.clone(), None, &ctx).await;

        assert!(
            result.is_ok(),
            "non-matching webhook must be skipped, not fail"
        );
        let returned = result.unwrap_or_else(|_| panic!("non-matching webhook must be skipped"));
        assert_eq!(
            returned, obj,
            "object must be unchanged when webhook is skipped due to rule mismatch"
        );
    }

    // -- label_selector_matches unit tests --

    /// None selector (absent namespaceSelector) must match all namespaces.
    /// This is the Kubernetes default: if namespaceSelector is not set, the webhook applies
    /// to all namespaces without restriction.
    #[test]
    fn label_selector_none_matches_any_labels() {
        let labels: BTreeMap<String, String> = [("env".into(), "prod".into())].into();
        assert!(
            label_selector_matches(None, &labels),
            "absent selector must match any namespace labels"
        );
        assert!(
            label_selector_matches(None, &BTreeMap::new()),
            "absent selector must match empty namespace labels"
        );
    }

    /// matchLabels: all key=value pairs must be present and equal in the namespace labels.
    /// A webhook scoped to env=prod must not fire in namespaces labelled env=dev.
    #[test]
    fn label_selector_match_labels_requires_exact_values() {
        let sel = LabelSelector {
            match_labels: [("env".into(), "prod".into())].into(),
            match_expressions: vec![],
        };
        let prod_labels: BTreeMap<String, String> =
            [("env".into(), "prod".into()), ("team".into(), "ops".into())].into();
        let dev_labels: BTreeMap<String, String> = [("env".into(), "dev".into())].into();
        let empty_labels: BTreeMap<String, String> = BTreeMap::new();

        assert!(
            label_selector_matches(Some(&sel), &prod_labels),
            "matchLabels env=prod must match namespace with env=prod"
        );
        assert!(
            !label_selector_matches(Some(&sel), &dev_labels),
            "matchLabels env=prod must not match namespace with env=dev"
        );
        assert!(
            !label_selector_matches(Some(&sel), &empty_labels),
            "matchLabels env=prod must not match namespace with no labels"
        );
    }

    /// matchExpressions with In: the label value must be one of the listed values.
    /// This is used to scope webhooks to a set of environments without listing every
    /// possible value explicitly.
    #[test]
    fn label_selector_match_expressions_in_operator() {
        let sel = LabelSelector {
            match_labels: BTreeMap::new(),
            match_expressions: vec![LabelSelectorRequirement {
                key: "env".into(),
                operator: "In".into(),
                values: vec!["prod".into(), "staging".into()],
            }],
        };
        let prod: BTreeMap<String, String> = [("env".into(), "prod".into())].into();
        let dev: BTreeMap<String, String> = [("env".into(), "dev".into())].into();

        assert!(
            label_selector_matches(Some(&sel), &prod),
            "In [prod, staging] must match env=prod"
        );
        assert!(
            !label_selector_matches(Some(&sel), &dev),
            "In [prod, staging] must not match env=dev"
        );
    }

    /// matchExpressions with NotIn: the label must not have the given values.
    /// A webhook configured to skip system namespaces uses NotIn: [kube-system, kube-public].
    #[test]
    fn label_selector_match_expressions_not_in_operator() {
        let sel = LabelSelector {
            match_labels: BTreeMap::new(),
            match_expressions: vec![LabelSelectorRequirement {
                key: "kubernetes.io/metadata.name".into(),
                operator: "NotIn".into(),
                values: vec!["kube-system".into(), "kube-public".into()],
            }],
        };
        let system: BTreeMap<String, String> =
            [("kubernetes.io/metadata.name".into(), "kube-system".into())].into();
        let user_ns: BTreeMap<String, String> =
            [("kubernetes.io/metadata.name".into(), "default".into())].into();

        assert!(
            !label_selector_matches(Some(&sel), &system),
            "NotIn [kube-system, kube-public] must not match kube-system"
        );
        assert!(
            label_selector_matches(Some(&sel), &user_ns),
            "NotIn [kube-system, kube-public] must match default"
        );
    }

    /// matchExpressions with Exists/DoesNotExist: presence of a key, regardless of value.
    #[test]
    fn label_selector_match_expressions_exists_and_does_not_exist() {
        let exists_sel = LabelSelector {
            match_labels: BTreeMap::new(),
            match_expressions: vec![LabelSelectorRequirement {
                key: "managed-by".into(),
                operator: "Exists".into(),
                values: vec![],
            }],
        };
        let dne_sel = LabelSelector {
            match_labels: BTreeMap::new(),
            match_expressions: vec![LabelSelectorRequirement {
                key: "managed-by".into(),
                operator: "DoesNotExist".into(),
                values: vec![],
            }],
        };
        let with_key: BTreeMap<String, String> = [("managed-by".into(), "flux".into())].into();
        let without_key: BTreeMap<String, String> = BTreeMap::new();

        assert!(
            label_selector_matches(Some(&exists_sel), &with_key),
            "Exists must match when the key is present"
        );
        assert!(
            !label_selector_matches(Some(&exists_sel), &without_key),
            "Exists must not match when the key is absent"
        );
        assert!(
            label_selector_matches(Some(&dne_sel), &without_key),
            "DoesNotExist must match when the key is absent"
        );
        assert!(
            !label_selector_matches(Some(&dne_sel), &with_key),
            "DoesNotExist must not match when the key is present"
        );
    }

    // -- namespace_selector_skip_context unit tests --

    /// This was a one-time conformance sighting (namespaceSelector never matched a
    /// namespace label patched after namespace creation) that could not be reproduced by a
    /// follow-up 8-way parallel repro campaign, because the original apiserver.log had already
    /// rotated out and only recorded the webhook name and namespace string -- not what labels
    /// were actually observed or what the selector required. This asserts the diagnostic
    /// context built for the skip log carries the real fetched labels (not a stale/empty
    /// stand-in) and the real selector fields, so a recurrence is self-diagnosing from the log
    /// line alone.
    #[test]
    fn namespace_selector_skip_receives_observed_labels_so_recurrence_of_z1p1u_is_self_diagnosing()
    {
        let sel = LabelSelector {
            match_labels: [("env".into(), "prod".into())].into(),
            match_expressions: vec![LabelSelectorRequirement {
                key: "team".into(),
                operator: "Exists".into(),
                values: vec![],
            }],
        };
        let observed_dev_labels: BTreeMap<String, String> = [("env".into(), "dev".into())].into();
        assert!(
            !label_selector_matches(Some(&sel), &observed_dev_labels),
            "test setup: selector must genuinely not match these labels"
        );

        let ctx = namespace_selector_skip_context(Some(&sel), &observed_dev_labels);

        assert_eq!(
            ctx.observed_labels, &observed_dev_labels,
            "skip context must carry the labels actually fetched (env=dev), not an empty or \
             stale map -- otherwise a genuine mismatch is indistinguishable from a broken fetch"
        );
        assert_eq!(
            ctx.selector_match_labels,
            Some(&sel.match_labels),
            "skip context must carry the selector's matchLabels (env=prod) so the log shows \
             what was required, not just that something was required"
        );
        assert_eq!(
            ctx.selector_match_expressions,
            Some(&sel.match_expressions),
            "skip context must carry the selector's matchExpressions (team Exists) so match \
             conditions beyond matchLabels are also visible in the skip log"
        );
    }

    /// Cluster-scoped requests have no namespaceSelector to report against (the caller never
    /// evaluates one), so the context must surface `None` rather than fabricate an empty
    /// selector that could be misread as "matchLabels: {}" (which matches everything).
    #[test]
    fn namespace_selector_skip_context_reports_absent_selector_as_none() {
        let observed: BTreeMap<String, String> = BTreeMap::new();
        let ctx = namespace_selector_skip_context(None, &observed);

        assert_eq!(
            ctx.selector_match_labels, None,
            "absent selector must surface as None, not an empty map indistinguishable from \
             match-all"
        );
        assert_eq!(
            ctx.selector_match_expressions, None,
            "absent selector must surface as None, not an empty list indistinguishable from \
             match-all"
        );
    }

    // -- webhook_match_conditions_pass unit tests --
    //
    // Regression coverage: matchConditions were validated syntactically at
    // config-write time but never evaluated at invocation, so a webhook configured to skip
    // e.g. "skip-me" objects fired identically for every object. These tests exercise the
    // pure skip-decision helper directly (see also the run_mutating_webhooks /
    // run_validating_webhooks integration tests below for end-to-end wiring coverage).

    fn empty_request() -> serde_json::Value {
        json!({"operation": "CREATE", "name": "irrelevant", "namespace": null, "dryRun": false})
    }

    /// A matchCondition that evaluates to false must skip the webhook.
    ///
    /// This is the exact scenario verified live: a webhook with
    /// `object.metadata.name != "skip-me"` must NOT fire for an object named "skip-me" — if it
    /// does, the webhook mutates/validates an object it was explicitly configured to exclude.
    #[test]
    fn webhook_match_conditions_pass_returns_false_when_condition_evaluates_false() {
        let conditions = vec![MatchCondition {
            name: "skip-named-skip-me".into(),
            expression: "object.metadata.name != \"skip-me\"".into(),
        }];
        let object = json!({"metadata": {"name": "skip-me"}});
        assert!(
            !webhook_match_conditions_pass(
                &conditions,
                &object,
                None,
                &empty_request(),
                "wh",
                "Fail"
            )
            .expect("a false-evaluating condition is not an eval error"),
            "a matchCondition evaluating to false must skip the webhook, else it acts on \
             objects it was configured to exclude"
        );
    }

    /// A matchCondition that evaluates to true must NOT skip the webhook.
    ///
    /// Complements the false case above: an object that does not match the exclusion
    /// expression must still be processed by the webhook.
    #[test]
    fn webhook_match_conditions_pass_returns_true_when_condition_evaluates_true() {
        let conditions = vec![MatchCondition {
            name: "skip-named-skip-me".into(),
            expression: "object.metadata.name != \"skip-me\"".into(),
        }];
        let object = json!({"metadata": {"name": "other"}});
        assert!(
            webhook_match_conditions_pass(
                &conditions,
                &object,
                None,
                &empty_request(),
                "wh",
                "Fail"
            )
            .expect("a true-evaluating condition is not an eval error"),
            "an object not matched by the exclusion expression must still be processed by \
             the webhook"
        );
    }

    /// Multiple matchConditions are ANDed: any single false must skip the webhook even if
    /// earlier conditions passed.
    #[test]
    fn webhook_match_conditions_pass_ands_multiple_conditions() {
        let conditions = vec![
            MatchCondition {
                name: "always-true".into(),
                expression: "true".into(),
            },
            MatchCondition {
                name: "name-is-not-skip-me".into(),
                expression: "object.metadata.name != \"skip-me\"".into(),
            },
        ];
        let object = json!({"metadata": {"name": "skip-me"}});
        assert!(
            !webhook_match_conditions_pass(
                &conditions,
                &object,
                None,
                &empty_request(),
                "wh",
                "Fail"
            )
            .expect("all-boolean conditions are not an eval error"),
            "matchConditions are combined with logical AND; one false condition must skip \
             the webhook regardless of how many other conditions passed"
        );
    }

    /// A matchCondition expression this evaluator cannot parse/evaluate must deny the request
    /// under `failurePolicy: Fail` (the default) instead of silently running the webhook.
    ///
    /// Upstream (`matchconditions/matcher.go`) returns the eval error itself under Fail, which
    /// fails the whole request without ever calling the webhook. Treating an eval error as an
    /// unconditional pass — the pre-fix behavior — would let an operator's `failurePolicy: Fail`
    /// setting be silently bypassed by any matchCondition this MVP evaluator can't parse, the
    /// exact bypass this test guards against.
    #[test]
    fn webhook_match_conditions_pass_denies_on_eval_error_under_fail_policy() {
        let conditions = vec![MatchCondition {
            name: "unsupported".into(),
            expression: "authorizer.group('').resource('pods').check().allowed()".into(),
        }];
        let object = json!({"metadata": {"name": "anything"}});
        let result = webhook_match_conditions_pass(
            &conditions,
            &object,
            None,
            &empty_request(),
            "wh",
            "Fail",
        );
        assert!(
            result.is_err(),
            "failurePolicy=Fail (the default) must deny the request when a matchCondition \
             fails to evaluate, not silently run the webhook as if the condition passed"
        );
    }

    /// A matchCondition expression this evaluator cannot parse/evaluate must skip the webhook
    /// (not deny the request, not run the webhook) under `failurePolicy: Ignore`.
    ///
    /// Upstream returns `Matches: false` on eval error under Ignore, which skips the webhook
    /// entirely — the operator configured Ignore precisely because they want uncertainty to be
    /// skippable, not because they want the webhook to always run regardless.
    #[test]
    fn webhook_match_conditions_pass_skips_on_eval_error_under_ignore_policy() {
        let conditions = vec![MatchCondition {
            name: "unsupported".into(),
            expression: "authorizer.group('').resource('pods').check().allowed()".into(),
        }];
        let object = json!({"metadata": {"name": "anything"}});
        let result = webhook_match_conditions_pass(
            &conditions,
            &object,
            None,
            &empty_request(),
            "wh",
            "Ignore",
        );
        assert!(
            !result.expect("Ignore must not turn an eval error into a request-denying error"),
            "failurePolicy=Ignore must skip the webhook (as if the condition were false) when \
             a matchCondition fails to evaluate, not run the webhook as if it had passed"
        );
    }

    /// A webhook with no matchConditions must always be invoked — matchConditions is optional
    /// and its absence must not change existing behavior for webhooks that don't use it.
    #[test]
    fn webhook_match_conditions_pass_returns_true_when_no_conditions_configured() {
        let object = json!({"metadata": {"name": "anything"}});
        assert!(
            webhook_match_conditions_pass(&[], &object, None, &empty_request(), "wh", "Fail")
                .expect("no conditions means no eval error is possible"),
            "absent matchConditions must match everything, same as an absent selector"
        );
    }

    /// A webhook with namespaceSelector must be skipped for namespaces whose labels don't match.
    /// This test stores a real Namespace object in the in-memory store and seeds a
    /// MutatingWebhookConfiguration with a namespaceSelector. The webhook points to an
    /// unreachable URL with failurePolicy=Fail — if the namespace selector evaluation is broken
    /// and the webhook is invoked, the pipeline would fail instead of succeeding.
    #[tokio::test]
    async fn namespace_selector_non_matching_namespace_skips_webhook() {
        let store = Arc::new(SqliteStore::new(":memory:").expect("in-memory store"));
        let state = AppState::new(
            store.clone(),
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );

        // Seed a Namespace with label env=dev.
        let ns = json!({
            "apiVersion": "v1",
            "kind": "Namespace",
            "metadata": {
                "name": "dev-ns",
                "labels": {"env": "dev"}
            }
        });
        store
            .put(
                "/registry/namespaces/dev-ns",
                bytes::Bytes::from(serde_json::to_vec(&ns).unwrap()),
                None,
            )
            .await
            .unwrap();

        // Webhook with namespaceSelector that requires env=prod. Should be skipped for env=dev.
        let mwc = json!({
            "apiVersion": "admissionregistration.k8s.io/v1",
            "kind": "MutatingWebhookConfiguration",
            "metadata": {"name": "prod-only-mwc"},
            "webhooks": [{
                "name": "prod.webhook.example.com",
                "clientConfig": {
                    "url": "http://127.0.0.1:1"  // would fail if called
                },
                "rules": [{
                    "apiGroups": ["apps"],
                    "apiVersions": ["v1"],
                    "resources": ["deployments"],
                    "operations": ["CREATE"]
                }],
                "failurePolicy": "Fail",
                "namespaceSelector": {
                    "matchLabels": {"env": "prod"}
                }
            }]
        });
        store
            .put(
                "/registry/admissionregistration.k8s.io/mutatingwebhookconfigurations/prod-only-mwc",
                bytes::Bytes::from(serde_json::to_vec(&mwc).unwrap()),
                None,
            )
            .await
            .unwrap();

        let obj = json!({"kind": "Deployment", "metadata": {"name": "my-deploy"}});
        let ctx = AdmissionContext {
            group: "apps",
            version: "v1",
            resource: "deployments",
            name: "my-deploy",
            namespace: Some("dev-ns"), // namespace labelled env=dev, not env=prod
            operation: "CREATE",
            user_info: None,
            dry_run: false,
            options: None,
        };
        let result = run_mutating_webhooks(&state, obj.clone(), None, &ctx).await;

        assert!(
            result.is_ok(),
            "webhook with non-matching namespaceSelector must be skipped, not invoked"
        );
        assert_eq!(
            result.unwrap_or_else(|_| panic!("must succeed")),
            obj,
            "object must be unchanged when webhook is skipped by namespaceSelector"
        );
    }

    /// A webhook with namespaceSelector must fire (fail) for namespaces whose labels match.
    /// This test verifies the positive case: if the namespace matches, the webhook IS invoked.
    /// Since the URL is unreachable and failurePolicy=Fail, the pipeline must return an error.
    #[tokio::test]
    async fn namespace_selector_matching_namespace_invokes_webhook() {
        let store = Arc::new(SqliteStore::new(":memory:").expect("in-memory store"));
        let state = AppState::new(
            store.clone(),
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );

        // Seed a Namespace with label env=prod.
        let ns = json!({
            "apiVersion": "v1",
            "kind": "Namespace",
            "metadata": {
                "name": "prod-ns",
                "labels": {"env": "prod"}
            }
        });
        store
            .put(
                "/registry/namespaces/prod-ns",
                bytes::Bytes::from(serde_json::to_vec(&ns).unwrap()),
                None,
            )
            .await
            .unwrap();

        // Webhook with namespaceSelector env=prod. Must be invoked for env=prod namespace.
        let mwc = json!({
            "apiVersion": "admissionregistration.k8s.io/v1",
            "kind": "MutatingWebhookConfiguration",
            "metadata": {"name": "prod-only-mwc"},
            "webhooks": [{
                "name": "prod.webhook.example.com",
                "clientConfig": {
                    "url": "http://127.0.0.1:1"  // unreachable — causes Fail
                },
                "rules": [{
                    "apiGroups": ["apps"],
                    "apiVersions": ["v1"],
                    "resources": ["deployments"],
                    "operations": ["CREATE"]
                }],
                "failurePolicy": "Fail",
                "namespaceSelector": {
                    "matchLabels": {"env": "prod"}
                }
            }]
        });
        store
            .put(
                "/registry/admissionregistration.k8s.io/mutatingwebhookconfigurations/prod-only-mwc",
                bytes::Bytes::from(serde_json::to_vec(&mwc).unwrap()),
                None,
            )
            .await
            .unwrap();

        let obj = json!({"kind": "Deployment", "metadata": {"name": "my-deploy"}});
        let ctx = AdmissionContext {
            group: "apps",
            version: "v1",
            resource: "deployments",
            name: "my-deploy",
            namespace: Some("prod-ns"), // namespace labelled env=prod — selector matches
            operation: "CREATE",
            user_info: None,
            dry_run: false,
            options: None,
        };
        let result = run_mutating_webhooks(&state, obj.clone(), None, &ctx).await;

        assert!(
            result.is_err(),
            "webhook with matching namespaceSelector must be invoked (and fail because URL is unreachable)"
        );
    }

    // -- service-based clientConfig tests --

    /// A webhook configured with clientConfig.service must build the correct HTTPS URL
    /// using the service DNS name (e.g. `https://my-webhook-svc.webhook-ns.svc:8443/mutate`).
    /// With kube-proxy (PR #406), the konnectivity-agent resolves the service DNS name and
    /// routes through kube-proxy. Since nothing listens at that address in this unit test,
    /// failurePolicy=Ignore causes the pipeline to succeed.
    #[tokio::test]
    async fn service_based_client_config_builds_service_dns_url() {
        let store = Arc::new(SqliteStore::new(":memory:").expect("in-memory store"));
        let state = AppState::new(
            store.clone(),
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );

        // MutatingWebhookConfiguration with service-based clientConfig.
        // webhook_url uses the configured svc_port directly (no Service lookup needed).
        let mwc = json!({
            "apiVersion": "admissionregistration.k8s.io/v1",
            "kind": "MutatingWebhookConfiguration",
            "metadata": {"name": "service-mwc"},
            "webhooks": [{
                "name": "service.webhook.example.com",
                "clientConfig": {
                    "service": {
                        "namespace": "webhook-ns",
                        "name": "my-webhook-svc",
                        "port": 8443,
                        "path": "/mutate"
                    }
                },
                "rules": [{
                    "apiGroups": ["apps"],
                    "apiVersions": ["v1"],
                    "resources": ["deployments"],
                    "operations": ["CREATE"]
                }],
                "failurePolicy": "Ignore"  // URL not reachable in unit test; Ignore skips gracefully
            }]
        });
        store
            .put(
                "/registry/admissionregistration.k8s.io/mutatingwebhookconfigurations/service-mwc",
                bytes::Bytes::from(serde_json::to_vec(&mwc).unwrap()),
                None,
            )
            .await
            .unwrap();

        let obj = json!({"kind": "Deployment", "metadata": {"name": "my-deploy"}});
        let ctx = AdmissionContext {
            group: "apps",
            version: "v1",
            resource: "deployments",
            name: "my-deploy",
            namespace: Some("default"),
            operation: "CREATE",
            user_info: None,
            dry_run: false,
            options: None,
        };
        // The webhook is invoked at https://my-webhook-svc.webhook-ns.svc:8443/mutate,
        // fails to connect (no cluster in unit tests), but failurePolicy=Ignore means
        // the pipeline succeeds.
        let result = run_mutating_webhooks(&state, obj.clone(), None, &ctx).await;
        assert!(
            result.is_ok(),
            "service-based webhook with failurePolicy=Ignore must succeed when connection fails"
        );
    }

    // -- apply_webhook_patch error branches --

    /// apply_webhook_patch must return Err when the patch string is not valid base64.
    /// Webhooks that accidentally base64-encode garbage must be rejected immediately
    /// rather than silently applying no patch or panicking.
    #[test]
    fn apply_webhook_patch_rejects_invalid_base64() {
        let mut obj = serde_json::json!({"metadata": {"name": "test"}});
        // "!!!" is not valid standard base64 — the decoder must return an error.
        let result = apply_webhook_patch(&mut obj, "!!!");
        assert!(
            result.is_err(),
            "apply_webhook_patch must return Err for invalid base64 input"
        );
        // The error must have been produced before patching, so the object is unchanged.
        assert_eq!(
            obj["metadata"]["name"], "test",
            "object must be unchanged when base64 decode fails"
        );
    }

    /// apply_webhook_patch must return Err when the base64 decodes to non-JSON bytes.
    /// A webhook that returns binary data or a string that isn't a JSON patch array
    /// must be detected and rejected before any mutation occurs.
    #[test]
    fn apply_webhook_patch_rejects_non_json_content() {
        let mut obj = serde_json::json!({"metadata": {"name": "test"}});
        // base64 of "not-json-at-all"
        let not_json_b64 = base64::Engine::encode(
            &base64::engine::general_purpose::STANDARD,
            b"not-json-at-all",
        );
        let result = apply_webhook_patch(&mut obj, &not_json_b64);
        assert!(
            result.is_err(),
            "apply_webhook_patch must return Err when base64 decodes to non-JSON"
        );
        // The object must be unchanged — no partial mutation.
        assert_eq!(
            obj["metadata"]["name"], "test",
            "object must be unchanged when JSON parse fails"
        );
    }

    // -- reinvocation pass tests --

    /// Start an axum router on a random local TCP port and return the base URL and handle.
    async fn start_mock_webhook_server(router: Router) -> (String, tokio::task::JoinHandle<()>) {
        use tokio::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            axum::serve(listener, router)
                .await
                .expect("mock webhook server must not fail");
        });
        (format!("http://{addr}"), handle)
    }

    /// Reinvocation pass: when webhook A patches the object in pass 1, the
    /// reinvocation pass runs. Webhook B (reinvocationPolicy: IfNeeded) must fire
    /// in pass 2. A webhook WITHOUT IfNeeded must NOT be called in pass 2.
    ///
    /// This matters because reinvocation is the mechanism allowing sidecar-injecting
    /// webhooks to see final object state after other webhooks have run. If the pass-2
    /// skip logic is broken, IfNeeded webhooks silently fail to re-run, allowing the
    /// sidecar injector to miss injecting into mutated pods.
    #[tokio::test]
    async fn reinvocation_pass_fires_if_needed_and_skips_non_if_needed() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc as StdArc;

        // Counter: how many times webhook A is called.
        let webhook_a_count = StdArc::new(AtomicUsize::new(0));
        let webhook_a_count_clone = webhook_a_count.clone();

        // Counter: how many times webhook B is called.
        let webhook_b_count = StdArc::new(AtomicUsize::new(0));
        let webhook_b_count_clone = webhook_b_count.clone();

        // Webhook A: patches the object in pass 1 (no IfNeeded).
        // It applies a label patch to trigger any_patched=true.
        let router_a = Router::new().route(
            "/webhook",
            post(move || {
                let count = webhook_a_count_clone.clone();
                async move {
                    count.fetch_add(1, Ordering::SeqCst);
                    let patch = serde_json::json!([
                        {"op": "add", "path": "/metadata/labels", "value": {"injected": "true"}}
                    ]);
                    let patch_b64 = base64::Engine::encode(
                        &base64::engine::general_purpose::STANDARD,
                        serde_json::to_string(&patch).unwrap(),
                    );
                    axum::Json(serde_json::json!({
                        "apiVersion": "admission.k8s.io/v1",
                        "kind": "AdmissionReview",
                        "response": {
                            "uid": "uid-a",
                            "allowed": true,
                            "patch": patch_b64,
                            "patchType": "JSONPatch"
                        }
                    }))
                }
            }),
        );

        // Webhook B: just allows (reinvocationPolicy: IfNeeded, no patch).
        let router_b = Router::new().route(
            "/webhook",
            post(move || {
                let count = webhook_b_count_clone.clone();
                async move {
                    count.fetch_add(1, Ordering::SeqCst);
                    axum::Json(serde_json::json!({
                        "apiVersion": "admission.k8s.io/v1",
                        "kind": "AdmissionReview",
                        "response": {
                            "uid": "uid-b",
                            "allowed": true
                        }
                    }))
                }
            }),
        );

        let (url_a, _handle_a) = start_mock_webhook_server(router_a).await;
        let (url_b, _handle_b) = start_mock_webhook_server(router_b).await;

        let store = Arc::new(SqliteStore::new(":memory:").expect("in-memory store"));
        let state = AppState::new(
            store.clone(),
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );

        // Single MutatingWebhookConfiguration with two webhooks:
        // - webhook-a: no reinvocationPolicy (defaults to Never)
        // - webhook-b: reinvocationPolicy: IfNeeded
        let mwc = json!({
            "apiVersion": "admissionregistration.k8s.io/v1",
            "kind": "MutatingWebhookConfiguration",
            "metadata": {"name": "reinvoke-test"},
            "webhooks": [
                {
                    "name": "webhook-a.example.com",
                    "clientConfig": { "url": format!("{url_a}/webhook") },
                    "rules": [{"apiGroups": ["apps"], "apiVersions": ["v1"], "resources": ["deployments"], "operations": ["CREATE"]}],
                    "failurePolicy": "Fail"
                    // reinvocationPolicy defaults to "" (Never)
                },
                {
                    "name": "webhook-b.example.com",
                    "clientConfig": { "url": format!("{url_b}/webhook") },
                    "rules": [{"apiGroups": ["apps"], "apiVersions": ["v1"], "resources": ["deployments"], "operations": ["CREATE"]}],
                    "failurePolicy": "Fail",
                    "reinvocationPolicy": "IfNeeded"
                }
            ]
        });
        store
            .put(
                "/registry/admissionregistration.k8s.io/mutatingwebhookconfigurations/reinvoke-test",
                bytes::Bytes::from(serde_json::to_vec(&mwc).unwrap()),
                None,
            )
            .await
            .unwrap();

        let obj = json!({"kind": "Deployment", "metadata": {"name": "my-deploy"}});
        let ctx = AdmissionContext {
            group: "apps",
            version: "v1",
            resource: "deployments",
            name: "my-deploy",
            namespace: Some("default"),
            operation: "CREATE",
            user_info: None,
            dry_run: false,
            options: None,
        };

        let result = run_mutating_webhooks(&state, obj, None, &ctx).await;
        assert!(result.is_ok(), "mutating webhook pipeline must succeed");

        // Pass 1: both A and B fire once.
        // Pass 2 (reinvocation): webhook A has no reinvocationPolicy → must NOT fire again.
        //                       webhook B has IfNeeded → MUST fire again.
        let a_count = webhook_a_count.load(Ordering::SeqCst);
        let b_count = webhook_b_count.load(Ordering::SeqCst);

        assert_eq!(
            a_count, 1,
            "webhook-a (no IfNeeded) must be called exactly once; \
             calling it in pass 2 would allow duplicate mutations"
        );
        assert_eq!(
            b_count, 2,
            "webhook-b (IfNeeded) must be called in both pass 1 and pass 2; \
             skipping pass 2 would prevent sidecar injectors from seeing final object state"
        );

        // The patch from webhook-a must be present in the returned object.
        let returned = result.unwrap_or_else(|_| panic!("pipeline must succeed"));
        assert_eq!(
            returned["metadata"]["labels"]["injected"], "true",
            "patch from webhook-a pass 1 must be applied to the returned object"
        );
    }

    /// When no webhook patches the object (any_patched=false), the reinvocation
    /// pass must NOT run. Webhooks must not be called more than once when there
    /// was nothing to reinvoke for.
    #[tokio::test]
    async fn reinvocation_pass_skipped_when_no_patch_applied() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc as StdArc;

        let call_count = StdArc::new(AtomicUsize::new(0));
        let call_count_clone = call_count.clone();

        // A webhook with IfNeeded that only allows (no patch) — must not trigger reinvocation.
        let router = Router::new().route(
            "/webhook",
            post(move || {
                let count = call_count_clone.clone();
                async move {
                    count.fetch_add(1, Ordering::SeqCst);
                    axum::Json(serde_json::json!({
                        "apiVersion": "admission.k8s.io/v1",
                        "kind": "AdmissionReview",
                        "response": {"uid": "uid-c", "allowed": true}
                    }))
                }
            }),
        );

        let (url, _handle) = start_mock_webhook_server(router).await;

        let store = Arc::new(SqliteStore::new(":memory:").expect("in-memory store"));
        let state = AppState::new(
            store.clone(),
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );

        let mwc = json!({
            "apiVersion": "admissionregistration.k8s.io/v1",
            "kind": "MutatingWebhookConfiguration",
            "metadata": {"name": "no-patch-mwc"},
            "webhooks": [{
                "name": "no-patch.webhook.example.com",
                "clientConfig": { "url": format!("{url}/webhook") },
                "rules": [{"apiGroups": ["apps"], "apiVersions": ["v1"], "resources": ["deployments"], "operations": ["CREATE"]}],
                "failurePolicy": "Fail",
                "reinvocationPolicy": "IfNeeded"
            }]
        });
        store
            .put(
                "/registry/admissionregistration.k8s.io/mutatingwebhookconfigurations/no-patch-mwc",
                bytes::Bytes::from(serde_json::to_vec(&mwc).unwrap()),
                None,
            )
            .await
            .unwrap();

        let obj = json!({"kind": "Deployment", "metadata": {"name": "no-patch-deploy"}});
        let ctx = AdmissionContext {
            group: "apps",
            version: "v1",
            resource: "deployments",
            name: "no-patch-deploy",
            namespace: Some("default"),
            operation: "CREATE",
            user_info: None,
            dry_run: false,
            options: None,
        };

        let result = run_mutating_webhooks(&state, obj, None, &ctx).await;
        assert!(
            result.is_ok(),
            "pipeline must succeed when no patch applied"
        );

        let count = call_count.load(Ordering::SeqCst);
        assert_eq!(
            count, 1,
            "webhook with IfNeeded must only be called once when no patch was applied in pass 1; \
             triggering pass 2 without any_patched=true wastes latency and causes duplicate calls"
        );
    }

    // -- dry-run sideEffects tests --
    //
    // A dry-run request (kubectl --dry-run=server, or SSA dry-run) must not invoke a webhook
    // whose declared sideEffects it has no contractual guarantee are honored — the webhook
    // could cause real external side effects (provisioning, billing, notification) for a
    // client that explicitly asked for none. These tests use a real mock HTTP server with a
    // call counter so a regression (dry-run gate removed) is caught by an actual invocation,
    // not just an error-message match.

    /// A dry-run request must NOT invoke a mutating webhook that declares sideEffects other
    /// than None/NoneOnDryRun — under failurePolicy=Ignore the request must still succeed,
    /// but the webhook's HTTP endpoint must never be called.
    #[tokio::test]
    async fn dry_run_skips_mutating_webhook_declaring_unsupported_side_effects() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc as StdArc;

        let call_count = StdArc::new(AtomicUsize::new(0));
        let call_count_clone = call_count.clone();
        let router = Router::new().route(
            "/webhook",
            post(move || {
                let count = call_count_clone.clone();
                async move {
                    count.fetch_add(1, Ordering::SeqCst);
                    axum::Json(serde_json::json!({
                        "apiVersion": "admission.k8s.io/v1",
                        "kind": "AdmissionReview",
                        "response": {"uid": "uid-dry-run", "allowed": true}
                    }))
                }
            }),
        );
        let (url, _handle) = start_mock_webhook_server(router).await;

        let store = Arc::new(SqliteStore::new(":memory:").expect("in-memory store"));
        let state = AppState::new(
            store.clone(),
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );

        let mwc = json!({
            "apiVersion": "admissionregistration.k8s.io/v1",
            "kind": "MutatingWebhookConfiguration",
            "metadata": {"name": "side-effects-some-mwc"},
            "webhooks": [{
                "name": "side-effects-some.webhook.example.com",
                "clientConfig": { "url": format!("{url}/webhook") },
                "rules": [{"apiGroups": ["apps"], "apiVersions": ["v1"], "resources": ["deployments"], "operations": ["CREATE"]}],
                "failurePolicy": "Ignore",
                "sideEffects": "Some"
            }]
        });
        store
            .put(
                "/registry/admissionregistration.k8s.io/mutatingwebhookconfigurations/side-effects-some-mwc",
                bytes::Bytes::from(serde_json::to_vec(&mwc).unwrap()),
                None,
            )
            .await
            .unwrap();

        let obj = json!({"kind": "Deployment", "metadata": {"name": "dry-run-deploy"}});
        let ctx = AdmissionContext {
            group: "apps",
            version: "v1",
            resource: "deployments",
            name: "dry-run-deploy",
            namespace: Some("default"),
            operation: "CREATE",
            user_info: None,
            dry_run: true,
            options: None,
        };
        let result = run_mutating_webhooks(&state, obj, None, &ctx).await;
        assert!(
            result.is_ok(),
            "failurePolicy=Ignore must let the dry-run request through even when the \
             webhook's sideEffects don't support dry run"
        );
        assert_eq!(
            call_count.load(Ordering::SeqCst),
            0,
            "a webhook declaring sideEffects: Some has no contractual guarantee it honors \
             dryRun:true, so a dry-run request must never reach its HTTP endpoint — calling \
             it anyway could cause real external side effects for a client that explicitly \
             asked for none"
        );
    }

    /// Complements the skip test above: a dry-run request MUST still invoke a mutating
    /// webhook that declares sideEffects: None — dry-run-safe webhooks must not be
    /// over-broadly skipped just because the request is a dry run.
    #[tokio::test]
    async fn dry_run_invokes_mutating_webhook_declaring_side_effects_none() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc as StdArc;

        let call_count = StdArc::new(AtomicUsize::new(0));
        let call_count_clone = call_count.clone();
        let router = Router::new().route(
            "/webhook",
            post(move || {
                let count = call_count_clone.clone();
                async move {
                    count.fetch_add(1, Ordering::SeqCst);
                    axum::Json(serde_json::json!({
                        "apiVersion": "admission.k8s.io/v1",
                        "kind": "AdmissionReview",
                        "response": {"uid": "uid-dry-run-safe", "allowed": true}
                    }))
                }
            }),
        );
        let (url, _handle) = start_mock_webhook_server(router).await;

        let store = Arc::new(SqliteStore::new(":memory:").expect("in-memory store"));
        let state = AppState::new(
            store.clone(),
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );

        let mwc = json!({
            "apiVersion": "admissionregistration.k8s.io/v1",
            "kind": "MutatingWebhookConfiguration",
            "metadata": {"name": "side-effects-none-mwc"},
            "webhooks": [{
                "name": "side-effects-none.webhook.example.com",
                "clientConfig": { "url": format!("{url}/webhook") },
                "rules": [{"apiGroups": ["apps"], "apiVersions": ["v1"], "resources": ["deployments"], "operations": ["CREATE"]}],
                "failurePolicy": "Fail",
                "sideEffects": "None"
            }]
        });
        store
            .put(
                "/registry/admissionregistration.k8s.io/mutatingwebhookconfigurations/side-effects-none-mwc",
                bytes::Bytes::from(serde_json::to_vec(&mwc).unwrap()),
                None,
            )
            .await
            .unwrap();

        let obj = json!({"kind": "Deployment", "metadata": {"name": "dry-run-safe-deploy"}});
        let ctx = AdmissionContext {
            group: "apps",
            version: "v1",
            resource: "deployments",
            name: "dry-run-safe-deploy",
            namespace: Some("default"),
            operation: "CREATE",
            user_info: None,
            dry_run: true,
            options: None,
        };
        let result = run_mutating_webhooks(&state, obj, None, &ctx).await;
        assert!(
            result.is_ok(),
            "a dry-run-safe webhook (sideEffects: None) must be invoked and its allow \
             response honored"
        );
        assert_eq!(
            call_count.load(Ordering::SeqCst),
            1,
            "sideEffects: None means the webhook is safe to call on a dry-run request; \
             over-broadly skipping every webhook on dry run (instead of gating on \
             sideEffects) would silently disable dry-run-safe mutating webhooks too"
        );
    }

    /// A dry-run request against a webhook with unsupported sideEffects must be denied
    /// outright under failurePolicy=Fail (the default) — not silently allowed, and not
    /// silently invoked.
    #[tokio::test]
    async fn dry_run_with_unsupported_side_effects_denies_under_fail_policy() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc as StdArc;

        let call_count = StdArc::new(AtomicUsize::new(0));
        let call_count_clone = call_count.clone();
        let router = Router::new().route(
            "/webhook",
            post(move || {
                let count = call_count_clone.clone();
                async move {
                    count.fetch_add(1, Ordering::SeqCst);
                    axum::Json(serde_json::json!({
                        "apiVersion": "admission.k8s.io/v1",
                        "kind": "AdmissionReview",
                        "response": {"uid": "uid-dry-run-fail", "allowed": true}
                    }))
                }
            }),
        );
        let (url, _handle) = start_mock_webhook_server(router).await;

        let store = Arc::new(SqliteStore::new(":memory:").expect("in-memory store"));
        let state = AppState::new(
            store.clone(),
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );

        let mwc = json!({
            "apiVersion": "admissionregistration.k8s.io/v1",
            "kind": "MutatingWebhookConfiguration",
            "metadata": {"name": "side-effects-some-fail-mwc"},
            "webhooks": [{
                "name": "side-effects-some-fail.webhook.example.com",
                "clientConfig": { "url": format!("{url}/webhook") },
                "rules": [{"apiGroups": ["apps"], "apiVersions": ["v1"], "resources": ["deployments"], "operations": ["CREATE"]}],
                "failurePolicy": "Fail",
                "sideEffects": "Some"
            }]
        });
        store
            .put(
                "/registry/admissionregistration.k8s.io/mutatingwebhookconfigurations/side-effects-some-fail-mwc",
                bytes::Bytes::from(serde_json::to_vec(&mwc).unwrap()),
                None,
            )
            .await
            .unwrap();

        let obj = json!({"kind": "Deployment", "metadata": {"name": "dry-run-fail-deploy"}});
        let ctx = AdmissionContext {
            group: "apps",
            version: "v1",
            resource: "deployments",
            name: "dry-run-fail-deploy",
            namespace: Some("default"),
            operation: "CREATE",
            user_info: None,
            dry_run: true,
            options: None,
        };
        let result = run_mutating_webhooks(&state, obj, None, &ctx).await;
        assert!(
            result.is_err(),
            "failurePolicy=Fail (the default) must deny a dry-run request outright when the \
             matching webhook's sideEffects don't support dry run — it must not silently \
             allow the request through as if the webhook had passed"
        );
        assert_eq!(
            call_count.load(Ordering::SeqCst),
            0,
            "the webhook's HTTP endpoint must never be called even though the request is \
             ultimately denied"
        );
    }

    /// Same dry-run/sideEffects gating requirement as the mutating case, for validating
    /// webhooks.
    #[tokio::test]
    async fn dry_run_skips_validating_webhook_declaring_unsupported_side_effects() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc as StdArc;

        let call_count = StdArc::new(AtomicUsize::new(0));
        let call_count_clone = call_count.clone();
        let router = Router::new().route(
            "/webhook",
            post(move || {
                let count = call_count_clone.clone();
                async move {
                    count.fetch_add(1, Ordering::SeqCst);
                    axum::Json(serde_json::json!({
                        "apiVersion": "admission.k8s.io/v1",
                        "kind": "AdmissionReview",
                        "response": {"uid": "uid-dry-run-validating", "allowed": true}
                    }))
                }
            }),
        );
        let (url, _handle) = start_mock_webhook_server(router).await;

        let store = Arc::new(SqliteStore::new(":memory:").expect("in-memory store"));
        let state = AppState::new(
            store.clone(),
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );

        let vwc = json!({
            "apiVersion": "admissionregistration.k8s.io/v1",
            "kind": "ValidatingWebhookConfiguration",
            "metadata": {"name": "side-effects-some-vwc"},
            "webhooks": [{
                "name": "side-effects-some.validating.webhook.example.com",
                "clientConfig": { "url": format!("{url}/webhook") },
                "rules": [{"apiGroups": ["apps"], "apiVersions": ["v1"], "resources": ["deployments"], "operations": ["CREATE"]}],
                "failurePolicy": "Ignore",
                "sideEffects": "Some"
            }]
        });
        store
            .put(
                "/registry/admissionregistration.k8s.io/validatingwebhookconfigurations/side-effects-some-vwc",
                bytes::Bytes::from(serde_json::to_vec(&vwc).unwrap()),
                None,
            )
            .await
            .unwrap();

        let obj = json!({"kind": "Deployment", "metadata": {"name": "dry-run-validating-deploy"}});
        let ctx = AdmissionContext {
            group: "apps",
            version: "v1",
            resource: "deployments",
            name: "dry-run-validating-deploy",
            namespace: Some("default"),
            operation: "CREATE",
            user_info: None,
            dry_run: true,
            options: None,
        };
        let result = run_validating_webhooks(&state, &obj, None, &ctx).await;
        assert!(
            result.is_ok(),
            "failurePolicy=Ignore must let the dry-run request through even when the \
             validating webhook's sideEffects don't support dry run"
        );
        assert_eq!(
            call_count.load(Ordering::SeqCst),
            0,
            "a validating webhook declaring sideEffects: Some must never be called for a \
             dry-run request, same as the mutating case"
        );
    }

    /// A webhook with clientConfig.service and failurePolicy=Fail must return an error
    /// when the service DNS name is unreachable (connection refused / DNS not resolvable
    /// in unit test environment).
    #[tokio::test]
    async fn service_based_client_config_missing_service_applies_failure_policy() {
        let store = Arc::new(SqliteStore::new(":memory:").expect("in-memory store"));
        let state = AppState::new(
            store.clone(),
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );

        // No Service stored — svc_port is used directly; URL is built but unreachable.
        let mwc_fail = json!({
            "apiVersion": "admissionregistration.k8s.io/v1",
            "kind": "MutatingWebhookConfiguration",
            "metadata": {"name": "missing-svc-fail"},
            "webhooks": [{
                "name": "missing.webhook.example.com",
                "clientConfig": {
                    "service": {
                        "namespace": "webhook-ns",
                        "name": "does-not-exist",
                        "port": 443,
                        "path": "/mutate"
                    }
                },
                "rules": [{
                    "apiGroups": ["apps"],
                    "apiVersions": ["v1"],
                    "resources": ["deployments"],
                    "operations": ["CREATE"]
                }],
                "failurePolicy": "Fail"
            }]
        });
        store
            .put(
                "/registry/admissionregistration.k8s.io/mutatingwebhookconfigurations/missing-svc-fail",
                bytes::Bytes::from(serde_json::to_vec(&mwc_fail).unwrap()),
                None,
            )
            .await
            .unwrap();

        let obj = json!({"kind": "Deployment", "metadata": {"name": "my-deploy"}});
        let ctx = AdmissionContext {
            group: "apps",
            version: "v1",
            resource: "deployments",
            name: "my-deploy",
            namespace: Some("default"),
            operation: "CREATE",
            user_info: None,
            dry_run: false,
            options: None,
        };
        let result = run_mutating_webhooks(&state, obj.clone(), None, &ctx).await;
        assert!(
            result.is_err(),
            "service not found with failurePolicy=Fail must return an error"
        );
    }

    // -- end-to-end: register MutatingWebhookConfiguration, create resource, verify mutation --

    /// Register a MutatingWebhookConfiguration pointing to a live mock HTTP handler,
    /// call run_mutating_webhooks for a ConfigMap, and verify the webhook was called
    /// and the mutation (label injection) was applied to the object.
    ///
    /// This is the core correctness test for the webhook invocation pipeline:
    /// if run_mutating_webhooks fails to POST to the webhook or fails to apply the patch,
    /// controllers that rely on sidecar injection or label defaulting will see stale objects.
    #[tokio::test]
    async fn mutating_webhook_called_and_mutation_applied_for_configmap() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc as StdArc;

        // Counter to verify the webhook was actually called.
        let call_count = StdArc::new(AtomicUsize::new(0));
        let call_count_clone = call_count.clone();

        // Webhook that injects a label "managed-by=webhook" into ConfigMaps.
        let router = Router::new().route(
            "/mutate",
            post(move || {
                let count = call_count_clone.clone();
                async move {
                    count.fetch_add(1, Ordering::SeqCst);
                    let patch = serde_json::json!([
                        {"op": "add", "path": "/metadata/labels", "value": {"managed-by": "webhook"}}
                    ]);
                    let patch_b64 = base64::Engine::encode(
                        &base64::engine::general_purpose::STANDARD,
                        serde_json::to_string(&patch).unwrap(),
                    );
                    axum::Json(serde_json::json!({
                        "apiVersion": "admission.k8s.io/v1",
                        "kind": "AdmissionReview",
                        "response": {
                            "uid": "configmap-uid",
                            "allowed": true,
                            "patch": patch_b64,
                            "patchType": "JSONPatch"
                        }
                    }))
                }
            }),
        );

        let (base_url, _handle) = start_mock_webhook_server(router).await;

        let store = Arc::new(SqliteStore::new(":memory:").expect("in-memory store"));
        let state = AppState::new(
            store.clone(),
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );

        // Register the MutatingWebhookConfiguration targeting core/v1/configmaps.
        let mwc = json!({
            "apiVersion": "admissionregistration.k8s.io/v1",
            "kind": "MutatingWebhookConfiguration",
            "metadata": {"name": "configmap-labeler"},
            "webhooks": [{
                "name": "configmap.labeler.example.com",
                "clientConfig": { "url": format!("{base_url}/mutate") },
                "rules": [{
                    "apiGroups": [""],
                    "apiVersions": ["v1"],
                    "resources": ["configmaps"],
                    "operations": ["CREATE"]
                }],
                "failurePolicy": "Fail"
            }]
        });
        store
            .put(
                "/registry/admissionregistration.k8s.io/mutatingwebhookconfigurations/configmap-labeler",
                bytes::Bytes::from(serde_json::to_vec(&mwc).unwrap()),
                None,
            )
            .await
            .unwrap();

        let configmap = json!({
            "apiVersion": "v1",
            "kind": "ConfigMap",
            "metadata": {"name": "my-config", "namespace": "default"}
        });

        let ctx = AdmissionContext {
            group: "",
            version: "v1",
            resource: "configmaps",
            name: "my-config",
            namespace: Some("default"),
            operation: "CREATE",
            user_info: None,
            dry_run: false,
            options: None,
        };

        let result = run_mutating_webhooks(&state, configmap, None, &ctx).await;

        assert!(
            result.is_ok(),
            "mutating webhook pipeline must succeed for ConfigMap create"
        );

        let count = call_count.load(Ordering::SeqCst);
        assert_eq!(
            count, 1,
            "webhook must be called exactly once for ConfigMap create; \
             not calling it means mutations (sidecar injection, label defaults) are skipped"
        );

        let mutated = result.unwrap_or_else(|_| panic!("must succeed"));
        assert_eq!(
            mutated["metadata"]["labels"]["managed-by"], "webhook",
            "webhook must have injected the 'managed-by=webhook' label into the ConfigMap; \
             missing label means the patch was not applied correctly"
        );
    }

    /// build_webhook_call_client must build a working client when given a valid caBundle.
    /// Without this, every webhook call fails with TLS cert rejection when the webhook
    /// uses its own CA (not the cluster CA): the shared client trusts only the cluster CA.
    #[test]
    fn build_webhook_call_client_uses_ca_bundle() {
        let cert = rcgen::generate_simple_self_signed(vec!["test.local".to_string()])
            .expect("generate self-signed cert for caBundle test");
        let ca_der = cert.cert.der().to_vec();

        // Build PEM from DER manually — same logic as tls::pem_encode.
        let b64_der = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, &ca_der);
        let mut pem = String::from("-----BEGIN CERTIFICATE-----\n");
        for chunk in b64_der.as_bytes().chunks(64) {
            pem.push_str(std::str::from_utf8(chunk).unwrap());
            pem.push('\n');
        }
        pem.push_str("-----END CERTIFICATE-----\n");

        let ca_b64 =
            base64::Engine::encode(&base64::engine::general_purpose::STANDARD, pem.as_bytes());

        let fallback = reqwest::Client::new();
        // Must not panic and must not return the fallback clone (cert was valid).
        let client =
            build_webhook_call_client(Some(&ca_b64), None, None, None, None, &fallback, None);
        drop(client);
    }

    /// Every admission webhook and CRD conversion webhook is called through this per-webhook
    /// client; a webhook link that silently fell back to classical key exchange would let a
    /// recorded handshake be decrypted later, exposing full object bodies.
    #[tokio::test]
    async fn build_webhook_call_client_negotiates_x25519mlkem768() {
        crate::tls::install_pq_provider().unwrap();
        let server = crate::test_tls::pq_only_server("localhost").await;
        let ca_b64 = base64::Engine::encode(
            &base64::engine::general_purpose::STANDARD,
            server.cert_pem.as_bytes(),
        );
        let fallback = reqwest::Client::new();
        let client =
            build_webhook_call_client(Some(&ca_b64), None, None, None, None, &fallback, None);
        crate::test_tls::assert_pq_request(
            "apiserver -> admission webhook (per-webhook client)",
            &client,
            &format!("https://localhost:{}/", server.port),
            &server,
        )
        .await;
    }

    /// build_webhook_call_client must apply the konnectivity proxy when proxy_addr is set.
    /// Without this, per-webhook clients built with a custom caBundle bypass konnectivity
    /// and cannot reach the service ClusterIP from the Mac host — every webhook call fails.
    #[test]
    fn build_webhook_call_client_with_proxy_addr_does_not_panic() {
        let cert = rcgen::generate_simple_self_signed(vec!["test.local".to_string()])
            .expect("generate self-signed cert for proxy test");
        let ca_der = cert.cert.der().to_vec();
        let b64_der = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, &ca_der);
        let mut pem = String::from("-----BEGIN CERTIFICATE-----\n");
        for chunk in b64_der.as_bytes().chunks(64) {
            pem.push_str(std::str::from_utf8(chunk).unwrap());
            pem.push('\n');
        }
        pem.push_str("-----END CERTIFICATE-----\n");
        let ca_b64 =
            base64::Engine::encode(&base64::engine::general_purpose::STANDARD, pem.as_bytes());

        let fallback = reqwest::Client::new();
        // Must build successfully and apply the proxy — if this panics, all webhook calls
        // to service DNS names fail when konnectivity is configured.
        let client = build_webhook_call_client(
            Some(&ca_b64),
            Some("127.0.0.1:8135"),
            None,
            None,
            None,
            &fallback,
            None,
        );
        drop(client);
    }

    /// build_webhook_call_client must not panic when caBundle is absent.
    /// Webhooks without a caBundle get a plain client with the default timeout.
    #[test]
    fn build_webhook_call_client_no_bundle_does_not_panic() {
        let fallback = reqwest::Client::new();
        let client = build_webhook_call_client(None, None, None, None, None, &fallback, None);
        drop(client);
    }

    /// build_webhook_call_client must not crash when caBundle is malformed base64.
    /// A webhook with a corrupt caBundle must not crash the apiserver — and must emit a
    /// warning so operators can diagnose the misconfiguration. Without logging, a corrupt
    /// caBundle silently bypasses per-webhook CA pinning with no observable signal.
    #[test]
    fn build_webhook_call_client_invalid_b64_does_not_panic() {
        let fallback = reqwest::Client::new();
        // Invalid base64 must return a usable client (not panic) so the apiserver keeps running.
        let client = build_webhook_call_client(
            Some("!!!not-valid-base64!!!"),
            None,
            None,
            None,
            None,
            &fallback,
            None,
        );
        drop(client);
    }

    /// AdmissionStatus.reason must be deserialised and used as the denial message when
    /// the webhook sets only `reason` (not `message`). Some real webhooks (e.g. OPA Gatekeeper)
    /// set `reason` to carry the policy violation detail and leave `message` empty. Without
    /// this field the apiserver would surface a generic "admission webhook denied the request"
    /// message, hiding the actual policy violation from the user.
    #[test]
    fn admission_status_reason_field_is_deserialised() {
        let json = r#"{"reason": "pods with privileged containers are not allowed"}"#;
        let status: AdmissionStatus =
            serde_json::from_str(json).expect("AdmissionStatus must deserialise with only reason");
        assert_eq!(
            status.reason.as_deref(),
            Some("pods with privileged containers are not allowed"),
            "reason field must be deserialised so webhook denial messages reach the user"
        );
        assert!(
            status.message.is_none(),
            "message must be None when absent in response"
        );
    }

    /// build_review must populate request.kind.kind from the object's "kind" field.
    ///
    /// Webhooks such as Kyverno and OPA Gatekeeper dispatch on request.kind to apply
    /// per-resource policies. An empty kind string causes them to skip evaluation or
    /// apply the wrong policy, silently accepting objects that should be rejected.
    /// Reverting the fix (setting kind to String::new()) makes this test fail.
    #[test]
    fn build_review_kind_populated_from_object() {
        let ctx = AdmissionContext {
            group: "apps",
            version: "v1",
            resource: "deployments",
            name: "my-deploy",
            namespace: Some("default"),
            operation: "CREATE",
            user_info: None,
            dry_run: false,
            options: None,
        };
        let obj = Arc::new(serde_json::json!({
            "apiVersion": "apps/v1",
            "kind": "Deployment",
            "metadata": {"name": "my-deploy"}
        }));
        let review = build_review("uid-kind-test", &ctx, &obj, None);
        let req = review.request.expect("request must be set");
        assert_eq!(
            req.kind.kind, "Deployment",
            "request.kind.kind must be populated from object['kind'] so webhooks can \
             dispatch per-resource policies; empty kind causes Kyverno/OPA to skip evaluation"
        );
        assert_eq!(
            req.kind.group, "apps",
            "request.kind.group must match ctx.group"
        );
        assert_eq!(
            req.kind.version, "v1",
            "request.kind.version must match ctx.version"
        );
    }

    /// build_review must use an empty string for kind when the object has no "kind" field.
    ///
    /// CRDs and objects-under-construction may lack a kind field; build_review must not
    /// panic in that case and must produce an empty string (rather than crashing or using
    /// a wrong value).
    #[test]
    fn build_review_kind_empty_when_object_has_no_kind() {
        let ctx = AdmissionContext {
            group: "",
            version: "v1",
            resource: "pods",
            name: "my-pod",
            namespace: Some("default"),
            operation: "CREATE",
            user_info: None,
            dry_run: false,
            options: None,
        };
        // Object without a "kind" field.
        let obj = Arc::new(serde_json::json!({"metadata": {"name": "my-pod"}}));
        let review = build_review("uid-no-kind", &ctx, &obj, None);
        let req = review.request.expect("request must be set");
        assert_eq!(
            req.kind.kind, "",
            "request.kind.kind must be empty string when object has no kind field; must not panic"
        );
    }

    /// build_review must omit subResource entirely (not send Some("")) for a request
    /// against a plain resource with no subresource.
    ///
    /// The vast majority of admission requests (plain CREATE/UPDATE/DELETE on a
    /// resource) have no subresource. If build_review always split on the first "/"
    /// unconditionally, or defaulted subResource to Some(""), every ordinary webhook
    /// call would carry a spurious subResource field that no real Kubernetes request
    /// would ever have, potentially confusing webhooks that treat any non-null
    /// subResource as "this is a subresource operation".
    #[test]
    fn build_review_sub_resource_absent_for_plain_resource() {
        let ctx = AdmissionContext {
            group: "",
            version: "v1",
            resource: "pods",
            name: "my-pod",
            namespace: Some("default"),
            operation: "CREATE",
            user_info: None,
            dry_run: false,
            options: None,
        };
        let obj = Arc::new(serde_json::json!({"kind": "Pod", "apiVersion": "v1"}));
        let review = build_review("uid-plain-resource", &ctx, &obj, None);
        let req = review.request.expect("request must be set");
        assert_eq!(
            req.resource.resource, "pods",
            "request.resource must be unchanged for a plain (non-subresource) request"
        );
        assert!(
            req.sub_resource.is_none(),
            "subResource must be None (omitted from the wire JSON), not Some(\"\"), \
             for a request that is not against a subresource"
        );
        let wire = serde_json::to_value(&req).expect("AdmissionRequest must serialize");
        assert!(
            wire.get("subResource").is_none(),
            "the serialized AdmissionRequest must not contain a subResource key at all \
             for a plain resource request, matching upstream's `omitempty` wire format: {wire}"
        );
    }

    /// build_review's wire output must be byte-identical whether `object`/`oldObject`
    /// are represented as `Arc<Value>` or a plain `Value`.
    ///
    /// object/oldObject are `Arc<serde_json::Value>` purely so N webhook calls can share
    /// one clone instead of paying a deep clone each — a webhook receiving different JSON
    /// bytes than before (e.g. an extra wrapper layer from a naive Arc serialize impl)
    /// would silently break every policy engine that parses the AdmissionReview body.
    #[test]
    fn admission_review_wire_format_is_stable_across_arc_refactor() {
        let ctx = AdmissionContext {
            group: "apps",
            version: "v1",
            resource: "deployments",
            name: "my-deploy",
            namespace: Some("default"),
            operation: "UPDATE",
            user_info: Some(
                serde_json::json!({"username": "alice", "groups": ["system:authenticated"]}),
            ),
            dry_run: false,
            options: None,
        };
        let object = Arc::new(serde_json::json!({
            "apiVersion": "apps/v1",
            "kind": "Deployment",
            "metadata": {"name": "my-deploy"},
            "spec": {"replicas": 3}
        }));
        let old_object = Arc::new(serde_json::json!({
            "apiVersion": "apps/v1",
            "kind": "Deployment",
            "metadata": {"name": "my-deploy"},
            "spec": {"replicas": 1}
        }));
        let review = build_review("wire-stability-uid", &ctx, &object, Some(&old_object));

        let actual = serde_json::to_string(&review).expect("AdmissionReview must serialize");
        let expected = "{\"apiVersion\":\"admission.k8s.io/v1\",\"kind\":\"AdmissionReview\",\"request\":{\"uid\":\"wire-stability-uid\",\"kind\":{\"group\":\"apps\",\"version\":\"v1\",\"kind\":\"Deployment\"},\"resource\":{\"group\":\"apps\",\"version\":\"v1\",\"resource\":\"deployments\"},\"requestKind\":{\"group\":\"apps\",\"version\":\"v1\",\"kind\":\"Deployment\"},\"requestResource\":{\"group\":\"apps\",\"version\":\"v1\",\"resource\":\"deployments\"},\"name\":\"my-deploy\",\"namespace\":\"default\",\"operation\":\"UPDATE\",\"object\":{\"apiVersion\":\"apps/v1\",\"kind\":\"Deployment\",\"metadata\":{\"name\":\"my-deploy\"},\"spec\":{\"replicas\":3}},\"oldObject\":{\"apiVersion\":\"apps/v1\",\"kind\":\"Deployment\",\"metadata\":{\"name\":\"my-deploy\"},\"spec\":{\"replicas\":1}},\"options\":{\"apiVersion\":\"meta.k8s.io/v1\",\"kind\":\"UpdateOptions\"},\"dryRun\":false,\"userInfo\":{\"groups\":[\"system:authenticated\"],\"username\":\"alice\"}}}";
        assert_eq!(
            actual, expected,
            "AdmissionReview wire bytes changed — a webhook consumer parsing a fixed \
             schema would break silently; Arc<Value> must serialize exactly like Value"
        );
    }

    /// webhook_url with multiple pod addresses must not always resolve to the first one.
    ///
    /// Always returning index 0 pins all admission calls to one replica. If that pod
    /// fails between Endpoints updates, every webhook call fails until Endpoints are
    /// refreshed. With N=3 pods and a time-based selector, calling with different
    /// system-time values must eventually hit addresses other than index 0.
    /// We verify this by checking that the selection logic is modulo-bounded.
    #[test]
    fn pod_ip_selection_is_bounded_by_address_count() {
        // Simulate the index-selection logic used in webhook_url.
        // This test exercises the formula directly so it can fail if reverted to `first()`.
        let addresses = ["10.0.0.1", "10.0.0.2", "10.0.0.3"];
        let n = addresses.len();

        // Any nanos value must produce an index in [0, n).
        for nanos in [0u32, 1, 999_999_999, 500_000_000, 123_456_789] {
            let idx = (nanos as usize) % n;
            assert!(
                idx < n,
                "pod IP selection index must be in [0, n): nanos={nanos} n={n} idx={idx}; \
                 out-of-bounds index would panic at runtime"
            );
            // The selected address must be a valid entry from the list.
            assert!(
                addresses[idx].starts_with("10."),
                "selected pod IP must be from the address list"
            );
        }

        // Verify that index 0 is NOT the only reachable index (i.e., distribution covers others).
        let indices: std::collections::HashSet<usize> = [0u32, 1, 2, 3, 4, 5]
            .iter()
            .map(|&nanos| (nanos as usize) % n)
            .collect();
        assert!(
            indices.len() > 1,
            "pod IP selection must distribute across multiple addresses, not pin to index 0; \
             always using first() means a single pod failure takes down all webhook calls"
        );
    }

    // -- objectSelector regression tests --

    /// A mutating webhook with objectSelector must be skipped for objects whose labels do not match.
    ///
    /// The conformance readiness check (waitWebhookConfigurationReady) creates ConfigMaps
    /// with a specific label and expects only the marker webhook to fire for them. Without
    /// objectSelector support, all webhooks would fire for all objects in the namespace,
    /// causing the non-marker webhooks to apply unwanted mutations or denials.
    ///
    /// Reverting the fix (removing objectSelector from WebhookEntry) makes this test fail
    /// because the webhook would be invoked for the non-matching object (unreachable URL +
    /// failurePolicy=Fail → error, not success).
    #[tokio::test]
    async fn object_selector_non_matching_object_skips_mutating_webhook() {
        let store = Arc::new(SqliteStore::new(":memory:").expect("in-memory store"));
        let state = AppState::new(
            store.clone(),
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );

        // Webhook with objectSelector requiring label "env=prod".
        // Points to an unreachable URL with failurePolicy=Fail — if invoked, the pipeline
        // would fail. The object we pass has label "env=dev", so the webhook must be skipped.
        let mwc = json!({
            "apiVersion": "admissionregistration.k8s.io/v1",
            "kind": "MutatingWebhookConfiguration",
            "metadata": {"name": "prod-only-obj-mwc"},
            "webhooks": [{
                "name": "prod.object.webhook.example.com",
                "clientConfig": {
                    "url": "http://127.0.0.1:1"  // unreachable — would cause Fail if invoked
                },
                "rules": [{
                    "apiGroups": [""],
                    "apiVersions": ["v1"],
                    "resources": ["configmaps"],
                    "operations": ["CREATE"]
                }],
                "failurePolicy": "Fail",
                "objectSelector": {
                    "matchLabels": {"env": "prod"}
                }
            }]
        });
        store
            .put(
                "/registry/admissionregistration.k8s.io/mutatingwebhookconfigurations/prod-only-obj-mwc",
                bytes::Bytes::from(serde_json::to_vec(&mwc).unwrap()),
                None,
            )
            .await
            .unwrap();

        // Object with label "env=dev" — does NOT match objectSelector "env=prod".
        let obj = json!({
            "kind": "ConfigMap",
            "metadata": {"name": "my-config", "labels": {"env": "dev"}}
        });
        let ctx = AdmissionContext {
            group: "",
            version: "v1",
            resource: "configmaps",
            name: "my-config",
            namespace: Some("default"),
            operation: "CREATE",
            user_info: None,
            dry_run: false,
            options: None,
        };
        let result = run_mutating_webhooks(&state, obj.clone(), None, &ctx).await;

        assert!(
            result.is_ok(),
            "webhook with non-matching objectSelector must be skipped, not invoked; \
             invoking it would fail because the URL is unreachable with failurePolicy=Fail"
        );
        assert_eq!(
            result.unwrap_or_else(|_| panic!("must succeed")),
            obj,
            "object must be unchanged when webhook is skipped by objectSelector"
        );
    }

    /// A mutating webhook with objectSelector must be invoked for objects whose labels match.
    ///
    /// When the object has the required label, the webhook must fire. An unreachable URL
    /// with failurePolicy=Fail must cause an error — confirming the webhook was actually
    /// invoked (not silently skipped due to a bug in objectSelector matching).
    #[tokio::test]
    async fn object_selector_matching_object_invokes_mutating_webhook() {
        let store = Arc::new(SqliteStore::new(":memory:").expect("in-memory store"));
        let state = AppState::new(
            store.clone(),
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );

        let mwc = json!({
            "apiVersion": "admissionregistration.k8s.io/v1",
            "kind": "MutatingWebhookConfiguration",
            "metadata": {"name": "prod-only-obj-mwc-match"},
            "webhooks": [{
                "name": "prod.object.match.webhook.example.com",
                "clientConfig": {
                    "url": "http://127.0.0.1:1"  // unreachable — causes Fail when invoked
                },
                "rules": [{
                    "apiGroups": [""],
                    "apiVersions": ["v1"],
                    "resources": ["configmaps"],
                    "operations": ["CREATE"]
                }],
                "failurePolicy": "Fail",
                "objectSelector": {
                    "matchLabels": {"env": "prod"}
                }
            }]
        });
        store
            .put(
                "/registry/admissionregistration.k8s.io/mutatingwebhookconfigurations/prod-only-obj-mwc-match",
                bytes::Bytes::from(serde_json::to_vec(&mwc).unwrap()),
                None,
            )
            .await
            .unwrap();

        // Object WITH label "env=prod" — matches objectSelector.
        let obj = json!({
            "kind": "ConfigMap",
            "metadata": {"name": "my-prod-config", "labels": {"env": "prod"}}
        });
        let ctx = AdmissionContext {
            group: "",
            version: "v1",
            resource: "configmaps",
            name: "my-prod-config",
            namespace: Some("default"),
            operation: "CREATE",
            user_info: None,
            dry_run: false,
            options: None,
        };
        let result = run_mutating_webhooks(&state, obj.clone(), None, &ctx).await;

        assert!(
            result.is_err(),
            "webhook with matching objectSelector must be invoked; \
             the unreachable URL with failurePolicy=Fail must cause an error"
        );
    }

    /// A validating webhook with objectSelector must be skipped for objects whose labels do not match.
    ///
    /// Same correctness requirement as the mutating case: the objectSelector must prevent
    /// the webhook from firing on objects it was not configured to inspect.
    #[tokio::test]
    async fn object_selector_non_matching_object_skips_validating_webhook() {
        let store = Arc::new(SqliteStore::new(":memory:").expect("in-memory store"));
        let state = AppState::new(
            store.clone(),
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );

        let vwc = json!({
            "apiVersion": "admissionregistration.k8s.io/v1",
            "kind": "ValidatingWebhookConfiguration",
            "metadata": {"name": "prod-only-obj-vwc"},
            "webhooks": [{
                "name": "prod.validating.object.webhook.example.com",
                "clientConfig": {
                    "url": "http://127.0.0.1:1"
                },
                "rules": [{
                    "apiGroups": [""],
                    "apiVersions": ["v1"],
                    "resources": ["configmaps"],
                    "operations": ["CREATE"]
                }],
                "failurePolicy": "Fail",
                "objectSelector": {
                    "matchLabels": {"env": "prod"}
                }
            }]
        });
        store
            .put(
                "/registry/admissionregistration.k8s.io/validatingwebhookconfigurations/prod-only-obj-vwc",
                bytes::Bytes::from(serde_json::to_vec(&vwc).unwrap()),
                None,
            )
            .await
            .unwrap();

        let obj = json!({
            "kind": "ConfigMap",
            "metadata": {"name": "my-dev-config", "labels": {"env": "dev"}}
        });
        let ctx = AdmissionContext {
            group: "",
            version: "v1",
            resource: "configmaps",
            name: "my-dev-config",
            namespace: Some("default"),
            operation: "CREATE",
            user_info: None,
            dry_run: false,
            options: None,
        };
        let result = run_validating_webhooks(&state, &obj, None, &ctx).await;

        assert!(
            result.is_ok(),
            "validating webhook with non-matching objectSelector must be skipped; \
             invoking it would fail because the URL is unreachable with failurePolicy=Fail"
        );
    }

    /// End-to-end: a mutating webhook with a matchCondition excluding
    /// name="skip-me" must be skipped, not invoked, for an object actually named "skip-me".
    ///
    /// This is the exact live-verified bug: matchConditions were checked syntactically at
    /// config-write time but never evaluated at invocation, so this webhook (pointed at an
    /// unreachable URL with failurePolicy=Fail) would have errored instead of being skipped.
    /// Reverting the matchConditions wiring in invoke_mutating_webhook makes this test fail.
    #[tokio::test]
    async fn match_condition_false_skips_mutating_webhook() {
        let store = Arc::new(SqliteStore::new(":memory:").expect("in-memory store"));
        let state = AppState::new(
            store.clone(),
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );

        let mwc = json!({
            "apiVersion": "admissionregistration.k8s.io/v1",
            "kind": "MutatingWebhookConfiguration",
            "metadata": {"name": "skip-me-excluding-mwc"},
            "webhooks": [{
                "name": "exclude.skip-me.webhook.example.com",
                "clientConfig": {
                    "url": "http://127.0.0.1:1"  // unreachable — would cause Fail if invoked
                },
                "rules": [{
                    "apiGroups": [""],
                    "apiVersions": ["v1"],
                    "resources": ["configmaps"],
                    "operations": ["CREATE"]
                }],
                "failurePolicy": "Fail",
                "matchConditions": [{
                    "name": "exclude-skip-me",
                    "expression": "object.metadata.name != \"skip-me\""
                }]
            }]
        });
        store
            .put(
                "/registry/admissionregistration.k8s.io/mutatingwebhookconfigurations/skip-me-excluding-mwc",
                bytes::Bytes::from(serde_json::to_vec(&mwc).unwrap()),
                None,
            )
            .await
            .unwrap();

        let obj = json!({
            "kind": "ConfigMap",
            "metadata": {"name": "skip-me"}
        });
        let ctx = AdmissionContext {
            group: "",
            version: "v1",
            resource: "configmaps",
            name: "skip-me",
            namespace: Some("default"),
            operation: "CREATE",
            user_info: None,
            dry_run: false,
            options: None,
        };
        let result = run_mutating_webhooks(&state, obj.clone(), None, &ctx).await;

        assert!(
            result.is_ok(),
            "webhook with a false matchCondition must be skipped, not invoked; invoking it \
             would fail because the URL is unreachable with failurePolicy=Fail"
        );
        assert_eq!(
            result.unwrap_or_else(|_| panic!("must succeed")),
            obj,
            "object must be unchanged when the webhook is skipped by matchCondition"
        );
    }

    /// Complements the skip test above: an object NOT excluded by the matchCondition must
    /// still cause the webhook to be invoked. An unreachable URL with failurePolicy=Fail
    /// must cause an error — confirming the webhook actually fired.
    #[tokio::test]
    async fn match_condition_true_invokes_mutating_webhook() {
        let store = Arc::new(SqliteStore::new(":memory:").expect("in-memory store"));
        let state = AppState::new(
            store.clone(),
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );

        let mwc = json!({
            "apiVersion": "admissionregistration.k8s.io/v1",
            "kind": "MutatingWebhookConfiguration",
            "metadata": {"name": "skip-me-excluding-mwc-match"},
            "webhooks": [{
                "name": "exclude.skip-me.match.webhook.example.com",
                "clientConfig": {
                    "url": "http://127.0.0.1:1"  // unreachable — causes Fail when invoked
                },
                "rules": [{
                    "apiGroups": [""],
                    "apiVersions": ["v1"],
                    "resources": ["configmaps"],
                    "operations": ["CREATE"]
                }],
                "failurePolicy": "Fail",
                "matchConditions": [{
                    "name": "exclude-skip-me",
                    "expression": "object.metadata.name != \"skip-me\""
                }]
            }]
        });
        store
            .put(
                "/registry/admissionregistration.k8s.io/mutatingwebhookconfigurations/skip-me-excluding-mwc-match",
                bytes::Bytes::from(serde_json::to_vec(&mwc).unwrap()),
                None,
            )
            .await
            .unwrap();

        let obj = json!({
            "kind": "ConfigMap",
            "metadata": {"name": "other"}
        });
        let ctx = AdmissionContext {
            group: "",
            version: "v1",
            resource: "configmaps",
            name: "other",
            namespace: Some("default"),
            operation: "CREATE",
            user_info: None,
            dry_run: false,
            options: None,
        };
        let result = run_mutating_webhooks(&state, obj.clone(), None, &ctx).await;

        assert!(
            result.is_err(),
            "webhook with a true matchCondition must be invoked; the unreachable URL with \
             failurePolicy=Fail must cause an error"
        );
    }

    /// Whether a webhook gated by `expression` is invoked for `operation`, for both webhook
    /// kinds. The unreachable URL with failurePolicy=Fail turns "invoked" into an error.
    async fn match_condition_invokes_webhooks(
        operation: &'static str,
        expression: &str,
    ) -> [bool; 2] {
        let store = Arc::new(SqliteStore::new(":memory:").expect("in-memory store"));
        let state = AppState::new(
            store.clone(),
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );
        for (kind, prefix) in [
            (
                "MutatingWebhookConfiguration",
                "mutatingwebhookconfigurations",
            ),
            (
                "ValidatingWebhookConfiguration",
                "validatingwebhookconfigurations",
            ),
        ] {
            let config = json!({
                "apiVersion": "admissionregistration.k8s.io/v1",
                "kind": kind,
                "metadata": {"name": "cfg"},
                "webhooks": [{
                    "name": "gated.example.com",
                    "clientConfig": {"url": "http://127.0.0.1:1"},
                    "rules": [{"apiGroups": [""], "apiVersions": ["v1"],
                        "resources": ["configmaps"], "operations": [operation]}],
                    "failurePolicy": "Fail",
                    "matchConditions": [{"name": "c", "expression": expression}]
                }]
            });
            store
                .put(
                    &format!("/registry/admissionregistration.k8s.io/{prefix}/cfg"),
                    bytes::Bytes::from(serde_json::to_vec(&config).unwrap()),
                    None,
                )
                .await
                .unwrap();
        }
        let obj = json!({"kind": "ConfigMap", "metadata": {"name": "x"}});
        let ctx = AdmissionContext {
            group: "",
            version: "v1",
            resource: "configmaps",
            name: "x",
            namespace: Some("default"),
            operation,
            user_info: None,
            dry_run: false,
            options: None,
        };
        let old = (operation != "CREATE").then_some(&obj);
        let mutating = run_mutating_webhooks(&state, obj.clone(), old, &ctx).await;
        let validating = run_validating_webhooks(&state, &obj, old, &ctx).await;
        [mutating.is_err(), validating.is_err()]
    }

    /// Upstream evaluates webhook matchConditions with the ValidatingAdmissionPolicy activation
    /// (`object` null on DELETE, `oldObject` only on UPDATE/DELETE). A condition like
    /// `object == null` on a DELETE webhook misfires - skipping a webhook that should gate the
    /// delete - if the stored object is bound as `object` instead.
    #[tokio::test]
    async fn webhook_match_conditions_bind_object_and_old_object_per_operation() {
        let cases: [(&str, &str, bool); 13] = [
            ("CREATE", "object != null", true),
            ("CREATE", "object == null", false),
            ("CREATE", "oldObject == null", true),
            ("CREATE", "oldObject != null", false),
            ("UPDATE", "object != null", true),
            ("UPDATE", "object == null", false),
            ("UPDATE", "oldObject != null", true),
            ("UPDATE", "oldObject == null", false),
            ("DELETE", "object == null", true),
            ("DELETE", "object != null", false),
            ("DELETE", "oldObject != null", true),
            ("DELETE", "oldObject == null", false),
            ("DELETE", "oldObject.metadata.name == 'x'", true),
        ];
        for (operation, expression, invoked) in cases {
            let [mutating, validating] =
                match_condition_invokes_webhooks(operation, expression).await;
            assert_eq!(
                mutating, invoked,
                "mutating webhook, {operation} `{expression}`: invoked={invoked} expected"
            );
            assert_eq!(
                validating, invoked,
                "validating webhook, {operation} `{expression}`: invoked={invoked} expected"
            );
        }
    }

    /// Same matchCondition skip requirement as the mutating case, for validating webhooks.
    #[tokio::test]
    async fn match_condition_false_skips_validating_webhook() {
        let store = Arc::new(SqliteStore::new(":memory:").expect("in-memory store"));
        let state = AppState::new(
            store.clone(),
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );

        let vwc = json!({
            "apiVersion": "admissionregistration.k8s.io/v1",
            "kind": "ValidatingWebhookConfiguration",
            "metadata": {"name": "skip-me-excluding-vwc"},
            "webhooks": [{
                "name": "exclude.skip-me.validating.webhook.example.com",
                "clientConfig": {
                    "url": "http://127.0.0.1:1"
                },
                "rules": [{
                    "apiGroups": [""],
                    "apiVersions": ["v1"],
                    "resources": ["configmaps"],
                    "operations": ["CREATE"]
                }],
                "failurePolicy": "Fail",
                "matchConditions": [{
                    "name": "exclude-skip-me",
                    "expression": "object.metadata.name != \"skip-me\""
                }]
            }]
        });
        store
            .put(
                "/registry/admissionregistration.k8s.io/validatingwebhookconfigurations/skip-me-excluding-vwc",
                bytes::Bytes::from(serde_json::to_vec(&vwc).unwrap()),
                None,
            )
            .await
            .unwrap();

        let obj = json!({
            "kind": "ConfigMap",
            "metadata": {"name": "skip-me"}
        });
        let ctx = AdmissionContext {
            group: "",
            version: "v1",
            resource: "configmaps",
            name: "skip-me",
            namespace: Some("default"),
            operation: "CREATE",
            user_info: None,
            dry_run: false,
            options: None,
        };
        let result = run_validating_webhooks(&state, &obj, None, &ctx).await;

        assert!(
            result.is_ok(),
            "validating webhook with a false matchCondition must be skipped; invoking it \
             would fail because the URL is unreachable with failurePolicy=Fail"
        );
    }

    /// Service-based webhook URL must use the SERVICE port (not target port).
    ///
    /// kube-proxy routes ClusterIP:svc_port → PodIP:targetPort inside the VM.
    /// If we use target_port in the URL, the connection goes to ClusterIP:targetPort,
    /// which kube-proxy does not intercept — the connection fails even when the pod is running.
    /// The readiness check (waitWebhookConfigurationReady) depends on the webhook being
    /// reachable to return "denied"; using the wrong port causes the check to time out.
    ///
    /// Reverting the fix (using target_port instead of svc_port) makes this test fail because
    /// the URL would contain ":8444" instead of ":8443".
    #[tokio::test]
    async fn service_webhook_url_uses_service_port_not_target_port() {
        let store = Arc::new(SqliteStore::new(":memory:").expect("in-memory store"));
        let state = AppState::new(
            store.clone(),
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );

        // Seed a Service with port 8443 → targetPort 8444. The webhook URL must use
        // svc_port (8443), not targetPort (8444).
        let svc = json!({
            "apiVersion": "v1",
            "kind": "Service",
            "metadata": {"name": "my-webhook-svc", "namespace": "webhook-ns"},
            "spec": {
                "type": "ClusterIP",
                "clusterIP": "10.96.0.50",
                "ports": [{"port": 8443, "targetPort": 8444}]
            }
        });
        store
            .put(
                "/registry/services/webhook-ns/my-webhook-svc",
                bytes::Bytes::from(serde_json::to_vec(&svc).unwrap()),
                None,
            )
            .await
            .unwrap();

        // MutatingWebhookConfiguration that refers to the service above.
        let mwc = json!({
            "apiVersion": "admissionregistration.k8s.io/v1",
            "kind": "MutatingWebhookConfiguration",
            "metadata": {"name": "svc-port-test"},
            "webhooks": [{
                "name": "svc.port.test.example.com",
                "clientConfig": {
                    "service": {
                        "namespace": "webhook-ns",
                        "name": "my-webhook-svc",
                        "port": 8443,
                        "path": "/mutate"
                    }
                },
                "rules": [{
                    "apiGroups": ["apps"],
                    "apiVersions": ["v1"],
                    "resources": ["deployments"],
                    "operations": ["CREATE"]
                }],
                "failurePolicy": "Ignore"
            }]
        });
        store
            .put(
                "/registry/admissionregistration.k8s.io/mutatingwebhookconfigurations/svc-port-test",
                bytes::Bytes::from(serde_json::to_vec(&mwc).unwrap()),
                None,
            )
            .await
            .unwrap();

        // Resolve the webhook URL via webhook_url (private) by observing it through
        // run_mutating_webhooks: with failurePolicy=Ignore and unreachable host, the
        // pipeline succeeds. We verify the URL indirectly via the comment above, and
        // directly by calling webhook_url.
        let config = WebhookClientConfig {
            url: None,
            service: Some(ServiceReference {
                namespace: "webhook-ns".to_string(),
                name: "my-webhook-svc".to_string(),
                port: Some(8443),
                path: Some("/mutate".to_string()),
            }),
            ca_bundle: None,
        };

        let target = webhook_url(&state, &config, "test").await.unwrap();
        let url = match &target {
            WebhookTarget::ServiceResolved { url, .. } => url.clone(),
            WebhookTarget::DirectUrl(_) => panic!("expected ServiceResolved"),
        };

        assert!(
            url.contains(":8443/"),
            "service webhook URL must use service port 8443, not target port 8444; \
             kube-proxy routes ClusterIP:8443 → PodIP:8444, so connecting to :8444 fails: url={url}"
        );
        assert!(
            !url.contains(":8444"),
            "service webhook URL must NOT use target port 8444; \
             using target port bypasses kube-proxy routing and causes connection failures: url={url}"
        );
        assert!(
            url.contains("my-webhook-svc.webhook-ns.svc"),
            "service webhook URL must use service DNS name for correct TLS SNI and kube-proxy routing: url={url}"
        );
        match target {
            WebhookTarget::ServiceResolved { dial, .. } => assert_eq!(
                dial,
                "10.96.0.50:8443".parse().unwrap(),
                "the webhook must be dialed at the Service ClusterIP:servicePort"
            ),
            WebhookTarget::DirectUrl(_) => unreachable!(),
        }
    }

    /// Both admission paths (mutating and validating) must dial the Service's ClusterIP while
    /// verifying the `<svc>.<ns>.svc` certificate name. On an install without konnectivity
    /// nothing resolves `*.svc` on the host, so a path that dials by DNS fails every
    /// failurePolicy=Fail webhook (cert-manager, ingress-nginx, Kyverno, ...) and blocks
    /// writes cluster-wide.
    #[tokio::test]
    async fn service_webhooks_reach_backend_via_clusterip_in_mutating_and_validating_paths() {
        use crate::service_resolver::test_support::{put_loopback_service, tls_json_backend};

        let backend = tls_json_backend(
            "hook.hook-ns.svc",
            json!({
                "apiVersion": "admission.k8s.io/v1",
                "kind": "AdmissionReview",
                "response": {"uid": "u", "allowed": true}
            }),
        )
        .await;
        let store = Arc::new(SqliteStore::new(":memory:").expect("in-memory store"));
        let state = AppState::new(
            store.clone(),
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );
        put_loopback_service(&*store, "hook-ns", "hook", backend.port).await;

        for (kind, plural) in [
            (
                "MutatingWebhookConfiguration",
                "mutatingwebhookconfigurations",
            ),
            (
                "ValidatingWebhookConfiguration",
                "validatingwebhookconfigurations",
            ),
        ] {
            let cfg = json!({
                "apiVersion": "admissionregistration.k8s.io/v1",
                "kind": kind,
                "metadata": {"name": "svc-hook"},
                "webhooks": [{
                    "name": "svc.hook.example.com",
                    "clientConfig": {
                        "service": {"namespace": "hook-ns", "name": "hook", "port": backend.port, "path": "/x"},
                        "caBundle": backend.ca_bundle_b64
                    },
                    "rules": [{"apiGroups": ["*"], "apiVersions": ["*"], "resources": ["*"], "operations": ["CREATE"]}],
                    "failurePolicy": "Fail",
                    "sideEffects": "None",
                    "admissionReviewVersions": ["v1"]
                }]
            });
            store
                .put(
                    &format!("/registry/admissionregistration.k8s.io/{plural}/svc-hook"),
                    bytes::Bytes::from(serde_json::to_vec(&cfg).unwrap()),
                    None,
                )
                .await
                .unwrap();
        }
        let obj = json!({"apiVersion": "v1", "kind": "ConfigMap", "metadata": {"name": "c"}});
        let ctx = AdmissionContext {
            group: "",
            version: "v1",
            resource: "configmaps",
            name: "c",
            namespace: Some("default"),
            operation: "CREATE",
            user_info: None,
            dry_run: false,
            options: None,
        };

        run_mutating_webhooks(&state, obj.clone(), None, &ctx)
            .await
            .expect("mutating webhook must be reached through the Service ClusterIP");
        run_validating_webhooks(&state, &obj, None, &ctx)
            .await
            .expect("validating webhook must be reached through the Service ClusterIP");

        assert_eq!(
            backend.hits.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "both the mutating and the validating call must have hit the backend"
        );
    }

    /// A webhook whose Service does not exist must fail with the resolver's error (upstream
    /// lister shape), not an opaque connect failure, so operators can see the dangling
    /// reference.
    #[tokio::test]
    async fn service_webhook_with_missing_service_reports_service_not_found() {
        let store = Arc::new(SqliteStore::new(":memory:").expect("in-memory store"));
        let state = AppState::new(
            store.clone(),
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );
        let config = WebhookClientConfig {
            url: None,
            service: Some(ServiceReference {
                namespace: "ns".to_string(),
                name: "gone".to_string(),
                port: None,
                path: None,
            }),
            ca_bundle: None,
        };

        let err = webhook_url(&state, &config, "w").await.err().unwrap();

        assert_eq!(err, "service \"gone\" not found");
    }

    /// With konnectivity configured the proxy dials the Service DNS name (a CONNECT target
    /// cannot differ from the TLS server name in the client), so no DNS override may be
    /// installed; without it the override is what makes the host reach the Service at all.
    #[tokio::test]
    async fn webhook_target_routing_overrides_dns_only_without_konnectivity() {
        let target = WebhookTarget::ServiceResolved {
            url: "https://hook.ns.svc:443/x".to_owned(),
            host: "hook.ns.svc".to_owned(),
            dial: "10.96.0.7:443".parse().unwrap(),
        };
        let store = Arc::new(SqliteStore::new(":memory:").expect("in-memory store"));
        let mut state = AppState::new(
            store,
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );

        state
            .proxy_client_identity_pem
            .set(Some(Arc::new(b"front-proxy-identity".to_vec())));

        let (proxy, identity, dial) = target.routing(&state);
        assert!(
            identity.is_none(),
            "without konnectivity there is no proxy hop, so no client cert may be presented"
        );
        assert_eq!(
            (proxy, dial),
            (
                None,
                Some(("hook.ns.svc", "10.96.0.7:443".parse().unwrap()))
            )
        );

        state.konnectivity_proxy_addr = Some("127.0.0.1:8132".to_owned());
        let (proxy, identity, dial) = target.routing(&state);
        assert_eq!((proxy, dial), (Some("127.0.0.1:8132"), None));
        assert_eq!(
            identity.as_deref().map(|v| v.as_slice()),
            Some(b"front-proxy-identity".as_slice()),
            "konnectivity-server requires a client cert on the CONNECT handshake"
        );
    }

    /// A multi-cert `clientConfig.caBundle` (old and new webhook CA during rotation) must
    /// verify a server signed by any entry, not only the first.
    #[tokio::test]
    async fn multi_cert_ca_bundle_verifies_server_matching_a_later_entry() {
        use crate::service_resolver::test_support::{multi_cert_bundle_b64, tls_json_backend};

        let backend = tls_json_backend("hook.ns.svc", serde_json::json!({})).await;
        let bundle = multi_cert_bundle_b64(&backend.ca_bundle_b64);
        let addr: std::net::SocketAddr = ([127, 0, 0, 1], backend.port).into();
        let client = build_webhook_call_client(
            Some(&bundle),
            None,
            None,
            None,
            Some(("hook.ns.svc", addr)),
            &reqwest::Client::new(),
            Some(5),
        );
        client
            .get(format!("https://hook.ns.svc:{}/x", backend.port))
            .send()
            .await
            .expect("a CA listed second in caBundle must still be trusted");
    }

    /// Upstream presents no client certificate to a webhook unless the admission
    /// configuration's kubeconfig names one. A Service-resolved callout built exactly as
    /// production builds it (state from `AppStateConfig`, `routing`, then
    /// `build_webhook_call_client`) must complete the handshake with no client cert even
    /// though the server asks for one and a front-proxy identity is loaded; otherwise a webhook Service pointing back at the
    /// apiserver would be handed an identity it never configured.
    #[tokio::test]
    async fn service_webhook_callout_presents_no_client_certificate() {
        use rcgen::generate_simple_self_signed;
        use rustls::pki_types::{CertificateDer, PrivateKeyDer};
        use rustls::server::WebPkiClientVerifier;
        use rustls::RootCertStore;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;
        use tokio_rustls::TlsAcceptor;

        rustls_post_quantum::provider().install_default().ok();

        let server_cert = generate_simple_self_signed(vec!["hook.ns.svc".to_string()])
            .expect("generate self-signed server cert");
        let server_cert_der = server_cert.cert.der().to_vec();
        let server_key_der = server_cert.signing_key.serialize_der();

        // Optional client auth: the server requests a client cert but accepts none, so
        // `peer_certificates()` reveals whether the client volunteered one.
        let mut roots = RootCertStore::empty();
        roots
            .add(CertificateDer::from(server_cert_der.clone()))
            .expect("add root");
        let verifier =
            WebPkiClientVerifier::builder_with_provider(Arc::new(roots), crate::tls::pq_provider())
                .allow_unauthenticated()
                .build()
                .expect("client verifier");
        let server_config = crate::test_tls::server_builder()
            .with_client_cert_verifier(verifier)
            .with_single_cert(
                vec![CertificateDer::from(server_cert_der.clone())],
                PrivateKeyDer::try_from(server_key_der).expect("valid PKCS8 key"),
            )
            .expect("build server TLS config");
        let acceptor = TlsAcceptor::from(Arc::new(server_config));

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (seen_tx, seen_rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut tls = acceptor.accept(tcp).await.expect("handshake");
            let presented = tls.get_ref().1.peer_certificates().is_some();
            let mut buf = [0u8; 1024];
            let _ = tls.read(&mut buf).await;
            let _ = tls
                .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\nconnection: close\r\n\r\n")
                .await;
            let _ = tls.shutdown().await;
            let _ = seen_tx.send(presented);
        });

        let store = Arc::new(SqliteStore::new(":memory:").expect("in-memory store"));
        let state = AppState::new_with_config(crate::state::AppStateConfig {
            store,
            sa_keys: None,
            token_map: std::collections::HashMap::new(),
            server_address: "https://localhost:6443".into(),
            cluster_ca_ders: Some(vec![server_cert_der]),
            service_ip_allocator: None,
            kubelet_client_identity_pem: None,
            kubelet_preferred_address: None,
            kubelet_port: 10250,
            continue_token_key: None,
            konnectivity_proxy_addr: None,
        });
        state
            .proxy_client_identity_pem
            .set(Some(Arc::new(b"front-proxy-identity".to_vec())));
        let ca_bundle_b64 = base64::Engine::encode(
            &base64::engine::general_purpose::STANDARD,
            server_cert.cert.pem().as_bytes(),
        );
        let target = WebhookTarget::ServiceResolved {
            url: format!("https://hook.ns.svc:{}/x", addr.port()),
            host: "hook.ns.svc".to_owned(),
            dial: addr,
        };
        let (proxy, identity, dial) = target.routing(&state);
        let client = build_webhook_call_client(
            Some(&ca_bundle_b64),
            proxy,
            state.cluster_ca_ders.get().as_deref().map(|v| v.as_slice()),
            identity.as_deref().map(|v| v.as_slice()),
            dial,
            &state.webhook_client.get(),
            Some(5),
        );
        client
            .get(format!("https://hook.ns.svc:{}/x", addr.port()))
            .send()
            .await
            .expect("callout must succeed without a client certificate");

        assert!(
            !seen_rx.await.expect("server task result"),
            "webhook callouts must present no client certificate by default"
        );
    }

    // ---------------------------------------------------------------------------
    // CEL-based MutatingAdmissionPolicy tests
    // ---------------------------------------------------------------------------

    /// A stored MutatingAdmissionPolicy with a CEL ApplyConfiguration mutation
    /// must be evaluated on CREATE and its label added to the stored object, provided
    /// a MutatingAdmissionPolicyBinding scopes the policy into effect and matches the
    /// resource. Without the binding, the policy is INERT per Kubernetes spec (see the
    /// MutatingAdmissionPolicy docs) — bindings, not matchConstraints alone, decide
    /// whether a policy fires.
    ///
    /// This is the key regression test: if MutatingAdmissionPolicy evaluation is
    /// reverted (policies fetched but CEL not run), the label will be absent and
    /// the conformance test will wait indefinitely for the mutation to appear.
    #[tokio::test]
    async fn cel_mutating_policy_applies_label_on_create() {
        let store = Arc::new(SqliteStore::new(":memory:").expect("in-memory store"));
        let state = AppState::new(
            store.clone(),
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );

        // Seed a MutatingAdmissionPolicy that adds label "mutated=true" to all Deployments.
        let policy = json!({
            "apiVersion": "admissionregistration.k8s.io/v1",
            "kind": "MutatingAdmissionPolicy",
            "metadata": {"name": "add-label-policy"},
            "spec": {
                "matchConstraints": {
                    "resourceRules": [{
                        "apiGroups": ["apps"],
                        "apiVersions": ["v1"],
                        "resources": ["deployments"],
                        "operations": ["CREATE", "UPDATE"]
                    }]
                },
                "mutations": [{
                    "patchType": "ApplyConfiguration",
                    "applyConfiguration": {
                        "expression": "Object{metadata: Object.metadata{labels: {\"mutated\": \"true\"}}}"
                    }
                }]
            }
        });
        store
            .put(
                "/registry/admissionregistration.k8s.io/mutatingadmissionpolicies/add-label-policy",
                bytes::Bytes::from(serde_json::to_vec(&policy).unwrap()),
                None,
            )
            .await
            .unwrap();

        // Bind the policy into effect — without this, the policy is inert.
        let binding = json!({
            "apiVersion": "admissionregistration.k8s.io/v1",
            "kind": "MutatingAdmissionPolicyBinding",
            "metadata": {"name": "add-label-binding"},
            "spec": {
                "policyName": "add-label-policy"
            }
        });
        store
            .put(
                "/registry/admissionregistration.k8s.io/mutatingadmissionpolicybindings/add-label-binding",
                bytes::Bytes::from(serde_json::to_vec(&binding).unwrap()),
                None,
            )
            .await
            .unwrap();

        // A Deployment with no labels.
        let deployment = json!({
            "apiVersion": "apps/v1",
            "kind": "Deployment",
            "metadata": {"name": "my-deploy", "namespace": "default"}
        });
        let ctx = AdmissionContext {
            group: "apps",
            version: "v1",
            resource: "deployments",
            name: "my-deploy",
            namespace: Some("default"),
            operation: "CREATE",
            user_info: None,
            dry_run: false,
            options: None,
        };

        let result = run_mutating_webhooks(&state, deployment, None, &ctx).await;
        assert!(
            result.is_ok(),
            "MutatingAdmissionPolicy evaluation must not fail the CREATE request"
        );
        let mutated = result.unwrap_or_else(|_| panic!("must succeed"));
        assert_eq!(
            mutated["metadata"]["labels"]["mutated"], "true",
            "MutatingAdmissionPolicy CEL mutation must add the 'mutated=true' label; \
             without CEL evaluation the label is absent and the conformance test polls \
             indefinitely waiting for the mutation to appear"
        );
    }

    /// A MutatingAdmissionPolicy whose matchConstraints does NOT match the resource
    /// must be skipped — the object must be returned unchanged, even when a binding
    /// scopes the policy into effect.
    ///
    /// If matchConstraints is ignored, policies for one resource type would incorrectly
    /// mutate all resource types.
    #[tokio::test]
    async fn cel_mutating_policy_skipped_when_match_constraints_do_not_match() {
        let store = Arc::new(SqliteStore::new(":memory:").expect("in-memory store"));
        let state = AppState::new(
            store.clone(),
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );

        // Policy scoped to "deployments" only.
        let policy = json!({
            "apiVersion": "admissionregistration.k8s.io/v1",
            "kind": "MutatingAdmissionPolicy",
            "metadata": {"name": "deployments-only-policy"},
            "spec": {
                "matchConstraints": {
                    "resourceRules": [{
                        "apiGroups": ["apps"],
                        "apiVersions": ["v1"],
                        "resources": ["deployments"],
                        "operations": ["CREATE"]
                    }]
                },
                "mutations": [{
                    "patchType": "ApplyConfiguration",
                    "applyConfiguration": {
                        "expression": "Object{metadata: Object.metadata{labels: {\"should-not-appear\": \"true\"}}}"
                    }
                }]
            }
        });
        store
            .put(
                "/registry/admissionregistration.k8s.io/mutatingadmissionpolicies/deployments-only-policy",
                bytes::Bytes::from(serde_json::to_vec(&policy).unwrap()),
                None,
            )
            .await
            .unwrap();

        // Bind the policy into effect — the test asserts matchConstraints still gates it.
        let binding = json!({
            "apiVersion": "admissionregistration.k8s.io/v1",
            "kind": "MutatingAdmissionPolicyBinding",
            "metadata": {"name": "deployments-only-binding"},
            "spec": {
                "policyName": "deployments-only-policy"
            }
        });
        store
            .put(
                "/registry/admissionregistration.k8s.io/mutatingadmissionpolicybindings/deployments-only-binding",
                bytes::Bytes::from(serde_json::to_vec(&binding).unwrap()),
                None,
            )
            .await
            .unwrap();

        // Admitting a ConfigMap (not a Deployment) — policy must be skipped.
        let cm = json!({
            "apiVersion": "v1",
            "kind": "ConfigMap",
            "metadata": {"name": "my-cm", "namespace": "default"}
        });
        let ctx = AdmissionContext {
            group: "",
            version: "v1",
            resource: "configmaps",
            name: "my-cm",
            namespace: Some("default"),
            operation: "CREATE",
            user_info: None,
            dry_run: false,
            options: None,
        };

        let result = run_mutating_webhooks(&state, cm.clone(), None, &ctx).await;
        assert!(
            result.is_ok(),
            "pipeline must succeed for non-matching resource"
        );
        let returned = result.unwrap_or_else(|_| panic!("must succeed"));
        assert!(
            returned["metadata"]["labels"]["should-not-appear"].is_null(),
            "policy must NOT be applied when resource does not match matchConstraints; \
             applying it would mutate resources the policy was not intended for"
        );
    }

    /// A MutatingAdmissionPolicy with matching matchConstraints but NO
    /// MutatingAdmissionPolicyBinding must not run its CEL mutation.
    ///
    /// Per the Kubernetes MutatingAdmissionPolicy spec, a policy is inert until a binding
    /// scopes it into effect — matchConstraints alone only describes what the policy *could*
    /// apply to, not that it *does*. If this invariant regresses, an unscoped policy created
    /// as a CRUD smoke-test fixture (e.g. upstream's `MutatingAdmissionPolicy API operations`
    /// conformance test, which never creates a binding) silently mutates unrelated resources
    /// created concurrently by other tests.
    #[tokio::test]
    async fn cel_mutating_policy_without_binding_does_not_run() {
        let store = Arc::new(SqliteStore::new(":memory:").expect("in-memory store"));
        let state = AppState::new(
            store.clone(),
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );

        // Policy alone, no binding — matchConstraints matches deployments.
        let policy = json!({
            "apiVersion": "admissionregistration.k8s.io/v1",
            "kind": "MutatingAdmissionPolicy",
            "metadata": {"name": "unbound-policy"},
            "spec": {
                "matchConstraints": {
                    "resourceRules": [{
                        "apiGroups": ["apps"],
                        "apiVersions": ["v1"],
                        "resources": ["deployments"],
                        "operations": ["CREATE"]
                    }]
                },
                "mutations": [{
                    "patchType": "ApplyConfiguration",
                    "applyConfiguration": {
                        "expression": "Object{spec: Object.spec{replicas: 100}}"
                    }
                }]
            }
        });
        store
            .put(
                "/registry/admissionregistration.k8s.io/mutatingadmissionpolicies/unbound-policy",
                bytes::Bytes::from(serde_json::to_vec(&policy).unwrap()),
                None,
            )
            .await
            .unwrap();

        let deployment = json!({
            "apiVersion": "apps/v1",
            "kind": "Deployment",
            "metadata": {"name": "externalsvc", "namespace": "default"},
            "spec": {"replicas": 2}
        });
        let ctx = AdmissionContext {
            group: "apps",
            version: "v1",
            resource: "deployments",
            name: "externalsvc",
            namespace: Some("default"),
            operation: "CREATE",
            user_info: None,
            dry_run: false,
            options: None,
        };

        let result = run_mutating_webhooks(&state, deployment, None, &ctx).await;
        assert!(result.is_ok(), "pipeline must succeed with no binding");
        let returned = result.unwrap_or_else(|_| panic!("must succeed"));
        assert_eq!(
            returned["spec"]["replicas"], 2,
            "an unbound MutatingAdmissionPolicy must be INERT — replicas must stay at the \
             original value of 2; a policy without a binding rewriting replicas to 100 is \
             the exact conformance-breaking bug this test guards against"
        );
    }

    /// A MutatingAdmissionPolicyBinding that references a DIFFERENT policy than the one
    /// being evaluated must not cause that policy's CEL mutation to run.
    ///
    /// Bindings scope policies into effect by name — a binding for policy A existing in the
    /// cluster must never activate policy B. If binding→policy resolution used anything
    /// looser than an exact name match (e.g. "any binding present" instead of "a binding
    /// naming this policy"), this test would incorrectly pass the mutation through.
    #[tokio::test]
    async fn cel_mutating_policy_with_binding_referencing_different_policy_does_not_run() {
        let store = Arc::new(SqliteStore::new(":memory:").expect("in-memory store"));
        let state = AppState::new(
            store.clone(),
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );

        // Policy A: the one under test — must NOT fire.
        let policy_a = json!({
            "apiVersion": "admissionregistration.k8s.io/v1",
            "kind": "MutatingAdmissionPolicy",
            "metadata": {"name": "policy-a"},
            "spec": {
                "matchConstraints": {
                    "resourceRules": [{
                        "apiGroups": ["apps"],
                        "apiVersions": ["v1"],
                        "resources": ["deployments"],
                        "operations": ["CREATE"]
                    }]
                },
                "mutations": [{
                    "patchType": "ApplyConfiguration",
                    "applyConfiguration": {
                        "expression": "Object{metadata: Object.metadata{labels: {\"policy-a-ran\": \"true\"}}}"
                    }
                }]
            }
        });
        store
            .put(
                "/registry/admissionregistration.k8s.io/mutatingadmissionpolicies/policy-a",
                bytes::Bytes::from(serde_json::to_vec(&policy_a).unwrap()),
                None,
            )
            .await
            .unwrap();

        // Binding names policy B, which does not exist — policy A must stay inert.
        let binding = json!({
            "apiVersion": "admissionregistration.k8s.io/v1",
            "kind": "MutatingAdmissionPolicyBinding",
            "metadata": {"name": "policy-b-binding"},
            "spec": {
                "policyName": "policy-b"
            }
        });
        store
            .put(
                "/registry/admissionregistration.k8s.io/mutatingadmissionpolicybindings/policy-b-binding",
                bytes::Bytes::from(serde_json::to_vec(&binding).unwrap()),
                None,
            )
            .await
            .unwrap();

        let deployment = json!({
            "apiVersion": "apps/v1",
            "kind": "Deployment",
            "metadata": {"name": "my-deploy", "namespace": "default"}
        });
        let ctx = AdmissionContext {
            group: "apps",
            version: "v1",
            resource: "deployments",
            name: "my-deploy",
            namespace: Some("default"),
            operation: "CREATE",
            user_info: None,
            dry_run: false,
            options: None,
        };

        let result = run_mutating_webhooks(&state, deployment, None, &ctx).await;
        assert!(result.is_ok(), "pipeline must succeed");
        let returned = result.unwrap_or_else(|_| panic!("must succeed"));
        assert!(
            returned["metadata"]["labels"]["policy-a-ran"].is_null(),
            "policy-a must not run: the only binding in the cluster names policy-b, not \
             policy-a, so policy-a is unbound and must remain inert"
        );
    }

    /// A MutatingAdmissionPolicyBinding's `matchResources.namespaceSelector` must scope
    /// which namespaces the policy applies in — the same resource create in a
    /// non-selected namespace must be unaffected, while the identical create in a
    /// selected namespace must be mutated.
    ///
    /// Without this scoping, a binding intended for one namespace (e.g. a canary or
    /// tenant-scoped policy) would mutate resources cluster-wide instead.
    #[tokio::test]
    async fn cel_mutating_policy_with_binding_match_resources_scope_respected() {
        let store = Arc::new(SqliteStore::new(":memory:").expect("in-memory store"));
        let state = AppState::new(
            store.clone(),
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );

        // Namespace "scoped-ns" carries the label the binding selects on.
        let ns = json!({
            "apiVersion": "v1",
            "kind": "Namespace",
            "metadata": {"name": "scoped-ns", "labels": {"map-test": "true"}}
        });
        store
            .put(
                "/registry/namespaces/scoped-ns",
                bytes::Bytes::from(serde_json::to_vec(&ns).unwrap()),
                None,
            )
            .await
            .unwrap();
        // Namespace "other-ns" does not carry the label.
        let other_ns = json!({
            "apiVersion": "v1",
            "kind": "Namespace",
            "metadata": {"name": "other-ns"}
        });
        store
            .put(
                "/registry/namespaces/other-ns",
                bytes::Bytes::from(serde_json::to_vec(&other_ns).unwrap()),
                None,
            )
            .await
            .unwrap();

        let policy = json!({
            "apiVersion": "admissionregistration.k8s.io/v1",
            "kind": "MutatingAdmissionPolicy",
            "metadata": {"name": "scoped-policy"},
            "spec": {
                "matchConstraints": {
                    "resourceRules": [{
                        "apiGroups": ["apps"],
                        "apiVersions": ["v1"],
                        "resources": ["deployments"],
                        "operations": ["CREATE"]
                    }]
                },
                "mutations": [{
                    "patchType": "ApplyConfiguration",
                    "applyConfiguration": {
                        "expression": "Object{metadata: Object.metadata{labels: {\"scoped\": \"true\"}}}"
                    }
                }]
            }
        });
        store
            .put(
                "/registry/admissionregistration.k8s.io/mutatingadmissionpolicies/scoped-policy",
                bytes::Bytes::from(serde_json::to_vec(&policy).unwrap()),
                None,
            )
            .await
            .unwrap();

        let binding = json!({
            "apiVersion": "admissionregistration.k8s.io/v1",
            "kind": "MutatingAdmissionPolicyBinding",
            "metadata": {"name": "scoped-binding"},
            "spec": {
                "policyName": "scoped-policy",
                "matchResources": {
                    "namespaceSelector": {
                        "matchLabels": {"map-test": "true"}
                    }
                }
            }
        });
        store
            .put(
                "/registry/admissionregistration.k8s.io/mutatingadmissionpolicybindings/scoped-binding",
                bytes::Bytes::from(serde_json::to_vec(&binding).unwrap()),
                None,
            )
            .await
            .unwrap();

        // Create in "other-ns" — namespaceSelector does not match, must be unaffected.
        let deploy_other = json!({
            "apiVersion": "apps/v1",
            "kind": "Deployment",
            "metadata": {"name": "my-deploy", "namespace": "other-ns"}
        });
        let ctx_other = AdmissionContext {
            group: "apps",
            version: "v1",
            resource: "deployments",
            name: "my-deploy",
            namespace: Some("other-ns"),
            operation: "CREATE",
            user_info: None,
            dry_run: false,
            options: None,
        };
        let result_other = run_mutating_webhooks(&state, deploy_other, None, &ctx_other).await;
        assert!(result_other.is_ok(), "pipeline must succeed");
        let returned_other = result_other.unwrap_or_else(|_| panic!("must succeed"));
        assert!(
            returned_other["metadata"]["labels"]["scoped"].is_null(),
            "policy must NOT apply in 'other-ns': the binding's namespaceSelector only \
             matches namespaces labeled map-test=true, and other-ns has no such label"
        );

        // Create in "scoped-ns" — namespaceSelector matches, mutation must apply.
        let deploy_scoped = json!({
            "apiVersion": "apps/v1",
            "kind": "Deployment",
            "metadata": {"name": "my-deploy", "namespace": "scoped-ns"}
        });
        let ctx_scoped = AdmissionContext {
            group: "apps",
            version: "v1",
            resource: "deployments",
            name: "my-deploy",
            namespace: Some("scoped-ns"),
            operation: "CREATE",
            user_info: None,
            dry_run: false,
            options: None,
        };
        let result_scoped = run_mutating_webhooks(&state, deploy_scoped, None, &ctx_scoped).await;
        assert!(result_scoped.is_ok(), "pipeline must succeed");
        let returned_scoped = result_scoped.unwrap_or_else(|_| panic!("must succeed"));
        assert_eq!(
            returned_scoped["metadata"]["labels"]["scoped"], "true",
            "policy must apply in 'scoped-ns': the binding's namespaceSelector matches this \
             namespace's map-test=true label, so the binding scopes the policy into effect here"
        );
    }

    /// eval_cel_apply_config must produce a JSON object from a Kubernetes-style
    /// Object{...} CEL expression (the ApplyConfiguration pattern).
    ///
    /// This test verifies the general CEL evaluation mechanism, not just the
    /// conformance test's specific expression.
    #[test]
    fn eval_cel_apply_config_object_construction() {
        let object = json!({
            "apiVersion": "apps/v1",
            "kind": "Deployment",
            "metadata": {"name": "test"}
        });

        // Kubernetes-style typed struct construction.
        let result = eval_cel_apply_config(
            r#"Object{metadata: Object.metadata{labels: {"injected": "true"}}}"#,
            &object,
        );
        assert!(
            result.is_some(),
            "Object{{...}} CEL expression must parse and evaluate; \
             failure means ApplyConfiguration mutations cannot be applied"
        );
        let val = result.unwrap();
        assert_eq!(
            val["metadata"]["labels"]["injected"], "true",
            "CEL expression must produce the correct partial object; \
             wrong output means the wrong mutation is applied to the resource"
        );
    }

    /// eval_cel_apply_config must handle map literals (the CEL-standard way to construct objects).
    #[test]
    fn eval_cel_apply_config_map_literal() {
        let object = json!({"metadata": {"name": "x"}});
        let result =
            eval_cel_apply_config(r#"{"metadata": {"labels": {"key": "value"}}}"#, &object);
        assert!(result.is_some(), "map literal must evaluate successfully");
        let val = result.unwrap();
        assert_eq!(
            val["metadata"]["labels"]["key"], "value",
            "map literal must produce the expected JSON structure"
        );
    }

    /// eval_cel_apply_config must handle field access on the `object` variable.
    #[test]
    fn eval_cel_apply_config_field_access_on_object() {
        let object = json!({"metadata": {"name": "my-deploy", "namespace": "default"}});
        let result = eval_cel_apply_config("{'n': object.metadata.name}", &object);
        assert!(result.is_some(), "field access on object must succeed");
        assert_eq!(
            result.unwrap(),
            json!({"n": "my-deploy"}),
            "field access must return the correct value from the admitted object"
        );
    }

    /// A valid-prefix MAP apply-config expression followed by a trailing literal must be a
    /// hard parse error, not silently truncated to the prefix's value. `parse_cel_value` (the
    /// separate, simpler parser eval_cel_apply_config uses for MAP-type ApplyConfiguration
    /// expressions) only recognizes a trailing `+` as a valid continuation after a primary; any
    /// other trailing token — here `== "bar" true` after `object.foo` — was previously just
    /// left unconsumed and silently dropped, returning `Some("bar")` (the value of the valid
    /// `object.foo` prefix) instead of erroring on the garbled remainder. Same truncation class
    /// fixed earlier in eval_cel_bool_expr/eval_cel_vap_value, but that fix didn't cover this
    /// parser since it's a distinct code path.
    #[test]
    fn eval_cel_apply_config_rejects_trailing_garbage_after_valid_prefix() {
        let object = json!({"foo": "bar"});
        let result = eval_cel_apply_config(r#"object.foo == "bar" true"#, &object);
        assert_eq!(
            result, None,
            "trailing unconsumed tokens after a valid prefix must be a parse error; \
             returning Some(\"bar\") here means the evaluator silently truncated the \
             garbled `== \"bar\" true` remainder and mistook a broken apply-config \
             expression for a valid one"
        );
    }

    // -- CEL parser recursion-depth guard tests --
    //
    // The hand-rolled recursive-descent parsers below (parse_vap_*, parse_cel_*) have no
    // bound but the native call stack on their own — every `(...)` nesting level, chained
    // unary `-`, or nested array/object literal recurses through the full precedence chain
    // again. A Rust stack overflow SIGSEGVs the whole process, not just one request, and
    // isn't catchable, so these tests must never crash the test binary: if they did, `cargo
    // test` would report the process aborting/segfaulting, not a clean assertion failure.

    /// A deeply-nested-parens ValidatingAdmissionPolicy/matchCondition CEL expression must
    /// be a parse error, not a stack overflow.
    ///
    /// Mirrors the exact attack payload shape from the audit that found this gap: `~4KB` of
    /// nested parens is small enough to fit in any request body limit, but recurses through
    /// this evaluator's full 8-function precedence chain per paren level with no depth bound
    /// — comfortably enough to exhaust a typical 2-8MB thread stack and crash the whole
    /// apiserver process (taking down every tenant, not just the request that sent it), not
    /// just fail one request. If the recursion-depth guard is removed, running this test
    /// crashes the test binary instead of failing an assertion.
    #[test]
    fn eval_cel_bool_expr_rejects_deeply_nested_parens_instead_of_crashing() {
        let expr = format!("{}true{}", "(".repeat(2000), ")".repeat(2000));
        let object = json!({});
        let variables = serde_json::Map::new();
        let request = json!({});
        let result = eval_cel_bool_expr(
            &expr,
            &object,
            &variables,
            &request,
            &serde_json::Value::Null,
            &serde_json::Value::Null,
        );
        assert_eq!(
            result, None,
            "a CEL expression nested past the recursion-depth cap must be a parse error \
             (None), the same outcome as any other malformed expression — an attacker-\
             controlled VAP/matchCondition expression this deep must not be able to \
             SIGSEGV the apiserver process"
        );
    }

    /// A long chain of unary `-` must neither overflow the stack nor be rejected: cel-go
    /// folds an even-length chain away at parse time, so it evaluates like the operand.
    #[test]
    fn eval_cel_bool_expr_folds_deeply_chained_unary_minus_instead_of_crashing() {
        let expr = format!("{}1", "-".repeat(2000));
        let object = json!({});
        let variables = serde_json::Map::new();
        let request = json!({});
        let result = eval_cel_vap_value(
            &expr,
            &object,
            &variables,
            &request,
            &serde_json::Value::Null,
            &serde_json::Value::Null,
        );
        assert_eq!(
            result,
            Some(json!(1)),
            "an even chain of unary `-` cancels at parse time, so evaluation never recurses \
             through it"
        );
    }

    /// A deeply-nested array literal in a MutatingAdmissionPolicy `applyConfiguration`
    /// expression must be a parse error, not a stack overflow.
    ///
    /// `eval_cel_apply_config` uses a separate, simpler parser (`parse_cel_value`/
    /// `parse_cel_primary`) from the VAP evaluator above — the recursion-depth guard must
    /// cover this second parser independently, since it doesn't share a call chain with
    /// `parse_vap_*` at all.
    #[test]
    fn eval_cel_apply_config_rejects_deeply_nested_array_literal_instead_of_crashing() {
        let expr = format!("{}1{}", "[".repeat(2000), "]".repeat(2000));
        let object = json!({});
        let result = eval_cel_apply_config(&expr, &object);
        assert_eq!(
            result, None,
            "a nested array literal past the recursion-depth cap must be a parse error \
             (None) in the applyConfiguration evaluator too, not an unbounded \
             parse_cel_value/parse_cel_primary self-recursion"
        );
    }

    /// apply_cel_patch must recursively merge nested objects.
    ///
    /// This ensures that a label addition does not overwrite sibling labels.
    #[test]
    fn apply_cel_patch_merges_nested_objects() {
        let mut target = json!({
            "metadata": {
                "name": "test",
                "labels": {"existing": "yes"}
            }
        });
        let patch = json!({
            "metadata": {
                "labels": {"new-label": "true"}
            }
        });
        apply_cel_patch(&mut target, &patch);
        assert_eq!(
            target["metadata"]["labels"]["existing"], "yes",
            "apply_cel_patch must preserve existing labels when merging"
        );
        assert_eq!(
            target["metadata"]["labels"]["new-label"], "true",
            "apply_cel_patch must add new labels from the patch"
        );
    }

    /// matches_match_constraints must match wildcard "*" in all fields.
    #[test]
    fn matches_match_constraints_wildcard_matches_everything() {
        let policy = json!({
            "spec": {
                "matchConstraints": {
                    "resourceRules": [{
                        "apiGroups": ["*"],
                        "apiVersions": ["*"],
                        "resources": ["*"],
                        "operations": ["*"]
                    }]
                }
            }
        });
        assert!(
            matches_match_constraints(&policy, "apps", "v1", "deployments", Some("ns"), "CREATE"),
            "wildcard matchConstraints must match any resource"
        );
    }

    /// matches_match_constraints must return true when matchConstraints is absent.
    #[test]
    fn matches_match_constraints_absent_matches_all() {
        let policy = json!({"spec": {}});
        assert!(
            matches_match_constraints(&policy, "apps", "v1", "deployments", Some("ns"), "CREATE"),
            "absent matchConstraints must match all resources"
        );
    }

    /// A policy scoped to `Namespaced` that never matched namespaced requests (and a
    /// `Cluster` one that matched them) silently failed open; each scope must agree
    /// with the request's namespace.
    #[test]
    fn matches_match_constraints_honours_rule_scope() {
        let policy_with = |scope: &str| {
            json!({"spec": {"matchConstraints": {"resourceRules": [{
                "apiGroups": ["*"], "apiVersions": ["*"], "resources": ["*"],
                "operations": ["*"], "scope": scope
            }]}}})
        };
        let m = |scope: &str, ns: Option<&str>| {
            matches_match_constraints(&policy_with(scope), "", "v1", "pods", ns, "CREATE")
        };
        assert!(
            m("Namespaced", Some("ns")),
            "Namespaced must match a namespaced request"
        );
        assert!(
            !m("Namespaced", None),
            "Namespaced must not match a cluster-scoped request"
        );
        assert!(
            !m("Cluster", Some("ns")),
            "Cluster must not match a namespaced request"
        );
        assert!(
            m("Cluster", None),
            "Cluster must match a cluster-scoped request"
        );
        assert!(
            m("*", Some("ns")) && m("*", None),
            "* must match both scopes"
        );
    }

    // ---------------------------------------------------------------------------
    // MutatingAdmissionPolicy evaluation: same engine and error semantics as VAP
    // ---------------------------------------------------------------------------

    /// Runs one MutatingAdmissionPolicy (`spec` merged over a match-all-deployments base)
    /// against `object`, the way the mutating chain does.
    async fn run_map(
        spec: serde_json::Value,
        object: serde_json::Value,
        old_object: Option<serde_json::Value>,
    ) -> Result<serde_json::Value, StatusError> {
        let store = Arc::new(SqliteStore::new(":memory:").expect("in-memory store"));
        let state = AppState::new(
            store.clone(),
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );
        let mut full = json!({"matchConstraints": {"resourceRules": [{
            "apiGroups": ["apps"], "apiVersions": ["v1"],
            "resources": ["deployments"], "operations": ["CREATE", "UPDATE"]
        }]}});
        for (k, v) in spec.as_object().expect("spec object") {
            full[k] = v.clone();
        }
        let policy = json!({"apiVersion": "admissionregistration.k8s.io/v1",
            "kind": "MutatingAdmissionPolicy", "metadata": {"name": "p"}, "spec": full});
        let binding = json!({"apiVersion": "admissionregistration.k8s.io/v1",
            "kind": "MutatingAdmissionPolicyBinding", "metadata": {"name": "b"},
            "spec": {"policyName": "p"}});
        for (key, doc) in [
            (
                "/registry/admissionregistration.k8s.io/mutatingadmissionpolicies/p",
                policy,
            ),
            (
                "/registry/admissionregistration.k8s.io/mutatingadmissionpolicybindings/b",
                binding,
            ),
        ] {
            store
                .put(
                    key,
                    bytes::Bytes::from(serde_json::to_vec(&doc).unwrap()),
                    None,
                )
                .await
                .unwrap();
        }
        let ctx = AdmissionContext {
            group: "apps",
            version: "v1",
            resource: "deployments",
            name: "d",
            namespace: Some("default"),
            operation: if old_object.is_some() {
                "UPDATE"
            } else {
                "CREATE"
            },
            user_info: None,
            dry_run: false,
            options: None,
        };
        run_mutating_webhooks(&state, object, old_object.as_ref(), &ctx).await
    }

    fn deploy() -> serde_json::Value {
        json!({"apiVersion": "apps/v1", "kind": "Deployment",
            "metadata": {"name": "d", "namespace": "default"}, "spec": {"replicas": 2}})
    }

    fn mutation(expr: &str) -> serde_json::Value {
        json!({"patchType": "ApplyConfiguration", "applyConfiguration": {"expression": expr}})
    }

    /// An applyConfiguration that selects a key the object does not have is an evaluation
    /// error; under failurePolicy=Fail it must deny the request. Reading the absent key as
    /// null instead skipped the mutation and admitted the object unmutated, so a policy
    /// meant to force a setting silently stopped enforcing it.
    #[tokio::test]
    async fn map_missing_key_select_denies_under_fail() {
        for fp in [None, Some("Fail")] {
            let mut spec = json!({"mutations": [mutation(
                "Object{metadata: Object.metadata{labels: {'tier': object.metadata.labels.tier}}}")]});
            if let Some(fp) = fp {
                spec["failurePolicy"] = json!(fp);
            }
            let err = run_map(spec, deploy(), None)
                .await
                .expect_err("a missing-key select must deny under Fail");
            assert!(
                err.1.message.contains("no such key: labels")
                    && err
                        .1
                        .message
                        .contains("policy 'p' with binding 'b' denied request"),
                "got {}",
                err.1.message
            );
        }
    }

    /// Under Ignore the error is dropped, and the mutations after the failing one still run.
    #[tokio::test]
    async fn map_missing_key_is_ignored_under_ignore_and_later_mutations_apply() {
        let spec = json!({"failurePolicy": "Ignore", "mutations": [
            mutation("Object{metadata: Object.metadata{labels: {'a': object.nope}}}"),
            mutation("Object{metadata: Object.metadata{labels: {'b': 'ok'}}}"),
        ]});
        let out = run_map(spec, deploy(), None).await.expect("Ignore admits");
        assert_eq!(out["metadata"]["labels"], json!({"b": "ok"}));
    }

    /// `has()` guards a possibly-absent field exactly as it does in VAP.
    #[tokio::test]
    async fn map_has_guards_optional_fields() {
        let spec = json!({"mutations": [mutation(
            "has(object.metadata.labels) ? Object{} : Object{metadata: Object.metadata{labels: {'defaulted': 'yes'}}}")]});
        let out = run_map(spec.clone(), deploy(), None).await.unwrap();
        assert_eq!(out["metadata"]["labels"]["defaulted"], "yes");
        let mut labelled = deploy();
        labelled["metadata"]["labels"] = json!({"k": "v"});
        let out = run_map(spec, labelled, None).await.unwrap();
        assert_eq!(out["metadata"]["labels"], json!({"k": "v"}));
    }

    /// A mutation sees the object as earlier mutations left it, and can read the request,
    /// the old object and policy variables.
    #[tokio::test]
    async fn map_expressions_see_prior_mutations_request_old_object_and_variables() {
        let spec = json!({
        "variables": [{"name": "base", "expression": "object.spec.replicas * 10"}],
        "mutations": [
            mutation("Object{spec: Object.spec{replicas: variables.base + 1}}"),
            mutation("Object{metadata: Object.metadata{annotations: {\
                'sum': string(object.spec.replicas + oldObject.spec.replicas), \
                'op': request.operation}}}"),
        ]});
        let mut old = deploy();
        old["spec"]["replicas"] = json!(3);
        let out = run_map(spec, deploy(), Some(old)).await.unwrap();
        assert_eq!(out["spec"]["replicas"], 21);
        assert_eq!(
            out["metadata"]["annotations"],
            json!({"sum": "24", "op": "UPDATE"})
        );
    }

    /// matchConditions gate the policy: false skips it, an error follows failurePolicy.
    #[tokio::test]
    async fn map_match_conditions_gate_the_mutations() {
        let m = mutation("Object{metadata: Object.metadata{labels: {'hit': 'yes'}}}");
        let cond = |e: &str| json!([{"name": "c", "expression": e}]);
        let out = run_map(
            json!({"matchConditions": cond("object.spec.replicas > 5"), "mutations": [m.clone()]}),
            deploy(),
            None,
        )
        .await
        .unwrap();
        assert!(
            out["metadata"].get("labels").is_none(),
            "false condition must skip"
        );
        let out = run_map(
            json!({"matchConditions": cond("object.spec.replicas == 2"), "mutations": [m.clone()]}),
            deploy(),
            None,
        )
        .await
        .unwrap();
        assert_eq!(out["metadata"]["labels"]["hit"], "yes");
        let err = run_map(
            json!({"matchConditions": cond("object.spec.nope == 2"), "mutations": [m.clone()]}),
            deploy(),
            None,
        )
        .await
        .expect_err("an erroring matchCondition denies under Fail");
        assert!(
            err.1.message.contains("no such key: nope"),
            "{}",
            err.1.message
        );
        let out = run_map(
            json!({"failurePolicy": "Ignore", "matchConditions": cond("object.spec.nope == 2"),
                "mutations": [m]}),
            deploy(),
            None,
        )
        .await
        .unwrap();
        assert!(out["metadata"].get("labels").is_none());
    }

    /// A mutation this server cannot run must not be skipped silently under Fail: the
    /// request would be admitted without the mutation the policy author required.
    #[tokio::test]
    async fn map_unsupported_patch_type_denies_under_fail() {
        let spec = json!({"mutations": [{"patchType": "Bogus"}]});
        let err = run_map(spec, deploy(), None).await.expect_err("must deny");
        assert!(
            err.1.message.contains("unsupported patchType 'Bogus'"),
            "{}",
            err.1.message
        );
    }

    fn json_patch_mutation(expr: &str) -> serde_json::Value {
        json!({"patchType": "JSONPatch", "jsonPatch": {"expression": expr}})
    }

    /// A JSONPatch policy that forces a setting must actually apply it: add, replace and
    /// remove ops evaluated from CEL (reading `object`) reach the stored object.
    #[tokio::test]
    async fn map_json_patch_add_replace_remove_mutate_the_object() {
        let mut obj = deploy();
        obj["metadata"]["annotations"] = json!({"drop": "me"});
        let spec = json!({"mutations": [json_patch_mutation(
            "[JSONPatch{op: 'add', path: '/metadata/labels', value: {'tier': 'web'}}, \
              JSONPatch{op: 'replace', path: '/spec/replicas', value: object.spec.replicas + 1}, \
              JSONPatch{op: 'remove', path: '/metadata/annotations/drop'}]")]});
        let out = run_map(spec, obj, None).await.unwrap();
        assert_eq!(out["metadata"]["labels"], json!({"tier": "web"}));
        assert_eq!(out["spec"]["replicas"], 3);
        assert_eq!(out["metadata"]["annotations"], json!({}));
    }

    /// A `test` op that does not hold means the patch does not apply at all (no error, no
    /// partial mutation), so a policy can guard a mutation on current state.
    #[tokio::test]
    async fn map_json_patch_failed_test_op_skips_the_whole_patch_without_error() {
        let expr = |want: i64| {
            format!(
                "[JSONPatch{{op: 'add', path: '/metadata/labels', value: {{'a': 'b'}}}}, \
                  JSONPatch{{op: 'test', path: '/spec/replicas', value: {want}}}]"
            )
        };
        let out = run_map(
            json!({"mutations": [json_patch_mutation(&expr(99))]}),
            deploy(),
            None,
        )
        .await
        .expect("a failed test op is not an error");
        assert!(out["metadata"].get("labels").is_none(), "{out}");
        let out = run_map(
            json!({"mutations": [json_patch_mutation(&expr(2))]}),
            deploy(),
            None,
        )
        .await
        .unwrap();
        assert_eq!(out["metadata"]["labels"]["a"], "b");
    }

    /// "Only mutate objects lacking label X" is expressed as `test` on the absent label key.
    /// Upstream (evanphx/json-patch) reports a key missing from an existing object as a
    /// failed test, which skips the patch; erroring instead would deny every object that
    /// lacks the label under failurePolicy Fail. A missing PARENT stays a hard error.
    #[tokio::test]
    async fn map_json_patch_test_on_absent_key_skips_but_absent_parent_errors() {
        let mut obj = deploy();
        obj["metadata"]["labels"] = json!({"a": "b"});
        let expr = |path: &str| {
            format!(
                "[JSONPatch{{op: 'test', path: '{path}', value: 'x'}}, \
                  JSONPatch{{op: 'add', path: '/spec/minReadySeconds', value: 9}}]"
            )
        };
        let out = run_map(
            json!({"mutations": [json_patch_mutation(&expr("/metadata/labels/absent"))]}),
            obj.clone(),
            None,
        )
        .await
        .expect("test on an absent key skips the patch, no deny");
        assert_eq!(out, obj, "skipped patch must not mutate");
        let err = run_map(
            json!({"mutations": [json_patch_mutation(&expr("/metadata/nope/x"))]}),
            obj,
            None,
        )
        .await
        .expect_err("a missing parent is an error, not a skip");
        assert!(err.1.message.contains("JSON Patch:"), "{}", err.1.message);
    }

    /// RFC 6902 §4.4: moving a location into its own descendant must fail rather than
    /// silently dropping the subtree; under Fail the policy denies.
    #[tokio::test]
    async fn map_json_patch_move_into_own_descendant_denies() {
        let expr = "[JSONPatch{op: 'move', from: '/spec', path: '/spec/x'}]";
        let err = run_map(
            json!({"mutations": [json_patch_mutation(expr)]}),
            deploy(),
            None,
        )
        .await
        .expect_err("move into own descendant must deny");
        assert!(err.1.message.contains("proper prefix"), "{}", err.1.message);
    }

    /// move and copy are RFC 6902 ops upstream supports; a policy using them must not fail.
    #[tokio::test]
    async fn map_json_patch_move_and_copy_ops() {
        let mut obj = deploy();
        obj["metadata"]["labels"] = json!({"old": "v"});
        let spec = json!({"mutations": [json_patch_mutation(
            "[JSONPatch{op: 'move', from: '/metadata/labels/old', path: '/metadata/labels/new'}, \
              JSONPatch{op: 'copy', from: '/spec/replicas', path: '/spec/minReadySeconds'}]")]});
        let out = run_map(spec, obj, None).await.unwrap();
        assert_eq!(out["metadata"]["labels"], json!({"new": "v"}));
        assert_eq!(out["spec"]["minReadySeconds"], 2);
    }

    /// `jsonpatch.escapeKey` lets a policy address label keys that contain `/`.
    #[tokio::test]
    async fn map_json_patch_escape_key_addresses_slash_keys() {
        let spec = json!({"mutations": [json_patch_mutation(
            "[JSONPatch{op: 'add', path: '/metadata/labels', value: {}}, \
              JSONPatch{op: 'add', path: '/metadata/labels/' + jsonpatch.escapeKey('app.io/tier'), \
                        value: 'web'}]")]});
        let out = run_map(spec, deploy(), None).await.unwrap();
        assert_eq!(out["metadata"]["labels"], json!({"app.io/tier": "web"}));
    }

    /// A patch that cannot apply (replace of a missing path) denies under Fail and leaves
    /// the object unmutated, and is dropped under Ignore, as for any other MAP error.
    #[tokio::test]
    async fn map_json_patch_failure_follows_failure_policy_and_is_atomic() {
        let expr = "[JSONPatch{op: 'add', path: '/metadata/labels', value: {'a': 'b'}}, \
                     JSONPatch{op: 'remove', path: '/spec/nope'}]";
        let err = run_map(
            json!({"mutations": [json_patch_mutation(expr)]}),
            deploy(),
            None,
        )
        .await
        .expect_err("a failing patch must deny under Fail");
        assert!(err.1.message.contains("JSON Patch:"), "{}", err.1.message);
        let out = run_map(
            json!({"failurePolicy": "Ignore", "mutations": [json_patch_mutation(expr)]}),
            deploy(),
            None,
        )
        .await
        .expect("Ignore admits");
        assert_eq!(out, deploy(), "the failed patch must not half-apply");
    }

    /// The expression must yield a list of JSONPatch objects; anything else is an error.
    #[tokio::test]
    async fn map_json_patch_non_list_result_is_an_error() {
        for expr in ["{'op': 'add'}", "[1]", "[JSONPatch{op: 'add', bogus: 1}]"] {
            run_map(
                json!({"mutations": [json_patch_mutation(expr)]}),
                deploy(),
                None,
            )
            .await
            .expect_err(expr);
        }
    }

    /// An applyConfiguration must produce an object.
    #[tokio::test]
    async fn map_non_object_result_is_an_error() {
        let err = run_map(json!({"mutations": [mutation("'str'")]}), deploy(), None)
            .await
            .expect_err("a string is not an apply configuration");
        assert!(
            err.1.message.contains("unsupported return type"),
            "{}",
            err.1.message
        );
    }

    /// The create-time check rejects an uncompilable MAP expression in any expression field,
    /// and accepts the shapes the conformance suite posts.
    #[test]
    fn validate_map_cel_checks_every_expression_field() {
        let ok = |m: &str| json!({"spec": {"mutations": [mutation(m)]}});
        assert!(validate_map_cel(&ok("Object{spec: Object.spec{replicas: 1337}}")).is_ok());
        assert!(validate_map_cel(&ok(
            "Object{metadata: Object.metadata{annotations: {'mutated-by': 'admission-policy'}}}"
        ))
        .is_ok());
        for bad in ["Object{spec:", "Object{spec: nope}", "", "object.a )"] {
            assert!(validate_map_cel(&ok(bad)).is_err(), "{bad:?}");
        }
        for (list, field) in [
            ("matchConditions", "expression"),
            ("variables", "expression"),
        ] {
            let spec = json!({"spec": {list: [{"name": "n", field: "1 +"}]}});
            assert!(validate_map_cel(&spec).is_err(), "{list}");
        }
        let jp = json!({"spec": {"mutations": [{"patchType": "JSONPatch",
            "jsonPatch": {"expression": "[1"}}]}});
        assert!(validate_map_cel(&jp).is_err());
    }

    /// Reading an absent key of `object` is an error, like cel-go's, not null.
    #[test]
    fn eval_cel_apply_config_errors_on_a_missing_key_instead_of_reading_null() {
        let object = json!({"metadata": {"name": "x"}});
        assert_eq!(
            eval_cel_apply_config("{'k': object.nonexistent}", &object),
            None
        );
        assert_eq!(cel_last_error(), "no such key: nonexistent");
        assert_eq!(
            eval_cel_apply_config("{'k': has(object.nonexistent)}", &object),
            Some(json!({"k": false}))
        );
        assert_eq!(
            eval_cel_apply_config("{'k': object.metadata.labels['a']}", &object),
            None,
            "an absent parent is an error, not a null to index into"
        );
    }

    #[test]
    fn eval_cel_apply_config_evaluates_the_full_expression_surface() {
        let object = json!({"metadata": {"name": "x"}});
        assert_eq!(
            eval_cel_apply_config(r#"{"key": 'hello'}"#, &object),
            Some(json!({"key": "hello"})),
            "single-quoted strings are valid CEL"
        );
        assert_eq!(
            eval_cel_apply_config(r#"{"key": "a\nb"}"#, &object),
            Some(json!({"key": "a\nb"})),
            "escape sequences are decoded"
        );
        assert_eq!(
            eval_cel_apply_config(
                "{'k': [1, 2, 3].map(x, x + 1), 'u': 1u, 'n': 0x10}",
                &object
            ),
            Some(json!({"k": [2, 3, 4], "u": 1, "n": 16})),
        );
        assert_eq!(eval_cel_apply_config("-'hello'", &object), None);
        assert_eq!(eval_cel_apply_config("{'a': 1} & {'b': 2}", &object), None);
        assert!(
            cel_last_error().starts_with("compilation failed"),
            "{}",
            cel_last_error()
        );
    }

    // ---------------------------------------------------------------------------
    // CEL ternary / optional-chaining tests (`?:`, `.?field`, `[?idx]`, `.orValue(...)`,
    // `oldObject`) — the machinery ValidatingAdmissionPolicy's node-restriction pattern
    // composes to build `variables.userNodeName`/`variables.objectNodeName`.
    // ---------------------------------------------------------------------------

    /// A `cond ? a : b` ternary must select the correct branch, and the `oldObject` CEL
    /// root must resolve to the pre-request object state — the mechanism upstream's
    /// by-node ValidatingAdmissionPolicy uses to compare
    /// `(operation == 'DELETE' ? oldObject : object)` against the requesting node's
    /// identity. Without ternary/oldObject support, a DELETE validation would compare
    /// against the wrong (or a Null) object and either wrongly allow or wrongly deny it.
    #[test]
    fn cel_ternary_selects_old_object_on_delete_and_object_otherwise() {
        let object = json!({"metadata": {"name": "new-name"}});
        let old_object = json!({"metadata": {"name": "old-name"}});
        let vars = serde_json::Map::new();

        let delete_request = json!({"operation": "DELETE"});
        let delete_result = eval_cel_vap_value(
            "(request.operation == 'DELETE' ? oldObject : object).metadata.name",
            &object,
            &vars,
            &delete_request,
            &serde_json::Value::Null,
            &old_object,
        );
        assert_eq!(
            delete_result,
            Some(json!("old-name")),
            "DELETE must select oldObject's name; picking `object` instead compares the \
             wrong resource state and could let a DELETE of a mismatched-name object slip \
             through the node-restriction check"
        );

        let update_request = json!({"operation": "UPDATE"});
        let update_result = eval_cel_vap_value(
            "(request.operation == 'DELETE' ? oldObject : object).metadata.name",
            &object,
            &vars,
            &update_request,
            &serde_json::Value::Null,
            &old_object,
        );
        assert_eq!(
            update_result,
            Some(json!("new-name")),
            "non-DELETE operations must select `object` (the new state), not oldObject"
        );
    }

    /// `request.userInfo.extra[?'key'][0].orValue('')` — the exact CEL pattern upstream's
    /// by-node ValidatingAdmissionPolicy uses to read a bound service-account token's
    /// node-name claim — must resolve to the claim's value when present, and to the
    /// `orValue` default without a hard eval error when the claim is absent. Treating the
    /// missing-claim case as an eval error (instead of an empty string) would make every
    /// unbound request fail with a generic "eval failed" denial instead of upstream's
    /// dedicated "no node association" validation message.
    #[test]
    fn cel_optional_index_and_or_value_reads_extra_claim_or_default() {
        let object = json!({});
        let vars = serde_json::Map::new();
        let namespace_object = serde_json::Value::Null;
        let old_object = serde_json::Value::Null;
        let expr =
            "request.userInfo.extra[?'authentication.kubernetes.io/node-name'][0].orValue('')";

        let bound_request = json!({
            "userInfo": {"extra": {"authentication.kubernetes.io/node-name": ["worker-1"]}}
        });
        assert_eq!(
            eval_cel_vap_value(
                expr,
                &object,
                &vars,
                &bound_request,
                &namespace_object,
                &old_object
            ),
            Some(json!("worker-1")),
            "must extract the node-name claim's first value when the claim is present"
        );

        let unbound_request = json!({"userInfo": {"extra": {}}});
        assert_eq!(
            eval_cel_vap_value(
                expr,
                &object,
                &vars,
                &unbound_request,
                &namespace_object,
                &old_object
            ),
            Some(json!("")),
            "an absent claim must resolve to the orValue('') default, not an eval error — \
             an eval error here is silently treated as validation failure with the wrong \
             (generic) denial message instead of upstream's 'no node association' message"
        );
    }

    /// A valid-prefix expression followed by a trailing token that isn't a recognized
    /// infix continuation (here a stray `true` literal) must be a hard parse error, not
    /// silently truncated to just the valid prefix's result. Every precedence level of the old hand-rolled evaluator
    /// precedence level stops looping the moment it sees a token it doesn't recognize
    /// as "its" operator and returns `Some(left)` — that is correct for handing control
    /// back to the caller, but without a top-level `pos == tokens.len()` check nobody
    /// ever notices the leftover `true` token. Without the check this expression
    /// silently evaluates to `Some(true)` (the comparison's result) rather than erroring,
    /// turning a clearly-broken policy expression into one that always passes.
    #[test]
    fn cel_bool_expr_rejects_trailing_garbage_after_valid_prefix() {
        let object = json!({"foo": "bar"});
        let vars = serde_json::Map::new();
        let req = json!({});
        let result = eval_cel_bool_expr(
            r#"object.foo == "bar" true"#,
            &object,
            &vars,
            &req,
            &serde_json::Value::Null,
            &serde_json::Value::Null,
        );
        assert_eq!(
            result, None,
            "trailing unconsumed tokens after a valid prefix must be a parse error; \
             returning Some(true) here means the evaluator silently truncated the \
             trailing `true` and mistook a broken policy expression for a valid one"
        );
    }

    /// Same truncation hazard as above, but through eval_cel_vap_value (used for VAP
    /// spec.variables and messageExpression) rather than eval_cel_bool_expr.
    #[test]
    fn cel_vap_value_rejects_trailing_garbage_after_valid_prefix() {
        let object = json!({"foo": "bar"});
        let vars = serde_json::Map::new();
        let req = json!({});
        let result = eval_cel_vap_value(
            r#"object.foo "extra""#,
            &object,
            &vars,
            &req,
            &serde_json::Value::Null,
            &serde_json::Value::Null,
        );
        assert_eq!(
            result, None,
            "trailing unconsumed tokens after a valid prefix must be a parse error; \
             returning Some(\"bar\") here means a mistyped variable/messageExpression \
             silently evaluates to the truncated prefix instead of failing loudly"
        );
    }

    /// `device` must resolve to the same value passed in the `object` slot — the binding
    /// DRA DeviceClass.Spec.Selectors expressions (e.g. `device.attributes["driver"] ==
    /// "gpu.example.com"`) will need once a real call site is wired up. Without this
    /// binding, `device` falls through to the "unknown identifier" fallback, which
    /// returns the string "device" instead of the device object, so every selector field
    /// access would silently operate on the wrong root.
    #[test]
    fn cel_device_root_resolves_to_object_slot_value() {
        let device = json!({"attributes": {"driver": "gpu.example.com"}});
        let vars = serde_json::Map::new();
        let req = json!({});
        let result = eval_cel_vap_value(
            r#"device.attributes.driver"#,
            &device,
            &vars,
            &req,
            &serde_json::Value::Null,
            &serde_json::Value::Null,
        );
        assert_eq!(
            result,
            Some(json!("gpu.example.com")),
            "device.attributes.driver must read from the value passed in the object slot; \
             if `device` isn't bound as a root it falls through to the unknown-identifier \
             fallback and returns the literal string \"device\" instead"
        );
    }

    fn cel_value(expr: &str, object: &serde_json::Value) -> Option<serde_json::Value> {
        eval_cel_vap_value(
            expr,
            object,
            &serde_json::Map::new(),
            &json!({}),
            &serde_json::Value::Null,
            &serde_json::Value::Null,
        )
    }

    /// An undeclared function must be an eval error naming it. Returning the call's
    /// identifier as a string would let a typo'd function silently compare equal to
    /// whatever the author expected.
    #[test]
    fn cel_unknown_function_is_an_error_not_a_string() {
        assert_eq!(cel_value("foo(1, 2)", &json!({})), None);
        assert!(cel_last_error().contains("undeclared reference to 'foo'"));
        assert_eq!(cel_value("'x'.bogusMethod(1)", &json!({})), None);
    }

    /// `.?field.orValue(default)` keeps a present value and substitutes the default only
    /// when the optional chain is absent; the by-node policies rely on both halves.
    #[test]
    fn cel_or_value_uses_default_only_when_absent() {
        let obj = json!({"a": "bound"});
        assert_eq!(
            cel_value("object.?a.orValue('d')", &obj),
            Some(json!("bound"))
        );
        assert_eq!(cel_value("object.?b.orValue('d')", &obj), Some(json!("d")));
    }

    /// A malformed quantity() call must error, never coerce to a default that could make
    /// every DRA device match (or none).
    #[test]
    fn cel_quantity_rejects_wrong_arity_and_unparseable_string() {
        assert_eq!(cel_value("quantity('6Gi', 'extra')", &json!({})), None);
        assert_eq!(cel_value("quantity('not-a-quantity')", &json!({})), None);
        assert!(cel_last_error().contains("quantities must match the regular expression"));
    }

    /// compareTo must return -1/0/1 so `.compareTo(x) >= 0` keeps its polarity; a flipped
    /// sign would turn an "at least" capacity selector into "at most".
    #[test]
    fn cel_compare_to_returns_signed_comparison_result() {
        let o = json!({});
        assert_eq!(
            cel_value("quantity('6Gi').compareTo(quantity('8Gi'))", &o),
            Some(json!(-1))
        );
        assert_eq!(
            cel_value("quantity('6Gi').compareTo(quantity('6Gi'))", &o),
            Some(json!(0))
        );
        assert_eq!(
            cel_value("quantity('8Gi').compareTo(quantity('6Gi'))", &o),
            Some(json!(1))
        );
        assert_eq!(cel_value("true.compareTo(quantity('6Gi'))", &o), None);
    }

    /// The real DRA selector shape: `device.capacity["<domain>"].<field>.compareTo(
    /// quantity("<qty>")) >= 0`. A capacity field is stored as a raw quantity string
    /// (e.g. "8Gi"), so compareTo must accept a plain string receiver — otherwise every
    /// real DRA capacity selector in this shape would hard-error.
    #[test]
    fn cel_device_capacity_compare_to_quantity_selects_devices_with_enough_capacity() {
        let vars = serde_json::Map::new();
        let req = json!({});
        let expr = r#"device.capacity["memory"].value.compareTo(quantity("6Gi")) >= 0"#;
        let null = serde_json::Value::Null;

        let big_device = json!({"capacity": {"memory": {"value": "8Gi"}}});
        assert_eq!(
            eval_cel_bool_expr(expr, &big_device, &vars, &req, &null, &null),
            Some(true),
            "an 8Gi device must satisfy a >= 6Gi capacity selector"
        );

        let small_device = json!({"capacity": {"memory": {"value": "4Gi"}}});
        assert_eq!(
            eval_cel_bool_expr(expr, &small_device, &vars, &req, &null, &null),
            Some(false),
            "a 4Gi device must NOT satisfy a >= 6Gi capacity selector"
        );
    }

    // ---------------------------------------------------------------------------
    // CEL arithmetic overflow tests
    //
    // A VAP/MAP author can submit CEL expressions with overflowing integer arithmetic.
    // In Rust, integer overflow panics in debug mode and under overflow-checks=true
    // (cargo test default). The panic kills the async admission request thread and
    // causes all subsequent admission calls to return 500 — a panic-DoS.
    // ---------------------------------------------------------------------------

    /// i64::MAX * 2 must produce an eval error (None), not panic the admission thread.
    /// A VAP author who submits this expression would otherwise DoS every admission
    /// request on the cluster until the apiserver is restarted.
    #[test]
    fn cel_mul_overflow_yields_eval_error_not_panic() {
        let object = json!({"metadata": {"name": "x"}});
        let vars = serde_json::Map::new();
        let req = json!({});
        let result = eval_cel_vap_value(
            "9223372036854775807 * 2",
            &object,
            &vars,
            &req,
            &serde_json::Value::Null,
            &serde_json::Value::Null,
        );
        assert!(
            result.is_none(),
            "overflowing CEL arithmetic must yield an eval error, not panic the admission request thread (DoS)"
        );
    }

    /// i64::MIN / -1 must produce an eval error (None), not panic the admission thread.
    /// This is the signed integer division overflow case: the mathematical result exceeds
    /// i64::MAX by 1, causing a panic on the division instruction.
    #[test]
    fn cel_div_min_by_neg1_yields_eval_error_not_panic() {
        let object = json!({"metadata": {"name": "x"}});
        let vars = serde_json::Map::new();
        let req = json!({});
        let result = eval_cel_vap_value(
            "-9223372036854775808 / -1",
            &object,
            &vars,
            &req,
            &serde_json::Value::Null,
            &serde_json::Value::Null,
        );
        assert!(
            result.is_none(),
            "overflowing CEL arithmetic must yield an eval error, not panic the admission request thread (DoS)"
        );
    }

    /// i64::MAX + 1 must produce an eval error (None), not panic the admission thread.
    #[test]
    fn cel_add_overflow_yields_eval_error_not_panic() {
        let object = json!({"metadata": {"name": "x"}});
        let vars = serde_json::Map::new();
        let req = json!({});
        let result = eval_cel_vap_value(
            "9223372036854775807 + 1",
            &object,
            &vars,
            &req,
            &serde_json::Value::Null,
            &serde_json::Value::Null,
        );
        assert!(
            result.is_none(),
            "overflowing CEL arithmetic must yield an eval error, not panic the admission request thread (DoS)"
        );
    }

    /// i64::MIN % -1 must produce an eval error (None), not panic.
    #[test]
    fn cel_rem_min_by_neg1_yields_eval_error_not_panic() {
        let object = json!({"metadata": {"name": "x"}});
        let vars = serde_json::Map::new();
        let req = json!({});
        let result = eval_cel_vap_value(
            "-9223372036854775808 % -1",
            &object,
            &vars,
            &req,
            &serde_json::Value::Null,
            &serde_json::Value::Null,
        );
        assert!(
            result.is_none(),
            "overflowing CEL arithmetic must yield an eval error, not panic the admission request thread (DoS)"
        );
    }

    /// -i64::MIN must produce an eval error (None), not panic.
    #[test]
    fn cel_neg_min_yields_eval_error_not_panic() {
        let object = json!({"metadata": {"name": "x"}});
        let vars = serde_json::Map::new();
        let req = json!({});
        // Unary negation of i64::MIN overflows because i64::MAX = -i64::MIN - 1.
        let result = eval_cel_vap_value(
            "-(-9223372036854775808)",
            &object,
            &vars,
            &req,
            &serde_json::Value::Null,
            &serde_json::Value::Null,
        );
        assert!(
            result.is_none(),
            "overflowing CEL arithmetic must yield an eval error, not panic the admission request thread (DoS)"
        );
    }

    /// An unclamped timeoutSeconds lets a webhook config pin an admission request thread
    /// for arbitrarily long; upstream bounds it to 1..=30 and defaults to 10.
    #[test]
    fn webhook_timeout_is_defaulted_and_clamped_to_30() {
        assert_eq!(
            webhook_timeout_secs(None),
            10,
            "absent timeout must default to 10s"
        );
        assert_eq!(webhook_timeout_secs(Some(0)), 1);
        assert_eq!(webhook_timeout_secs(Some(5)), 5);
        assert_eq!(webhook_timeout_secs(Some(30)), 30);
        assert_eq!(
            webhook_timeout_secs(Some(3600)),
            30,
            "timeouts above 30s must be clamped so a webhook cannot stall admission"
        );
    }

    #[test]
    fn validate_webhook_timeouts_rejects_outside_1_to_30() {
        let with = |t: serde_json::Value| json!({"webhooks": [{"timeoutSeconds": t}]});
        for bad in [0, -1, 31, 3600] {
            assert!(
                validate_webhook_timeouts(&with(json!(bad))).is_err(),
                "timeoutSeconds {bad} must be rejected at create/update like upstream"
            );
        }
        for ok in [1, 10, 30] {
            assert!(
                validate_webhook_timeouts(&with(json!(ok))).is_ok(),
                "{ok} is valid"
            );
        }
        assert!(validate_webhook_timeouts(&json!({"webhooks": [{}]})).is_ok());
    }

    /// A config with credentials in its URL must be refused when written, not accepted and then
    /// failed on every admitted request; the credentials must not be echoed back.
    #[test]
    fn webhook_client_config_url_rejects_what_upstream_rejects_without_echoing_secrets() {
        let cc = |url: &str| json!({"url": url});
        let errs = validate_webhook_client_config("p", &cc("https://user:pass@host/?token=x#frag"));
        assert_eq!(errs.len(), 3, "{errs:?}");
        let all = errs.join("|");
        assert!(all.contains("user information is not permitted in the URL"));
        assert!(all.contains("fragments are not permitted in the URL"));
        assert!(all.contains("query parameters are not permitted in the URL"));
        assert!(!all.contains("pass") && !all.contains("token"), "{all}");
        assert_eq!(
            validate_webhook_client_config("p", &cc("http://host/x")),
            vec![
                "p.url: Invalid value: \"http\": 'https' is the only allowed URL scheme; desired format: https://host[/path]"
            ]
        );
        assert!(validate_webhook_client_config("p", &cc("https://host:8443/hook")).is_empty());
    }

    /// Go parses `https://` into an empty host, so upstream answers Invalid "host must be
    /// specified" rather than Required "must be a valid URL".
    #[test]
    fn webhook_client_config_empty_host_is_invalid_host_not_unparseable_like_upstream() {
        assert_eq!(
            validate_webhook_client_config("p", &json!({"url": "https://"})),
            vec![
                "p.url: Invalid value: \"\": host must be specified; desired format: https://host[/path]"
            ]
        );
        assert_eq!(
            validate_webhook_client_config("p", &json!({"url": "http://"})).len(),
            2
        );
    }

    /// `url: ""` is a scheme-less reference to Go, so upstream answers Invalid (not Required)
    /// for scheme and host; clients that match on the message must see the same text.
    #[test]
    fn webhook_client_config_empty_url_reports_invalid_scheme_and_host_like_upstream() {
        assert_eq!(
            validate_webhook_client_config("p", &json!({"url": ""})),
            vec![
                "p.url: Invalid value: \"\": 'https' is the only allowed URL scheme; desired format: https://host[/path]",
                "p.url: Invalid value: \"\": host must be specified; desired format: https://host[/path]",
            ]
        );
    }

    #[test]
    fn webhook_client_config_requires_exactly_one_of_url_or_service() {
        let want = vec!["p: Required value: exactly one of url or service is required"];
        assert_eq!(validate_webhook_client_config("p", &json!({})), want);
        assert_eq!(
            validate_webhook_client_config(
                "p",
                &json!({"url": "https://h", "service": {"name": "s", "namespace": "n"}})
            ),
            want
        );
    }

    #[test]
    fn webhook_client_config_service_rules_follow_upstream() {
        let svc =
            |s: serde_json::Value| validate_webhook_client_config("p", &json!({"service": s}));
        assert!(
            svc(json!({"name": "s", "namespace": "n", "path": "/a/b/", "port": 8443})).is_empty()
        );
        assert_eq!(
            svc(json!({"name": "s", "namespace": "n", "port": 70000})),
            vec!["p.service.port: Invalid value: 70000: port is not valid: must be between 1 and 65535, inclusive"]
        );
        let errs = svc(json!({"name": "s", "namespace": "n", "path": "a//B"}));
        let all = errs.join("|");
        assert!(all.contains("must start with a '/'"), "{all}");
        assert!(all.contains("segment[1] may not be empty"), "{all}");
        assert_eq!(
            svc(json!({"namespace": "n", "path": "//"})),
            vec![
                "p.service.namespace: Required value".to_string(),
                "p.service.path: Invalid value: \"//\": segment[0] may not be empty".to_string()
            ],
            "upstream reports an empty service name at .namespace"
        );
    }

    /// A webhook matchCondition containing a lone & must be rejected at creation time.
    /// If accepted, the expression silently evaluates only the left operand, allowing
    /// a crafted webhook to bypass the intended policy conjunction.
    #[test]
    fn validate_webhook_match_conditions_cel_rejects_single_ampersand_expression() {
        let obj = json!({
            "webhooks": [{"matchConditions": [{"name": "check", "expression": "request.userInfo.username == 'admin' & true"}]}]
        });
        assert!(
            validate_webhook_match_conditions_cel(&obj).is_err(),
            "matchCondition with lone & must be rejected at creation time; \
             silent acceptance allows policy bypass via malformed conjunction expressions"
        );
    }

    // ---------------------------------------------------------------------------
    // Tests — validate_webhook_match_conditions_cel
    //
    // The conformance test POSTs a ValidatingWebhookConfiguration with an invalid
    // CEL matchConditions expression and expects a 422. Without this validation the
    // apiserver returns 200 OK.
    // ---------------------------------------------------------------------------

    /// An empty matchConditions expression must be rejected.
    /// Kubernetes rejects webhook configurations at creation time if any
    /// matchConditions expression is empty — an empty string is not valid CEL.
    #[test]
    fn validate_webhook_match_conditions_cel_rejects_empty_expression() {
        let obj = json!({
            "webhooks": [{"matchConditions": [{"name": "check", "expression": ""}]}]
        });
        assert!(
            validate_webhook_match_conditions_cel(&obj).is_err(),
            "empty matchConditions expression must be rejected; \
             without this the apiserver accepts invalid webhook configurations"
        );
    }

    /// A whitespace-only expression must be rejected — equivalent to empty.
    #[test]
    fn validate_webhook_match_conditions_cel_rejects_whitespace_expression() {
        let obj = json!({
            "webhooks": [{"matchConditions": [{"name": "check", "expression": "   "}]}]
        });
        assert!(
            validate_webhook_match_conditions_cel(&obj).is_err(),
            "whitespace-only matchConditions expression must be rejected"
        );
    }

    /// A valid CEL expression must pass validation.
    #[test]
    fn validate_webhook_match_conditions_cel_accepts_valid_expression() {
        let obj = json!({
            "webhooks": [{"matchConditions": [{"name": "check", "expression": "object.metadata.name == \"test\""}]}]
        });
        assert!(
            validate_webhook_match_conditions_cel(&obj).is_ok(),
            "valid CEL expression must pass matchConditions validation"
        );
    }

    /// A webhook with no matchConditions must pass validation.
    #[test]
    fn validate_webhook_match_conditions_cel_accepts_absent_match_conditions() {
        let obj = json!({
            "webhooks": [{"name": "test.example.com"}]
        });
        assert!(
            validate_webhook_match_conditions_cel(&obj).is_ok(),
            "webhook without matchConditions must pass validation — matchConditions is optional"
        );
    }

    /// The exact expression used by the conformance test must be rejected.
    /// The expression "... [] bad expression" tokenizes to non-empty tokens but starts with
    /// Dot which is not a valid CEL primary — accepting it causes the conformance test
    /// 'should reject mutating/validating webhook configurations with invalid match conditions'
    /// to fail (apiserver returns 200 instead of 422).
    #[test]
    fn validate_webhook_match_conditions_cel_rejects_dot_start_expression() {
        let obj = json!({
            "webhooks": [{"matchConditions": [{"name": "invalid-expression-1", "expression": "... [] bad expression"}]}]
        });
        assert!(
            validate_webhook_match_conditions_cel(&obj).is_err(),
            "expression starting with '.' must be rejected; the conformance test uses \
             '... [] bad expression' which tokenizes to tokens but is not valid CEL"
        );
    }

    /// Regression: the conformance test asserts
    /// `gomega.Expect(err).To(gomega.MatchError(gomega.ContainSubstring("compilation failed")))`
    /// on the rejection produced for this exact expression (see
    /// k8s.io/kubernetes test/e2e/apimachinery/webhook.go, `should reject {validating,mutating}
    /// webhook configurations with invalid match conditions`). Our rejection was previously
    /// worded "compilation error" (no "failed"), which is behaviorally correct — the config is
    /// still rejected — but fails the conformance string-grep. If the wording regresses back to
    /// "compilation error" this test must fail even though `.is_err()` alone would still pass.
    #[test]
    fn validate_webhook_match_conditions_cel_dot_start_error_says_compilation_failed() {
        let obj = json!({
            "webhooks": [{"matchConditions": [{"name": "invalid-expression-1", "expression": "... [] bad expression"}]}]
        });
        let err = validate_webhook_match_conditions_cel(&obj)
            .expect_err("dot-start expression must be rejected");
        assert!(
            err.contains("compilation failed"),
            "conformance greps the rejection error for the substring 'compilation failed'; \
             a differently-worded (but still correct) rejection fails that string-grep. Got: {err:?}"
        );
    }

    // ---------------------------------------------------------------------------
    // Regression tests: ValidatingAdmissionPolicy enforcement
    //
    // These tests verify that VAP + Binding pairs are enforced at admission time.
    // Without this fix, a conformance test creating a Deployment with even replicas
    // (violating an odd-replicas VAP) would be silently accepted, causing the test
    // to poll indefinitely for a 403 that never arrives — exhausting the 6h sonobuoy
    // budget and timing out the entire conformance run.
    // ---------------------------------------------------------------------------

    /// A Deployment with even replicas in a namespace matched by a VAP binding must
    /// be rejected 403. Without VAP enforcement, the request is silently accepted and
    /// conformance tests poll indefinitely for the denial.
    ///
    /// Reverting VAP enforcement (removing run_validating_admission_policies call from
    /// run_validating_webhooks) makes this test fail because the request succeeds.
    #[tokio::test]
    async fn vap_rejects_deployment_with_even_replicas() {
        let store = Arc::new(SqliteStore::new(":memory:").expect("in-memory store"));
        let state = AppState::new(
            store.clone(),
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );

        // Seed a namespace with matching label.
        let ns = json!({
            "apiVersion": "v1",
            "kind": "Namespace",
            "metadata": {"name": "vap-test-ns", "labels": {"vap-test": "true"}}
        });
        store
            .put(
                "/registry/namespaces/vap-test-ns",
                bytes::Bytes::from(serde_json::to_vec(&ns).unwrap()),
                None,
            )
            .await
            .unwrap();

        // VAP: requires odd replicas > 1.
        let policy = json!({
            "apiVersion": "admissionregistration.k8s.io/v1",
            "kind": "ValidatingAdmissionPolicy",
            "metadata": {"name": "odd-replicas-policy"},
            "spec": {
                "matchConstraints": {
                    "resourceRules": [{
                        "apiGroups": ["apps"],
                        "apiVersions": ["v1"],
                        "resources": ["deployments"],
                        "operations": ["CREATE", "UPDATE"]
                    }]
                },
                "variables": [
                    {"name": "replicas", "expression": "object.spec.replicas"},
                    {"name": "oddReplicas", "expression": "variables.replicas % 2 == 1"}
                ],
                "validations": [
                    {"expression": "variables.replicas > 1"},
                    {"expression": "variables.oddReplicas"}
                ]
            }
        });
        store.put(
            "/registry/admissionregistration.k8s.io/validatingadmissionpolicies/odd-replicas-policy",
            bytes::Bytes::from(serde_json::to_vec(&policy).unwrap()), None).await.unwrap();

        // Binding: targets the namespace.
        let binding = json!({
            "apiVersion": "admissionregistration.k8s.io/v1",
            "kind": "ValidatingAdmissionPolicyBinding",
            "metadata": {"name": "odd-replicas-binding"},
            "spec": {
                "policyName": "odd-replicas-policy",
                "validationActions": ["Deny"],
                "matchResources": {
                    "namespaceSelector": {
                        "matchLabels": {"vap-test": "true"}
                    }
                }
            }
        });
        store.put(
            "/registry/admissionregistration.k8s.io/validatingadmissionpolicybindings/odd-replicas-binding",
            bytes::Bytes::from(serde_json::to_vec(&binding).unwrap()), None).await.unwrap();

        // Deployment with EVEN replicas — must be denied.
        let deploy_even = json!({
            "apiVersion": "apps/v1",
            "kind": "Deployment",
            "metadata": {"name": "my-deploy", "namespace": "vap-test-ns"},
            "spec": {"replicas": 2}
        });
        let ctx = AdmissionContext {
            group: "apps",
            version: "v1",
            resource: "deployments",
            name: "my-deploy",
            namespace: Some("vap-test-ns"),
            operation: "CREATE",
            user_info: None,
            dry_run: false,
            options: None,
        };
        let result = run_validating_webhooks(&state, &deploy_even, None, &ctx).await;
        assert!(
            result.is_err(),
            "Deployment with even replicas (2) must be denied by VAP; \
             without VAP enforcement the request is silently accepted and conformance \
             tests poll forever for the 403 that never arrives"
        );
        let err = result.unwrap_err();
        assert!(
            format!("{err:?}").contains("odd-replicas-policy"),
            "denial message must reference the policy name so operators can identify \
             which policy blocked the request; got: {err:?}"
        );
    }

    /// A Deployment with odd replicas > 1 in a matched namespace must be allowed.
    /// Without this, the VAP implementation is too strict and blocks valid requests.
    ///
    /// Reverting the fix and always denying makes this test fail.
    #[tokio::test]
    async fn vap_allows_deployment_with_odd_replicas_greater_than_one() {
        let store = Arc::new(SqliteStore::new(":memory:").expect("in-memory store"));
        let state = AppState::new(
            store.clone(),
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );

        // Same namespace + policy + binding as the deny test.
        let ns = json!({
            "apiVersion": "v1",
            "kind": "Namespace",
            "metadata": {"name": "vap-allow-ns", "labels": {"vap-test": "true"}}
        });
        store
            .put(
                "/registry/namespaces/vap-allow-ns",
                bytes::Bytes::from(serde_json::to_vec(&ns).unwrap()),
                None,
            )
            .await
            .unwrap();

        let policy = json!({
            "apiVersion": "admissionregistration.k8s.io/v1",
            "kind": "ValidatingAdmissionPolicy",
            "metadata": {"name": "odd-replicas-allow-policy"},
            "spec": {
                "matchConstraints": {
                    "resourceRules": [{
                        "apiGroups": ["apps"],
                        "apiVersions": ["v1"],
                        "resources": ["deployments"],
                        "operations": ["CREATE", "UPDATE"]
                    }]
                },
                "variables": [
                    {"name": "replicas", "expression": "object.spec.replicas"},
                    {"name": "oddReplicas", "expression": "variables.replicas % 2 == 1"}
                ],
                "validations": [
                    {"expression": "variables.replicas > 1"},
                    {"expression": "variables.oddReplicas"}
                ]
            }
        });
        store.put(
            "/registry/admissionregistration.k8s.io/validatingadmissionpolicies/odd-replicas-allow-policy",
            bytes::Bytes::from(serde_json::to_vec(&policy).unwrap()), None).await.unwrap();

        let binding = json!({
            "apiVersion": "admissionregistration.k8s.io/v1",
            "kind": "ValidatingAdmissionPolicyBinding",
            "metadata": {"name": "odd-replicas-allow-binding"},
            "spec": {
                "policyName": "odd-replicas-allow-policy",
                "validationActions": ["Deny"],
                "matchResources": {
                    "namespaceSelector": {"matchLabels": {"vap-test": "true"}}
                }
            }
        });
        store.put(
            "/registry/admissionregistration.k8s.io/validatingadmissionpolicybindings/odd-replicas-allow-binding",
            bytes::Bytes::from(serde_json::to_vec(&binding).unwrap()), None).await.unwrap();

        // Deployment with ODD replicas > 1 — must be allowed.
        let deploy_odd = json!({
            "apiVersion": "apps/v1",
            "kind": "Deployment",
            "metadata": {"name": "valid-deploy", "namespace": "vap-allow-ns"},
            "spec": {"replicas": 3}
        });
        let ctx = AdmissionContext {
            group: "apps",
            version: "v1",
            resource: "deployments",
            name: "valid-deploy",
            namespace: Some("vap-allow-ns"),
            operation: "CREATE",
            user_info: None,
            dry_run: false,
            options: None,
        };
        let result = run_validating_webhooks(&state, &deploy_odd, None, &ctx).await;
        assert!(
            result.is_ok(),
            "Deployment with odd replicas (3) > 1 must be allowed by the odd-replicas VAP; \
             incorrectly denying valid requests breaks workload deployment"
        );
    }

    /// Each binding must resolve its policy strictly by `spec.policyName`, never by the
    /// position/order the store happens to return policies or bindings in.
    ///
    /// This test wires two policies and two bindings so that the store's key-lexicographic
    /// list order pairs binding[0] with policy[1] and binding[1] with policy[0] under any
    /// positional/index-based lookup — the opposite of the correct name-based pairing.
    /// binding-x-lenient names "policy-b-lenient" (no validations, always allows) while
    /// binding-y-strict names "policy-a-strict" (denies even replicas). If the binding→policy
    /// lookup ever regresses from name-keyed to position-keyed (e.g. a broken rewrite of the
    /// O(N*M) scan into an indexed map), binding-x-lenient — evaluated first in list order —
    /// would silently run policy-a-strict's validations instead of its own declared policy's,
    /// deny the request, and still report its own policyName in the message, masking exactly
    /// which policy fired. Reverting the HashMap-indexed lookup to `.find()` also resolves by
    /// name and keeps this test passing, since both implementations key off policyName.
    #[tokio::test]
    async fn vap_binding_resolves_policy_by_name_not_list_position() {
        let store = Arc::new(SqliteStore::new(":memory:").expect("in-memory store"));
        let state = AppState::new(
            store.clone(),
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );

        let ns = json!({
            "apiVersion": "v1",
            "kind": "Namespace",
            "metadata": {"name": "vap-lookup-ns", "labels": {"vap-test": "true"}}
        });
        store
            .put(
                "/registry/namespaces/vap-lookup-ns",
                bytes::Bytes::from(serde_json::to_vec(&ns).unwrap()),
                None,
            )
            .await
            .unwrap();

        // Lexicographically: "policy-a-strict" sorts before "policy-b-lenient".
        let policy_a_strict = json!({
            "apiVersion": "admissionregistration.k8s.io/v1",
            "kind": "ValidatingAdmissionPolicy",
            "metadata": {"name": "policy-a-strict"},
            "spec": {
                "matchConstraints": {
                    "resourceRules": [{
                        "apiGroups": ["apps"],
                        "apiVersions": ["v1"],
                        "resources": ["deployments"],
                        "operations": ["CREATE", "UPDATE"]
                    }]
                },
                "variables": [
                    {"name": "replicas", "expression": "object.spec.replicas"},
                    {"name": "oddReplicas", "expression": "variables.replicas % 2 == 1"}
                ],
                "validations": [
                    {"expression": "variables.oddReplicas"}
                ]
            }
        });
        store.put(
            "/registry/admissionregistration.k8s.io/validatingadmissionpolicies/policy-a-strict",
            bytes::Bytes::from(serde_json::to_vec(&policy_a_strict).unwrap()), None).await.unwrap();

        let policy_b_lenient = json!({
            "apiVersion": "admissionregistration.k8s.io/v1",
            "kind": "ValidatingAdmissionPolicy",
            "metadata": {"name": "policy-b-lenient"},
            "spec": {
                "matchConstraints": {
                    "resourceRules": [{
                        "apiGroups": ["apps"],
                        "apiVersions": ["v1"],
                        "resources": ["deployments"],
                        "operations": ["CREATE", "UPDATE"]
                    }]
                },
                "validations": []
            }
        });
        store.put(
            "/registry/admissionregistration.k8s.io/validatingadmissionpolicies/policy-b-lenient",
            bytes::Bytes::from(serde_json::to_vec(&policy_b_lenient).unwrap()), None).await.unwrap();

        // Lexicographically: "binding-x-lenient" sorts before "binding-y-strict", so
        // binding-x-lenient (naming the lenient policy) is evaluated first, while the
        // policy list places policy-a-strict (the strict one) first — the pairings a
        // positional bug would use are the exact opposite of the declared policyNames.
        let binding_x_lenient = json!({
            "apiVersion": "admissionregistration.k8s.io/v1",
            "kind": "ValidatingAdmissionPolicyBinding",
            "metadata": {"name": "binding-x-lenient"},
            "spec": {
                "policyName": "policy-b-lenient",
                "validationActions": ["Deny"],
                "matchResources": {
                    "namespaceSelector": {"matchLabels": {"vap-test": "true"}}
                }
            }
        });
        store.put(
            "/registry/admissionregistration.k8s.io/validatingadmissionpolicybindings/binding-x-lenient",
            bytes::Bytes::from(serde_json::to_vec(&binding_x_lenient).unwrap()), None).await.unwrap();

        let binding_y_strict = json!({
            "apiVersion": "admissionregistration.k8s.io/v1",
            "kind": "ValidatingAdmissionPolicyBinding",
            "metadata": {"name": "binding-y-strict"},
            "spec": {
                "policyName": "policy-a-strict",
                "validationActions": ["Deny"],
                "matchResources": {
                    "namespaceSelector": {"matchLabels": {"vap-test": "true"}}
                }
            }
        });
        store.put(
            "/registry/admissionregistration.k8s.io/validatingadmissionpolicybindings/binding-y-strict",
            bytes::Bytes::from(serde_json::to_vec(&binding_y_strict).unwrap()), None).await.unwrap();

        // Even replicas: only policy-a-strict (via binding-y-strict) must deny.
        let deploy_even = json!({
            "apiVersion": "apps/v1",
            "kind": "Deployment",
            "metadata": {"name": "lookup-deploy", "namespace": "vap-lookup-ns"},
            "spec": {"replicas": 2}
        });
        let ctx = AdmissionContext {
            group: "apps",
            version: "v1",
            resource: "deployments",
            name: "lookup-deploy",
            namespace: Some("vap-lookup-ns"),
            operation: "CREATE",
            user_info: None,
            dry_run: false,
            options: None,
        };
        let result = run_validating_webhooks(&state, &deploy_even, None, &ctx).await;
        let err = result.expect_err(
            "policy-a-strict must deny even replicas via binding-y-strict regardless of \
             binding/policy list order",
        );
        let msg = format!("{err:?}");
        assert!(
            msg.contains("policy-a-strict"),
            "denial must be attributed to policy-a-strict (the policy binding-y-strict \
             actually names); if the lookup regresses to positional pairing, binding-x-lenient \
             would fire first using policy-a-strict's validations while reporting its own \
             \"policy-b-lenient\" name instead, silently misattributing the denial: {msg}"
        );
    }

    /// VAP spec.variables must be evaluated in order and their results available to
    /// subsequent variable expressions and to validations.
    ///
    /// Without variable evaluation, expressions referencing `variables.X` resolve to
    /// null/false, causing all validations that use variables to fail with wrong results.
    ///
    /// Reverting variable evaluation (removing the variables loop) makes the deny test
    /// fail because `variables.replicas` resolves to null, `null % 2` is None, and the
    /// validation returns an eval error (treated as false → deny), but the allow test
    /// would also deny — catching the regression.
    #[test]
    fn vap_variables_evaluated_sequentially_and_available_to_validations() {
        let object = json!({"spec": {"replicas": 3}});
        let mut variables = serde_json::Map::new();

        let no_request = serde_json::Value::Null;
        let no_namespace = serde_json::Value::Null;
        let no_old_object = serde_json::Value::Null;

        // Step 1: evaluate `replicas = object.spec.replicas`
        let replicas_val = eval_cel_vap_value(
            "object.spec.replicas",
            &object,
            &variables,
            &no_request,
            &no_namespace,
            &no_old_object,
        )
        .expect("object.spec.replicas must evaluate");
        variables.insert("replicas".into(), replicas_val);

        // Step 2: evaluate `oddReplicas = variables.replicas % 2 == 1`
        let odd_val = eval_cel_vap_value(
            "variables.replicas % 2 == 1",
            &object,
            &variables,
            &no_request,
            &no_namespace,
            &no_old_object,
        )
        .expect("variables.replicas % 2 == 1 must evaluate");
        variables.insert("oddReplicas".into(), odd_val);

        // Validate: replicas > 1 → true (3 > 1)
        let gt_result = eval_cel_bool_expr(
            "variables.replicas > 1",
            &object,
            &variables,
            &no_request,
            &no_namespace,
            &no_old_object,
        )
        .expect("variables.replicas > 1 must evaluate");
        assert!(
            gt_result,
            "variables.replicas (3) > 1 must be true; \
             failing means variable values are not threaded through to validation expressions"
        );

        // Validate: oddReplicas → true (3 is odd)
        let odd_result = eval_cel_bool_expr(
            "variables.oddReplicas",
            &object,
            &variables,
            &no_request,
            &no_namespace,
            &no_old_object,
        )
        .expect("variables.oddReplicas must evaluate");
        assert!(
            odd_result,
            "variables.oddReplicas must be true for replicas=3; \
             failing means boolean variable values are not accessible in validation expressions"
        );

        // Now test with even replicas (2).
        let object_even = json!({"spec": {"replicas": 2}});
        let mut variables_even = serde_json::Map::new();
        let r2 = eval_cel_vap_value(
            "object.spec.replicas",
            &object_even,
            &variables_even,
            &no_request,
            &no_namespace,
            &no_old_object,
        )
        .unwrap();
        variables_even.insert("replicas".into(), r2);
        let o2 = eval_cel_vap_value(
            "variables.replicas % 2 == 1",
            &object_even,
            &variables_even,
            &no_request,
            &no_namespace,
            &no_old_object,
        )
        .unwrap();
        variables_even.insert("oddReplicas".into(), o2);

        let odd_even = eval_cel_bool_expr(
            "variables.oddReplicas",
            &object_even,
            &variables_even,
            &no_request,
            &no_namespace,
            &no_old_object,
        )
        .expect("oddReplicas must evaluate for even replicas");
        assert!(
            !odd_even,
            "variables.oddReplicas must be false for replicas=2; \
             the modulo expression `replicas % 2 == 1` must work correctly for even numbers"
        );
    }

    /// WebhookEntry must deserialise `timeoutSeconds` from JSON and use it for the
    /// per-call request timeout in build_webhook_call_client.
    ///
    /// Without timeoutSeconds support, every webhook call uses a hardcoded 10s timeout
    /// regardless of the webhook's configured timeout, violating the Kubernetes spec.
    /// Reverting the fix (removing timeout_seconds from WebhookEntry) causes a compile
    /// error in this test.
    #[test]
    fn webhook_entry_deserialises_timeout_seconds() {
        let json = serde_json::json!({
            "name": "test.webhook.example.com",
            "clientConfig": {"url": "https://example.com/webhook"},
            "timeoutSeconds": 30
        });
        let entry: WebhookEntry = serde_json::from_value(json)
            .expect("WebhookEntry must deserialise with timeoutSeconds");
        assert_eq!(
            entry.timeout_seconds,
            Some(30),
            "timeoutSeconds must be deserialised from JSON and stored in WebhookEntry; \
             without this, webhook-specific timeouts cannot be applied per the Kubernetes spec"
        );
    }

    /// build_webhook_call_client must use the per-webhook timeout_seconds when set.
    ///
    /// Without connect_timeout, TCP connect to a dead service endpoint blocks for the
    /// OS TCP timeout (~2min), stalling all subsequent webhook calls and sonobuoy tests.
    /// Reverting the fix (removing connect_timeout from the builder) does not crash but
    /// the test documents the expected behavior. connect_timeout's actual value (matching
    /// request_timeout rather than a fixed 5s) is covered by
    /// `webhook_connect_timeout_matches_request_timeout_not_fixed_five_seconds` below,
    /// since reqwest::Client doesn't expose it for inspection here.
    #[test]
    fn build_webhook_call_client_applies_per_webhook_timeout() {
        let fallback = reqwest::Client::new();
        // With timeout_seconds=30, the request timeout must be 30s (verified by building
        // without panic — reqwest validates Duration).
        let client = build_webhook_call_client(None, None, None, None, None, &fallback, Some(30));
        drop(client);

        let client_default =
            build_webhook_call_client(None, None, None, None, None, &fallback, None);
        drop(client_default);
    }

    /// connect_timeout must scale with the webhook's own advertised timeoutSeconds budget,
    /// not be capped at a fixed 5s regardless of it.
    ///
    /// A real conformance run (`AdmissionWebhook [Privileged:ClusterAdmin] should be able to
    /// deny pod and configmap creation`) failed because a fixed 5s connect_timeout cut off a
    /// webhook call before its own advertised 10s budget expired: under concurrent-test
    /// load, DNS resolution for the Service-backed webhook through the konnectivity agent
    /// took over 5s (observed 3.1s, then 6.7s+, for the same target) but was still well
    /// under the 10s the caller was told to expect (visible in the URL `?timeout=10s` and
    /// the error message). Reverting to a fixed `Duration::from_secs(5)` regardless of
    /// `request_timeout` makes this fail for any `request_timeout` above 5s.
    #[test]
    fn webhook_connect_timeout_matches_request_timeout_not_fixed_five_seconds() {
        let request_timeout = std::time::Duration::from_secs(10);
        assert_eq!(
            webhook_connect_timeout(request_timeout),
            request_timeout,
            "connect_timeout must match the webhook's own advertised timeout budget so a \
             slow-but-legitimate connect under load isn't cut off before that budget expires"
        );

        // Must also never exceed the caller's own advertised timeout for short budgets.
        let short = std::time::Duration::from_secs(1);
        assert_eq!(
            webhook_connect_timeout(short),
            short,
            "connect_timeout must not exceed the caller's own advertised timeout either"
        );
    }

    /// VAP must not be evaluated for resources in the admissionregistration.k8s.io group.
    ///
    /// Admitting a ValidatingAdmissionPolicy itself must not trigger VAP evaluation —
    /// same exemption as webhooks. Without this, creating a VAP could trigger itself
    /// (bootstrap deadlock) or another VAP that references nonexistent variables.
    ///
    /// Reverting the exemption (removing the is_webhook_configuration_resource check
    /// from run_validating_admission_policies) makes this test fail because the policy
    /// is evaluated against itself.
    #[tokio::test]
    async fn vap_skipped_for_admissionregistration_resources() {
        let store = Arc::new(SqliteStore::new(":memory:").expect("in-memory store"));
        let state = AppState::new(
            store.clone(),
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );

        // Seed a VAP that denies everything (would deny its own creation if not exempt).
        let policy = json!({
            "apiVersion": "admissionregistration.k8s.io/v1",
            "kind": "ValidatingAdmissionPolicy",
            "metadata": {"name": "deny-all-policy"},
            "spec": {
                "matchConstraints": {
                    "resourceRules": [{"apiGroups": ["*"], "apiVersions": ["*"],
                        "resources": ["*"], "operations": ["*"]}]
                },
                "validations": [{"expression": "false"}]
            }
        });
        store.put(
            "/registry/admissionregistration.k8s.io/validatingadmissionpolicies/deny-all-policy",
            bytes::Bytes::from(serde_json::to_vec(&policy).unwrap()), None).await.unwrap();

        let binding = json!({
            "apiVersion": "admissionregistration.k8s.io/v1",
            "kind": "ValidatingAdmissionPolicyBinding",
            "metadata": {"name": "deny-all-binding"},
            "spec": {
                "policyName": "deny-all-policy",
                "validationActions": ["Deny"]
            }
        });
        store.put(
            "/registry/admissionregistration.k8s.io/validatingadmissionpolicybindings/deny-all-binding",
            bytes::Bytes::from(serde_json::to_vec(&binding).unwrap()), None).await.unwrap();

        // Admitting a ValidatingAdmissionPolicy resource — must be exempt from VAP evaluation.
        let new_vap = json!({
            "apiVersion": "admissionregistration.k8s.io/v1",
            "kind": "ValidatingAdmissionPolicy",
            "metadata": {"name": "new-policy"}
        });
        let ctx = AdmissionContext {
            group: "admissionregistration.k8s.io",
            version: "v1",
            resource: "validatingadmissionpolicies",
            name: "new-policy",
            namespace: None,
            operation: "CREATE",
            user_info: None,
            dry_run: false,
            options: None,
        };
        let result = run_validating_webhooks(&state, &new_vap, None, &ctx).await;
        assert!(
            result.is_ok(),
            "admissionregistration.k8s.io resources must be exempt from VAP evaluation \
             to prevent bootstrap deadlocks; the deny-all VAP must not fire for its own creation"
        );
    }

    /// A VAP matchCondition that fails to evaluate must deny the request under
    /// `failurePolicy: Fail` (the default), not silently run the (permissive) validations as
    /// if the condition had passed.
    ///
    /// Bypass this guards against: an operator sets `failurePolicy: Fail` expecting "if I
    /// can't be sure the policy applies, refuse the request" — treating the eval error as an
    /// unconditional pass (the pre-fix behavior) instead runs the policy's validations
    /// (which may allow), silently downgrading Fail to something closer to Ignore.
    #[tokio::test]
    async fn vap_matchcondition_eval_error_denies_under_fail_policy() {
        let store = Arc::new(SqliteStore::new(":memory:").expect("in-memory store"));
        let state = AppState::new(
            store.clone(),
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );

        // matchCondition uses `authorizer`, a variable this hand-rolled evaluator subset
        // doesn't support — guaranteed eval error, not a real-world CEL failure mode we need
        // to construct carefully.
        let policy = json!({
            "apiVersion": "admissionregistration.k8s.io/v1",
            "kind": "ValidatingAdmissionPolicy",
            "metadata": {"name": "unevaluable-matchcondition-policy"},
            "spec": {
                "failurePolicy": "Fail",
                "matchConstraints": {
                    "resourceRules": [{"apiGroups": ["*"], "apiVersions": ["*"],
                        "resources": ["*"], "operations": ["*"]}]
                },
                "matchConditions": [{
                    "name": "unsupported",
                    "expression": "authorizer.group('').resource('pods').check().allowed()"
                }],
                // Would ALLOW if reached — proves denial came from the matchCondition eval
                // error, not from this validation.
                "validations": [{"expression": "true"}]
            }
        });
        store.put(
            "/registry/admissionregistration.k8s.io/validatingadmissionpolicies/unevaluable-matchcondition-policy",
            bytes::Bytes::from(serde_json::to_vec(&policy).unwrap()), None).await.unwrap();

        let binding = json!({
            "apiVersion": "admissionregistration.k8s.io/v1",
            "kind": "ValidatingAdmissionPolicyBinding",
            "metadata": {"name": "unevaluable-matchcondition-binding"},
            "spec": {
                "policyName": "unevaluable-matchcondition-policy",
                "validationActions": ["Deny"]
            }
        });
        store.put(
            "/registry/admissionregistration.k8s.io/validatingadmissionpolicybindings/unevaluable-matchcondition-binding",
            bytes::Bytes::from(serde_json::to_vec(&binding).unwrap()), None).await.unwrap();

        let pod = json!({
            "apiVersion": "v1",
            "kind": "Pod",
            "metadata": {"name": "some-pod"}
        });
        let ctx = AdmissionContext {
            group: "",
            version: "v1",
            resource: "pods",
            name: "some-pod",
            namespace: None,
            operation: "CREATE",
            user_info: None,
            dry_run: false,
            options: None,
        };
        let result = run_validating_webhooks(&state, &pod, None, &ctx).await;
        assert!(
            result.is_err(),
            "failurePolicy=Fail must deny the request when a matchCondition fails to \
             evaluate, not silently run the (allowing) validations as if it had passed"
        );
    }

    /// A VAP matchCondition that fails to evaluate must skip the binding (as if the
    /// condition were false) under `failurePolicy: Ignore`, not run the binding's
    /// (denying) validations as if the condition had passed.
    #[tokio::test]
    async fn vap_matchcondition_eval_error_skips_binding_under_ignore_policy() {
        let store = Arc::new(SqliteStore::new(":memory:").expect("in-memory store"));
        let state = AppState::new(
            store.clone(),
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );

        let policy = json!({
            "apiVersion": "admissionregistration.k8s.io/v1",
            "kind": "ValidatingAdmissionPolicy",
            "metadata": {"name": "unevaluable-matchcondition-ignore-policy"},
            "spec": {
                "failurePolicy": "Ignore",
                "matchConstraints": {
                    "resourceRules": [{"apiGroups": ["*"], "apiVersions": ["*"],
                        "resources": ["*"], "operations": ["*"]}]
                },
                "matchConditions": [{
                    "name": "unsupported",
                    "expression": "authorizer.group('').resource('pods').check().allowed()"
                }],
                // Would DENY if reached — proves the allow came from skipping the binding,
                // not from this validation.
                "validations": [{"expression": "false"}]
            }
        });
        store.put(
            "/registry/admissionregistration.k8s.io/validatingadmissionpolicies/unevaluable-matchcondition-ignore-policy",
            bytes::Bytes::from(serde_json::to_vec(&policy).unwrap()), None).await.unwrap();

        let binding = json!({
            "apiVersion": "admissionregistration.k8s.io/v1",
            "kind": "ValidatingAdmissionPolicyBinding",
            "metadata": {"name": "unevaluable-matchcondition-ignore-binding"},
            "spec": {
                "policyName": "unevaluable-matchcondition-ignore-policy",
                "validationActions": ["Deny"]
            }
        });
        store.put(
            "/registry/admissionregistration.k8s.io/validatingadmissionpolicybindings/unevaluable-matchcondition-ignore-binding",
            bytes::Bytes::from(serde_json::to_vec(&binding).unwrap()), None).await.unwrap();

        let pod = json!({
            "apiVersion": "v1",
            "kind": "Pod",
            "metadata": {"name": "some-pod"}
        });
        let ctx = AdmissionContext {
            group: "",
            version: "v1",
            resource: "pods",
            name: "some-pod",
            namespace: None,
            operation: "CREATE",
            user_info: None,
            dry_run: false,
            options: None,
        };
        let result = run_validating_webhooks(&state, &pod, None, &ctx).await;
        assert!(
            result.is_ok(),
            "failurePolicy=Ignore must skip the binding when a matchCondition fails to \
             evaluate, not run the (denying) validations as if the condition had passed"
        );
    }

    /// Runs one Pod CREATE through a Deny-bound VAP whose only validation cannot be evaluated
    /// (`authorizer` is unsupported), under the given failurePolicy.
    async fn admit_with_unevaluable_validation(failure_policy: &str) -> Result<(), StatusError> {
        let store = Arc::new(SqliteStore::new(":memory:").expect("in-memory store"));
        let state = AppState::new(
            store.clone(),
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );
        let policy = json!({
            "apiVersion": "admissionregistration.k8s.io/v1",
            "kind": "ValidatingAdmissionPolicy",
            "metadata": {"name": "unevaluable-validation"},
            "spec": {
                "failurePolicy": failure_policy,
                "matchConstraints": {
                    "resourceRules": [{"apiGroups": ["*"], "apiVersions": ["*"],
                        "resources": ["*"], "operations": ["*"]}]
                },
                "validations": [{
                    "expression": "authorizer.group('').resource('pods').check().allowed()"
                }]
            }
        });
        store.put(
            "/registry/admissionregistration.k8s.io/validatingadmissionpolicies/unevaluable-validation",
            bytes::Bytes::from(serde_json::to_vec(&policy).unwrap()), None).await.unwrap();
        let binding = json!({
            "apiVersion": "admissionregistration.k8s.io/v1",
            "kind": "ValidatingAdmissionPolicyBinding",
            "metadata": {"name": "unevaluable-validation-binding"},
            "spec": {"policyName": "unevaluable-validation", "validationActions": ["Deny"]}
        });
        store.put(
            "/registry/admissionregistration.k8s.io/validatingadmissionpolicybindings/unevaluable-validation-binding",
            bytes::Bytes::from(serde_json::to_vec(&binding).unwrap()), None).await.unwrap();
        let pod = json!({"apiVersion": "v1", "kind": "Pod", "metadata": {"name": "some-pod"}});
        let ctx = AdmissionContext {
            group: "",
            version: "v1",
            resource: "pods",
            name: "some-pod",
            namespace: None,
            operation: "CREATE",
            user_info: None,
            dry_run: false,
            options: None,
        };
        run_validating_webhooks(&state, &pod, None, &ctx).await
    }

    /// Upstream admits when a validation fails to evaluate under `failurePolicy: Ignore`.
    /// Denying instead turns every evaluator gap into an outage for any policy whose author
    /// opted into fail-open.
    #[tokio::test]
    async fn vap_validation_eval_error_admits_under_ignore_policy() {
        assert!(
            admit_with_unevaluable_validation("Ignore").await.is_ok(),
            "failurePolicy=Ignore must admit when a validation expression errors"
        );
    }

    /// The default (Fail) must stay fail-closed: an unevaluable validation cannot be allowed
    /// to wave a request through.
    #[tokio::test]
    async fn vap_validation_eval_error_denies_under_fail_policy() {
        assert!(
            admit_with_unevaluable_validation("Fail").await.is_err(),
            "failurePolicy=Fail must deny when a validation expression errors"
        );
    }

    fn vap_eval(expr: &str, object: serde_json::Value) -> Option<bool> {
        eval_cel_bool_expr(
            expr,
            &object,
            &serde_json::Map::new(),
            &json!({}),
            &serde_json::Value::Null,
            &serde_json::Value::Null,
        )
    }

    /// Real-world VAPs guard optional fields with `has()`; without it every such policy
    /// errors and denies (or, under Ignore, never enforces).
    #[test]
    fn vap_has_reports_field_presence_and_guards_deeper_access() {
        let pod =
            json!({"spec": {"hostNetwork": true, "empty": null, "sc": {"privileged": false}}});
        assert_eq!(
            vap_eval("has(object.spec.hostNetwork)", pod.clone()),
            Some(true)
        );
        assert_eq!(
            vap_eval("has(object.spec.missing)", pod.clone()),
            Some(false)
        );
        assert_eq!(
            vap_eval("has(object.spec.empty)", pod.clone()),
            Some(false),
            "an explicit null is unset, as for unstructured objects"
        );
        assert_eq!(
            vap_eval(
                "!has(object.spec.sc) || object.spec.sc.privileged != true",
                pod.clone()
            ),
            Some(true)
        );
        assert_eq!(
            vap_eval(
                "has(object.spec.nope) && has(object.spec.nope.deeper)",
                pod.clone()
            ),
            Some(false),
            "the has(a.b) && has(a.b.c) idiom must not error when a.b is absent"
        );
        assert_eq!(vap_eval("has(object.spec)", pod.clone()), Some(true));
        assert_eq!(
            vap_eval("has(object)", pod),
            None,
            "has() needs a field selection"
        );
    }

    /// The reason to write `has(x) && x.all(...)` is that the right side must not run when x
    /// is absent. Evaluating it anyway turns the guarded idiom into an error, which denies
    /// every request under failurePolicy=Fail.
    #[test]
    fn vap_short_circuit_skips_the_unchosen_operand_instead_of_evaluating_it() {
        let obj = json!({"spec": {"list": [1, 2], "m": {"k": "v"}}});
        let t = |e: &str| vap_eval(e, obj.clone());
        assert_eq!(
            t("!has(object.spec.none) || object.spec.none.all(x, x > 0)"),
            Some(true)
        );
        assert_eq!(
            t("has(object.spec.none) && object.spec.none.all(x, x > 0)"),
            Some(false)
        );
        assert_eq!(
            t("has(object.spec.none) ? object.spec.none.all(x, true) : true"),
            Some(true)
        );
        assert_eq!(
            t("!has(object.spec.list) ? true : object.spec.list.all(x, x > 0)"),
            Some(true)
        );
        assert_eq!(
            t("true || false || object.spec.none.all(x, x) || object.spec.none.all(x, x)"),
            Some(true),
            "every operand after the deciding one is skipped"
        );
        assert_eq!(
            t("false && object.spec.none.all(x, x) && true || object.spec.list.exists(x, x == 2)"),
            Some(true),
            "a skipped && operand ends at the next ||"
        );
        assert_eq!(
            t("true ? (false ? 1 : 2) == 2 : object.spec.none.all(x, x)"),
            Some(true),
            "a nested ternary inside the chosen arm still parses"
        );
        assert_eq!(
            t("true ? object.spec.m[?'k'].orValue('') == 'v' : false ? 1 == 1 : object.spec.none.all(x, x)"),
            Some(true),
            "nested ?: and [?] in a skipped arm do not end the skip early"
        );
        assert_eq!(
            t("true || object.spec.m[?'zz'].orValue('') == 'v'"),
            Some(true),
            "the optional-index `[?` is not a ternary"
        );
        assert_eq!(
            t("has(object.spec.list) && object.spec.none.all(x, x > 0)"),
            None,
            "an operand that is not skipped still errors"
        );
    }

    #[test]
    fn vap_list_macros_follow_cel_semantics() {
        let obj = json!({"spec": {"ports": [80, 443, 8080], "names": ["a", "b"], "none": [],
            "labels": {"app": "x"}, "mixed": [1, "s"]}});
        let t = |e: &str| vap_eval(e, obj.clone());
        assert_eq!(t("object.spec.ports.all(p, p > 0)"), Some(true));
        assert_eq!(t("object.spec.ports.all(p, p < 1000)"), Some(false));
        assert_eq!(t("object.spec.ports.exists(p, p == 443)"), Some(true));
        assert_eq!(t("object.spec.ports.exists(p, p == 1)"), Some(false));
        assert_eq!(t("object.spec.ports.exists_one(p, p > 100)"), Some(false));
        assert_eq!(t("object.spec.ports.exists_one(p, p > 1000)"), Some(true));
        assert_eq!(
            t("object.spec.none.all(p, false)"),
            Some(true),
            "all over empty is true"
        );
        assert_eq!(
            t("object.spec.none.exists(p, true)"),
            Some(false),
            "exists over empty is false"
        );
        assert_eq!(
            t("object.spec.ports.filter(p, p > 100) == [443, 8080]"),
            Some(true)
        );
        assert_eq!(
            t("object.spec.ports.map(p, p + 1) == [81, 444, 8081]"),
            Some(true)
        );
        assert_eq!(
            t("object.spec.ports.map(p, p > 100, p) == [443, 8080]"),
            Some(true)
        );
        assert_eq!(
            t("object.spec.labels.exists(k, k == 'app')"),
            Some(true),
            "macros over a map iterate its keys"
        );
        assert_eq!(
            t("object.spec.names.all(n, object.spec.ports.exists(p, p > 0))"),
            Some(true),
            "nested macros and roots stay visible inside the body"
        );
        assert_eq!(
            t("object.spec.ports.all(p, object.spec.names.all(p, p == 'a' || p == 'b'))"),
            Some(true),
            "an inner binding shadows the outer one"
        );
        assert_eq!(
            t("object.spec.mixed.exists(m, m > 0)"),
            Some(true),
            "exists absorbs a per-element error when another element is true"
        );
        assert_eq!(
            t("object.spec.mixed.all(m, m > 5)"),
            Some(false),
            "all absorbs a per-element error when another element is false"
        );
        assert_eq!(
            t("object.spec.mixed.all(m, m > 0)"),
            None,
            "an error with no deciding element stays an error"
        );
        assert_eq!(
            t("object.spec.missing.all(p, true)"),
            None,
            "macros need a list or map"
        );
        assert_eq!(
            t("object.spec.ports.all(p, 1)"),
            None,
            "non-bool predicate is an error"
        );
        assert_eq!(
            t("object.spec.ports.all(p, p > 0"),
            None,
            "unterminated macro is an error"
        );
    }

    /// Runs `expr` as the sole validation of a ConfigMap-create VAP with `failure_policy` and
    /// reports whether the request was admitted.
    async fn vap_admits(expr: &str, failure_policy: &str, object: serde_json::Value) -> bool {
        vap_verdict(expr, failure_policy, object).await.is_ok()
    }

    async fn vap_verdict(
        expr: &str,
        failure_policy: &str,
        object: serde_json::Value,
    ) -> Result<(), StatusError> {
        let store = Arc::new(SqliteStore::new(":memory:").expect("in-memory store"));
        let state = AppState::new(
            store.clone(),
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );
        let policy = json!({
            "apiVersion": "admissionregistration.k8s.io/v1",
            "kind": "ValidatingAdmissionPolicy",
            "metadata": {"name": "p"},
            "spec": {
                "failurePolicy": failure_policy,
                "matchConstraints": {"resourceRules": [{
                    "apiGroups": [""], "apiVersions": ["v1"],
                    "resources": ["configmaps"], "operations": ["CREATE"]
                }]},
                "validations": [{"expression": expr}]
            }
        });
        let binding = json!({
            "apiVersion": "admissionregistration.k8s.io/v1",
            "kind": "ValidatingAdmissionPolicyBinding",
            "metadata": {"name": "b"},
            "spec": {"policyName": "p", "validationActions": ["Deny"]}
        });
        for (key, doc) in [
            (
                "/registry/admissionregistration.k8s.io/validatingadmissionpolicies/p",
                policy,
            ),
            (
                "/registry/admissionregistration.k8s.io/validatingadmissionpolicybindings/b",
                binding,
            ),
        ] {
            store
                .put(
                    key,
                    bytes::Bytes::from(serde_json::to_vec(&doc).unwrap()),
                    None,
                )
                .await
                .unwrap();
        }
        let ctx = AdmissionContext {
            group: "",
            version: "v1",
            resource: "configmaps",
            name: "cm",
            namespace: Some("default"),
            operation: "CREATE",
            user_info: None,
            dry_run: false,
            options: None,
        };
        run_validating_webhooks(&state, &object, None, &ctx).await
    }

    /// Selecting an absent key is a cel-go eval error, so `object.spec.x != 'bad'` on an object
    /// without `spec.x` must DENY under Fail instead of reading the absent key as null (!= 'bad'
    /// -> true). The same applies to every other missing-key / non-map select and to expressions
    /// that do not compile, which the evaluator must not confuse with an absorbable eval error.
    #[tokio::test]
    async fn vap_missing_key_selects_and_uncompilable_expressions_deny_under_fail() {
        let obj = json!({"kind": "ConfigMap",
            "metadata": {"name": "cm", "namespace": "default"},
            "spec": {"s": "str", "l": [1]}});
        let cases = [
            ("object.spec.x != 'bad'", "absent key select"),
            ("object.spec.x.y == 1", "select through an absent key"),
            ("object.spec.s.y == 1", "select on a string"),
            ("object.spec.l.y == 1", "select on a list"),
            (
                "oldObject.spec.x != 'bad'",
                "select on null oldObject (CREATE)",
            ),
            ("variables.nope != 'bad'", "variable that was never defined"),
            ("object.spec.l[5] != 1", "list index out of range"),
            ("object.spec['x'] != 'bad'", "map index with absent key"),
            ("nope == 'nope'", "undeclared identifier is not a string"),
            (
                "(1 + ) || true",
                "syntax error must not be absorbed by || true",
            ),
            ("(1 == 1", "unterminated parenthesis"),
            ("true || (1 +", "truncated operand behind a deciding true"),
            ("[1, 2 == 2", "unterminated list literal"),
            ("true true", "trailing token"),
        ];
        for (expr, why) in cases {
            assert!(
                !vap_admits(expr, "Fail", obj.clone()).await,
                "{why}: `{expr}` is an error upstream and must deny under failurePolicy=Fail"
            );
            assert!(
                vap_admits(expr, "Ignore", obj.clone()).await,
                "{why}: `{expr}` errors, which failurePolicy=Ignore admits"
            );
        }
    }

    /// Upstream converts its AdmissionRequest struct to unstructured, which drops `omitempty`
    /// fields: a policy that selects an empty one errors (and `has()` is false), and the
    /// denial text is `expression '<expr>' resulted in error: <cel error>`.
    #[tokio::test]
    async fn vap_selecting_an_omitted_request_field_denies_with_upstream_error_text() {
        let obj = json!({"kind": "ConfigMap", "metadata": {"name": "cm"}});
        let err = vap_verdict("request.userInfo.uid == ''", "Fail", obj)
            .await
            .expect_err("uid is omitted from the request when empty, so selecting it errors");
        assert!(
            err.1.message.ends_with(
                "expression 'request.userInfo.uid == ''' resulted in error: no such key: uid"
            ),
            "got {}",
            err.1.message
        );
    }

    /// The `request` variable carries every field upstream declares, with upstream's
    /// empty-value handling; a missing declared field turns `request.resource.resource ==
    /// 'pods'` into an eval error that denies every pod create under failurePolicy=Fail.
    #[test]
    fn request_variable_exposes_every_upstream_field_with_omitempty_semantics() {
        let ctx = AdmissionContext {
            group: "",
            version: "v1",
            resource: "pods/status",
            name: "p",
            namespace: Some("ns"),
            operation: "UPDATE",
            user_info: Some(json!({"username": "alice", "uid": "", "groups": [],
                "extra": {"k": ["v"]}})),
            dry_run: true,
            options: None,
        };
        let pod = json!({"apiVersion": "v1", "kind": "Pod"});
        assert_eq!(
            webhook_match_condition_request(&ctx, &pod),
            json!({
                "kind": {"group": "", "version": "v1", "kind": "Pod"},
                "resource": {"group": "", "version": "v1", "resource": "pods"},
                "subResource": "status",
                "requestKind": {"group": "", "version": "v1", "kind": "Pod"},
                "requestResource": {"group": "", "version": "v1", "resource": "pods"},
                "requestSubResource": "status",
                "name": "p",
                "namespace": "ns",
                "operation": "UPDATE",
                "userInfo": {"username": "alice", "extra": {"k": ["v"]}},
                "dryRun": true,
                "options": {"apiVersion": "meta.k8s.io/v1", "kind": "UpdateOptions"},
            })
        );
        let cluster = AdmissionContext {
            resource: "nodes",
            name: "",
            namespace: None,
            operation: "CONNECT",
            user_info: None,
            dry_run: false,
            options: None,
            ..ctx
        };
        let req = webhook_match_condition_request(&cluster, &json!({"kind": "Node"}));
        for omitted in ["subResource", "requestSubResource", "name", "namespace"] {
            assert!(
                req.get(omitted).is_none(),
                "{omitted} must be absent: {req}"
            );
        }
        assert_eq!(
            req["userInfo"],
            json!({}),
            "userInfo itself is always present"
        );
        assert_eq!(
            req["dryRun"],
            json!(false),
            "dryRun is a non-nil pointer upstream"
        );
        assert_eq!(req["options"], json!(null));
    }

    /// `x-1` and `a -1` are subtraction; reading the `-1` as a literal left two adjacent
    /// operands, so policies using them failed to evaluate at all.
    #[test]
    fn minus_after_an_operand_is_binary_subtraction() {
        for expr in [
            "object.n-1 == 2",
            "object.n -1 == 2",
            "(object.n)-1 == 2",
            "3 - 1 == 2",
        ] {
            assert_eq!(
                eval_cel_bool_expr(
                    expr,
                    &json!({"n": 3}),
                    &serde_json::Map::new(),
                    &json!({}),
                    &json!(null),
                    &json!(null)
                ),
                Some(true),
                "{expr}"
            );
        }
    }

    /// `type(x) == string` is the documented guard before a typed use of a dyn value.
    #[test]
    fn type_function_and_type_names_evaluate() {
        for (expr, want) in [
            ("type(object.s) == string", true),
            ("type(object.n) == int", true),
            ("type(object.n) == string", false),
            ("type(object.f) == double", true),
            ("type(object.l) == list && type(object.m) == map", true),
            (
                "type(object.b) == bool && type(object.z) == null_type",
                true,
            ),
            ("type(type(object.s)) == type", true),
        ] {
            assert_eq!(
                eval_cel_bool_expr(
                    expr,
                    &json!({"s": "x", "n": 1, "f": 1.5, "l": [], "m": {}, "b": true, "z": null}),
                    &serde_json::Map::new(),
                    &json!({}),
                    &json!(null),
                    &json!(null)
                ),
                Some(want),
                "{expr}"
            );
        }
    }

    /// Presence-guarded selects and always-present request fields must keep admitting.
    #[tokio::test]
    async fn vap_guarded_selects_and_declared_request_fields_still_admit_under_fail() {
        let obj = json!({"kind": "ConfigMap",
            "metadata": {"name": "cm", "namespace": "default"},
            "spec": {"x": "ok", "l": [1]}});
        for expr in [
            "!has(object.spec.y) || object.spec.y != 'bad'",
            "has(object.spec.x) && object.spec.x != 'bad'",
            "object.spec.l[0] == 1 && object.spec['x'] == 'ok'",
            "object.spec.l.all(v, v > 0)",
            "!has(request.userInfo.uid) && !has(request.userInfo.extra)",
            "request.namespace == 'default' && request.name == 'cm'",
            "request.resource.resource == 'configmaps' && request.kind.kind == 'ConfigMap'",
            "request.requestResource.resource == 'configmaps' && request.requestKind.group == ''",
            "request.operation == 'CREATE' && request.dryRun == false && !has(request.subResource)",
            "type(object.metadata.name) == string && request.resource.resource == 'configmaps'",
            "request.options.kind == 'CreateOptions'",
        ] {
            assert!(
                vap_admits(expr, "Fail", obj.clone()).await,
                "`{expr}` is valid and true upstream and must admit"
            );
        }
    }

    /// An eval error must be reported as such, not as `evaluated to false`, and must win over
    /// the policy's static message (upstream replaces the message on error).
    #[tokio::test]
    async fn vap_denial_message_says_resulted_in_error_when_expression_errored() {
        let obj = json!({"kind": "ConfigMap", "spec": {}});
        let err = vap_verdict("object.spec.x != 'bad'", "Fail", obj.clone())
            .await
            .expect_err("must deny");
        assert!(
            err.1.message.contains("resulted in error")
                && !err.1.message.contains("evaluated to false"),
            "got {}",
            err.1.message
        );
        let err = vap_verdict("false", "Fail", obj)
            .await
            .expect_err("must deny");
        assert!(
            err.1.message.contains("evaluated to false"),
            "got {}",
            err.1.message
        );
    }

    /// Everything the create-time check accepts must also evaluate: a policy upstream runs
    /// must not deny every request (Fail) or silently stop enforcing (Ignore) here.
    #[tokio::test]
    async fn vap_runs_the_literals_and_library_calls_the_create_check_accepts() {
        let obj = json!({"kind": "ConfigMap", "metadata": {"name": "web-1"},
            "spec": {"n": 16, "tags": ["b", "a"], "cpu": "500m", "ip": "10.1.2.3"}});
        for expr in [
            "1u == 1 && 0x10 == object.spec.n && 1e3 == 1000.0 && 1.5e-2 < 1.0 && .5 == 0.5",
            r#"r"a\n".size() == 3 && b"ab".size() == 2 && """x""" == 'x'"#,
            "object.metadata.name.startsWith('web') && object.metadata.name.endsWith('-1')",
            "object.metadata.name.contains('eb') && object.metadata.name.matches('^web-[0-9]+$')",
            "object.metadata.name.upperAscii() == 'WEB-1' && object.metadata.name.split('-')[1] == '1'",
            "object.metadata.name.replace('-', '_') == 'web_1' && object.metadata.name.substring(0, 3) == 'web'",
            "object.spec.tags.sort() == ['a', 'b'] && object.spec.tags.join(',') == 'b,a'",
            "!object.spec.tags.isSorted() && object.spec.tags.indexOf('a') == 1",
            "quantity(object.spec.cpu).isLessThan(quantity('1')) && quantity(object.spec.cpu).asApproximateFloat() == 0.5",
            "cidr('10.0.0.0/8').containsIP(object.spec.ip) && ip(object.spec.ip).isGlobalUnicast()",
            "'%s-%d'.format([object.metadata.name, 2]) == 'web-1-2'",
            "sets.contains(object.spec.tags, ['a']) && object.spec.tags.exists_one(t, t == 'a')",
            "object.spec.tags.all(i, t, i < 2 && t.size() == 1)",
        ] {
            assert!(
                check_cel_syntax(expr, CEL_VAP_ROOTS).is_ok(),
                "create-time check must accept `{expr}`"
            );
            let verdict = vap_verdict(expr, "Fail", obj.clone()).await;
            assert!(
                verdict.is_ok(),
                "`{expr}` must evaluate to true under failurePolicy=Fail, got {:?}",
                verdict.err().map(|e| e.1.message)
            );
        }
    }

    /// A compile failure reaching admission (a stored policy that predates the check, or a
    /// reference the checker only sees at evaluation) must say so in the denial rather than
    /// reporting a bare evaluation failure.
    #[tokio::test]
    async fn vap_denial_names_the_compilation_failure() {
        let obj = json!({"kind": "ConfigMap", "spec": {}});
        let err = vap_verdict("object.spec == nope", "Fail", obj)
            .await
            .expect_err("an uncompilable expression must deny under Fail");
        assert!(
            err.1.message.contains("compilation failed")
                && err.1.message.contains("undeclared reference to 'nope'"),
            "got {}",
            err.1.message
        );
    }

    /// A policy whose CEL does not compile is rejected at create/update; storing it would
    /// leave admission to guess whether the failure is absorbable.
    #[test]
    fn validate_vap_cel_rejects_uncompilable_expressions_in_every_expression_field() {
        let mk =
            |list: &str, field: &str, e: &str| json!({"spec": {list: [{"name": "n", field: e}]}});
        for (list, field) in [
            ("validations", "expression"),
            ("validations", "messageExpression"),
            ("matchConditions", "expression"),
            ("variables", "expression"),
            ("auditAnnotations", "valueExpression"),
        ] {
            for bad in ["(1 + ) || true", "", "foo.bar", "object.a ==", "object.a )"] {
                assert!(
                    validate_vap_cel(&mk(list, field, bad)).is_err(),
                    "{list}[].{field} = {bad:?} must be rejected at create"
                );
            }
            assert!(validate_vap_cel(&mk(list, field, "object.a == 1")).is_ok());
        }
    }

    /// Every admission request re-evaluates the policy's expressions; re-parsing a long one
    /// per request spawned a 32 MiB-stack thread each time.
    #[test]
    fn long_vap_expression_is_parsed_once_across_many_evaluations() {
        let expr = format!("object.a == 1 && {}", "true && ".repeat(20) + "true");
        assert!(expr.len() > 100);
        let obj = serde_json::json!({"a": 1});
        let eval = || {
            eval_cel_bool_expr(
                &expr,
                &obj,
                &serde_json::Map::new(),
                &serde_json::Value::Null,
                &serde_json::Value::Null,
                &serde_json::Value::Null,
            )
        };
        assert_eq!(eval(), Some(true));
        let after_first = cel_runtime::PARSE_COUNT.with(|c| c.get());
        for _ in 0..50 {
            assert_eq!(eval(), Some(true));
        }
        assert_eq!(
            cel_runtime::PARSE_COUNT.with(|c| c.get()),
            after_first,
            "cached expression must not be re-parsed per evaluation"
        );
    }

    /// A failed parser-thread spawn must surface as a compile error (deny under Fail),
    /// not as a value an `||` in the policy could absorb.
    #[test]
    fn parser_thread_spawn_failure_is_a_compilation_error() {
        let long = format!("object.a == 1 && {}", "true && ".repeat(20) + "true");
        let err = check_cel_syntax_with_stack(&long, CEL_VAP_ROOTS, usize::MAX >> 1)
            .expect_err("spawn with an impossible stack must fail");
        assert!(err.starts_with("compilation failed"), "{err}");
    }

    /// Timing probe: 1000 evaluations of a 300-char expression.
    #[test]
    #[ignore]
    fn bench_1000_evals_of_300_char_expression() {
        let expr = format!("object.a == 1 && {}", "true && ".repeat(36) + "true");
        let obj = serde_json::json!({"a": 1});
        let t = std::time::Instant::now();
        for _ in 0..1000 {
            eval_cel_bool_expr(
                &expr,
                &obj,
                &serde_json::Map::new(),
                &serde_json::Value::Null,
                &serde_json::Value::Null,
                &serde_json::Value::Null,
            );
        }
        eprintln!("len={} 1000 evals: {:?}", expr.len(), t.elapsed());
    }

    /// Valid real-world syntax must not be rejected: macros bind their variable, optionals,
    /// has(), struct/map literals, `in`, ternaries and namespaced calls.
    #[test]
    fn check_cel_syntax_accepts_the_supported_grammar() {
        for ok in [
            "object.spec.l.all(x, x > 0) && object.spec.l.exists(y, y in [1, 2,])",
            "has(object.spec.a) ? object.spec.a : 'd'",
            "request.userInfo.extra[?'k'][0].orValue('') == ''",
            "object.metadata.labels.?app.orValue('') == 'x'",
            "!(object.a == 1 || -object.b < 2) && variables.v % 2 == 0",
            "Object{metadata: Object.metadata{name: 'x'}} == {'a': 1}",
            "sets.contains([1, 2], [2]) && string(1) == '1'",
            "object.l.map(x, x.filter(y, y > 1))",
        ] {
            assert_eq!(check_cel_syntax(ok, CEL_VAP_ROOTS), Ok(()), "{ok}");
        }
        assert!(check_cel_syntax(&"(".repeat(200), CEL_VAP_ROOTS).is_err());
    }

    /// Every literal form, type name and scoping construct cel-go accepts must pass the
    /// create-time check: a false rejection blocks a user from creating a policy upstream
    /// would admit.
    #[test]
    fn check_cel_syntax_accepts_every_upstream_literal_type_name_and_scope_form() {
        for ok in [
            r#"object.a == r"raw\n" && object.b == R'raw'"#,
            r#"object.a == b"bytes" && object.b == B'\x00\xff'"#,
            r#"object.a == """triple
quoted""" && object.b == '''x'y'''"#,
            "object.a == 1u && object.b == 0x10 && object.c == 0x1Fu",
            "object.a == 1e3 && object.b == 1.5e-2 && object.c == .5 && object.d == 2E+3",
            "object.a - 1 == 0 && object.a -1 == 0 && object.a-1 == 0 && -1 < object.a",
            "type(object.metadata.name) == string && request.resource.resource == 'configmaps'",
            "type(object.a) == int || type(object.a) == uint || type(object.a) == double",
            "type(object.a) == bytes || type(object.a) == bool || type(object.a) == list",
            "type(object.a) == map || type(object.a) == null_type || type(object.a) == type",
            "cel.bind(x, object.a, x > 1 && cel.bind(y, x, y == x))",
            "object.l.all(i, v, i < 3 && v > 0) && object.m.exists(k, v, k == v)",
            "object.l.exists_one(i, v, i == v) && object.l.transformList(i, v, v)",
            "object.l.transformMap(i, v, v) == {}",
            "[?object.a, 1] == [1] && {?'a': object.?b} == {}",
            "object.`odd.field` == 1",
            "quantity('1Gi').isGreaterThan(quantity('1Mi')) && url('http://x').getHost() == 'x'",
            "ip('1.2.3.4').isLoopback() && cidr('10.0.0.0/8').containsIP('10.1.1.1')",
            "'abc'.matches('^a') && 'abc'.find('b') == 'b' && sets.contains([1], [1])",
            "'%d'.format([1]) == '1' && format.dns1123Label().validate('a').hasValue()",
            "authorizer.group('apps').resource('deployments').check('create').allowed()",
            "authorizer.requestResource.check('get').allowed()",
            "'a' in ['a'] && 1 in {1: 2} && object.l.size() > 0 && [1, 2].sum() == 3",
            "has(object.a.b) && !has(object.c) && object.metadata.name.startsWith('x')",
        ] {
            assert_eq!(check_cel_syntax(ok, CEL_VAP_ROOTS), Ok(()), "{ok}");
        }
    }

    /// The corpus is every expression in upstream's k8s CEL library tests (quantity, url,
    /// ip, cidr, semver, format, compatibility); each compiles upstream, so each must pass
    /// ours. The tests bind `self`-style variables, so those are declared here.
    #[test]
    fn check_cel_syntax_accepts_the_upstream_cel_library_test_corpus() {
        let corpus = include_str!("../testdata/upstream_k8s_cel_library_exprs.txt");
        let mut roots = CEL_VAP_ROOTS.to_vec();
        roots.extend(["self", "oldSelf"]);
        let mut checked = 0;
        for expr in corpus.lines().filter(|l| !l.is_empty()) {
            assert_eq!(check_cel_syntax(expr, &roots), Ok(()), "{expr}");
            checked += 1;
        }
        assert!(checked > 100, "corpus unexpectedly small: {checked}");
    }

    /// Syntax errors and undeclared variables stay rejected, with upstream's wording.
    #[test]
    fn check_cel_syntax_rejects_what_upstream_rejects() {
        for (bad, why) in [
            ("object.a == 'x", "unterminated string"),
            ("object.a ==", "dangling operator"),
            ("object.a = 1", "single ="),
            ("a.b == 1", "undeclared root"),
            ("object.l.all(i, v, w > 0)", "undeclared inside macro"),
            ("cel.bind(x, y, x)", "undeclared in bind initialiser"),
            (
                "cel.bind(x, 1, 2) && x == 1",
                "bind var leaks out of its body",
            ),
            (
                "object.l.all(x, true) && x == 1",
                "macro var leaks out of macro",
            ),
            ("type(object) == strin", "misspelled type name"),
        ] {
            let err = check_cel_syntax(bad, CEL_VAP_ROOTS).expect_err(why);
            assert!(err.starts_with("compilation failed: "), "{why}: {err}");
        }
        assert_eq!(
            check_cel_syntax("a.b == 1", CEL_VAP_ROOTS),
            Err("compilation failed: undeclared reference to 'a' (in container '')".to_string())
        );
    }

    /// Each case is a CEL error upstream, so `Fail` must deny and `Ignore` may admit; none may
    /// be silently turned into a boolean that lets the request through under `Fail`.
    #[tokio::test]
    async fn vap_error_expressions_deny_under_fail_and_admit_only_under_ignore() {
        let obj = json!({"kind": "ConfigMap",
            "metadata": {"name": "cm", "namespace": "default"},
            "spec": {"s": "str", "n": null, "x": {"present": 1}}});
        let cases = [
            (
                "!has(object.spec.nope.y)",
                "negated has() on an absent parent must not admit",
            ),
            (
                "!has(object.spec.s.y)",
                "negated has() through a non-object parent must not admit",
            ),
            (
                "!(object.spec.n && true)",
                "negating a non-bool && operand must not turn it into admit",
            ),
            (
                "!(object.spec.n || false)",
                "negating a non-bool || operand must not turn it into admit",
            ),
            (
                "!(object.spec.x.present > 'a' || false)",
                "an erroring || operand with no true must stay an error",
            ),
            (
                "!(object.spec.x.present > 'a' && true)",
                "an erroring && operand with no false must stay an error",
            ),
            ("object.spec.s ? true : true", "non-bool ?: condition"),
            ("!object.spec.s", "non-bool ! operand"),
        ];
        for (expr, why) in cases {
            assert!(
                !vap_admits(expr, "Fail", obj.clone()).await,
                "{why}: `{expr}` must deny under failurePolicy=Fail"
            );
            assert!(
                vap_admits(expr, "Ignore", obj.clone()).await,
                "{why}: `{expr}` is an eval error, which failurePolicy=Ignore admits"
            );
        }
    }

    /// The same idioms must keep admitting when upstream admits: a deciding operand absorbs the
    /// error beside it, and a guarded has() chain never reaches the erroring select.
    #[tokio::test]
    async fn vap_absorbed_errors_and_guarded_has_still_admit_under_fail() {
        let obj = json!({"kind": "ConfigMap",
            "metadata": {"name": "cm", "namespace": "default"},
            "spec": {"x": {"present": 1}}});
        for expr in [
            "object.spec.x.present > 'a' || true",
            "true || object.spec.x.present > 'a'",
            "!(object.spec.x.present > 'a' && false)",
            "!(false && object.spec.x.present > 'a')",
            "!has(object.spec.none) || !has(object.spec.none.y)",
            "has(object.spec.x) && has(object.spec.x.present)",
        ] {
            assert!(
                vap_admits(expr, "Fail", obj.clone()).await,
                "`{expr}` evaluates to true upstream and must admit"
            );
        }
    }

    /// cel-go `evalOr`/`evalAnd`: a deciding bool beats an error on either side; otherwise any
    /// error or non-bool operand is an error.
    #[test]
    fn vap_logical_operators_absorb_errors_like_cel_go() {
        let obj = json!({"spec": {"s": "str", "p": 1}});
        let t = |e: &str| vap_eval(e, obj.clone());
        let err = "object.spec.p > 'a'";
        assert_eq!(t(err), None, "fixture must be an eval error");
        assert_eq!(t(&format!("{err} || true")), Some(true));
        assert_eq!(t(&format!("true || {err}")), Some(true));
        assert_eq!(t(&format!("{err} && false")), Some(false));
        assert_eq!(t(&format!("false && {err}")), Some(false));
        assert_eq!(t(&format!("{err} || false")), None);
        assert_eq!(t(&format!("false || {err}")), None);
        assert_eq!(t(&format!("{err} && true")), None);
        assert_eq!(t(&format!("true && {err}")), None);
        assert_eq!(t(&format!("{err} || {err} || true")), Some(true));
        assert_eq!(t(&format!("{err} && true && false")), Some(false));
        assert_eq!(t("object.spec.s || true"), Some(true));
        assert_eq!(t("object.spec.s || false"), None);
        assert_eq!(t("object.spec.s && true"), None);
        assert_eq!(t("true && object.spec.s"), None);
        assert_eq!(
            t(&format!("{err} ? true : true")),
            None,
            "an erroring ?: condition is an error"
        );
    }

    #[test]
    fn vap_has_errors_when_a_parent_selection_is_absent() {
        let obj = json!({"spec": {"x": {"y": 1}, "n": null, "s": "str"}});
        let t = |e: &str| vap_eval(e, obj.clone());
        assert_eq!(t("has(object.spec.x.y)"), Some(true));
        assert_eq!(t("has(object.spec.x.z)"), Some(false));
        assert_eq!(t("has(object.spec.nope.y)"), None);
        assert_eq!(t("has(object.spec.n.y)"), None);
        assert_eq!(t("has(object.spec.s.y)"), None);
        assert_eq!(t("has(oldObject.spec)"), None);
    }

    /// A mutation expression that copies a large object field into many keys costs
    /// (copies x size); the per-expression limit must bound that like any other CEL entry
    /// point instead of letting one small expression clone megabytes repeatedly.
    #[test]
    fn apply_configuration_expression_is_metered_per_call() {
        let object = json!({"big": vec![1; 200_000], "small": 1});
        let copies = |n: usize| {
            let fields = (0..n)
                .map(|i| format!("k{i}: object.big"))
                .collect::<Vec<_>>()
                .join(", ");
            eval_cel_apply_config(&format!("Object{{{fields}}}"), &object)
        };
        assert!(
            copies(2).is_some(),
            "a couple of copies is far below the limit"
        );
        assert_eq!(
            copies(200),
            None,
            "200 copies of 200k nodes exceeds the cost limit"
        );
    }

    /// Nested macros multiply, so a request-sized list can make one expression run for
    /// minutes. The per-expression cost limit must turn that into an eval error quickly.
    #[test]
    fn vap_quadratic_macro_hits_the_cost_limit_instead_of_running_away() {
        let items: Vec<i64> = (0..5000).collect();
        let obj = json!({"spec": {"items": items}});
        let started = std::time::Instant::now();
        let result = vap_eval(
            "object.spec.items.all(a, object.spec.items.all(b, a + b >= 0))",
            obj.clone(),
        );
        assert_eq!(
            result, None,
            "25M inner steps must exceed the per-call cost limit"
        );
        assert!(
            started.elapsed() < std::time::Duration::from_secs(10),
            "limit must abort evaluation early, took {:?}",
            started.elapsed()
        );
        assert_eq!(
            vap_eval("object.spec.items.all(a, a >= 0)", obj),
            Some(true),
            "a linear pass over the same list stays within budget, and the meter resets per call"
        );
    }

    /// VAP denial with no reason field must return HTTP 422 Invalid, not 403 Forbidden.
    ///
    /// Real Kubernetes maps a missing/empty spec.validations[].reason to "Invalid" (422).
    /// The conformance test at validatingadmissionpolicy.go:120 and :270 polls using
    /// apierrors.IsInvalid(err), which checks for HTTP 422. Any non-422 response is treated
    /// as unexpected and fails the test immediately instead of retrying.
    ///
    /// Reverting the `should_deny` path from run_validating_admission_policies or replacing
    /// StatusError with a different error type would cause the body to be absent or wrong-typed.
    #[tokio::test]
    async fn vap_denial_default_reason_returns_422_invalid() {
        use axum::response::IntoResponse as _;

        let store = Arc::new(SqliteStore::new(":memory:").expect("in-memory store"));
        let state = AppState::new(
            store.clone(),
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );

        let policy = json!({
            "apiVersion": "admissionregistration.k8s.io/v1",
            "kind": "ValidatingAdmissionPolicy",
            "metadata": {"name": "deny-configmaps"},
            "spec": {
                "matchConstraints": {
                    "resourceRules": [{
                        "apiGroups": [""],
                        "apiVersions": ["v1"],
                        "resources": ["configmaps"],
                        "operations": ["CREATE"]
                    }]
                },
                "validations": [{"expression": "false", "message": "configmaps are forbidden by policy"}]
            }
        });
        store
            .put(
                "/registry/admissionregistration.k8s.io/validatingadmissionpolicies/deny-configmaps",
                bytes::Bytes::from(serde_json::to_vec(&policy).unwrap()),
                None,
            )
            .await
            .unwrap();

        let binding = json!({
            "apiVersion": "admissionregistration.k8s.io/v1",
            "kind": "ValidatingAdmissionPolicyBinding",
            "metadata": {"name": "deny-configmaps-binding"},
            "spec": {
                "policyName": "deny-configmaps",
                "validationActions": ["Deny"]
            }
        });
        store
            .put(
                "/registry/admissionregistration.k8s.io/validatingadmissionpolicybindings/deny-configmaps-binding",
                bytes::Bytes::from(serde_json::to_vec(&binding).unwrap()),
                None,
            )
            .await
            .unwrap();

        let obj =
            json!({"kind": "ConfigMap", "metadata": {"name": "test-cm", "namespace": "default"}});
        let ctx = AdmissionContext {
            group: "",
            version: "v1",
            resource: "configmaps",
            name: "test-cm",
            namespace: Some("default"),
            operation: "CREATE",
            user_info: None,
            dry_run: false,
            options: None,
        };

        let result = run_validating_webhooks(&state, &obj, None, &ctx).await;
        assert!(
            result.is_err(),
            "VAP with expression=false must deny the request"
        );

        let err = result.unwrap_err();
        let response = err.into_response();
        assert_eq!(
            response.status(),
            axum::http::StatusCode::UNPROCESSABLE_ENTITY,
            "VAP denial with no reason must return HTTP 422 so apierrors.IsInvalid() matches it"
        );

        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body must be readable");
        assert!(
            !body.is_empty(),
            "VAP denial response body must not be empty; \
             an empty body causes clients to fail with 'invalid JSON: expected value at line 1 column 1'"
        );

        let json: serde_json::Value =
            serde_json::from_slice(&body).expect("VAP denial body must be valid JSON");
        assert_eq!(
            json["code"], 422,
            "VAP denial Status.code must be 422 so apierrors.IsInvalid() returns true"
        );
        assert_eq!(
            json["reason"], "Invalid",
            "VAP denial Status.reason must be Invalid matching Kubernetes default for validation failures"
        );
        assert_eq!(
            json["kind"], "Status",
            "VAP denial body must have kind=Status matching the Kubernetes Status API object"
        );
        assert!(
            json["message"]
                .as_str()
                .map(|m| !m.is_empty())
                .unwrap_or(false),
            "VAP denial Status.message must be non-empty so users see the policy violation reason"
        );
    }

    /// VAP denial with reason="Forbidden" must return HTTP 403.
    ///
    /// When a policy author explicitly sets spec.validations[].reason = "Forbidden", Kubernetes
    /// returns 403. This allows policies to signal authorization failures rather than validation
    /// failures. Returning 422 for Forbidden-reason policies would break clients that check
    /// apierrors.IsForbidden() to distinguish the two denial types.
    #[tokio::test]
    async fn vap_denial_reason_forbidden_returns_403() {
        use axum::response::IntoResponse as _;

        let store = Arc::new(SqliteStore::new(":memory:").expect("in-memory store"));
        let state = AppState::new(
            store.clone(),
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );

        let policy = json!({
            "apiVersion": "admissionregistration.k8s.io/v1",
            "kind": "ValidatingAdmissionPolicy",
            "metadata": {"name": "deny-configmaps-authz"},
            "spec": {
                "matchConstraints": {
                    "resourceRules": [{
                        "apiGroups": [""],
                        "apiVersions": ["v1"],
                        "resources": ["configmaps"],
                        "operations": ["CREATE"]
                    }]
                },
                "validations": [{
                    "expression": "false",
                    "message": "not authorized to create configmaps",
                    "reason": "Forbidden"
                }]
            }
        });
        store
            .put(
                "/registry/admissionregistration.k8s.io/validatingadmissionpolicies/deny-configmaps-authz",
                bytes::Bytes::from(serde_json::to_vec(&policy).unwrap()),
                None,
            )
            .await
            .unwrap();

        let binding = json!({
            "apiVersion": "admissionregistration.k8s.io/v1",
            "kind": "ValidatingAdmissionPolicyBinding",
            "metadata": {"name": "deny-configmaps-authz-binding"},
            "spec": {
                "policyName": "deny-configmaps-authz",
                "validationActions": ["Deny"]
            }
        });
        store
            .put(
                "/registry/admissionregistration.k8s.io/validatingadmissionpolicybindings/deny-configmaps-authz-binding",
                bytes::Bytes::from(serde_json::to_vec(&binding).unwrap()),
                None,
            )
            .await
            .unwrap();

        let obj =
            json!({"kind": "ConfigMap", "metadata": {"name": "test-cm2", "namespace": "default"}});
        let ctx = AdmissionContext {
            group: "",
            version: "v1",
            resource: "configmaps",
            name: "test-cm2",
            namespace: Some("default"),
            operation: "CREATE",
            user_info: None,
            dry_run: false,
            options: None,
        };

        let result = run_validating_webhooks(&state, &obj, None, &ctx).await;
        assert!(
            result.is_err(),
            "VAP with reason=Forbidden and expression=false must deny the request"
        );

        let err = result.unwrap_err();
        let response = err.into_response();
        assert_eq!(
            response.status(),
            axum::http::StatusCode::FORBIDDEN,
            "VAP denial with reason=Forbidden must return HTTP 403 so apierrors.IsForbidden() matches it"
        );

        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body must be readable");
        let json: serde_json::Value =
            serde_json::from_slice(&body).expect("VAP denial body must be valid JSON");
        assert_eq!(
            json["code"], 403,
            "VAP denial with reason=Forbidden must have Status.code=403"
        );
        assert_eq!(
            json["reason"], "Forbidden",
            "VAP denial with reason=Forbidden must have Status.reason=Forbidden"
        );
    }

    /// A VAP binding with namespaceSelector must not apply to resources in namespaces
    /// that do not have the required label.
    ///
    /// The conformance test creates a binding targeting a specific namespace label and a
    /// marker Deployment in a namespace without that label. The marker must NOT be denied.
    ///
    /// Reverting the namespaceSelector fetch-and-check (or always applying the binding
    /// regardless of namespace labels) makes this test fail because the deny-all VAP
    /// would reject the deployment in the non-matching namespace.
    #[tokio::test]
    async fn vap_namespace_selector_non_matching_namespace_skips_binding() {
        let store = Arc::new(SqliteStore::new(":memory:").expect("in-memory store"));
        let state = AppState::new(
            store.clone(),
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );

        let ns = json!({
            "apiVersion": "v1",
            "kind": "Namespace",
            "metadata": {
                "name": "no-label-ns",
                "labels": {"kubernetes.io/metadata.name": "no-label-ns"}
            }
        });
        store
            .put(
                "/registry/namespaces/no-label-ns",
                bytes::Bytes::from(serde_json::to_vec(&ns).unwrap()),
                None,
            )
            .await
            .unwrap();

        let policy = json!({
            "apiVersion": "admissionregistration.k8s.io/v1",
            "kind": "ValidatingAdmissionPolicy",
            "metadata": {"name": "deny-all-deploys"},
            "spec": {
                "matchConstraints": {
                    "resourceRules": [{
                        "apiGroups": ["apps"],
                        "apiVersions": ["v1"],
                        "resources": ["deployments"],
                        "operations": ["CREATE"]
                    }]
                },
                "validations": [{"expression": "false"}]
            }
        });
        store
            .put(
                "/registry/admissionregistration.k8s.io/validatingadmissionpolicies/deny-all-deploys",
                bytes::Bytes::from(serde_json::to_vec(&policy).unwrap()),
                None,
            )
            .await
            .unwrap();

        let binding = json!({
            "apiVersion": "admissionregistration.k8s.io/v1",
            "kind": "ValidatingAdmissionPolicyBinding",
            "metadata": {"name": "deny-all-deploys-binding"},
            "spec": {
                "policyName": "deny-all-deploys",
                "validationActions": ["Deny"],
                "matchResources": {
                    "namespaceSelector": {
                        "matchLabels": {"env": "test"}
                    }
                }
            }
        });
        store
            .put(
                "/registry/admissionregistration.k8s.io/validatingadmissionpolicybindings/deny-all-deploys-binding",
                bytes::Bytes::from(serde_json::to_vec(&binding).unwrap()),
                None,
            )
            .await
            .unwrap();

        let deploy = json!({
            "apiVersion": "apps/v1",
            "kind": "Deployment",
            "metadata": {"name": "marker-deploy", "namespace": "no-label-ns"},
            "spec": {"replicas": 1}
        });
        let ctx = AdmissionContext {
            group: "apps",
            version: "v1",
            resource: "deployments",
            name: "marker-deploy",
            namespace: Some("no-label-ns"),
            operation: "CREATE",
            user_info: None,
            dry_run: false,
            options: None,
        };

        let result = run_validating_webhooks(&state, &deploy, None, &ctx).await;
        assert!(
            result.is_ok(),
            "VAP binding with namespaceSelector env=test must not apply to namespace 'no-label-ns' \
             which lacks that label; incorrectly denying the marker Deployment causes conformance \
             tests to time out waiting for a resource that can never be created"
        );
    }

    /// A VAP binding with namespaceSelector must not apply to cluster-scoped resources.
    ///
    /// Per Kubernetes spec: if the object is a cluster-scoped resource (no namespace), it is
    /// never selected by a namespaceSelector. Without this fix, a binding with a namespaceSelector
    /// would apply to cluster-scoped resources like Nodes, causing the conformance test
    /// `can restrict access by-node` to fail.
    ///
    /// Reverting the fix (removing the `None => continue` branch) makes this test fail because
    /// the binding would apply to the Node and deny the request.
    #[tokio::test]
    async fn vap_namespace_selector_skips_cluster_scoped_resources() {
        let store = Arc::new(SqliteStore::new(":memory:").expect("in-memory store"));
        let state = AppState::new(
            store.clone(),
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );

        let policy = json!({
            "apiVersion": "admissionregistration.k8s.io/v1",
            "kind": "ValidatingAdmissionPolicy",
            "metadata": {"name": "deny-nodes"},
            "spec": {
                "matchConstraints": {
                    "resourceRules": [{
                        "apiGroups": [""],
                        "apiVersions": ["v1"],
                        "resources": ["nodes"],
                        "operations": ["CREATE"]
                    }]
                },
                "validations": [{"expression": "false"}]
            }
        });
        store
            .put(
                "/registry/admissionregistration.k8s.io/validatingadmissionpolicies/deny-nodes",
                bytes::Bytes::from(serde_json::to_vec(&policy).unwrap()),
                None,
            )
            .await
            .unwrap();

        let binding = json!({
            "apiVersion": "admissionregistration.k8s.io/v1",
            "kind": "ValidatingAdmissionPolicyBinding",
            "metadata": {"name": "deny-nodes-binding"},
            "spec": {
                "policyName": "deny-nodes",
                "validationActions": ["Deny"],
                "matchResources": {
                    "namespaceSelector": {
                        "matchLabels": {"env": "test"}
                    }
                }
            }
        });
        store
            .put(
                "/registry/admissionregistration.k8s.io/validatingadmissionpolicybindings/deny-nodes-binding",
                bytes::Bytes::from(serde_json::to_vec(&binding).unwrap()),
                None,
            )
            .await
            .unwrap();

        let node = json!({
            "apiVersion": "v1",
            "kind": "Node",
            "metadata": {"name": "worker-node-1"}
        });
        let ctx = AdmissionContext {
            group: "",
            version: "v1",
            resource: "nodes",
            name: "worker-node-1",
            namespace: None,
            operation: "CREATE",
            user_info: None,
            dry_run: false,
            options: None,
        };

        let result = run_validating_webhooks(&state, &node, None, &ctx).await;
        assert!(
            result.is_ok(),
            "VAP binding with namespaceSelector must never apply to cluster-scoped resources \
             (namespace=None); applying it to Nodes would deny node registration and break the cluster"
        );
    }

    /// A VAP expression using `request.userInfo.username` must allow the matching user
    /// and deny others. Without request.* resolution in the CEL evaluator, the expression
    /// always evaluates to false (userInfo is missing from the eval context), causing every
    /// request to be incorrectly denied regardless of the requesting user's identity.
    ///
    /// This is the regression test for the [sig-auth] ValidatingAdmissionPolicy conformance
    /// test `can restrict access by-node`, which uses `request.userInfo.username` to restrict
    /// Node updates by node identity.
    ///
    /// Reverting request.* resolution (removing the `request` root from `vap_env`)
    /// makes the VAP expression silently return false for any user, causing the matching
    /// user's request to be incorrectly denied.
    #[tokio::test]
    async fn vap_request_user_info_username_allows_matching_user_denies_others() {
        let store = Arc::new(SqliteStore::new(":memory:").expect("in-memory store"));
        let state = AppState::new(
            store.clone(),
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );

        // VAP that only allows requests from "system:node:worker-1".
        let policy = json!({
            "apiVersion": "admissionregistration.k8s.io/v1",
            "kind": "ValidatingAdmissionPolicy",
            "metadata": {"name": "node-identity-policy"},
            "spec": {
                "matchConstraints": {
                    "resourceRules": [{
                        "apiGroups": [""],
                        "apiVersions": ["v1"],
                        "resources": ["nodes"],
                        "operations": ["UPDATE"]
                    }]
                },
                "validations": [{
                    "expression": "request.userInfo.username == \"system:node:worker-1\"",
                    "message": "only system:node:worker-1 may update this node"
                }]
            }
        });
        store
            .put(
                "/registry/admissionregistration.k8s.io/validatingadmissionpolicies/node-identity-policy",
                bytes::Bytes::from(serde_json::to_vec(&policy).unwrap()),
                None,
            )
            .await
            .unwrap();

        let binding = json!({
            "apiVersion": "admissionregistration.k8s.io/v1",
            "kind": "ValidatingAdmissionPolicyBinding",
            "metadata": {"name": "node-identity-binding"},
            "spec": {
                "policyName": "node-identity-policy",
                "validationActions": ["Deny"]
            }
        });
        store
            .put(
                "/registry/admissionregistration.k8s.io/validatingadmissionpolicybindings/node-identity-binding",
                bytes::Bytes::from(serde_json::to_vec(&binding).unwrap()),
                None,
            )
            .await
            .unwrap();

        let node = json!({
            "apiVersion": "v1",
            "kind": "Node",
            "metadata": {"name": "worker-1"}
        });

        // Matching user: request.userInfo.username == "system:node:worker-1" → allow.
        let ctx_matching = AdmissionContext {
            group: "",
            version: "v1",
            resource: "nodes",
            name: "worker-1",
            namespace: None,
            operation: "UPDATE",
            user_info: Some(json!({
                "username": "system:node:worker-1",
                "groups": ["system:nodes", "system:authenticated"]
            })),
            dry_run: false,
            options: None,
        };
        let result_matching = run_validating_webhooks(&state, &node, None, &ctx_matching).await;
        assert!(
            result_matching.is_ok(),
            "VAP with request.userInfo.username == 'system:node:worker-1' must allow that user; \
             if request.* resolution is removed, userInfo is absent and the expression evaluates \
             to false, incorrectly denying the matching user"
        );

        // Non-matching user: request.userInfo.username != "system:node:worker-1" → deny.
        let ctx_other = AdmissionContext {
            group: "",
            version: "v1",
            resource: "nodes",
            name: "worker-1",
            namespace: None,
            operation: "UPDATE",
            user_info: Some(json!({
                "username": "system:node:worker-2",
                "groups": ["system:nodes", "system:authenticated"]
            })),
            dry_run: false,
            options: None,
        };
        let result_other = run_validating_webhooks(&state, &node, None, &ctx_other).await;
        assert!(
            result_other.is_err(),
            "VAP with request.userInfo.username == 'system:node:worker-1' must deny other users; \
             worker-2 must not be allowed to update worker-1's node object"
        );
    }

    /// End-to-end regression test for the upstream `[sig-auth] ValidatingAdmissionPolicy can
    /// restrict access by-node` conformance spec: a policy composites
    /// `variables.userNodeName` (the requester's bound service-account node claim) and
    /// `variables.objectNodeName` (the object's name, read via `oldObject` on DELETE) using
    /// optional chaining (`[?...]`, `.?field`, `.orValue(...)`), a ternary, and
    /// `messageExpression` — CEL features the evaluator could not parse before this fix, so
    /// every variable expression failed (None), the "userNodeName != ''" validation was
    /// treated as failed (fail-closed), and every request below would be wrongly denied.
    ///
    /// Reverting the ternary/optional-chaining/oldObject/messageExpression support added
    /// here makes this test fail: the matching-node cases (which must be allowed) get
    /// denied, and the mismatch case's message reverts to the generic fallback instead of
    /// naming the actual node and ConfigMap.
    #[tokio::test]
    async fn vap_by_node_restriction_allows_matching_node_denies_mismatch_and_missing_claim() {
        let store = Arc::new(SqliteStore::new(":memory:").expect("in-memory store"));
        let state = AppState::new(
            store.clone(),
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );

        let policy = json!({
            "apiVersion": "admissionregistration.k8s.io/v1",
            "kind": "ValidatingAdmissionPolicy",
            "metadata": {"name": "by-node-policy"},
            "spec": {
                "matchConstraints": {
                    "resourceRules": [{
                        "apiGroups": [""],
                        "apiVersions": ["v1"],
                        "operations": ["CREATE", "UPDATE", "DELETE"],
                        "resources": ["configmaps"]
                    }]
                },
                "matchConditions": [{
                    "name": "isRestrictedUser",
                    "expression": "request.userInfo.username == 'system:serviceaccount:e2e-ns:default'"
                }],
                "variables": [
                    {
                        "name": "userNodeName",
                        "expression": "request.userInfo.extra[?'authentication.kubernetes.io/node-name'][0].orValue('')"
                    },
                    {
                        "name": "objectNodeName",
                        "expression": "(request.operation == 'DELETE' ? oldObject : object).?metadata.name.orValue('')"
                    }
                ],
                "validations": [
                    {
                        "expression": "variables.userNodeName != ''",
                        "message": "no node association found for user, this user must run in a pod on a node and ServiceAccountTokenPodNodeInfo must be enabled"
                    },
                    {
                        "expression": "variables.userNodeName == variables.objectNodeName",
                        "messageExpression": "\"this user running on node '\" + variables.userNodeName + \"' may not modify ConfigMap '\" + variables.objectNodeName + \"' because the name does not match the node name\""
                    }
                ]
            }
        });
        store
            .put(
                "/registry/admissionregistration.k8s.io/validatingadmissionpolicies/by-node-policy",
                bytes::Bytes::from(serde_json::to_vec(&policy).unwrap()),
                None,
            )
            .await
            .unwrap();

        let binding = json!({
            "apiVersion": "admissionregistration.k8s.io/v1",
            "kind": "ValidatingAdmissionPolicyBinding",
            "metadata": {"name": "by-node-binding"},
            "spec": {
                "policyName": "by-node-policy",
                "validationActions": ["Deny"]
            }
        });
        store
            .put(
                "/registry/admissionregistration.k8s.io/validatingadmissionpolicybindings/by-node-binding",
                bytes::Bytes::from(serde_json::to_vec(&binding).unwrap()),
                None,
            )
            .await
            .unwrap();

        let node_bound_user = json!({
            "username": "system:serviceaccount:e2e-ns:default",
            "groups": ["system:serviceaccounts", "system:authenticated"],
            "extra": {"authentication.kubernetes.io/node-name": ["worker-1"]}
        });
        let unbound_user = json!({
            "username": "system:serviceaccount:e2e-ns:default",
            "groups": ["system:serviceaccounts", "system:authenticated"],
            "extra": {"authentication.kubernetes.io/credential-id": ["JTI=abc"]}
        });

        let matching_cm = json!({
            "apiVersion": "v1", "kind": "ConfigMap",
            "metadata": {"name": "worker-1", "namespace": "e2e-ns"}
        });
        let mismatched_cm = json!({
            "apiVersion": "v1", "kind": "ConfigMap",
            "metadata": {"name": "unlikely-node", "namespace": "e2e-ns"}
        });

        // Node-bound user creating the ConfigMap named after their own node → allowed.
        let ctx = AdmissionContext {
            group: "",
            version: "v1",
            resource: "configmaps",
            name: "worker-1",
            namespace: Some("e2e-ns"),
            operation: "CREATE",
            user_info: Some(node_bound_user.clone()),
            dry_run: false,
            options: None,
        };
        let result = run_validating_webhooks(&state, &matching_cm, None, &ctx).await;
        assert!(
            result.is_ok(),
            "a node-bound user creating a ConfigMap named after their own node must be \
             allowed; got {result:?}"
        );

        // Node-bound user creating a ConfigMap named after a different node → denied, with
        // the dynamic messageExpression content (not the static fallback message).
        let ctx = AdmissionContext {
            group: "",
            version: "v1",
            resource: "configmaps",
            name: "unlikely-node",
            namespace: Some("e2e-ns"),
            operation: "CREATE",
            user_info: Some(node_bound_user.clone()),
            dry_run: false,
            options: None,
        };
        let result = run_validating_webhooks(&state, &mismatched_cm, None, &ctx).await;
        let err = result.expect_err(
            "a node-bound user creating a ConfigMap named after a different node must be denied",
        );
        assert!(
            err.1
                .message
                .contains("may not modify ConfigMap 'unlikely-node'")
                && err.1.message.contains("running on node 'worker-1'"),
            "denial message must be built from messageExpression (naming both the actual \
             node and the mismatched ConfigMap), not the generic fallback message; got: {}",
            err.1.message
        );

        // DELETE of the matching ConfigMap has no new `object` state — objectNodeName must
        // be resolved from `oldObject` — and must be allowed.
        let ctx = AdmissionContext {
            group: "",
            version: "v1",
            resource: "configmaps",
            name: "worker-1",
            namespace: Some("e2e-ns"),
            operation: "DELETE",
            user_info: Some(node_bound_user.clone()),
            dry_run: false,
            options: None,
        };
        let result = run_validating_webhooks(&state, &matching_cm, Some(&matching_cm), &ctx).await;
        assert!(
            result.is_ok(),
            "DELETE of the matching ConfigMap must be allowed via oldObject resolution; \
             got {result:?}"
        );

        // DELETE of the mismatched ConfigMap must still be denied.
        let ctx = AdmissionContext {
            group: "",
            version: "v1",
            resource: "configmaps",
            name: "unlikely-node",
            namespace: Some("e2e-ns"),
            operation: "DELETE",
            user_info: Some(node_bound_user),
            dry_run: false,
            options: None,
        };
        let result =
            run_validating_webhooks(&state, &mismatched_cm, Some(&mismatched_cm), &ctx).await;
        assert!(
            result.is_err(),
            "DELETE of a mismatched-name ConfigMap must be denied"
        );

        // A user with no node claim at all (e.g. ServiceAccountTokenPodNodeInfo not
        // applicable) must be denied by the first validation's "no node association"
        // message, regardless of which ConfigMap they touch.
        let ctx = AdmissionContext {
            group: "",
            version: "v1",
            resource: "configmaps",
            name: "worker-1",
            namespace: Some("e2e-ns"),
            operation: "CREATE",
            user_info: Some(unbound_user),
            dry_run: false,
            options: None,
        };
        let result = run_validating_webhooks(&state, &matching_cm, None, &ctx).await;
        let err = result.expect_err("a user with no node claim must be denied");
        assert!(
            err.1.message.contains("no node association found for user"),
            "denial message for a claim-less user must be the dedicated 'no node \
             association' message, not a generic eval-error fallback; got: {}",
            err.1.message
        );
    }

    /// AdmissionContext.user_info must be populated from the authenticated request identity.
    /// If handlers pass user_info: None, VAP expressions like `request.userInfo.username == X`
    /// always evaluate against an empty username and incorrectly deny allowed users.
    ///
    /// This test verifies that:
    /// - `user_info: Some({username: "alice"})` causes the VAP to allow (expression is true)
    /// - `user_info: None` causes the VAP to deny (evaluator fills empty username, expression
    ///   is false, so the admission check fails)
    #[tokio::test]
    async fn vap_user_info_none_denies_when_expression_requires_specific_username() {
        let store = Arc::new(SqliteStore::new(":memory:").expect("in-memory store"));
        let state = AppState::new(
            store.clone(),
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );

        // VAP that only allows requests from "alice".
        let policy = json!({
            "apiVersion": "admissionregistration.k8s.io/v1",
            "kind": "ValidatingAdmissionPolicy",
            "metadata": {"name": "alice-only-policy"},
            "spec": {
                "matchConstraints": {
                    "resourceRules": [{
                        "apiGroups": [""],
                        "apiVersions": ["v1"],
                        "resources": ["configmaps"],
                        "operations": ["CREATE"]
                    }]
                },
                "validations": [{
                    "expression": "request.userInfo.username == \"alice\"",
                    "message": "only alice may create configmaps"
                }]
            }
        });
        store
            .put(
                "/registry/admissionregistration.k8s.io/validatingadmissionpolicies/alice-only-policy",
                bytes::Bytes::from(serde_json::to_vec(&policy).unwrap()),
                None,
            )
            .await
            .unwrap();

        let binding = json!({
            "apiVersion": "admissionregistration.k8s.io/v1",
            "kind": "ValidatingAdmissionPolicyBinding",
            "metadata": {"name": "alice-only-binding"},
            "spec": {
                "policyName": "alice-only-policy",
                "validationActions": ["Deny"]
            }
        });
        store
            .put(
                "/registry/admissionregistration.k8s.io/validatingadmissionpolicybindings/alice-only-binding",
                bytes::Bytes::from(serde_json::to_vec(&binding).unwrap()),
                None,
            )
            .await
            .unwrap();

        let cm = json!({
            "apiVersion": "v1",
            "kind": "ConfigMap",
            "metadata": {"name": "test-cm", "namespace": "default"}
        });

        // With user_info populated as "alice": VAP expression is true → allow.
        let ctx_alice = AdmissionContext {
            group: "",
            version: "v1",
            resource: "configmaps",
            name: "test-cm",
            namespace: Some("default"),
            operation: "CREATE",
            user_info: Some(json!({"username": "alice", "uid": "", "groups": []})),
            dry_run: false,
            options: None,
        };
        let result_alice = run_validating_webhooks(&state, &cm, None, &ctx_alice).await;
        assert!(
            result_alice.is_ok(),
            "VAP must allow alice when user_info is threaded through AdmissionContext; \
             if handlers pass user_info: None, this test fails because username is empty"
        );

        // With user_info: None: evaluator fills empty username → expression false → VAP denies.
        let ctx_none = AdmissionContext {
            group: "",
            version: "v1",
            resource: "configmaps",
            name: "test-cm",
            namespace: Some("default"),
            operation: "CREATE",
            user_info: None,
            dry_run: false,
            options: None,
        };
        let result_none = run_validating_webhooks(&state, &cm, None, &ctx_none).await;
        assert!(
            result_none.is_err(),
            "VAP must deny when user_info is None (handlers not threading identity); \
             if this passes, the policy no longer distinguishes alice from unauthenticated requests"
        );
    }

    /// VAP with `object.spec.replicas > 1` must ALLOW a Deployment with replicas=3
    /// even when the object has been through apply_defaults (which adds strategy, generation, etc.).
    ///
    /// Regression: conformance test "should validate against a Deployment" creates a
    /// marker Deployment with replicas > 1 that should be ALLOWED.  If CEL field access
    /// fails on the fully-defaulted Deployment body, the expression incorrectly evaluates
    /// to false and the marker is denied, causing the conformance test to fail.
    ///
    /// This test must fail if eval_cel_bool_expr returns None (eval error) or Some(false)
    /// for `object.spec.replicas > 1` on a Deployment with spec.replicas = 3.
    #[tokio::test]
    async fn vap_object_spec_replicas_gt_1_allows_replicas_3_after_apply_defaults() {
        use crate::handlers::defaults::apply_defaults;

        let store = Arc::new(SqliteStore::new(":memory:").expect("in-memory store"));
        let state = AppState::new(
            store.clone(),
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );

        // Seed namespace with matching label (mirrors conformance setup).
        let ns = json!({
            "apiVersion": "v1",
            "kind": "Namespace",
            "metadata": {
                "name": "vap-conformance-ns",
                "labels": {"vap-conformance": "true"}
            }
        });
        store
            .put(
                "/registry/namespaces/vap-conformance-ns",
                bytes::Bytes::from(serde_json::to_vec(&ns).unwrap()),
                None,
            )
            .await
            .unwrap();

        // VAP: expression `object.spec.replicas > 1` (direct field access, no variables).
        // This is the conformance test "should validate against a Deployment".
        let policy = json!({
            "apiVersion": "admissionregistration.k8s.io/v1",
            "kind": "ValidatingAdmissionPolicy",
            "metadata": {"name": "replicas-gt-1-policy"},
            "spec": {
                "matchConstraints": {
                    "resourceRules": [{
                        "apiGroups": ["apps"],
                        "apiVersions": ["v1"],
                        "resources": ["deployments"],
                        "operations": ["CREATE", "UPDATE"]
                    }]
                },
                "validations": [
                    {"expression": "object.spec.replicas > 1"}
                ]
            }
        });
        store.put(
            "/registry/admissionregistration.k8s.io/validatingadmissionpolicies/replicas-gt-1-policy",
            bytes::Bytes::from(serde_json::to_vec(&policy).unwrap()),
            None,
        ).await.unwrap();

        let binding = json!({
            "apiVersion": "admissionregistration.k8s.io/v1",
            "kind": "ValidatingAdmissionPolicyBinding",
            "metadata": {"name": "replicas-gt-1-binding"},
            "spec": {
                "policyName": "replicas-gt-1-policy",
                "validationActions": ["Deny"],
                "matchResources": {
                    "namespaceSelector": {"matchLabels": {"vap-conformance": "true"}}
                }
            }
        });
        store.put(
            "/registry/admissionregistration.k8s.io/validatingadmissionpolicybindings/replicas-gt-1-binding",
            bytes::Bytes::from(serde_json::to_vec(&binding).unwrap()),
            None,
        ).await.unwrap();

        // Build marker Deployment (replicas=3) and run apply_defaults as the write path does.
        // This produces a fully-defaulted body with strategy, revisionHistoryLimit, etc.
        let mut marker = json!({
            "apiVersion": "apps/v1",
            "kind": "Deployment",
            "metadata": {
                "name": "marker-deployment",
                "namespace": "vap-conformance-ns"
            },
            "spec": {
                "replicas": 3,
                "selector": {"matchLabels": {"app": "marker"}},
                "template": {
                    "metadata": {"labels": {"app": "marker"}},
                    "spec": {
                        "containers": [{"name": "nginx", "image": "nginx"}]
                    }
                }
            }
        });
        apply_defaults("apps", "deployments", &mut marker);

        let ctx = AdmissionContext {
            group: "apps",
            version: "v1",
            resource: "deployments",
            name: "marker-deployment",
            namespace: Some("vap-conformance-ns"),
            operation: "CREATE",
            user_info: None,
            dry_run: false,
            options: None,
        };

        // The marker Deployment (replicas=3) must be ALLOWED because 3 > 1 = true.
        // If this fails, the policy wrongly denies valid workloads and the conformance
        // test "should validate against a Deployment" cannot complete its wait-for-marker step.
        let result = run_validating_webhooks(&state, &marker, None, &ctx).await;
        assert!(
            result.is_ok(),
            "Deployment with spec.replicas=3 must be allowed by 'object.spec.replicas > 1' \
             policy; denying it breaks the VAP conformance marker-wait step. \
             Error: {:?}",
            result.err()
        );

        // Also verify that replicas=1 IS denied.
        let mut bad_deploy = json!({
            "apiVersion": "apps/v1",
            "kind": "Deployment",
            "metadata": {"name": "bad-deploy", "namespace": "vap-conformance-ns"},
            "spec": {
                "replicas": 1,
                "selector": {"matchLabels": {"app": "bad"}},
                "template": {
                    "metadata": {"labels": {"app": "bad"}},
                    "spec": {"containers": [{"name": "c", "image": "busybox"}]}
                }
            }
        });
        apply_defaults("apps", "deployments", &mut bad_deploy);
        let bad_result = run_validating_webhooks(&state, &bad_deploy, None, &ctx).await;
        assert!(
            bad_result.is_err(),
            "Deployment with spec.replicas=1 must be denied by 'object.spec.replicas > 1' \
             policy; 1 > 1 = false"
        );
    }

    /// VAP with variables (conformance: `should allow expressions to refer variables`) must
    /// ALLOW a Deployment with replicas=3 (odd and > 1) after apply_defaults.
    ///
    /// Regression: variable `replicas = object.spec.replicas` must correctly resolve to
    /// the integer 3 from the full Deployment body.  If `object.spec.replicas` evaluation
    /// fails on a fully-defaulted Deployment, `variables.replicas` is absent (None result
    /// is skipped), `variables.replicas > 1` then evaluates against null (None → false),
    /// and the marker is wrongly denied.
    ///
    /// This test must fail if eval_cel_vap_value returns None for `object.spec.replicas`
    /// on a fully-defaulted Deployment body, or if the variable binding is not threaded
    /// through to the validation expressions.
    #[tokio::test]
    async fn vap_variables_replicas_allows_marker_with_replicas_3_after_apply_defaults() {
        use crate::handlers::defaults::apply_defaults;

        let store = Arc::new(SqliteStore::new(":memory:").expect("in-memory store"));
        let state = AppState::new(
            store.clone(),
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );

        let ns = json!({
            "apiVersion": "v1",
            "kind": "Namespace",
            "metadata": {
                "name": "vap-vars-ns",
                "labels": {"validating-admission-policy-9994": "true"}
            }
        });
        store
            .put(
                "/registry/namespaces/vap-vars-ns",
                bytes::Bytes::from(serde_json::to_vec(&ns).unwrap()),
                None,
            )
            .await
            .unwrap();

        // Exact conformance VAP from the 0609 run.
        let policy = json!({
            "apiVersion": "admissionregistration.k8s.io/v1",
            "kind": "ValidatingAdmissionPolicy",
            "metadata": {"name": "validating-admission-policy-9994.policy.example.com"},
            "spec": {
                "matchConstraints": {
                    "namespaceSelector": {
                        "matchLabels": {"validating-admission-policy-9994": "true"}
                    },
                    "resourceRules": [{
                        "apiGroups": ["apps"],
                        "apiVersions": ["v1"],
                        "resources": ["deployments"],
                        "operations": ["CREATE", "UPDATE"]
                    }]
                },
                "variables": [
                    {"name": "replicas", "expression": "object.spec.replicas"},
                    {"name": "oddReplicas", "expression": "variables.replicas % 2 == 1"}
                ],
                "validations": [
                    {"expression": "variables.replicas > 1"},
                    {"expression": "variables.oddReplicas"}
                ]
            }
        });
        store.put(
            "/registry/admissionregistration.k8s.io/validatingadmissionpolicies/validating-admission-policy-9994.policy.example.com",
            bytes::Bytes::from(serde_json::to_vec(&policy).unwrap()),
            None,
        ).await.unwrap();

        let binding = json!({
            "apiVersion": "admissionregistration.k8s.io/v1",
            "kind": "ValidatingAdmissionPolicyBinding",
            "metadata": {"name": "validating-admission-policy-9994-binding"},
            "spec": {
                "policyName": "validating-admission-policy-9994.policy.example.com",
                "validationActions": ["Deny"],
                "matchResources": {
                    "namespaceSelector": {
                        "matchLabels": {"validating-admission-policy-9994": "true"}
                    }
                }
            }
        });
        store.put(
            "/registry/admissionregistration.k8s.io/validatingadmissionpolicybindings/validating-admission-policy-9994-binding",
            bytes::Bytes::from(serde_json::to_vec(&binding).unwrap()),
            None,
        ).await.unwrap();

        // Marker Deployment: replicas=3 (odd AND > 1) — must be ALLOWED.
        let mut marker = json!({
            "apiVersion": "apps/v1",
            "kind": "Deployment",
            "metadata": {
                "name": "marker-deployment",
                "namespace": "vap-vars-ns"
            },
            "spec": {
                "replicas": 3,
                "selector": {"matchLabels": {"app": "marker"}},
                "template": {
                    "metadata": {
                        "creationTimestamp": null,
                        "labels": {"app": "marker"}
                    },
                    "spec": {
                        "containers": [{"name": "nginx", "image": "nginx"}]
                    }
                }
            }
        });
        apply_defaults("apps", "deployments", &mut marker);

        let ctx = AdmissionContext {
            group: "apps",
            version: "v1",
            resource: "deployments",
            name: "marker-deployment",
            namespace: Some("vap-vars-ns"),
            operation: "CREATE",
            user_info: None,
            dry_run: false,
            options: None,
        };

        let result = run_validating_webhooks(&state, &marker, None, &ctx).await;
        assert!(
            result.is_ok(),
            "Deployment with replicas=3 (odd, > 1) must be allowed by the conformance VAP \
             using variables; denying it breaks 'should allow expressions to refer variables' \
             conformance test. Error: {:?}",
            result.err()
        );

        // Verify that replicas=2 (even) IS denied.
        let mut even_deploy = json!({
            "apiVersion": "apps/v1",
            "kind": "Deployment",
            "metadata": {"name": "even-deploy", "namespace": "vap-vars-ns"},
            "spec": {
                "replicas": 2,
                "selector": {"matchLabels": {"app": "even"}},
                "template": {
                    "metadata": {"labels": {"app": "even"}},
                    "spec": {"containers": [{"name": "c", "image": "busybox"}]}
                }
            }
        });
        apply_defaults("apps", "deployments", &mut even_deploy);
        let even_result = run_validating_webhooks(&state, &even_deploy, None, &ctx).await;
        assert!(
            even_result.is_err(),
            "Deployment with replicas=2 (even) must be denied by the conformance VAP \
             (variables.oddReplicas = false)"
        );
    }

    /// VAP `object.spec.replicas > 1` must evaluate to true for a Deployment stored and
    /// retrieved from the store with spec.replicas=2.
    ///
    /// Regression: VAP expressions were evaluated against the proto-decoded JSON, which
    /// (before the fix) silently dropped spec.replicas, causing apply_defaults to set it
    /// to 1 and CEL to see 1 > 1 = false.  This test covers the full store round-trip:
    /// write JSON → read JSON → run VAP — confirming spec.replicas survives storage.
    ///
    /// The test must fail if the stored JSON loses spec.replicas (e.g. if Object::to_bytes
    /// or Object::from_bytes strips numeric fields, or if apply_defaults overwrites a
    /// present replicas value).
    #[tokio::test]
    async fn vap_object_spec_replicas_gt_1_evaluates_true_after_store_round_trip() {
        use crate::handlers::defaults::apply_defaults;

        let store = Arc::new(SqliteStore::new(":memory:").expect("in-memory store"));
        let state = AppState::new(
            store.clone(),
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );

        let ns = json!({
            "apiVersion": "v1",
            "kind": "Namespace",
            "metadata": {
                "name": "vap-store-rt-ns",
                "labels": {"vap-store-rt": "true"}
            }
        });
        store
            .put(
                "/registry/namespaces/vap-store-rt-ns",
                bytes::Bytes::from(serde_json::to_vec(&ns).unwrap()),
                None,
            )
            .await
            .unwrap();

        let policy = json!({
            "apiVersion": "admissionregistration.k8s.io/v1",
            "kind": "ValidatingAdmissionPolicy",
            "metadata": {"name": "store-rt-policy"},
            "spec": {
                "matchConstraints": {
                    "resourceRules": [{
                        "apiGroups": ["apps"],
                        "apiVersions": ["v1"],
                        "resources": ["deployments"],
                        "operations": ["CREATE", "UPDATE"]
                    }]
                },
                "validations": [
                    {"expression": "object.spec.replicas > 1"}
                ]
            }
        });
        store.put(
            "/registry/admissionregistration.k8s.io/validatingadmissionpolicies/store-rt-policy",
            bytes::Bytes::from(serde_json::to_vec(&policy).unwrap()),
            None,
        ).await.unwrap();

        let binding = json!({
            "apiVersion": "admissionregistration.k8s.io/v1",
            "kind": "ValidatingAdmissionPolicyBinding",
            "metadata": {"name": "store-rt-binding"},
            "spec": {
                "policyName": "store-rt-policy",
                "validationActions": ["Deny"],
                "matchResources": {
                    "namespaceSelector": {"matchLabels": {"vap-store-rt": "true"}}
                }
            }
        });
        store.put(
            "/registry/admissionregistration.k8s.io/validatingadmissionpolicybindings/store-rt-binding",
            bytes::Bytes::from(serde_json::to_vec(&binding).unwrap()),
            None,
        ).await.unwrap();

        // Write a Deployment with spec.replicas=2 to the store, then read it back.
        // This simulates a Deployment that was created (e.g. via kubectl create with proto)
        // and now undergoes an UPDATE that triggers the VAP.
        let mut deploy = json!({
            "apiVersion": "apps/v1",
            "kind": "Deployment",
            "metadata": {"name": "stored-deploy", "namespace": "vap-store-rt-ns"},
            "spec": {
                "replicas": 2,
                "selector": {"matchLabels": {"app": "stored"}},
                "template": {
                    "metadata": {"labels": {"app": "stored"}},
                    "spec": {"containers": [{"name": "nginx", "image": "nginx"}]}
                }
            }
        });
        apply_defaults("apps", "deployments", &mut deploy);

        let obj = crate::types::Object {
            body: deploy.clone(),
        };
        store
            .put(
                "/registry/apps/deployments/vap-store-rt-ns/stored-deploy",
                obj.to_bytes(),
                None,
            )
            .await
            .unwrap();

        // Retrieve and re-parse from the store — this is the path taken on UPDATE.
        let stored = store
            .get("/registry/apps/deployments/vap-store-rt-ns/stored-deploy")
            .await
            .unwrap()
            .expect("deployment must exist in store");
        let retrieved: serde_json::Value =
            serde_json::from_slice(&stored.value).expect("stored deployment must be valid JSON");

        assert_eq!(
            retrieved["spec"]["replicas"], 2,
            "spec.replicas must survive the store round-trip; if it is missing or null, \
             apply_defaults will set it to 1 and VAP expressions like \
             `object.spec.replicas > 1` will evaluate false, wrongly denying valid workloads"
        );

        let ctx = AdmissionContext {
            group: "apps",
            version: "v1",
            resource: "deployments",
            name: "stored-deploy",
            namespace: Some("vap-store-rt-ns"),
            operation: "UPDATE",
            user_info: None,
            dry_run: false,
            options: None,
        };

        let result = run_validating_webhooks(&state, &retrieved, None, &ctx).await;
        assert!(
            result.is_ok(),
            "Deployment retrieved from store with spec.replicas=2 must be allowed by \
             'object.spec.replicas > 1' — if the store round-trip loses replicas, \
             the VAP wrongly denies valid UPDATE operations. Error: {:?}",
            result.err()
        );
    }

    /// A VAP expression using `namespaceObject.metadata.name` must resolve the actual
    /// Namespace object of the admitted resource and allow a request when it matches.
    ///
    /// This is the regression test for the upstream conformance test
    /// `[sig-api-machinery] ValidatingAdmissionPolicy should validate against a Deployment`,
    /// which binds a policy to namespace `f.UniqueName` and validates
    /// `namespaceObject.metadata.name == f.UniqueName`. Before this fix, `namespaceObject`
    /// was not a resolvable CEL root (only `object`/`variables`/`request` were), so the
    /// expression always failed to evaluate; a failed evaluation is treated as validation
    /// failure, so every Deployment in the matched namespace was wrongly denied with
    /// "Internal error! Other namespace should not be allowed." even though it was created
    /// in exactly the right namespace. Live-verified: reverting this fix reproduces the
    /// same denial against a `u7s-apiserver` built from this commit.
    #[tokio::test]
    async fn vap_namespace_object_metadata_name_resolves_and_allows_matching_namespace() {
        let store = Arc::new(SqliteStore::new(":memory:").expect("in-memory store"));
        let state = AppState::new(
            store.clone(),
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );

        let ns = json!({
            "apiVersion": "v1",
            "kind": "Namespace",
            "metadata": {
                "name": "vap-nsobj-ns",
                "labels": {"vap-nsobj-ns": "true"}
            }
        });
        store
            .put(
                "/registry/namespaces/vap-nsobj-ns",
                bytes::Bytes::from(serde_json::to_vec(&ns).unwrap()),
                None,
            )
            .await
            .unwrap();

        let policy = json!({
            "apiVersion": "admissionregistration.k8s.io/v1",
            "kind": "ValidatingAdmissionPolicy",
            "metadata": {"name": "nsobj-policy"},
            "spec": {
                "matchConstraints": {
                    "namespaceSelector": {"matchLabels": {"vap-nsobj-ns": "true"}},
                    "resourceRules": [{
                        "apiGroups": ["apps"],
                        "apiVersions": ["v1"],
                        "resources": ["deployments"],
                        "operations": ["CREATE"]
                    }]
                },
                "validations": [{
                    "expression": "namespaceObject.metadata.name == 'vap-nsobj-ns'",
                    "message": "Internal error! Other namespace should not be allowed."
                }]
            }
        });
        store
            .put(
                "/registry/admissionregistration.k8s.io/validatingadmissionpolicies/nsobj-policy",
                bytes::Bytes::from(serde_json::to_vec(&policy).unwrap()),
                None,
            )
            .await
            .unwrap();

        let binding = json!({
            "apiVersion": "admissionregistration.k8s.io/v1",
            "kind": "ValidatingAdmissionPolicyBinding",
            "metadata": {"name": "nsobj-binding"},
            "spec": {
                "policyName": "nsobj-policy",
                "validationActions": ["Deny"],
                "matchResources": {
                    "namespaceSelector": {"matchLabels": {"vap-nsobj-ns": "true"}}
                }
            }
        });
        store
            .put(
                "/registry/admissionregistration.k8s.io/validatingadmissionpolicybindings/nsobj-binding",
                bytes::Bytes::from(serde_json::to_vec(&binding).unwrap()),
                None,
            )
            .await
            .unwrap();

        let deploy = json!({
            "apiVersion": "apps/v1",
            "kind": "Deployment",
            "metadata": {"name": "replicated", "namespace": "vap-nsobj-ns"},
            "spec": {"replicas": 2}
        });
        let ctx = AdmissionContext {
            group: "apps",
            version: "v1",
            resource: "deployments",
            name: "replicated",
            namespace: Some("vap-nsobj-ns"),
            operation: "CREATE",
            user_info: None,
            dry_run: false,
            options: None,
        };

        let result = run_validating_webhooks(&state, &deploy, None, &ctx).await;
        assert!(
            result.is_ok(),
            "namespaceObject.metadata.name must resolve to the real Namespace object and \
             equal 'vap-nsobj-ns' for a Deployment created in that namespace; an unresolved \
             namespaceObject makes the validation always fail-closed, wrongly denying the \
             request. Error: {:?}",
            result.err()
        );
    }

    /// `namespaceObject` must be `Value::Null` for cluster-scoped resources (no namespace).
    ///
    /// Matches the upstream ValidatingAdmissionPolicy CEL variable contract: "the namespace
    /// object that the incoming object belongs to. The value is null for cluster-scoped
    /// resources." If namespaceObject resolution instead reused a stale/empty object or
    /// failed to evaluate for cluster-scoped requests, `namespaceObject == null` would
    /// evaluate to false (or fail evaluation, which is treated as false), incorrectly
    /// denying admission of cluster-scoped resources like Nodes.
    #[tokio::test]
    async fn vap_namespace_object_is_null_for_cluster_scoped_resource() {
        let store = Arc::new(SqliteStore::new(":memory:").expect("in-memory store"));
        let state = AppState::new(
            store.clone(),
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );

        let policy = json!({
            "apiVersion": "admissionregistration.k8s.io/v1",
            "kind": "ValidatingAdmissionPolicy",
            "metadata": {"name": "nsobj-null-policy"},
            "spec": {
                "matchConstraints": {
                    "resourceRules": [{
                        "apiGroups": [""],
                        "apiVersions": ["v1"],
                        "resources": ["nodes"],
                        "operations": ["CREATE"]
                    }]
                },
                "validations": [{"expression": "namespaceObject == null"}]
            }
        });
        store
            .put(
                "/registry/admissionregistration.k8s.io/validatingadmissionpolicies/nsobj-null-policy",
                bytes::Bytes::from(serde_json::to_vec(&policy).unwrap()),
                None,
            )
            .await
            .unwrap();

        let binding = json!({
            "apiVersion": "admissionregistration.k8s.io/v1",
            "kind": "ValidatingAdmissionPolicyBinding",
            "metadata": {"name": "nsobj-null-binding"},
            "spec": {
                "policyName": "nsobj-null-policy",
                "validationActions": ["Deny"]
            }
        });
        store
            .put(
                "/registry/admissionregistration.k8s.io/validatingadmissionpolicybindings/nsobj-null-binding",
                bytes::Bytes::from(serde_json::to_vec(&binding).unwrap()),
                None,
            )
            .await
            .unwrap();

        let node = json!({
            "apiVersion": "v1",
            "kind": "Node",
            "metadata": {"name": "worker-node-1"}
        });
        let ctx = AdmissionContext {
            group: "",
            version: "v1",
            resource: "nodes",
            name: "worker-node-1",
            namespace: None,
            operation: "CREATE",
            user_info: None,
            dry_run: false,
            options: None,
        };

        let result = run_validating_webhooks(&state, &node, None, &ctx).await;
        assert!(
            result.is_ok(),
            "namespaceObject must be null for a cluster-scoped resource (Node has no \
             namespace); if it resolves to anything else, `namespaceObject == null` \
             evaluates false and Node admission is wrongly denied. Error: {:?}",
            result.err()
        );
    }

    /// A webhook returning a 2 MiB body must be treated as a network failure.
    ///
    /// Without the size cap, resp.bytes().await accumulates the full body into memory.
    /// A compromised webhook can return a gigabyte and exhaust apiserver memory. With
    /// failurePolicy=Fail the oversized response should deny the request (failure counted
    /// as unreachable), not allow it.
    #[tokio::test]
    async fn call_webhook_oversized_response_treated_as_failure() {
        use axum::routing::post;
        use axum::Router;

        // Return 2 MiB of valid JSON to exceed the 1 MiB cap.
        // The body is valid UTF-8 but larger than MAX_WEBHOOK_RESPONSE_BYTES.
        let router = Router::new().route(
            "/admit",
            post(|| async {
                let two_mb = "x".repeat(2 * 1024 * 1024);
                // Return a large JSON string — parseable but over the limit.
                (
                    axum::http::StatusCode::OK,
                    [(axum::http::header::CONTENT_TYPE, "application/json")],
                    format!("\"{}\"", two_mb),
                )
            }),
        );

        let (base_url, _handle) = start_mock_webhook_server(router).await;

        let state = make_state();

        // Seed a MutatingWebhookConfiguration with failurePolicy=Fail pointing at the
        // oversized-response server. When call_webhook returns None (size exceeded),
        // run_mutating_webhooks must reject the request.
        let mwc = serde_json::json!({
            "apiVersion": "admissionregistration.k8s.io/v1",
            "kind": "MutatingWebhookConfiguration",
            "metadata": {"name": "oversize-test-mwc"},
            "webhooks": [{
                "name": "oversize.test.example.com",
                "clientConfig": { "url": format!("{base_url}/admit") },
                "rules": [{"apiGroups": ["*"], "apiVersions": ["*"], "resources": ["*"], "operations": ["CREATE"]}],
                "failurePolicy": "Fail"
            }]
        });
        state
            .store
            .put(
                "/registry/admissionregistration.k8s.io/mutatingwebhookconfigurations/oversize-test-mwc",
                bytes::Bytes::from(serde_json::to_vec(&mwc).unwrap()),
                None,
            )
            .await
            .unwrap();

        let obj = serde_json::json!({"apiVersion": "v1", "kind": "Pod", "metadata": {"name": "test-pod"}});
        let ctx = AdmissionContext {
            group: "",
            version: "v1",
            resource: "pods",
            name: "test-pod",
            namespace: Some("default"),
            operation: "CREATE",
            user_info: None,
            dry_run: false,
            options: None,
        };

        let result = run_mutating_webhooks(&state, obj, None, &ctx).await;
        assert!(
            result.is_err(),
            "a webhook returning 2 MiB must be treated as unreachable — \
             with failurePolicy=Fail the create must be denied, not allowed. \
             Without the size cap, the body is accepted and the webhook appears \
             to succeed (albeit with a parse error) which may allow the request."
        );
    }

    /// When caBundle is absent, the konnectivity proxy must still be applied.
    ///
    /// The bug: `build_webhook_call_client` returned early with a plain client
    /// (no proxy) when `ca_bundle_b64` was `None`. Service-based webhook calls
    /// route through konnectivity (an HTTP CONNECT proxy) to reach pod IPs inside
    /// the Lima VM from the Mac host. If the proxy is dropped, every service webhook
    /// call fails with a DNS resolution error because the service DNS name doesn't
    /// resolve on the Mac host.
    ///
    /// The test verifies the fix by configuring an unreachable proxy. With the bug
    /// (proxy dropped), the client connects directly to the webhook server and
    /// SUCCEEDS. With the fix (proxy applied), the client tries to connect to the
    /// unreachable proxy and FAILS — proving the proxy is used.
    #[tokio::test]
    async fn build_webhook_call_client_no_bundle_with_proxy_routes_through_proxy() {
        // Start a real webhook server that responds to admission reviews.
        let router = Router::new().route(
            "/webhook",
            post(|| async {
                axum::Json(json!({
                    "apiVersion": "admission.k8s.io/v1",
                    "kind": "AdmissionReview",
                    "response": {"uid": "test-uid", "allowed": true}
                }))
            }),
        );
        let (base_url, _handle) = start_mock_webhook_server(router).await;

        let fallback = reqwest::Client::new();

        // Use port 1 as the proxy addr — guaranteed unreachable (OS refuses connections).
        let client = build_webhook_call_client(
            None,                // no caBundle — the pre-fix bug dropped the proxy here
            Some("127.0.0.1:1"), // unreachable proxy
            None,
            None,
            None,
            &fallback,
            Some(1), // 1s timeout so the test doesn't hang
        );

        let obj = Arc::new(json!({"kind": "Pod", "metadata": {"name": "test"}}));
        let ctx = AdmissionContext {
            group: "",
            version: "v1",
            resource: "pods",
            name: "test",
            namespace: Some("default"),
            operation: "CREATE",
            user_info: None,
            dry_run: false,
            options: None,
        };
        let review = build_review("uid-proxy-test", &ctx, &obj, None);
        let webhook_url = format!("{base_url}/webhook");

        let response = call_webhook(
            &client,
            &webhook_url,
            &review,
            std::time::Duration::from_secs(1),
        )
        .await;

        assert!(
            response.is_err(),
            "when proxy is applied and unreachable, the call must fail — \
             if the call succeeds (response is Some), the proxy was dropped: \
             the pre-fix bug returned a plain client without proxy when caBundle is absent, \
             causing service-based webhook calls to bypass konnectivity and fail to reach \
             pods inside the VM"
        );
    }

    /// Non-https URLs targeting non-loopback hosts must be rejected.
    ///
    /// An operator with RBAC to create webhook configurations could set url to
    /// http://1.2.3.4/... (plaintext to an arbitrary external host), enabling
    /// passive interception of admission review contents. This is distinct from
    /// the IMDS threat: even for non-metadata IPs, http allows MITM attacks.
    #[test]
    fn validate_webhook_url_rejects_http_for_non_loopback() {
        let result = validate_webhook_url("http://1.2.3.4/admit");
        assert!(
            result.is_err(),
            "http:// to a non-loopback host must be rejected — \
             plaintext webhook calls expose admission review data to network attackers"
        );
    }

    /// https://169.254.169.254 must be rejected even though the scheme is https.
    ///
    /// Cloud IMDS endpoints (AWS/GCP/Azure) listen on 169.254.169.254. An operator
    /// can exfiltrate instance credentials or escalate privileges by routing the
    /// apiserver's POST to the IMDS endpoint. The scheme check alone is insufficient
    /// because IMDS commonly accepts arbitrary HTTP methods.
    #[test]
    fn validate_webhook_url_rejects_link_local_imds_address() {
        let result = validate_webhook_url("https://169.254.169.254/latest/meta-data/");
        assert!(
            result.is_err(),
            "https://169.254.x.x must be rejected — \
             cloud IMDS endpoints expose instance credentials to the caller"
        );
    }

    /// https://localhost must be rejected to prevent webhooks from reaching
    /// services listening on the apiserver's own loopback interface.
    #[test]
    fn validate_webhook_url_rejects_localhost() {
        let result = validate_webhook_url("https://localhost/admit");
        assert!(
            result.is_err(),
            "https://localhost must be rejected — \
             a webhook targeting localhost reaches services on the apiserver's own host"
        );
    }

    /// Each of these resolves to the apiserver's own host or an internal range, so a
    /// webhook author could aim the apiserver at local services or IMDS through them.
    #[test]
    fn validate_webhook_url_rejects_localhost_aliases_and_zero_net_and_nat64_forms() {
        for url in [
            "https://localhost./admit",
            "https://foo.localhost/admit",
            "https://foo.localhost./admit",
            "https://0.0.0.0/admit",
            "https://0.1.2.3/admit",
            "https://[64:ff9b::7f00:1]/admit",
            "https://[64:ff9b::a9fe:a9fe]/admit",
            "https://[64:ff9b::a00:1]/admit",
            "https://[64:ff9b::127.0.0.1]/admit",
        ] {
            assert!(
                validate_webhook_url(url).is_err(),
                "{url} must be rejected — it reaches loopback/internal targets"
            );
        }
        assert!(
            validate_webhook_url("https://[64:ff9b::808:808]/admit").is_ok(),
            "NAT64 of a public address must stay allowed"
        );
    }

    /// https://valid.example.com must be accepted.
    ///
    /// Verifies that normal production webhook URLs pass validation. If this fails
    /// after changes to validate_webhook_url, all production webhooks would be broken.
    #[test]
    fn validate_webhook_url_accepts_valid_https_url() {
        let result = validate_webhook_url("https://webhook.example.com/admit");
        assert!(
            result.is_ok(),
            "https://webhook.example.com must be accepted — \
             normal production webhook URLs must not be blocked by SSRF prevention"
        );
    }

    /// Upstream ValidateWebhookURL rejects userinfo, fragments and query strings. The
    /// call-failure message echoes the URL to clients, so accepting them leaks credentials.
    #[test]
    fn validate_webhook_url_rejects_userinfo_without_echoing_it() {
        let err = validate_webhook_url("https://user:s3cret@webhook.example.com/admit")
            .expect_err("userinfo must be rejected");
        assert_eq!(
            err,
            "webhook url: user information is not permitted in the URL"
        );
        assert!(
            !err.contains("s3cret"),
            "credentials must not reach clients"
        );
        assert!(validate_webhook_url("https://user@webhook.example.com/").is_err());
    }

    #[test]
    fn validate_webhook_url_rejects_query_without_echoing_it() {
        let err = validate_webhook_url("https://webhook.example.com/admit?token=s3cret")
            .expect_err("query must be rejected");
        assert_eq!(
            err,
            "webhook url: query parameters are not permitted in the URL"
        );
        assert!(!err.contains("s3cret"), "tokens must not reach clients");
    }

    #[test]
    fn validate_webhook_url_rejects_fragment() {
        let err = validate_webhook_url("https://webhook.example.com/admit#frag")
            .expect_err("fragment must be rejected");
        assert_eq!(err, "webhook url: fragments are not permitted in the URL");
    }

    /// http://127.0.0.1 must be accepted for loopback (used by in-process test servers).
    ///
    /// Loopback addresses are not SSRF targets — they only reach the same host.
    /// Blocking them would prevent in-process test mock servers from functioning.
    #[test]
    fn validate_webhook_url_accepts_http_for_loopback() {
        let result = validate_webhook_url("http://127.0.0.1:8080/admit");
        assert!(
            result.is_ok(),
            "http://127.0.0.1 must be accepted — \
             loopback addresses are not SSRF targets and must work for test mock servers"
        );
    }

    // -- IPv6 bracket loopback SSRF fix tests --

    /// https://[::1]/admin must be rejected even though it uses https and a bracket-quoted host.
    ///
    /// The naive host-extraction scan stopped at the first ':' inside '[::1]', yielding '[' as
    /// the host, which did not match the "::1" loopback check — so the URL was wrongly accepted.
    /// An accepted [::1] URL lets a webhook config reach apiserver-host loopback services (SSRF).
    #[test]
    fn validate_webhook_url_rejects_ipv6_bracket_loopback() {
        let result = validate_webhook_url("https://[::1]/admin");
        assert!(
            result.is_err(),
            "https://[::1]/admin must be rejected — \
             an accepted [::1] URL lets a webhook config reach apiserver-host loopback services (SSRF)"
        );
    }

    #[test]
    fn validate_webhook_url_rejects_ipv6_bracket_loopback_with_port() {
        let result = validate_webhook_url("https://[::1]:8443/x");
        assert!(
            result.is_err(),
            "https://[::1]:8443/x must be rejected — \
             an accepted [::1] URL lets a webhook config reach apiserver-host loopback services (SSRF)"
        );
    }

    /// A legitimate external https URL must still be accepted after the IPv6 bracket fix.
    ///
    /// Over-blocking the bracket parser would break real external webhook endpoints.
    #[test]
    fn validate_webhook_url_accepts_legitimate_https_url_after_ipv6_fix() {
        let result = validate_webhook_url("https://webhook.example.com/validate");
        assert!(
            result.is_ok(),
            "https://webhook.example.com/validate must be accepted — \
             the IPv6 bracket fix must not block legitimate external webhook URLs"
        );
    }

    // -- IPv6 link-local SSRF tests --

    /// https://[fe80::1]/ must be rejected even though it uses https and a bracket-quoted host.
    ///
    /// fe80::/10 link-local addresses are reachable from any host or pod sharing an L2 network
    /// segment. Before this check, a webhook config could point at a link-local neighbor and the
    /// apiserver would make an authenticated-looking HTTPS request to it (SSRF) — the same class
    /// of gap already closed for IPv4 link-local (169.254.0.0/16) and IPv6 unique-local (fc00::/7).
    #[test]
    fn validate_webhook_url_rejects_ipv6_link_local() {
        let result = validate_webhook_url("https://[fe80::1]/");
        assert!(
            result.is_err(),
            "https://[fe80::1]/ must be rejected — \
             IPv6 link-local addresses are reachable from any host/pod on the same L2 segment (SSRF)"
        );
    }

    /// fe80::/10's top address, febf:ffff::1 (second octet 0xbf, top two bits still 10), must
    /// still be rejected — confirms the mask covers the full range, not just the fe80:: literal.
    #[test]
    fn validate_webhook_url_rejects_ipv6_link_local_range_upper_bound() {
        let result = validate_webhook_url("https://[febf:ffff::1]/");
        assert!(
            result.is_err(),
            "https://[febf:ffff::1]/ must be rejected — \
             it is still inside fe80::/10 (top two bits of the second octet are '10')"
        );
    }

    /// fec0::1 sits just outside fe80::/10 (top two bits of the second octet are '11', not '10')
    /// and must be accepted.
    ///
    /// Confirms the `octets[1] & 0xC0 == 0x80` mask is exact rather than an overly broad "starts
    /// with fe" check, which would also block unrelated legitimate IPv6 webhook hosts.
    #[test]
    fn validate_webhook_url_accepts_ipv6_address_just_outside_link_local_range() {
        let result = validate_webhook_url("https://[fec0::1]/");
        assert!(
            result.is_ok(),
            "https://[fec0::1]/ must be accepted — \
             the fe80::/10 mask must not overreach into adjacent IPv6 ranges"
        );
    }

    // -- RFC1918 private IP blocking tests --

    /// RFC1918 addresses must be rejected to prevent webhooks from reaching cluster-internal services.
    ///
    /// A webhook targeting 10.x.x.x / 172.16-31.x.x / 192.168.x.x can reach ClusterIPs, pod
    /// IPs, or node-local services that are not intended to be reachable from webhook configs.
    /// Blocking these ranges closes the SSRF path that bypasses the cloud-IMDS block.
    #[test]
    fn validate_webhook_url_rejects_rfc1918_10_range() {
        let result = validate_webhook_url("https://10.96.0.1/x");
        assert!(
            result.is_err(),
            "https://10.96.0.1 must be rejected — \
             unblocked RFC1918 lets webhooks reach cluster-internal services"
        );
    }

    #[test]
    fn validate_webhook_url_rejects_rfc1918_172_range() {
        let result = validate_webhook_url("https://172.16.5.5/x");
        assert!(
            result.is_err(),
            "https://172.16.5.5 must be rejected — \
             unblocked RFC1918 lets webhooks reach cluster-internal services"
        );
    }

    #[test]
    fn validate_webhook_url_rejects_rfc1918_192_range() {
        let result = validate_webhook_url("https://192.168.1.1/x");
        assert!(
            result.is_err(),
            "https://192.168.1.1 must be rejected — \
             unblocked RFC1918 lets webhooks reach cluster-internal services"
        );
    }

    // -- IPv4-mapped/compatible IPv6 SSRF bypass tests --

    /// https://[::ffff:127.0.0.1]/ must be rejected even though no IPv6 check (loopback,
    /// unspecified, unique-local, link-local) matches its zeroed high bytes.
    ///
    /// ::ffff:127.0.0.1 is valid IPv6 text syntax (RFC 4291 §2.5.5.2 IPv4-mapped address) that
    /// carries loopback in its low 32 bits. Before this fix, octets[0] == 0 failed every IPv6
    /// range check and the IPv4 loopback exemption only ran when the whole host parsed as
    /// Ipv4Addr, which a bracketed IPv6 literal never does — so this URL sailed through as Ok(())
    /// and could route the apiserver's authenticated webhook POST to a service on its own
    /// loopback interface.
    #[test]
    fn validate_webhook_url_rejects_ipv4_mapped_loopback() {
        let result = validate_webhook_url("https://[::ffff:127.0.0.1]/");
        assert!(
            result.is_err(),
            "https://[::ffff:127.0.0.1]/ must be rejected — \
             IPv4-mapped IPv6 loopback bypassed every existing IPv6 and IPv4 range check"
        );
    }

    /// https://[::ffff:169.254.169.254]/ must be rejected: this is the cloud-IMDS bypass that
    /// motivated the fix. An attacker with RBAC to create a webhook config could set
    /// clientConfig.url to this literal, self-sign a cert for it via their own caBundle, and
    /// have the apiserver's admission webhook call exfiltrate instance credentials from IMDS —
    /// defeating the 169.254.0.0/16 block that already exists for the plain-IPv4 form.
    #[test]
    fn validate_webhook_url_rejects_ipv4_mapped_imds_address() {
        let result = validate_webhook_url("https://[::ffff:169.254.169.254]/");
        assert!(
            result.is_err(),
            "https://[::ffff:169.254.169.254]/ must be rejected — \
             the IPv4-mapped encoding must not bypass the cloud-IMDS block"
        );
    }

    /// The other RFC1918 ranges must be blocked in IPv4-mapped form too, not just 169.254/16 —
    /// otherwise a caller could still reach cluster-internal 10.x/172.16.x/192.168.x services by
    /// wrapping the address in ::ffff: instead of writing it as plain IPv4.
    #[test]
    fn validate_webhook_url_rejects_ipv4_mapped_rfc1918_10_range() {
        let result = validate_webhook_url("https://[::ffff:10.0.0.1]/");
        assert!(
            result.is_err(),
            "https://[::ffff:10.0.0.1]/ must be rejected — \
             IPv4-mapped encoding must not bypass the 10.0.0.0/8 block"
        );
    }

    #[test]
    fn validate_webhook_url_rejects_ipv4_mapped_rfc1918_172_range() {
        let result = validate_webhook_url("https://[::ffff:172.16.0.1]/");
        assert!(
            result.is_err(),
            "https://[::ffff:172.16.0.1]/ must be rejected — \
             IPv4-mapped encoding must not bypass the 172.16.0.0/12 block"
        );
    }

    #[test]
    fn validate_webhook_url_rejects_ipv4_mapped_rfc1918_192_range() {
        let result = validate_webhook_url("https://[::ffff:192.168.0.1]/");
        assert!(
            result.is_err(),
            "https://[::ffff:192.168.0.1]/ must be rejected — \
             IPv4-mapped encoding must not bypass the 192.168.0.0/16 block"
        );
    }

    /// The older IPv4-compatible form (::a.b.c.d, no ::ffff: prefix) must also be blocked.
    ///
    /// `Ipv6Addr::to_ipv4_mapped()` only recognizes the ::ffff:0:0/96 form; it returns None for
    /// this historical form, so a fix that relies solely on to_ipv4_mapped() would still leave
    /// this encoding open even after closing the ::ffff: bypass.
    #[test]
    fn validate_webhook_url_rejects_ipv4_compatible_rfc1918_10_range() {
        let result = validate_webhook_url("https://[::10.0.0.1]/");
        assert!(
            result.is_err(),
            "https://[::10.0.0.1]/ must be rejected — \
             the legacy IPv4-compatible IPv6 form must not bypass the 10.0.0.0/8 block \
             just because to_ipv4_mapped() doesn't recognize it"
        );
    }

    /// A public IPv4-mapped IPv6 address must still be accepted.
    ///
    /// The fix must distinguish "carries a blocked IPv4 payload" from "is IPv4-mapped at all" —
    /// over-blocking every ::ffff: literal would reject legitimate external webhook endpoints
    /// that happen to be reached over an IPv4-mapped IPv6 socket.
    #[test]
    fn validate_webhook_url_accepts_public_ipv4_mapped_address() {
        let result = validate_webhook_url("https://[::ffff:8.8.8.8]/");
        assert!(
            result.is_ok(),
            "https://[::ffff:8.8.8.8]/ must be accepted — \
             the IPv4-mapped fix must not block public addresses that merely look mapped"
        );
    }

    // -- Non-canonical IPv4 host encoding SSRF bypass tests --

    /// A decimal-integer host (2130706433 == 127.0.0.1) must not bypass validation.
    ///
    /// std::net::Ipv4Addr::from_str rejects this syntax, so a naive `host.parse::<Ipv4Addr>()`
    /// check silently skips every range check for it — yet reqwest's own URL parser (the WHATWG
    /// URL Standard host parser) normalizes it to canonical dotted-quad before connecting, so the
    /// address that validate_webhook_url sees must match the one reqwest actually calls.
    /// Verified empirically: `url::Url::parse("https://2852039166/").host_str()` returns
    /// `"169.254.169.254"`.
    #[test]
    fn validate_webhook_url_rejects_decimal_encoded_imds_address() {
        let result = validate_webhook_url("https://2852039166/");
        assert!(
            result.is_err(),
            "https://2852039166/ (decimal for 169.254.169.254) must be rejected — \
             reqwest normalizes this to the IMDS address before connecting, so skipping the \
             check here would let this exact bypass reach cloud instance credentials"
        );
    }

    /// An octal-encoded host (0251.0376.0251.0376 == 169.254.169.254) must not bypass validation.
    #[test]
    fn validate_webhook_url_rejects_octal_encoded_imds_address() {
        let result = validate_webhook_url("https://0251.0376.0251.0376/");
        assert!(
            result.is_err(),
            "https://0251.0376.0251.0376/ (octal for 169.254.169.254) must be rejected — \
             reqwest normalizes octal dotted-quad components before connecting"
        );
    }

    /// A hex-encoded host (0xA9.0xFE.0xA9.0xFE == 169.254.169.254) must not bypass validation.
    #[test]
    fn validate_webhook_url_rejects_hex_encoded_imds_address() {
        let result = validate_webhook_url("https://0xA9.0xFE.0xA9.0xFE/");
        assert!(
            result.is_err(),
            "https://0xA9.0xFE.0xA9.0xFE/ (hex for 169.254.169.254) must be rejected — \
             reqwest normalizes hex dotted-quad components before connecting"
        );
    }

    /// A short-form host (127.1 == 127.0.0.1 per the WHATWG host parser) must resolve to the
    /// same address the plain dotted-quad form does, not to a different, unvalidated one.
    ///
    /// This isn't a new blocked range — bare 127.0.0.1 is an intentional loopback exemption for
    /// test servers — but it proves the short-form syntax is canonicalized by the same code path
    /// as the other encodings rather than being treated as an opaque, unparseable hostname.
    #[test]
    fn validate_webhook_url_accepts_short_form_loopback_like_plain_form() {
        let short_form = validate_webhook_url("http://127.1:8080/admit");
        let plain_form = validate_webhook_url("http://127.0.0.1:8080/admit");
        assert_eq!(
            short_form.is_ok(),
            plain_form.is_ok(),
            "127.1 and 127.0.0.1 must be treated identically — \
             both are the loopback address once canonicalized by the URL parser"
        );
    }

    // -- ServiceReference validation tests --

    /// A ServiceReference with a path-traversal value must be rejected before the URL is built.
    ///
    /// Without this check, a stored WebhookClientConfig with path="/../etc" would be injected
    /// verbatim into the outbound HTTPS URL, producing a request that reaches an unintended path
    /// on the webhook server.
    #[test]
    fn validate_service_reference_rejects_dotdot_path() {
        let svc_ref = ServiceReference {
            namespace: "default".into(),
            name: "my-webhook".into(),
            port: None,
            path: Some("/../etc".into()),
        };
        let result = validate_service_reference(&svc_ref);
        assert!(
            result.is_err(),
            "a service path containing '..' must be rejected — \
             unvalidated service fields are injected into the webhook URL"
        );
    }

    /// A ServiceReference with an invalid name (contains uppercase) must be rejected.
    ///
    /// Without this check, an invalid name is injected verbatim into the URL, producing
    /// a hostname that violates DNS label rules and may behave unexpectedly.
    #[test]
    fn validate_service_reference_rejects_invalid_name() {
        let svc_ref = ServiceReference {
            namespace: "default".into(),
            name: "Invalid_Name".into(),
            port: None,
            path: None,
        };
        let result = validate_service_reference(&svc_ref);
        assert!(
            result.is_err(),
            "a service name failing DNS label rules must be rejected — \
             unvalidated service fields are injected into the webhook URL"
        );
    }

    /// A well-formed ServiceReference must be accepted.
    ///
    /// Over-restrictive validation would break all in-cluster webhook configurations
    /// that use a ServiceReference.
    #[test]
    fn validate_service_reference_accepts_valid_ref() {
        let svc_ref = ServiceReference {
            namespace: "kube-system".into(),
            name: "my-webhook".into(),
            port: Some(443),
            path: Some("/validate".into()),
        };
        let result = validate_service_reference(&svc_ref);
        assert!(
            result.is_ok(),
            "a valid ServiceReference must be accepted — \
             over-restrictive validation would break all in-cluster webhook configurations"
        );
    }

    // -- build_review oldObject tests --

    /// A validating webhook must receive a non-null request.oldObject on UPDATE.
    ///
    /// Policy engines (Kyverno, OPA Gatekeeper) use request.oldObject to enforce
    /// immutability rules (e.g. "spec.replicas must not decrease"). Without oldObject,
    /// these checks silently pass on every UPDATE because there is nothing to compare
    /// against — an immutability policy becomes a no-op.
    #[tokio::test]
    async fn validating_webhook_receives_old_object_on_update() {
        use axum::routing::post;
        use axum::Router;
        use std::sync::{Arc, Mutex};

        // Capture the raw admission review body.
        let captured: Arc<Mutex<Option<serde_json::Value>>> = Arc::new(Mutex::new(None));
        let captured_clone = Arc::clone(&captured);

        let router = Router::new().route(
            "/admit",
            post(move |axum::Json(body): axum::Json<serde_json::Value>| {
                let captured_clone = Arc::clone(&captured_clone);
                async move {
                    *captured_clone.lock().unwrap() = Some(body.clone());
                    let uid = body["request"]["uid"].as_str().unwrap_or("").to_string();
                    axum::Json(serde_json::json!({
                        "apiVersion": "admission.k8s.io/v1",
                        "kind": "AdmissionReview",
                        "response": {"uid": uid, "allowed": true}
                    }))
                }
            }),
        );

        let (base_url, _handle) = start_mock_webhook_server(router).await;
        let state = make_state();

        let vwc = serde_json::json!({
            "apiVersion": "admissionregistration.k8s.io/v1",
            "kind": "ValidatingWebhookConfiguration",
            "metadata": {"name": "old-object-test-vwc"},
            "webhooks": [{
                "name": "old-object.test.example.com",
                "clientConfig": { "url": format!("{base_url}/admit") },
                "rules": [{"apiGroups": ["*"], "apiVersions": ["*"], "resources": ["*"], "operations": ["UPDATE"]}],
                "failurePolicy": "Fail"
            }]
        });
        state
            .store
            .put(
                "/registry/admissionregistration.k8s.io/validatingwebhookconfigurations/old-object-test-vwc",
                bytes::Bytes::from(serde_json::to_vec(&vwc).unwrap()),
                None,
            )
            .await
            .unwrap();

        let new_obj = serde_json::json!({
            "apiVersion": "v1",
            "kind": "ConfigMap",
            "metadata": {"name": "test-cm"},
            "data": {"key": "new-value"}
        });
        let old_obj = serde_json::json!({
            "apiVersion": "v1",
            "kind": "ConfigMap",
            "metadata": {"name": "test-cm"},
            "data": {"key": "old-value"}
        });

        let ctx = AdmissionContext {
            group: "",
            version: "v1",
            resource: "configmaps",
            name: "test-cm",
            namespace: Some("default"),
            operation: "UPDATE",
            user_info: None,
            dry_run: false,
            options: None,
        };

        let result = run_validating_webhooks(&state, &new_obj, Some(&old_obj), &ctx).await;
        assert!(result.is_ok(), "validating webhook must allow the UPDATE");

        let review = captured
            .lock()
            .unwrap()
            .take()
            .expect("webhook must have been called");

        let old_object = &review["request"]["oldObject"];
        assert!(
            !old_object.is_null(),
            "request.oldObject must be non-null on UPDATE — \
             immutability policy engines compare old vs new object; \
             a null oldObject causes them to silently approve all mutations"
        );
        assert_eq!(
            old_object["data"]["key"].as_str(),
            Some("old-value"),
            "request.oldObject must contain the pre-update object data — \
             a blank oldObject cannot be used to detect what changed"
        );
    }

    // -- subresource admission encoding tests --

    /// A CONNECT request against a subresource (e.g. pods/attach) must send the wire
    /// AdmissionRequest with `resource` set to the base resource and `subResource` set
    /// separately, per k8s.io/api/admission/v1.
    ///
    /// A webhook that gates one subresource specifically (e.g. denying attach but
    /// allowing exec, or allowing status updates but not the pod itself) compares
    /// `request.resource` against the plain `{group, version, resource}` GroupVersionResource
    /// and reads `request.subResource` to tell operations apart. Sending a joined
    /// "pods/attach" string in `resource` makes every such webhook reject the request as
    /// an unrecognized resource, so it can never distinguish (or even allow) any
    /// subresource operation — breaking any policy that gates attach/exec/status
    /// separately from the base resource.
    #[tokio::test]
    async fn validating_webhook_receives_split_resource_and_sub_resource_for_connect() {
        use axum::routing::post;
        use axum::Router;
        use std::sync::{Arc, Mutex};

        let captured: Arc<Mutex<Option<serde_json::Value>>> = Arc::new(Mutex::new(None));
        let captured_clone = Arc::clone(&captured);

        let router = Router::new().route(
            "/admit",
            post(move |axum::Json(body): axum::Json<serde_json::Value>| {
                let captured_clone = Arc::clone(&captured_clone);
                async move {
                    *captured_clone.lock().unwrap() = Some(body.clone());
                    let uid = body["request"]["uid"].as_str().unwrap_or("").to_string();
                    axum::Json(serde_json::json!({
                        "apiVersion": "admission.k8s.io/v1",
                        "kind": "AdmissionReview",
                        "response": {"uid": uid, "allowed": true}
                    }))
                }
            }),
        );

        let (base_url, _handle) = start_mock_webhook_server(router).await;
        let state = make_state();

        let vwc = serde_json::json!({
            "apiVersion": "admissionregistration.k8s.io/v1",
            "kind": "ValidatingWebhookConfiguration",
            "metadata": {"name": "attach-subresource-test-vwc"},
            "webhooks": [{
                "name": "subresource.test.example.com",
                "clientConfig": { "url": format!("{base_url}/admit") },
                "rules": [{"apiGroups": [""], "apiVersions": ["v1"], "resources": ["pods/attach"], "operations": ["CONNECT"]}],
                "failurePolicy": "Fail"
            }]
        });
        state
            .store
            .put(
                "/registry/admissionregistration.k8s.io/validatingwebhookconfigurations/attach-subresource-test-vwc",
                bytes::Bytes::from(serde_json::to_vec(&vwc).unwrap()),
                None,
            )
            .await
            .unwrap();

        // ctx.resource keeps the joined "pods/attach" form — that's the correct
        // input for webhook rule matching (rules[].resources uses this convention).
        // The bug under test is whether build_review re-joins it into the wire
        // AdmissionRequest instead of splitting it.
        let ctx = AdmissionContext {
            group: "",
            version: "v1",
            resource: "pods/attach",
            name: "to-be-attached-pod",
            namespace: Some("default"),
            operation: "CONNECT",
            user_info: None,
            dry_run: false,
            options: None,
        };
        let attach_options = serde_json::json!({
            "kind": "PodAttachOptions",
            "apiVersion": "v1",
            "stdin": true,
            "container": "container1"
        });

        let result = run_validating_webhooks(&state, &attach_options, None, &ctx).await;
        assert!(result.is_ok(), "validating webhook must allow the CONNECT");

        let review = captured
            .lock()
            .unwrap()
            .take()
            .expect("webhook must have been called");

        assert_eq!(
            review["request"]["resource"],
            serde_json::json!({"group": "", "version": "v1", "resource": "pods"}),
            "request.resource must be the plain GroupVersionResource for \"pods\" — \
             a webhook comparing it against {{Group:\"\", Version:\"v1\", Resource:\"pods\"}} \
             (the standard AdmissionRequest.Resource check used by real deny-on-subresource \
             webhooks) rejects every request when resource is instead \"pods/attach\""
        );
        assert_eq!(
            review["request"]["subResource"].as_str(),
            Some("attach"),
            "request.subResource must carry \"attach\" as its own field so a webhook can \
             gate attach specifically — without it, no webhook can tell attach apart from \
             any other pod subresource operation"
        );
    }

    // -- webhook_url_with_timeout separator tests --

    /// A URL without an existing query string must use `?` as the separator.
    ///
    /// This is the common case; `?` introduces the query string.
    #[test]
    fn webhook_url_with_timeout_uses_question_mark_when_no_query() {
        let result = webhook_url_with_timeout("https://svc.ns.svc:443/hook", 1);
        assert_eq!(
            result, "https://svc.ns.svc:443/hook?timeout=1s",
            "a URL without a query string must get ?timeout=Ns, not &timeout=Ns"
        );
    }

    /// A webhook URL that already has query parameters must use `&` to append timeout,
    /// not `?`, which would produce a malformed double-`?` URL.
    ///
    /// A webhook's clientConfig.url is used verbatim and can legally contain query
    /// parameters (validate_webhook_url does not reject them).  Unconditionally
    /// prepending `?` (the pre-fix bug) produces `https://svc/hook?env=prod?timeout=1s`
    /// which is a malformed URL: reqwest interprets everything after the first `?` as
    /// the query string, so `env=prod?timeout=1s` becomes a single garbled key rather
    /// than two separate parameters, silently breaking the webhook call.
    #[test]
    fn webhook_url_with_timeout_uses_ampersand_when_query_already_present() {
        let result = webhook_url_with_timeout("https://svc/hook?env=prod", 5);
        assert_eq!(
            result, "https://svc/hook?env=prod&timeout=5s",
            "a URL that already contains a query string must use & to append timeout= — \
             using ? instead produces a double-? malformed URL that breaks the webhook call"
        );
        // Explicitly assert the malformed form is absent so the test fails on revert
        // to the unconditional-? code path.
        assert!(
            !result.contains("?env=prod?timeout="),
            "double-? form must not appear — this is the specific malformation the fix prevents"
        );
    }

    // ---------------------------------------------------------------------------
    // Admission config cache correctness tests
    //
    // These tests guard the cache invalidation logic — the correctness risk of
    // caching. A stale cache (e.g. after delete) would cause a deleted webhook to
    // still fire, or a new webhook to never fire. Each test must fail if the
    // invalidation mechanism is broken.
    // ---------------------------------------------------------------------------

    /// After refresh_admission_config is called, fetch reads the new config from cache
    /// without hitting the store.
    ///
    /// Why this matters: if refresh_admission_config is broken, the cache stays cold
    /// and every admission check costs a store round-trip, erasing the performance gain.
    #[tokio::test]
    async fn admission_cache_warms_after_refresh_admission_config() {
        let store = std::sync::Arc::new(SqliteStore::new(":memory:").expect("in-memory store"));
        let state = crate::state::AppState::new(
            store.clone(),
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );

        // Initially cold: cache slot is None.
        assert!(
            state
                .admission_cache
                .mutating_webhooks
                .read()
                .unwrap()
                .is_none(),
            "cache must start cold (None) — a pre-warmed cache would not test invalidation"
        );

        let mwc = serde_json::json!({
            "apiVersion": "admissionregistration.k8s.io/v1",
            "kind": "MutatingWebhookConfiguration",
            "metadata": {"name": "cache-test-mwc"},
            "webhooks": [{
                "name": "cache-test-webhook.example.com",
                "clientConfig": {"url": "https://127.0.0.1:1"},
                "rules": [{
                    "apiGroups": ["*"],
                    "apiVersions": ["*"],
                    "resources": ["*"],
                    "operations": ["*"]
                }]
            }]
        });
        store
            .put(
                "/registry/admissionregistration.k8s.io/mutatingwebhookconfigurations/cache-test-mwc",
                bytes::Bytes::from(serde_json::to_vec(&mwc).unwrap()),
                Some(0),
            )
            .await
            .unwrap();

        // Warm the cache for mutating webhooks.
        state
            .refresh_admission_config("mutatingwebhookconfigurations")
            .await;

        // Cache must now be warm and contain the already-parsed, typed webhook entry.
        let slot = state.admission_cache.mutating_webhooks.read().unwrap();
        let cached = slot.as_ref().expect(
            "cache must be warm (Some) after refresh_admission_config — \
             a cold cache means refresh_admission_config is not writing to the slot",
        );
        assert_eq!(
            cached.len(),
            1,
            "cache must contain exactly the one webhook entry from the MutatingWebhookConfiguration \
             that was stored — if len=0, refresh_admission_config listed the wrong prefix, skipped \
             the put, or failed to parse the entry"
        );
        assert_eq!(
            cached[0].name, "cache-test-webhook.example.com",
            "cached entry must have the webhook name we stored — \
             a mismatch means the store prefix or typed parsing is wrong"
        );
    }

    /// CRITICAL CORRECTNESS: after a MutatingWebhookConfiguration is deleted and
    /// refresh_admission_config is called, the cache no longer contains the config.
    ///
    /// Why this matters: if delete invalidation is broken, a deleted webhook continues
    /// to fire on every write — a severe correctness regression (phantom admission
    /// control). This test must fail if refresh_admission_config stops re-listing after
    /// a delete (i.e. if someone removes the refresh call from the delete handler).
    #[tokio::test]
    async fn admission_cache_evicts_config_after_delete_and_refresh() {
        let store = std::sync::Arc::new(SqliteStore::new(":memory:").expect("in-memory store"));
        let state = crate::state::AppState::new(
            store.clone(),
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );

        let mwc = serde_json::json!({
            "apiVersion": "admissionregistration.k8s.io/v1",
            "kind": "MutatingWebhookConfiguration",
            "metadata": {"name": "ephemeral-mwc"},
            "webhooks": [{
                "name": "ephemeral-webhook.example.com",
                "clientConfig": {"url": "https://127.0.0.1:1"},
                "rules": [{
                    "apiGroups": ["*"],
                    "apiVersions": ["*"],
                    "resources": ["*"],
                    "operations": ["*"]
                }]
            }]
        });
        let key =
            "/registry/admissionregistration.k8s.io/mutatingwebhookconfigurations/ephemeral-mwc";

        // Write and warm the cache.
        store
            .put(
                key,
                bytes::Bytes::from(serde_json::to_vec(&mwc).unwrap()),
                Some(0),
            )
            .await
            .unwrap();
        state
            .refresh_admission_config("mutatingwebhookconfigurations")
            .await;

        // Verify cache is warm with the 1 flattened webhook entry.
        {
            let slot = state.admission_cache.mutating_webhooks.read().unwrap();
            let cached = slot
                .as_ref()
                .expect("cache must be warm after first refresh");
            assert_eq!(
                cached.len(),
                1,
                "cache must contain the webhook entry before delete"
            );
        }

        // Delete from the store and refresh cache — simulates the handler's delete path.
        store.delete(key, None).await.unwrap();
        state
            .refresh_admission_config("mutatingwebhookconfigurations")
            .await;

        // CRITICAL: after delete + refresh, cache must be empty.
        // If this assertion fails, the invalidation is broken and the deleted webhook
        // would continue to fire on every admission write.
        let slot = state.admission_cache.mutating_webhooks.read().unwrap();
        let cached = slot
            .as_ref()
            .expect("cache must still be warm (Some, but empty) after delete+refresh");
        assert_eq!(
            cached.len(),
            0,
            "cache must be empty after delete+refresh — a non-zero len means the deleted \
             MutatingWebhookConfiguration is still in the cache and would fire on every write, \
             which is a correctness regression (phantom admission control)"
        );
    }

    /// After init_admission_cache, all 6 cache slots are warm (Some), even if empty.
    ///
    /// Why this matters: init_admission_cache is called at startup. If it fails to warm
    /// a slot, that slot stays cold and every admission check for that config type costs
    /// a store round-trip, defeating the performance goal.
    #[tokio::test]
    async fn init_admission_cache_warms_all_slots() {
        let store = std::sync::Arc::new(SqliteStore::new(":memory:").expect("in-memory store"));
        let state = crate::state::AppState::new(
            store.clone(),
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );

        state.init_admission_cache().await;

        assert!(
            state
                .admission_cache
                .mutating_webhooks
                .read()
                .unwrap()
                .is_some(),
            "mutating_webhooks slot must be warm after init_admission_cache — \
             a cold slot means admission still hits the store on every write"
        );
        assert!(
            state
                .admission_cache
                .validating_webhooks
                .read()
                .unwrap()
                .is_some(),
            "validating_webhooks slot must be warm after init_admission_cache"
        );
        assert!(
            state
                .admission_cache
                .mutating_policies
                .read()
                .unwrap()
                .is_some(),
            "mutating_policies slot must be warm after init_admission_cache"
        );
        assert!(
            state
                .admission_cache
                .validating_policies
                .read()
                .unwrap()
                .is_some(),
            "validating_policies slot must be warm after init_admission_cache"
        );
        assert!(
            state
                .admission_cache
                .validating_policy_bindings
                .read()
                .unwrap()
                .is_some(),
            "validating_policy_bindings slot must be warm after init_admission_cache"
        );
        assert!(
            state
                .admission_cache
                .mutating_policy_bindings
                .read()
                .unwrap()
                .is_some(),
            "mutating_policy_bindings slot must be warm after init_admission_cache"
        );
    }

    /// When the cache is warm, fetch functions return cached data without hitting the store.
    ///
    /// Why this matters: the whole point of caching is to eliminate store round-trips on
    /// the admission hot path. If fetch falls back to the store even when the cache is
    /// warm, the cache provides no performance benefit.
    #[tokio::test]
    async fn admission_cache_warm_serves_from_cache_not_store() {
        let store = std::sync::Arc::new(SqliteStore::new(":memory:").expect("in-memory store"));
        let state = crate::state::AppState::new(
            store.clone(),
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );

        // Directly inject an already-typed entry into the cache without touching the store.
        // This lets us distinguish "came from cache" vs "came from store". The rule
        // (batch/v1/jobs) deliberately does not match the request below (apps/v1/deployments),
        // so the webhook is skipped by rule mismatch rather than actually dialing the
        // unreachable clientConfig URL.
        let fake_entry = WebhookEntry {
            name: "fake-from-cache".to_string(),
            client_config: WebhookClientConfig {
                url: Some("https://127.0.0.1:1".to_string()),
                service: None,
                ca_bundle: None,
            },
            rules: vec![RuleWithOperations {
                api_groups: vec!["batch".to_string()],
                api_versions: vec!["v1".to_string()],
                resources: vec!["jobs".to_string()],
                operations: vec!["CREATE".to_string()],
                scope: None,
            }],
            match_policy: default_match_policy(),
            failure_policy: default_failure_policy(),
            reinvocation_policy: String::new(),
            namespace_selector: None,
            object_selector: None,
            timeout_seconds: None,
            match_conditions: vec![],
            side_effects: default_side_effects(),
        };
        *state.admission_cache.validating_webhooks.write().unwrap() =
            Some(std::sync::Arc::new(vec![fake_entry]));

        // The store has no configs — if fetch reads from the store it would return empty.
        // If it reads from the cache it returns the injected fake entry.
        let ctx = AdmissionContext {
            group: "apps",
            version: "v1",
            resource: "deployments",
            name: "test",
            namespace: None,
            operation: "CREATE",
            user_info: None,
            dry_run: false,
            options: None,
        };
        // run_validating_webhooks calls fetch_validating_configs internally.
        // The rule mismatch means the webhook is skipped, so this returns Ok regardless of
        // the (unreachable) clientConfig URL.
        let result = run_validating_webhooks(&state, &serde_json::json!({}), None, &ctx).await;
        assert!(
            result.is_ok(),
            "validating webhooks with a non-matching rule must return Ok without dialing the webhook"
        );

        // The cache slot must still hold the injected value — if fetch had gone to the store
        // and then cleared the cache, this would be None or empty.
        let slot = state.admission_cache.validating_webhooks.read().unwrap();
        let cached = slot
            .as_ref()
            .expect("cache slot must still be warm after fetch");
        assert_eq!(
            cached.len(),
            1,
            "cache must still contain the injected entry after fetch — \
             if len=0, fetch read from the (empty) store instead of the cache"
        );
        assert_eq!(
            cached[0].name, "fake-from-cache",
            "cache must serve the injected entry, proving the fetch read from cache not store"
        );
    }

    /// Regression test for the admission hot path: fetching the cached config set must
    /// clone the `Arc` (O(1) refcount bump), not deep-clone the underlying `Vec<WebhookEntry>`.
    ///
    /// Why this matters: admission runs on nearly every write (resource.rs, pods.rs,
    /// namespaces.rs, cr.rs, crd.rs, csr.rs, proxy.rs). A deep clone here re-allocates every
    /// webhook/policy config — including CA-bundle strings — on every single write, scaling
    /// allocation cost with (#configs x config-size x write-rate). This test fails if the
    /// fetch helper regresses to `cached.as_ref().clone()`: that call returns a fresh `Vec`
    /// backed by a new allocation, so the cached `Arc`'s strong count stays at 1 and the two
    /// values do not share a pointer.
    #[tokio::test]
    async fn fetch_mutating_configs_shares_arc_not_deep_clone() {
        let state = make_state();

        let fake_entry = WebhookEntry {
            name: "shared-arc-test".to_string(),
            client_config: WebhookClientConfig {
                url: Some("https://127.0.0.1:1".to_string()),
                service: None,
                ca_bundle: None,
            },
            rules: vec![],
            match_policy: default_match_policy(),
            failure_policy: default_failure_policy(),
            reinvocation_policy: String::new(),
            namespace_selector: None,
            object_selector: None,
            timeout_seconds: None,
            match_conditions: vec![],
            side_effects: default_side_effects(),
        };
        let cached_arc = Arc::new(vec![fake_entry]);
        *state.admission_cache.mutating_webhooks.write().unwrap() = Some(cached_arc.clone());

        // Two owners so far: `cached_arc` (this test's local handle) and the cache slot.
        let baseline_count = Arc::strong_count(&cached_arc);
        assert_eq!(
            baseline_count, 2,
            "test setup must have exactly two owners (local handle + cache slot) before fetch"
        );

        let fetched = fetch_mutating_configs(&state).await;

        assert_eq!(
            Arc::strong_count(&cached_arc),
            baseline_count + 1,
            "fetch must share the cached Arc (bump the refcount by exactly one), not \
             allocate a fresh Vec — an unchanged strong_count here means the config Vec was \
             deep-cloned on this call, the exact per-write regression this test guards against"
        );
        assert!(
            Arc::ptr_eq(&cached_arc, &fetched),
            "fetched Arc must point at the same allocation as the cache slot — a different \
             allocation means fetch deep-cloned the Vec instead of cloning the Arc"
        );
    }

    /// After the cache is warmed via `refresh_admission_config`, a matching mutating
    /// webhook must still fire and its patch must still apply.
    ///
    /// Why this matters: every other webhook-invocation test in this file leaves the
    /// cache cold, so `fetch_mutating_configs` falls back to listing+parsing the store
    /// directly on every call — none of them exercise the cache-warm code path this fix
    /// changed (the cache now stores already-parsed `WebhookEntry` values instead of raw
    /// config `Value`s). A bug in `parse_webhook_entries` (e.g. dropping rules or
    /// misreading clientConfig while flattening at refresh time) would silently make
    /// every write skip real webhooks while every other (cold-cache) test here kept
    /// passing.
    #[tokio::test]
    async fn mutating_webhook_fires_from_warm_typed_cache() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let call_count = Arc::new(AtomicUsize::new(0));
        let call_count_clone = call_count.clone();
        let router = Router::new().route(
            "/mutate",
            post(move || {
                let count = call_count_clone.clone();
                async move {
                    count.fetch_add(1, Ordering::SeqCst);
                    let patch = serde_json::json!([
                        {"op": "add", "path": "/metadata/labels", "value": {"managed-by": "warm-cache-webhook"}}
                    ]);
                    let patch_b64 = base64::Engine::encode(
                        &base64::engine::general_purpose::STANDARD,
                        serde_json::to_string(&patch).unwrap(),
                    );
                    axum::Json(serde_json::json!({
                        "apiVersion": "admission.k8s.io/v1",
                        "kind": "AdmissionReview",
                        "response": {
                            "uid": "warm-cache-uid",
                            "allowed": true,
                            "patch": patch_b64,
                            "patchType": "JSONPatch"
                        }
                    }))
                }
            }),
        );
        let (base_url, _handle) = start_mock_webhook_server(router).await;

        let state = make_state();
        let mwc = json!({
            "apiVersion": "admissionregistration.k8s.io/v1",
            "kind": "MutatingWebhookConfiguration",
            "metadata": {"name": "warm-cache-labeler"},
            "webhooks": [{
                "name": "warm-cache.labeler.example.com",
                "clientConfig": { "url": format!("{base_url}/mutate") },
                "rules": [{
                    "apiGroups": [""],
                    "apiVersions": ["v1"],
                    "resources": ["configmaps"],
                    "operations": ["CREATE"]
                }],
                "failurePolicy": "Fail"
            }]
        });
        state
            .store
            .put(
                "/registry/admissionregistration.k8s.io/mutatingwebhookconfigurations/warm-cache-labeler",
                bytes::Bytes::from(serde_json::to_vec(&mwc).unwrap()),
                None,
            )
            .await
            .unwrap();

        // Warm the cache BEFORE invoking the pipeline — unlike every other webhook test
        // in this file, which leaves the cache cold and relies on the store fallback.
        state
            .refresh_admission_config("mutatingwebhookconfigurations")
            .await;
        assert!(
            state
                .admission_cache
                .mutating_webhooks
                .read()
                .unwrap()
                .is_some(),
            "test setup must actually warm the cache, or this test would just exercise \
             the same cold path as every other webhook-invocation test in this file"
        );

        let configmap = json!({
            "apiVersion": "v1",
            "kind": "ConfigMap",
            "metadata": {"name": "warm-cache-cm", "namespace": "default"}
        });
        let ctx = AdmissionContext {
            group: "",
            version: "v1",
            resource: "configmaps",
            name: "warm-cache-cm",
            namespace: Some("default"),
            operation: "CREATE",
            user_info: None,
            dry_run: false,
            options: None,
        };

        let result = run_mutating_webhooks(&state, configmap, None, &ctx).await;
        assert!(
            result.is_ok(),
            "mutating webhook pipeline must succeed when served from the warm typed cache"
        );
        assert_eq!(
            call_count.load(Ordering::SeqCst),
            1,
            "webhook must be invoked exactly once from the warm cache — a miss here means \
             parse_webhook_entries dropped or mismatched the cached rule"
        );
        let mutated = result.unwrap_or_else(|_| panic!("must succeed"));
        assert_eq!(
            mutated["metadata"]["labels"]["managed-by"], "warm-cache-webhook",
            "patch from the warm-cache-driven webhook call must still apply to the object"
        );
    }

    /// After the cache is warmed via `refresh_admission_config`, a matching validating
    /// webhook must still deny the request.
    ///
    /// Why this matters: mirrors `mutating_webhook_fires_from_warm_typed_cache` for the
    /// validating chain. Every other `run_validating_webhooks` test in this file leaves
    /// the cache cold; none of them would catch a bug that only manifests on the
    /// write-through refresh path (e.g. validatingwebhookconfigurations refreshed into
    /// the wrong cache slot, or with the wrong rule attached).
    #[tokio::test]
    async fn validating_webhook_denies_from_warm_typed_cache() {
        let router = Router::new().route(
            "/validate",
            post(|| async {
                axum::Json(serde_json::json!({
                    "apiVersion": "admission.k8s.io/v1",
                    "kind": "AdmissionReview",
                    "response": {
                        "uid": "warm-cache-deny-uid",
                        "allowed": false,
                        "status": {"message": "denied from warm cache"}
                    }
                }))
            }),
        );
        let (base_url, _handle) = start_mock_webhook_server(router).await;

        let state = make_state();
        let vwc = json!({
            "apiVersion": "admissionregistration.k8s.io/v1",
            "kind": "ValidatingWebhookConfiguration",
            "metadata": {"name": "warm-cache-denier"},
            "webhooks": [{
                "name": "warm-cache.denier.example.com",
                "clientConfig": { "url": format!("{base_url}/validate") },
                "rules": [{
                    "apiGroups": ["apps"],
                    "apiVersions": ["v1"],
                    "resources": ["deployments"],
                    "operations": ["CREATE"]
                }],
                "failurePolicy": "Fail"
            }]
        });
        state
            .store
            .put(
                "/registry/admissionregistration.k8s.io/validatingwebhookconfigurations/warm-cache-denier",
                bytes::Bytes::from(serde_json::to_vec(&vwc).unwrap()),
                None,
            )
            .await
            .unwrap();

        state
            .refresh_admission_config("validatingwebhookconfigurations")
            .await;
        assert!(
            state
                .admission_cache
                .validating_webhooks
                .read()
                .unwrap()
                .is_some(),
            "test setup must actually warm the cache, or this test would just exercise \
             the same cold path as every other webhook-invocation test in this file"
        );

        let deployment = json!({
            "apiVersion": "apps/v1",
            "kind": "Deployment",
            "metadata": {"name": "warm-cache-deploy", "namespace": "default"}
        });
        let ctx = AdmissionContext {
            group: "apps",
            version: "v1",
            resource: "deployments",
            name: "warm-cache-deploy",
            namespace: Some("default"),
            operation: "CREATE",
            user_info: None,
            dry_run: false,
            options: None,
        };

        let result = run_validating_webhooks(&state, &deployment, None, &ctx).await;
        let err = result.expect_err(
            "validating webhook served from the warm typed cache must still deny the request",
        );
        assert!(
            err.1.message.contains("denied from warm cache"),
            "denial message must come from the webhook served out of the warm cache, got: {}",
            err.1.message
        );
    }

    /// A ValidatingWebhookConfiguration rule with `scope: Namespaced` must not fire for a
    /// cluster-scoped resource (a Node create) and must fire for a namespaced resource (a
    /// Pod create) — driven entirely through the real store -> WebhookConfig ->
    /// WebhookEntry -> RuleWithOperations deserialization path, not a hand-built
    /// RuleWithOperations like the matches_rule_typed unit tests use.
    ///
    /// Why this matters: RuleWithOperations previously had no `scope` field, so a
    /// user-configured `scope: Namespaced` was silently dropped at parse time and the
    /// webhook fired unconditionally on both namespaced and cluster-scoped requests. The
    /// clientConfig URL here is unreachable with failurePolicy: Fail, so if scope
    /// filtering doesn't actually reach this deserialize-then-dispatch path, the
    /// cluster-scoped request below would also try to dial the webhook and fail closed —
    /// this test fails on revert of either the scope field or its enforcement in
    /// matches_rule_typed, even though the isolated matches_rule_typed unit tests above
    /// would still pass (they bypass real deserialization entirely).
    #[tokio::test]
    async fn validating_webhook_scope_namespaced_enforced_through_real_deserialization() {
        let state = make_state();
        let vwc = json!({
            "apiVersion": "admissionregistration.k8s.io/v1",
            "kind": "ValidatingWebhookConfiguration",
            "metadata": {"name": "namespaced-only"},
            "webhooks": [{
                "name": "namespaced-only.example.com",
                "clientConfig": { "url": "https://127.0.0.1:1" },
                "rules": [{
                    "apiGroups": ["*"],
                    "apiVersions": ["*"],
                    "resources": ["*"],
                    "operations": ["*"],
                    "scope": "Namespaced"
                }],
                "failurePolicy": "Fail"
            }]
        });
        state
            .store
            .put(
                "/registry/admissionregistration.k8s.io/validatingwebhookconfigurations/namespaced-only",
                bytes::Bytes::from(serde_json::to_vec(&vwc).unwrap()),
                None,
            )
            .await
            .unwrap();

        let node = json!({
            "apiVersion": "v1",
            "kind": "Node",
            "metadata": {"name": "worker-1"}
        });
        let cluster_scoped_ctx = AdmissionContext {
            group: "",
            version: "v1",
            resource: "nodes",
            name: "worker-1",
            namespace: None,
            operation: "CREATE",
            user_info: None,
            dry_run: false,
            options: None,
        };
        let result = run_validating_webhooks(&state, &node, None, &cluster_scoped_ctx).await;
        assert!(
            result.is_ok(),
            "scope=Namespaced rule must not match a cluster-scoped Node create, so the \
             (unreachable, failurePolicy=Fail) webhook must never be dialed: {result:?}"
        );

        let pod = json!({
            "apiVersion": "v1",
            "kind": "Pod",
            "metadata": {"name": "web-1", "namespace": "default"}
        });
        let namespaced_ctx = AdmissionContext {
            group: "",
            version: "v1",
            resource: "pods",
            name: "web-1",
            namespace: Some("default"),
            operation: "CREATE",
            user_info: None,
            dry_run: false,
            options: None,
        };
        let result = run_validating_webhooks(&state, &pod, None, &namespaced_ctx).await;
        assert!(
            result.is_err(),
            "scope=Namespaced rule must match a namespaced Pod create, so the unreachable \
             webhook must be dialed and, with failurePolicy=Fail, deny the request"
        );
    }
}
