use super::logic::*;
use super::*;
use serde_json::{json, Value};

fn pod(spec_claims: Value, statuses: Value, node: &str, phase: &str) -> Pod {
    serde_json::from_value(json!({
        "metadata": {"name": "web", "namespace": "ns", "uid": "pod-uid"},
        "spec": {"nodeName": node, "resourceClaims": spec_claims},
        "status": {"phase": phase, "resourceClaimStatuses": statuses},
    }))
    .unwrap()
}

fn template_claim() -> Value {
    json!([{"name": "gpu", "resourceClaimTemplateName": "gpu-tpl"}])
}

fn claim(owner_uid: Option<&str>, allocated: bool, reserved: &[&str]) -> Arc<Claim> {
    let owners = owner_uid.map(|u| {
        json!([{"apiVersion": "v1", "kind": "Pod", "name": "web", "uid": u, "controller": true}])
    });
    let reserved: Vec<_> = reserved
        .iter()
        .map(|u| json!({"resource": "pods", "name": "p", "uid": u}))
        .collect();
    Arc::new(
        serde_json::from_value(json!({
            "metadata": {"name": "web-gpu-x1", "namespace": "ns", "ownerReferences": owners},
            "status": {"allocation": allocated.then(|| json!({})), "reservedFor": reserved},
        }))
        .unwrap(),
    )
}

#[test]
fn template_claim_without_a_status_entry_needs_work_or_the_pod_never_starts() {
    let p = pod(template_claim(), json!([]), "", "Pending");
    assert!(
        pod_needs_work(&p, |_| None),
        "no ResourceClaim is created until a worker handles the pod"
    );
}

#[test]
fn template_claim_not_generated_needs_nothing() {
    let p = pod(template_claim(), json!([{"name": "gpu"}]), "", "Pending");
    assert!(!pod_needs_work(&p, |_| None));
    assert_eq!(
        resolve(p.dra.as_deref().unwrap(), &p.dra.as_ref().unwrap().claims[0]),
        Resolved::NotNeeded
    );
}

#[test]
fn recorded_claim_missing_from_the_cache_is_recreated() {
    let p = pod(template_claim(), json!([{"name": "gpu", "resourceClaimName": "web-gpu-x1"}]), "", "Pending");
    assert!(
        pod_needs_work(&p, |_| None),
        "a claim deleted behind the pod's back must be recreated, else the pod waits forever"
    );
}

#[test]
fn user_claim_missing_is_the_users_to_create() {
    let p = pod(json!([{"name": "gpu", "resourceClaimName": "mine"}]), json!([]), "", "Pending");
    assert!(!pod_needs_work(&p, |_| None));
}

#[test]
fn scheduled_pod_with_allocated_unreserved_claim_needs_a_reservation() {
    let p = pod(template_claim(), json!([{"name": "gpu", "resourceClaimName": "web-gpu-x1"}]), "n1", "Pending");
    assert!(pod_needs_work(&p, |_| Some(claim(Some("pod-uid"), true, &[]))));
    assert!(
        !pod_needs_work(&p, |_| Some(claim(Some("pod-uid"), true, &["pod-uid"]))),
        "already reserved: nothing to do"
    );
    assert!(
        !pod_needs_work(&p, |_| Some(claim(Some("pod-uid"), false, &[]))),
        "an unallocated claim has nothing to reserve"
    );
}

#[test]
fn unscheduled_pod_is_left_to_the_scheduler_for_reservation() {
    let p = pod(template_claim(), json!([{"name": "gpu", "resourceClaimName": "web-gpu-x1"}]), "", "Pending");
    assert!(!pod_needs_work(&p, |_| Some(claim(Some("pod-uid"), true, &[]))));
}

#[test]
fn generated_claim_of_another_pod_is_never_reserved_for_this_one() {
    let p = pod(template_claim(), json!([{"name": "gpu", "resourceClaimName": "web-gpu-x1"}]), "n1", "Pending");
    assert!(
        !pod_needs_work(&p, |_| Some(claim(Some("other"), true, &[]))),
        "reserving a stranger's claim would hand it another pod's devices"
    );
    assert!(!pod_needs_work(&p, |_| Some(claim(None, true, &[]))));
}

#[test]
fn deleting_pod_needs_no_work() {
    let mut p = pod(template_claim(), json!([]), "", "Pending");
    p.metadata.deletion_timestamp = Some(1);
    assert!(!pod_needs_work(&p, |_| None));
}

#[test]
fn pod_without_claims_is_not_tracked() {
    let p: Pod = serde_json::from_value(json!({"metadata": {"name": "p"}, "spec": {}})).unwrap();
    assert!(p.dra.is_none(), "plain pods must not pay for DRA state in the pod cache");
}

#[test]
fn reservations_are_released_only_once_the_pod_can_no_longer_run() {
    let running = pod(template_claim(), json!([]), "n1", "Running");
    assert!(pod_may_run(&running, false));
    assert!(!pod_may_run(&running, true), "a deleted pod frees its claims");
    for phase in ["Succeeded", "Failed"] {
        let done = pod(template_claim(), json!([]), "n1", phase);
        assert!(!pod_may_run(&done, false), "a {phase} pod never runs again");
        assert!(is_pod_done(&done));
    }
    let mut unscheduled = pod(template_claim(), json!([]), "", "Pending");
    unscheduled.metadata.deletion_timestamp = Some(1);
    assert!(is_pod_done(&unscheduled), "deleted before scheduling: it never ran");
    let mut draining = pod(template_claim(), json!([]), "n1", "Running");
    draining.metadata.deletion_timestamp = Some(1);
    assert!(
        !is_pod_done(&draining),
        "a deleting pod on a node may still run its containers"
    );
}

#[test]
fn claims_of_a_pod_include_the_extended_resource_claim() {
    let p: Pod = serde_json::from_value(json!({
        "metadata": {"name": "p", "namespace": "ns"},
        "spec": {"resourceClaims": [{"name": "a", "resourceClaimName": "mine"}]},
        "status": {"extendedResourceClaimStatus": {"resourceClaimName": "ext-1"}},
    }))
    .unwrap();
    assert_eq!(pod_claims(&p), ["mine", "ext-1"]);
    assert!(references_claim(&p, "mine"));
    assert!(!references_claim(&p, "ext-1"), "only spec claims wake the pod on claim changes");
}

#[test]
fn extended_claim_alone_keeps_the_pod_tracked_for_cleanup() {
    let p: Pod = serde_json::from_value(json!({
        "metadata": {"name": "p"}, "spec": {},
        "status": {"extendedResourceClaimStatus": {"resourceClaimName": "ext-1"}},
    }))
    .unwrap();
    assert!(p.dra.is_some());
}

#[test]
fn generated_name_keeps_both_parts_within_the_name_limit() {
    assert_eq!(generate_name("web", "gpu"), "web-gpu-");
    let long = "p".repeat(50);
    let n = generate_name(&long, "gpu-claim-with-a-long-name");
    assert!(n.len() <= 57, "{n}: apiserver adds a hyphen and 5 characters to 63");
    assert!(n.starts_with('p') && n.contains("-gpu"), "{n}: truncating only the end would lose the claim name");
}

#[test]
fn generated_claim_is_controlled_by_the_pod_and_tied_to_the_pod_claim() {
    let p = pod(template_claim(), json!([]), "", "Pending");
    let tpl = json!({
        "metadata": {"labels": {"a": "b"}, "annotations": {"x": "y"}},
        "spec": {"devices": {"requests": [{"name": "r"}]}}});
    let c = claim_body(&p, "gpu", &tpl);
    assert_eq!(c["metadata"]["generateName"], "web-gpu-");
    let o = &c["metadata"]["ownerReferences"][0];
    assert_eq!((&o["kind"], &o["uid"], &o["controller"]), (&json!("Pod"), &json!("pod-uid"), &json!(true)));
    assert_eq!(
        c["metadata"]["annotations"],
        json!({"x": "y", POD_CLAIM_ANNOTATION: "gpu"}),
        "the annotation lets a retry find the claim a failed status update orphaned"
    );
    assert_eq!(c["metadata"]["labels"], json!({"a": "b"}));
    assert_eq!(c["spec"], tpl["spec"]);
}

#[test]
fn status_apply_keeps_recorded_claims_and_drops_ungenerated_ones() {
    let p = pod(
        json!([{"name": "a", "resourceClaimTemplateName": "t"}, {"name": "b", "resourceClaimTemplateName": "t"}, {"name": "c", "resourceClaimTemplateName": "t"}]),
        json!([{"name": "b", "resourceClaimName": "web-b-1"}, {"name": "a"}]),
        "",
        "Pending",
    );
    let body = status_apply_body(&p, &[("c".into(), "web-c-1".into())]);
    assert_eq!(
        body["status"]["resourceClaimStatuses"],
        json!([{"name": "b", "resourceClaimName": "web-b-1"}, {"name": "c", "resourceClaimName": "web-c-1"}]),
        "an apply that omitted recorded claims would release this manager's ownership of them"
    );
    assert_eq!(body["metadata"], json!({"name": "web", "namespace": "ns"}));
}

#[test]
fn claim_shape_reads_owner_annotation_and_reservations() {
    let c: Claim = serde_json::from_value(json!({"metadata": {
        "name": "c", "namespace": "ns", "finalizers": ["x", FINALIZER],
        "annotations": {POD_CLAIM_ANNOTATION: "gpu", "other": "v"},
        "ownerReferences": [{"apiVersion": "v1", "kind": "Pod", "name": "web", "uid": "u", "controller": true}]},
        "status": {"allocation": {"devices": {}}, "reservedFor": [
            {"resource": "pods", "name": "web", "uid": "u"},
            {"apiGroup": "scheduling.k8s.io", "resource": "podgroups", "name": "g", "uid": "g1"}]}}))
    .unwrap();
    assert!(c.metadata.has_finalizer);
    assert_eq!(c.metadata.pod_claim.as_deref(), Some("gpu"));
    assert_eq!(c.owning_pod(), Some(("web", "u")));
    assert!(c.status.allocation.is_some());
    let kinds: Vec<_> = c.status.reserved_for.iter().map(Consumer::is_pod).collect();
    assert_eq!(kinds, [true, false], "only pod consumers are validated; others are kept");
}

#[test]
fn deleted_uid_cache_forgets_the_least_recently_used_first() {
    let mut c = UidCache { tick: 0, seen: HashMap::new() };
    for i in 0..DELETED_UIDS {
        c.add(&format!("u{i}"));
    }
    assert!(c.has("u0"), "a lookup refreshes the entry");
    c.add("new");
    assert!(c.has("u0"), "the refreshed entry outlives older ones");
    assert!(!c.has("u1"), "the least recently used entry is evicted at capacity");
    assert!(c.has("new"));
}

/// A stub apiserver keeping objects by path: GET reads, PUT/POST/DELETE write, `fail` entries
/// (`METHOD path`) answer 500. Every request is logged.
#[derive(Default)]
struct Fake {
    objects: Mutex<HashMap<String, Value>>,
    log: Mutex<Vec<(String, Option<Value>)>>,
    fail: Mutex<Vec<String>>,
}

impl Fake {
    fn put(&self, path: &str, v: Value) {
        self.objects.lock().unwrap().insert(path.into(), v);
    }
    fn get(&self, path: &str) -> Value {
        self.objects.lock().unwrap()[path].clone()
    }
    fn requests(&self, prefix: &str) -> Vec<(String, Option<Value>)> {
        let all = self.log.lock().unwrap();
        all.iter().filter(|(c, _)| c.starts_with(prefix)).cloned().collect()
    }
    fn answer(&self, method: &str, path: &str, body: Option<Value>) -> (u16, Value) {
        let path = path.split('?').next().unwrap();
        let call = format!("{method} {path}");
        self.log.lock().unwrap().push((call.clone(), body.clone()));
        if self.fail.lock().unwrap().contains(&call) {
            return (500, json!({"message": "boom"}));
        }
        let base = path.strip_suffix("/status").unwrap_or(path);
        let mut objects = self.objects.lock().unwrap();
        match (method, body) {
            ("GET", _) => match objects.get(path) {
                Some(o) => (200, o.clone()),
                None => (404, json!({})),
            },
            ("PUT", Some(b)) => {
                objects.insert(base.into(), b.clone());
                (200, b)
            }
            ("POST", Some(mut b)) => {
                let generated = b["metadata"]["generateName"].as_str().map(|g| format!("{g}x1"));
                if let Some(n) = generated {
                    b["metadata"]["name"] = json!(n);
                }
                (201, b)
            }
            ("DELETE", _) => (200, json!({})),
            _ => (200, json!({})),
        }
    }
}

async fn serve(fake: Arc<Fake>) -> (State, std::path::PathBuf) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let pair = rcgen::generate_simple_self_signed(vec!["127.0.0.1".to_string()]).unwrap();
    let cfg = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_no_client_auth()
    .with_single_cert(
        vec![pair.cert.der().clone()],
        rustls::pki_types::PrivateKeyDer::Pkcs8(pair.signing_key.serialize_der().into()),
    )
    .unwrap();
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(cfg));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let (tcp, _) = listener.accept().await.unwrap();
            let (acceptor, fake) = (acceptor.clone(), fake.clone());
            tokio::spawn(async move {
                let Ok(mut tls) = acceptor.accept(tcp).await else { return };
                let mut buf = Vec::new();
                loop {
                    let head_end = loop {
                        if let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            break p + 4;
                        }
                        let mut chunk = [0u8; 4096];
                        match tls.read(&mut chunk).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => buf.extend_from_slice(&chunk[..n]),
                        }
                    };
                    let head = String::from_utf8_lossy(&buf[..head_end]).into_owned();
                    let len = head
                        .lines()
                        .find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse().unwrap()))
                        .unwrap_or(0usize);
                    while buf.len() < head_end + len {
                        let mut chunk = [0u8; 4096];
                        match tls.read(&mut chunk).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => buf.extend_from_slice(&chunk[..n]),
                        }
                    }
                    let body = serde_json::from_slice(&buf[head_end..head_end + len]).ok();
                    buf.drain(..head_end + len);
                    let mut first = head.split_whitespace();
                    let (method, path) = (first.next().unwrap(), first.next().unwrap());
                    let (status, resp) = fake.answer(method, path, body);
                    let resp = resp.to_string();
                    let out = format!(
                        "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{resp}",
                        resp.len()
                    );
                    if tls.write_all(out.as_bytes()).await.is_err() || tls.flush().await.is_err() {
                        return;
                    }
                }
            });
        }
    });
    let dir = std::env::temp_dir().join(format!("u7s-rc-{}-{port}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let d = dir.display();
    std::fs::write(dir.join("cert.pem"), pair.cert.pem()).unwrap();
    std::fs::write(dir.join("key.pem"), pair.signing_key.serialize_pem()).unwrap();
    std::fs::write(
        dir.join("kubeconfig"),
        format!(
            "server: https://127.0.0.1:{port}\ncertificate-authority: {d}/cert.pem\n\
             client-certificate: {d}/cert.pem\nclient-key: {d}/key.pem\n"
        ),
    )
    .unwrap();
    let inner = politeia::kubeconfig_client(dir.join("kubeconfig").to_str().unwrap()).unwrap();
    let client = Arc::new(ApiClient::from(inner));
    let state = State {
        recorder: Recorder::new(client.clone(), COMPONENT),
        client,
        pods: Arc::new(Informer::detached()),
        claims: Arc::new(Informer::detached()),
        templates: Arc::new(Informer::detached()),
        deleted: Mutex::new(UidCache { tick: 0, seen: HashMap::new() }),
        created: Mutex::default(),
    };
    (state, dir)
}

const CLAIM_PATH: &str = "/apis/resource.k8s.io/v1/namespaces/ns/resourceclaims/c1";

fn api_claim(finalizer: bool, allocated: bool, reserved: &[&str], deleting: bool) -> Value {
    let reserved: Vec<_> = reserved
        .iter()
        .map(|u| json!({"resource": "pods", "name": "p", "uid": u}))
        .collect();
    json!({
        "metadata": {"name": "c1", "namespace": "ns",
            "finalizers": finalizer.then_some(json!([FINALIZER])),
            "deletionTimestamp": deleting.then_some("2026-01-01T00:00:00Z")},
        "status": {"allocation": allocated.then(|| json!({})), "reservedFor": reserved},
    })
}

#[tokio::test]
async fn release_leaves_the_finalizer_the_scheduler_just_added_when_nothing_stale_was_removed() {
    let fake = Arc::new(Fake::default());
    let (st, _dir) = serve(fake.clone()).await;
    fake.put(CLAIM_PATH, api_claim(true, false, &[], false));

    st.release("ns", "c1", &["gone"]).await.unwrap();

    assert!(
        fake.requests("PUT").is_empty(),
        "nothing stale in the live claim: no write may happen, or a claim being allocated loses its delete protection"
    );
    assert!(has_finalizer(&fake.get(CLAIM_PATH)));
}

#[tokio::test]
async fn release_of_the_last_consumer_deallocates_and_drops_the_delete_protection() {
    let fake = Arc::new(Fake::default());
    let (st, _dir) = serve(fake.clone()).await;
    fake.put(CLAIM_PATH, api_claim(true, true, &["gone"], false));

    st.release("ns", "c1", &["gone"]).await.unwrap();

    let c = fake.get(CLAIM_PATH);
    assert!(c["status"]["allocation"].is_null(), "devices stay held otherwise");
    assert!(!has_finalizer(&c), "an unallocated claim must be deletable");
}

#[tokio::test]
async fn deleting_claim_nothing_reserves_is_unblocked_or_it_never_goes_away() {
    let fake = Arc::new(Fake::default());
    let (st, _dir) = serve(fake.clone()).await;
    let live = api_claim(true, true, &[], true);
    fake.put(CLAIM_PATH, live.clone());
    st.claims.apply(serde_json::from_value(live).unwrap());

    st.sync_claim("ns", "c1").await.unwrap();

    let c = fake.get(CLAIM_PATH);
    assert!(c["status"]["allocation"].is_null());
    assert!(!has_finalizer(&c), "the delete-protection finalizer blocks deletion forever");
}

#[tokio::test]
async fn deleting_claim_still_reserved_keeps_its_protection() {
    let fake = Arc::new(Fake::default());
    let (st, _dir) = serve(fake.clone()).await;
    let live = api_claim(true, true, &["live"], true);
    fake.put(CLAIM_PATH, live.clone());
    st.claims.apply(serde_json::from_value(live).unwrap());
    st.pods.apply(
        serde_json::from_value(json!({"metadata": {"name": "p", "namespace": "ns", "uid": "live"},
            "spec": {"nodeName": "n1", "resourceClaims": [{"name": "g", "resourceClaimName": "c1"}]},
            "status": {"phase": "Running"}}))
        .unwrap(),
    );

    st.sync_claim("ns", "c1").await.unwrap();

    assert!(fake.requests("PUT").is_empty(), "a running pod's devices must not be pulled away");
}

fn template_pod(extra_spec: Value) -> Pod {
    let mut p = json!({"metadata": {"name": "web", "namespace": "ns", "uid": "pod-uid"},
        "spec": {"resourceClaims": template_claim()}});
    p["spec"].as_object_mut().unwrap().extend(extra_spec.as_object().unwrap().clone());
    serde_json::from_value(p).unwrap()
}

#[tokio::test]
async fn orphaned_claim_of_a_failed_status_update_is_reused_not_duplicated() {
    let fake = Arc::new(Fake::default());
    let (st, _dir) = serve(fake.clone()).await;
    st.pods.apply(template_pod(json!({})));
    st.claims.apply(
        serde_json::from_value(json!({"metadata": {"name": "web-gpu-orphan", "namespace": "ns",
            "annotations": {POD_CLAIM_ANNOTATION: "gpu"},
            "ownerReferences": [{"apiVersion": "v1", "kind": "Pod", "name": "web", "uid": "pod-uid", "controller": true}]}}))
        .unwrap(),
    );

    st.sync_pod("ns", "web").await.unwrap();

    assert!(
        fake.requests("POST /apis").is_empty(),
        "a second claim would reserve a second set of devices for one pod claim"
    );
    let patch = &fake.requests("PATCH")[0].1.clone().unwrap();
    assert_eq!(
        patch["status"]["resourceClaimStatuses"],
        json!([{"name": "gpu", "resourceClaimName": "web-gpu-orphan"}]),
        "the pod must record the orphan so it stops waiting"
    );
}

#[tokio::test]
async fn pod_in_a_pod_group_gets_no_claims_as_upstream_with_the_gate_off() {
    let fake = Arc::new(Fake::default());
    let (st, _dir) = serve(fake.clone()).await;
    st.pods.apply(template_pod(json!({"schedulingGroup": {"podGroupName": "g"}})));

    st.sync_pod("ns", "web").await.unwrap();

    assert!(fake.log.lock().unwrap().is_empty(), "no claim may be created for a pod the controller rejects");
}

#[tokio::test]
async fn failed_claim_creation_is_reported_as_an_event_on_the_pod() {
    let fake = Arc::new(Fake::default());
    fake.fail.lock().unwrap().push("POST /apis/resource.k8s.io/v1/namespaces/ns/resourceclaims".into());
    let (st, _dir) = serve(fake.clone()).await;
    st.pods.apply(template_pod(json!({})));
    st.templates.apply(
        serde_json::from_value(json!({"metadata": {"name": "gpu-tpl", "namespace": "ns"},
            "spec": {"spec": {}}}))
        .unwrap(),
    );

    let err = st.sync_pod("ns", "web").await.unwrap_err();
    assert!(err.contains("create ResourceClaim"), "{err}");

    let mut events = vec![];
    for _ in 0..100 {
        events = fake.requests("POST /api/v1/namespaces/ns/events");
        if !events.is_empty() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    let body = events.first().expect("no event posted: `kubectl describe pod` would show nothing").1.clone().unwrap();
    assert_eq!(body["reason"], "FailedResourceClaimCreation");
    assert_eq!(body["involvedObject"]["name"], "web");
}
