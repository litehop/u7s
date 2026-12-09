#!/usr/bin/env bash
# Live check that admission converts a built-in hub kind to the matched version.
#
# Deploys the agnhost webhook behind a Service and registers a matchPolicy: Equivalent
# validating webhook whose rule names autoscaling/v2 horizontalpodautoscalers, then creates,
# updates and deletes an HPA through autoscaling/v1 and prints the AdmissionReviews the webhook
# received (kind/requestKind and the shape of object/oldObject). The webhook carries a
# matchCondition on v2-only fields, so a v1 request is only called if conditions see the v2 view.
#
# Requires: kubectl, openssl and jq on PATH; a cluster that can pull the agnhost image.
set -euo pipefail

NS="default"
NAME="u7s-hub-admission-smoke"
AGNHOST_IMAGE="registry.k8s.io/e2e-test-images/agnhost:2.63.0"
KUBECTL_ARGS=()

while [[ $# -gt 0 ]]; do
  case "$1" in
    --kubeconfig) KUBECTL_ARGS=(--kubeconfig "$2"); shift 2 ;;
    -h|--help) echo "Usage: $(basename "$0") [--kubeconfig PATH]"; exit 0 ;;
    *) echo "unknown argument: $1" >&2; exit 1 ;;
  esac
done

k() { kubectl "${KUBECTL_ARGS[@]}" "$@"; }
fail() { echo "FAIL: $*" >&2; exit 1; }

TMP="$(mktemp -d)"
cleanup() {
  k delete validatingwebhookconfiguration "$NAME" --ignore-not-found >/dev/null 2>&1 || true
  k -n "$NS" delete horizontalpodautoscalers.v1.autoscaling "$NAME" --ignore-not-found >/dev/null 2>&1 || true
  k -n "$NS" delete deployment,service,secret -l "app=$NAME" --ignore-not-found >/dev/null 2>&1 || true
  rm -rf "$TMP"
}
trap cleanup EXIT

SVC_DNS="$NAME.$NS.svc"
openssl req -x509 -newkey rsa:2048 -nodes -days 1 -subj "/CN=$NAME-ca" \
  -keyout "$TMP/ca.key" -out "$TMP/ca.crt" 2>/dev/null
openssl req -newkey rsa:2048 -nodes -subj "/CN=$SVC_DNS" -keyout "$TMP/tls.key" -out "$TMP/tls.csr" 2>/dev/null
printf 'subjectAltName=DNS:%s\nextendedKeyUsage=serverAuth\n' "$SVC_DNS" > "$TMP/ext.cnf"
openssl x509 -req -in "$TMP/tls.csr" -CA "$TMP/ca.crt" -CAkey "$TMP/ca.key" -CAcreateserial \
  -days 1 -extfile "$TMP/ext.cnf" -out "$TMP/tls.crt" 2>/dev/null
CA_B64="$(base64 < "$TMP/ca.crt" | tr -d '\n')"

k -n "$NS" create secret tls "$NAME" --cert="$TMP/tls.crt" --key="$TMP/tls.key"
k -n "$NS" label secret "$NAME" "app=$NAME"

k apply -f - <<EOF
apiVersion: apps/v1
kind: Deployment
metadata: {name: $NAME, namespace: $NS, labels: {app: $NAME}}
spec:
  replicas: 1
  selector: {matchLabels: {app: $NAME}}
  template:
    metadata: {labels: {app: $NAME}}
    spec:
      containers:
      - name: webhook
        image: $AGNHOST_IMAGE
        args: [webhook, --tls-cert-file=/certs/tls.crt, --tls-private-key-file=/certs/tls.key, --port=8444, --v=4]
        ports: [{containerPort: 8444}]
        readinessProbe: {httpGet: {path: /readyz, port: 8444, scheme: HTTPS}}
        volumeMounts: [{name: certs, mountPath: /certs, readOnly: true}]
      volumes: [{name: certs, secret: {secretName: $NAME}}]
---
apiVersion: v1
kind: Service
metadata: {name: $NAME, namespace: $NS, labels: {app: $NAME}}
spec:
  selector: {app: $NAME}
  ports: [{port: 443, targetPort: 8444}]
EOF
k -n "$NS" rollout status "deployment/$NAME" --timeout=240s

k apply -f - <<EOF
apiVersion: admissionregistration.k8s.io/v1
kind: ValidatingWebhookConfiguration
metadata: {name: $NAME}
webhooks:
- name: hpa-v2.example.com
  clientConfig: {service: {namespace: $NS, name: $NAME, path: /always-allow-delay-5s}, caBundle: $CA_B64}
  matchPolicy: Equivalent
  rules: [{apiGroups: [autoscaling], apiVersions: [v2], operations: [CREATE, UPDATE, DELETE], resources: [horizontalpodautoscalers]}]
  failurePolicy: Fail
  sideEffects: None
  admissionReviewVersions: [v1]
  timeoutSeconds: 10
  matchConditions:
  - name: v2-shaped
    expression: "(request.operation == 'DELETE' ? has(oldObject.spec.metrics) : has(object.spec.metrics)) && (request.operation != 'UPDATE' || has(oldObject.spec.metrics))"
EOF

hpa_v1() {
  printf 'apiVersion: autoscaling/v1\nkind: HorizontalPodAutoscaler\nmetadata: {name: %s, namespace: %s}\nspec:\n  scaleTargetRef: {apiVersion: apps/v1, kind: Deployment, name: d}\n  minReplicas: 1\n  maxReplicas: %s\n  targetCPUUtilizationPercentage: 50\n' "$NAME" "$NS" "$1"
}

# The apiserver picks up the webhook config asynchronously and kube-proxy may not have
# programmed the Service yet; retry the create until the webhook has been called.
for _ in $(seq 1 15); do
  if hpa_v1 5 | k create -f - >/dev/null 2>&1; then break; fi
  sleep 2
done
k -n "$NS" get horizontalpodautoscalers.v1.autoscaling "$NAME" >/dev/null || fail "v1 HPA was not created"
hpa_v1 7 | k replace -f - >/dev/null || fail "v1 update failed"
k -n "$NS" delete horizontalpodautoscalers.v1.autoscaling "$NAME" >/dev/null || fail "v1 delete failed"

sleep 2
reviews="$(k -n "$NS" logs "deployment/$NAME" | sed -n 's/.*handling request: //p')"
[[ -n "$reviews" ]] || fail "webhook logged no AdmissionReview; pod log: $(k -n "$NS" logs "deployment/$NAME" | tail -5)"
echo "$reviews" | jq -c '.request | {operation, kind, requestKind, resource, requestResource,
  object: (.object | if . == null then null else {apiVersion, spec} end),
  oldObject: (.oldObject | if . == null then null else {apiVersion, spec} end)}'
echo "$reviews" | jq -e -s '
  def v2shaped: .apiVersion == "autoscaling/v2" and (.spec | has("metrics") and (has("targetCPUUtilizationPercentage") | not));
  length >= 3
  and all(.[]; .request.kind.version == "v2" and .request.requestKind.version == "v1")
  and all(.[] | .request; (.operation == "DELETE" or (.object | v2shaped)) and (.operation == "CREATE" or (.oldObject | v2shaped)))
  and ([.[].request.operation] | (index("CREATE") != null and index("UPDATE") != null and index("DELETE") != null))' >/dev/null \
  || fail "every review must show kind autoscaling/v2 with requestKind autoscaling/v1 and v2-shaped object/oldObject, for CREATE, UPDATE and DELETE"
echo "PASS: v1 requests reached the v2 Equivalent webhook (matchConditions on v2-only fields held) as v2 objects"
