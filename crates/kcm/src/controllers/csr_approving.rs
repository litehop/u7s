//! Auto-approves kubelet client certificate requests, after a SubjectAccessReview on the
//! requester: `kubernetes.io/kube-apiserver-client-kubelet` requests that match the kubelet client
//! rules are approved when the requester may `create` the `selfnodeclient` subresource (a node
//! renewing its own certificate: the requester's name is the CSR's CN) or the `nodeclient`
//! subresource (a bootstrapping node).
//!
//! Matches upstream's `csrapproving` sarapprove recognisers. It never denies, and it does not touch
//! `kubernetes.io/kubelet-serving`: the apiserver approves those itself.

use super::Ctx;
use crate::{
    api::{api_error, get_json},
    csr::{self, parse_spec_request, validate_kubelet_client, NarrowCsr, Parsed, CSR_PATH},
    informer::{Config, Event, Object},
    workqueue,
};
use hyper::{Method, StatusCode};
use std::future::Future;
use crate::client::ApiClient;
use serde_json::{json, Value};

pub const NAME: &str = "certificatesigningrequest-approving-controller";
/// Upstream runs five workers.
const WORKERS: usize = 5;
const SAR_PATH: &str = "/apis/authorization.k8s.io/v1/subjectaccessreviews";

/// A recogniser the CSR matched: the `certificatesigningrequests/<subresource>` the requester
/// must be allowed to `create`.
#[derive(Debug, PartialEq, Clone, Copy)]
pub struct Recognized {
    pub subresource: &'static str,
    pub message: &'static str,
}

const SELF_NODE_CLIENT: Recognized = Recognized {
    subresource: "selfnodeclient",
    message: "Auto approving self kubelet client certificate after SubjectAccessReview.",
};
const NODE_CLIENT: Recognized = Recognized {
    subresource: "nodeclient",
    message: "Auto approving kubelet client certificate after SubjectAccessReview.",
};

/// The recognisers `csr` matches, `selfnodeclient` first, as upstream tries them. Empty when
/// there is nothing to approve: already issued, already approved or denied, or not a kubelet
/// client request.
pub fn recognize(csr: &NarrowCsr, parsed: &Parsed) -> Vec<Recognized> {
    let node_client = csr.spec.signer_name == csr::KUBELET_CLIENT
        && validate_kubelet_client(parsed, &csr.usages()).is_ok();
    let mut out = Vec::new();
    if node_client && csr.spec.username == parsed.common_name {
        out.push(SELF_NODE_CLIENT);
    }
    if node_client {
        out.push(NODE_CLIENT);
    }
    out
}

fn settled(csr: &NarrowCsr) -> bool {
    !csr.status.certificate.is_empty() || csr.has_condition("Approved") || csr.has_condition("Denied")
}

fn review(csr: &NarrowCsr, r: Recognized) -> Value {
    json!({
        "apiVersion": "authorization.k8s.io/v1", "kind": "SubjectAccessReview",
        "spec": {
            "user": csr.spec.username, "uid": csr.spec.uid,
            "groups": csr.spec.groups, "extra": csr.spec.extra,
            "resourceAttributes": {
                "group": "certificates.k8s.io", "resource": "certificatesigningrequests",
                "verb": "create", "subresource": r.subresource, "version": "*",
            },
        },
    })
}

pub async fn run(ctx: Ctx) -> Result<(), String> {
    let q = workqueue::queue();
    let csrs = ctx.informers.informer::<NarrowCsr>(Config::new(CSR_PATH));
    let q_c = q.clone();
    csrs.subscribe(move |ev| {
        if let Event::Applied { new, .. } = ev {
            q_c.add(new.name());
        }
    });
    csrs.wait_synced().await?;
    let (client, csrs) = (&ctx.client, &csrs);
    workqueue::serve(NAME, q, WORKERS, workqueue::RETRY, |name| async move {
        let Some(csr) = csrs.get("", &name) else {
            return Ok(());
        };
        sync_csr(
            &csr,
            |r| allowed(client, &csr, r),
            |r| approve(client, &name, &csr.metadata.uid, r.message),
        )
        .await
    })
    .await
}

/// A requester the SubjectAccessReview denies is final, not an error: upstream ignores it, so it
/// is not requeued and the review is not re-issued with backoff.
async fn sync_csr<A, AF, P, PF>(csr: &NarrowCsr, allowed: A, approve: P) -> Result<(), String>
where
    A: Fn(Recognized) -> AF,
    AF: Future<Output = Result<bool, String>>,
    P: Fn(Recognized) -> PF,
    PF: Future<Output = Result<(), String>>,
{
    if settled(csr) {
        return Ok(());
    }
    let name = csr.name();
    let parsed = parse_spec_request(&csr.spec.request)
        .map_err(|e| format!("unable to parse csr {name:?}: {e}"))?;
    let recognized = recognize(csr, &parsed);
    for r in &recognized {
        if allowed(*r).await? {
            return approve(*r).await;
        }
    }
    if !recognized.is_empty() {
        let tried: Vec<_> = recognized.iter().map(|r| r.subresource).collect();
        tracing::info!(
            "recognized csr {name:?} as {tried:?} but subject access review was not approved"
        );
    }
    Ok(())
}

async fn allowed(client: &ApiClient, csr: &NarrowCsr, r: Recognized) -> Result<bool, String> {
    let (st, body) = client
        .request(Method::POST, SAR_PATH, Some(review(csr, r).to_string()))
        .await
        .map_err(|e| format!("POST {SAR_PATH}: {e:#}"))?;
    if !st.is_success() {
        return Err(api_error(&format!("POST {SAR_PATH}"), st, &body));
    }
    let v: Value = serde_json::from_str(&body).map_err(|e| format!("{SAR_PATH}: {e}"))?;
    Ok(v["status"]["allowed"].as_bool().unwrap_or(false))
}

/// Appends `Approved` to the live CSR through `/approval`, unless it was settled meanwhile or
/// replaced by a same-named CSR with another UID.
async fn approve(
    client: &ApiClient,
    name: &str,
    uid: &str,
    message: &str,
) -> Result<(), String> {
    let path = format!("{CSR_PATH}/{name}");
    let url = format!("{path}/approval");
    approve_live(
        uid,
        message,
        &url,
        get_json(client, &path),
        |body| async {
            client
                .request(Method::PUT, &url, Some(body))
                .await
                .map_err(|e| format!("PUT {url}: {e:#}"))
        },
    )
    .await
}

async fn approve_live<PF>(
    uid: &str,
    message: &str,
    url: &str,
    get: impl Future<Output = Result<Option<Value>, String>>,
    put: impl FnOnce(String) -> PF,
) -> Result<(), String>
where
    PF: Future<Output = Result<(StatusCode, String), String>>,
{
    let Some(mut live) = get.await? else {
        return Ok(());
    };
    if !add_approval(&mut live, uid, message) {
        return Ok(());
    }
    // The body keeps live's metadata.resourceVersion: that is what turns a delete+recreate or
    // change after the UID check into a 409 instead of approving the new object.
    let (st, body) = put(live.to_string()).await?;
    if st.is_success() || st == StatusCode::NOT_FOUND {
        Ok(())
    } else {
        Err(format!(
            "error updating approval for csr: {}",
            api_error(&format!("PUT {url}"), st, &body)
        ))
    }
}

/// False when `live` is not the judged CSR (`uid`), or already has a certificate, an approval or
/// a denial.
pub fn add_approval(live: &mut Value, uid: &str, message: &str) -> bool {
    if !csr::is_same_object(live, uid) {
        return false;
    }
    let mut conds = live["status"]["conditions"].as_array().cloned().unwrap_or_default();
    let decided = conds.iter().any(|c| c["type"] == "Approved" || c["type"] == "Denied");
    if decided || live["status"]["certificate"].as_str().is_some_and(|c| !c.is_empty()) {
        return false;
    }
    conds.push(json!({
        "type": "Approved", "status": "True", "reason": "AutoApproved", "message": message,
    }));
    live["status"]["conditions"] = Value::Array(conds);
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::csr::testing::csr_pem;
    use base64::{engine::general_purpose::STANDARD, Engine};

    fn csr(signer: &str, username: &str, usages: &[&str], pem: &str) -> NarrowCsr {
        serde_json::from_value(json!({
            "metadata": {"name": "c"},
            "spec": {"request": STANDARD.encode(pem), "signerName": signer,
                "usages": usages, "username": username, "groups": ["system:nodes"]},
        }))
        .unwrap()
    }

    const CLIENT: [&str; 2] = ["digital signature", "client auth"];

    fn recognized(c: &NarrowCsr) -> Vec<&'static str> {
        let parsed = parse_spec_request(&c.spec.request).unwrap();
        recognize(c, &parsed).iter().map(|r| r.subresource).collect()
    }

    #[test]
    fn a_node_renewing_its_own_certificate_is_selfnodeclient_then_nodeclient() {
        let pem = csr_pem("system:node:n1", &["system:nodes"], &[], &[]);
        let c = csr(csr::KUBELET_CLIENT, "system:node:n1", &CLIENT, &pem);
        assert_eq!(recognized(&c), ["selfnodeclient", "nodeclient"]);
    }

    #[test]
    fn a_bootstrapping_node_is_only_nodeclient() {
        let pem = csr_pem("system:node:n1", &["system:nodes"], &[], &[]);
        let c = csr(csr::KUBELET_CLIENT, "system:bootstrap:abcdef", &CLIENT, &pem);
        assert_eq!(
            recognized(&c),
            ["nodeclient"],
            "a bootstrap token user is not the node, so it must pass the nodeclient review"
        );
    }

    #[test]
    fn requests_the_kubelet_client_rules_reject_are_never_recognised() {
        let good = csr_pem("system:node:n1", &["system:nodes"], &[], &[]);
        let other_signer = csr(csr::API_SERVER_CLIENT, "system:node:n1", &CLIENT, &good);
        assert!(
            recognized(&other_signer).is_empty(),
            "only the kubelet client signer is auto-approved"
        );
        let serving = csr(csr::KUBELET_SERVING, "system:node:n1", &CLIENT, &good);
        assert!(recognized(&serving).is_empty(), "kubelet-serving belongs to the apiserver");
        let wrong_usage = csr(
            csr::KUBELET_CLIENT,
            "system:node:n1",
            &["digital signature", "client auth", "server auth"],
            &good,
        );
        assert!(recognized(&wrong_usage).is_empty());
        let admin = csr_pem("system:node:n1", &["system:masters"], &[], &[]);
        let c = csr(csr::KUBELET_CLIENT, "system:node:n1", &CLIENT, &admin);
        assert!(
            recognized(&c).is_empty(),
            "a request for O=system:masters must never reach a SubjectAccessReview"
        );
    }

    #[test]
    fn issued_approved_or_denied_requests_are_left_alone() {
        let pem = csr_pem("system:node:n1", &["system:nodes"], &[], &[]);
        let mut c = csr(csr::KUBELET_CLIENT, "system:node:n1", &CLIENT, &pem);
        assert!(!settled(&c));
        c.status.conditions = vec![csr::CsrCondition {
            type_: "Denied".into(),
            status: "True".into(),
            ..Default::default()
        }];
        assert!(settled(&c), "an operator's denial must not be overridden");
    }

    #[test]
    fn review_carries_the_requesters_identity_not_the_controllers() {
        let pem = csr_pem("system:node:n1", &["system:nodes"], &[], &[]);
        let c = csr(csr::KUBELET_CLIENT, "system:bootstrap:abcdef", &CLIENT, &pem);
        let r = review(&c, NODE_CLIENT);
        assert_eq!(r["spec"]["user"], "system:bootstrap:abcdef");
        assert_eq!(r["spec"]["resourceAttributes"]["subresource"], "nodeclient");
        assert_eq!(r["spec"]["resourceAttributes"]["verb"], "create");
    }

    #[test]
    fn approval_is_appended_once_and_never_over_a_decision() {
        let meta = json!({"uid": "u1"});
        let mut live =
            json!({"metadata": meta, "status": {"conditions": [{"type": "Foo", "status": "True"}]}});
        assert!(add_approval(&mut live, "u1", "m"));
        assert_eq!(live["status"]["conditions"][1]["type"], "Approved");
        assert_eq!(live["status"]["conditions"][1]["reason"], "AutoApproved");
        assert!(!add_approval(&mut live, "u1", "m"), "already approved");
        let mut denied = json!({"metadata": meta, "status": {"conditions": [{"type": "Denied"}]}});
        assert!(!add_approval(&mut denied, "u1", "m"));
        let mut issued = json!({"metadata": meta, "status": {"certificate": "abc"}});
        assert!(!add_approval(&mut issued, "u1", "m"));
    }

    #[test]
    fn a_recreated_request_with_the_same_name_is_not_approved_on_the_old_ones_review() {
        let mut recreated = json!({"metadata": {"uid": "new"}, "status": {}});
        assert!(
            !add_approval(&mut recreated, "old", "m"),
            "the review judged another request; approving this one would bypass authorization"
        );
        assert!(recreated["status"]["conditions"].is_null());
    }

    /// An apiserver stand-in for one CSR: a PUT is a 409 unless its resourceVersion is the stored one.
    fn put_like_apiserver(store: &std::cell::RefCell<Value>, body: &str) -> (StatusCode, String) {
        let sent: Value = serde_json::from_str(body).unwrap();
        let mut stored = store.borrow_mut();
        let rv = &sent["metadata"]["resourceVersion"];
        if !rv.is_null() && rv != &stored["metadata"]["resourceVersion"] {
            return (StatusCode::CONFLICT, "conflict".into());
        }
        *stored = sent;
        (StatusCode::OK, String::new())
    }

    #[tokio::test]
    async fn a_csr_recreated_between_get_and_put_conflicts_and_is_rejudged_not_approved() {
        let old = json!({"metadata": {"uid": "old", "resourceVersion": "1"}, "status": {}});
        let store = std::cell::RefCell::new(old.clone());
        let recreated = json!({"metadata": {"uid": "new", "resourceVersion": "2"}, "status": {}});
        let res = approve_live(
            "old",
            "m",
            "/approval",
            async { Ok(Some(old)) },
            |body| {
                *store.borrow_mut() = recreated.clone();
                std::future::ready(Ok(put_like_apiserver(&store, &body)))
            },
        )
        .await;
        assert!(res.is_err(), "a 409 must requeue so the CSR is judged again: {res:?}");
        assert_eq!(*store.borrow(), recreated, "the recreated CSR must not inherit the old approval");

        let live = store.borrow().clone();
        let retry = approve_live(
            "old",
            "m",
            "/approval",
            async { Ok(Some(live)) },
            |_| async { panic!("the recreated CSR has another UID and must not be written") },
        )
        .await;
        assert_eq!(retry, Ok(()));
    }

    #[tokio::test]
    async fn a_failed_subject_access_review_is_requeued_not_swallowed() {
        let pem = csr_pem("system:node:n1", &["system:nodes"], &[], &[]);
        let c = csr(csr::KUBELET_CLIENT, "system:bootstrap:abcdef", &CLIENT, &pem);
        for failure in ["HTTP 503 Service Unavailable", "timed out"] {
            let res = sync_csr(
                &c,
                |_| async { Err(format!("POST {SAR_PATH}: {failure}")) },
                |_| async { panic!("an unanswered review must not approve") },
            )
            .await;
            assert!(
                res.is_err(),
                "Ok would drop a legitimate node's CSR on a transient apiserver error: {failure}"
            );
        }
    }

    #[tokio::test]
    async fn a_denied_requester_is_ignored_not_requeued() {
        let pem = csr_pem("system:node:n1", &["system:nodes"], &[], &[]);
        let c = csr(csr::KUBELET_CLIENT, "system:bootstrap:abcdef", &CLIENT, &pem);
        let reviews = std::cell::Cell::new(0);
        let res = sync_csr(
            &c,
            |_| {
                reviews.set(reviews.get() + 1);
                async { Ok(false) }
            },
            |_| async { panic!("denied requester must not be approved") },
        )
        .await;
        assert_eq!(res, Ok(()), "Err would requeue with backoff and re-issue the SAR each time");
        assert_eq!(reviews.get(), 1);
    }
}
