# API server request limits

Limits on request bodies and proxied upstreams, and where they differ from
upstream kube-apiserver.

| Limit | Value | Response |
|---|---|---|
| Request body size | 3 MiB per request (same as upstream), except proxy subresources (pods, services, nodes), which are streamed with no cap | 413 `RequestEntityTooLarge` Status |
| Shared in-flight body budget | 6 MiB across all concurrent requests | 429 with `Retry-After: 1` |
| Unread request-body budget (divergence: upstream has none; closest is max-requests-inflight 429s) | 728 x 64 KiB = 45.5 MiB; each body-carrying request is charged min(Content-Length, 64 KiB), 64 KiB if unknown; bodyless requests are never charged | 429 with `Retry-After: 1` |
| Body read deadline | 60 s for the body to finish arriving | 504 `Timeout` Status |
| Concurrent streamed proxy uploads (divergence: upstream has no cap) | 16 across the apiserver; bodyless proxy requests take no slot | 429 with `Retry-After: 1` |
| HTTP/2 stream receive window (divergence: upstream 256 KiB) | 64 KiB for every request | slower large writes over high-latency links: one window per round trip, so a 1 MiB body takes ~0.8 s at 50 ms RTT instead of ~0.2 s |
| HTTP/2 streams per connection | 100 (same as upstream) | clients open a further connection above it; one controller-manager connection carries ~21 watches plus requests |
| Connections (divergence: upstream has no connection cap) | 128 total, 64 per source IP (loopback exempt), 64 per authenticated identity (the admin is exempt from this cap only, not the other two); the identity cap counts a connection against the identity of its latest request | past the total new connections wait in the accept backlog, so a client holding 128 connections can delay the admin (accepted for now); a request that takes an identity over 64 is answered 429 with `Retry-After: 1` and its connection is closed after the response |
| Concurrent watch streams (divergence: upstream has no cap; it bounds watch initialization by APF seats) | 256 per username; ordinary identities share 512, and a request APF classifies into `exempt`, `system`, `leader-election`, `node-high` or `workload-high` (kube-system ServiceAccounts such as kube-proxy and CoreDNS under the bootstrap FlowSchemas) draws from a separate pool of 256 instead, with at most 16 per identity so one kube-system ServiceAccount cannot take the pool. `workload-low`, `global-default` and `catch-all` (tenant ServiceAccounts) share the 512. The admin takes no permit; the controller-manager, scheduler, kubelets and the controller-manager's ServiceAccounts keep their own pools. Tenant-vs-tenant fairness inside the 512 is not provided | 429 with `Retry-After: 1` |
| Default watch lifetime (same as upstream) | a client `timeoutSeconds` is used as sent; without one, or with `timeoutSeconds=0` (upstream treats 0 as unset), a random 1800 to 3600 s | stream closes; clients re-watch |
| Proxy response-header timeout | 60 s from the last body progress (a chunk received from the client) to upstream headers; also bounds dialing on direct paths; the tunnel path has two 60 s waits (CONNECT answer, then the pod request) | 504 `Timeout` Status |

The body budget is taken as bytes arrive, not from `Content-Length`, so a slow
client holds only what it has sent. Bytes are returned when the request
finishes. Ordinary requests (a few KiB) never notice it; several concurrent
maximum-size writes can be answered 429, and clients should retry.

Streamed requests (exec, attach, portforward, logs, watch) are not metered.

## Header limits (divergence)

u7s keeps hyper's defaults: 100 header lines (HTTP/1) and a 16 KiB header list
(HTTP/2). Upstream accepts up to 16384 header values and 1 MiB of header bytes
(kubernetes #142607, #142770). Impersonated or request-header-authenticated
users in more than ~100 groups (HTTP/1), or whose header list exceeds 16 KiB
(HTTP/2), receive 431. The limits bound pre-auth per-connection allocation:
hyper allocates the header array eagerly, before authentication.

## Proxy subresources

Upstream treats `pods|services|nodes/{name}/proxy` as long-running and
exempts them from the request timeout. u7s gives proxy requests the same 60 s
limit as every other request, for two waits:

- The request body must finish arriving within 60 s, else 504.
- The upstream (pod, service endpoint, kubelet, or konnectivity-server
  answering the tunnel `CONNECT`) must send its response headers within 60 s
  of the request being sent, else 504. Dialing konnectivity and its TLS
  handshake are bounded at 30 s and 10 s, as in upstream's transport.

Proxy request bodies are not size-capped (as upstream) and are streamed: each
chunk is forwarded to the pod, service endpoint or kubelet as it arrives, with
backpressure, so per-request memory is bounded whatever the body size. The
body reserves only the chunk in flight from the shared 6 MiB budget, not
everything read so far. The 60 s body deadline applies to the whole upload, so
a proxied body must arrive in 60 s (429 if the budget is exhausted by other
requests, 504 on the deadline). A client-declared `Content-Length` is
forwarded; a body without one is sent chunked. The response-header wait is
measured from the last body progress, so a long upload does not use up the
time the backend has to answer.

### Memory bound for streamed uploads

Because streamed bodies no longer take a share of the 6 MiB budget, memory is
bounded by explicit receive buffers and a cap on concurrent uploads. Every
buffer on the path from client socket to upstream socket:

| Buffer | Bound | Set by |
|---|---|---|
| h2 receive window, per request | 64 KiB | `H2_STREAM_WINDOW_BYTES` (adaptive window off) |
| h2 receive window, per connection | 256 KiB (4 stream windows); a memory term, see below | `H2_CONNECTION_WINDOW_BYTES` |
| h2 frame / one body chunk | 16 KiB (h1: up to 64 KiB) | hyper default / `H1_MAX_BUF_BYTES` |
| h1 read buffer, per connection | 64 KiB | `H1_MAX_BUF_BYTES` (hyper default ~400 KiB) |
| body-budget meter, deadline and forwarding wrappers | one chunk each | no queue; the upstream's read pulls the client's |
| upstream client write queue (reqwest/hyper) | ~408 KiB | hyper client default, not configurable through reqwest |
| TLS write buffer (tunnel, kubelet) | 64 KiB | rustls |

One upload therefore holds about 552 KiB in the apiserver (64 KiB window +
16 KiB frame + ~408 KiB client write queue + 64 KiB TLS), and at most
`MAX_STREAMED_UPLOADS` = 16 run at once; a 17th gets 429 with `Retry-After:
1`. Bodyless proxy requests take no slot.

h2 flow control returns window only as a handler reads, and hyper returns
stream and connection window together, so a stream whose handler stalls (up to
the 60 s body deadline) holds up to 64 KiB of the connection window.

The connection window bounds what a connection parks before any admission:
DATA payload up to the window, plus h2's small-frame overhead budget (half the
window), which 1-byte DATA frames spend at 255 B each before h2 closes the
connection with GOAWAY `ENHANCE_YOUR_CALM`. hyper does not expose that budget,
so it is set through the window: 256 KiB gives 128 x 1.5 x 256 KiB = 48 MiB
across all connections (an analytical bound: neither measured run reaches the full-window ceiling, 128 x 4 x 64 KiB = 32 MiB expected versus +7 MiB observed). The earlier 6.4 MiB window (100 streams x 64 KiB)
allowed ~13k frames, 1.4 MiB per connection measured, ~180 MiB at 128
connections. The cost: four stalled full-window uploads on one connection
leave its other body-carrying streams no credit until a handler reads or the
body deadline fires. Only client-to-server DATA is gated: responses, bodyless requests (GET, watch), and other connections are unaffected, and a single upload stream (64 KiB window) is unaffected. Aggregate upload throughput per connection is capped at 256 KiB per RTT.

Measured on a macOS host apiserver (release, `ps` RSS, restarted per size;
`crates/apiserver/benches/h2_preadmission.rs`, 120 s cap, send-limited):

| Probe | Before | After |
|---|---|---|
| 32 conns, 1-byte DATA frames filling the window (all got GOAWAY 11) | +45.9 MiB (1.43 MiB/conn) | +3.7 MiB (0.12 MiB/conn) |
| 128 conns x 100 streams, full windows, 8 identities (`--streams` clamps to what the server advertises) | +66 MiB (100 streams) | +7 MiB (client clamped to window/stream-window = 4 streams; the server still advertises 100) |

`u7s_unread_body_bytes` exports the bytes charged to the unread-body budget;
it does not see bytes h2 parks before the charge.

### Unread-body budget (divergence)

`UnreadBudgetLayer` sits in front of the inflight pools (inside
authentication). Every request that carries a body is charged
`min(Content-Length, 64 KiB)`, or 64 KiB when the length is unknown or the
body is chunked, from the budget. The charge is released when the body
ends, errors, or is dropped (an RAII guard, so a handler drop, client reset or
body deadline cannot leak it). Requests without a body (GET, watches, DELETE
without a body, and the h1 upgrade requests of exec/attach/portforward and
websocket log/proxy) are never charged; a watch cannot hit this 429. A
body-carrying exec/attach/portforward/log request (an h2 POST) is charged like
any other and holds its charge until its body ends, so those streams are inside
the 728-request bound rather than a separate term.

The budget mirrors the inflight partitions, and each identity may hold at most 64 charged requests (4 MiB) in either pool, so a tenant needs 10 identities to fill the shared part and 3 nodes to fill the reserved part (over its share: 429, counted as `kind="unread_body_bytes"`). The admin (`system:masters`) is
exempt and never charged, control-plane identities (nodes, controller-manager,
scheduler, controller service accounts) draw from a reserved 1/5 (145 x 64 KiB),
and everyone else from the remaining 583 x 64 KiB. One tenant can exhaust only
the shared part, so kubelet, KCM and scheduler writes are not 429'd by bulk
bodies. The total, and so the worst case below, is unchanged by the split. Over budget the request is answered 429
with `Retry-After: 1` and `retryAfterSeconds: 1`, the same shape the inflight
pools use, counted as `INFLIGHT_REJECTED_TOTAL{kind="unread_body_bytes"}`.

The budget is sized just above the requests the existing limits can already
hold, so a new 429 appears only where the queue would already reject:

| Term | Count |
|---|---|
| mutating queue (`MAX_MUTATING_QUEUE_DEPTH`) | 512 |
| inflight seats (`MAX_INFLIGHT`, which include the 100 mutating seats) | 200 |
| streamed proxy upload slots (outside the inflight pools) | 16 |
| total | 728 |

728 x 64 KiB = 45.5 MiB (`UNREAD_BODY_BUDGET_BYTES`). Upstream has no
unread-byte budget; the closest upstream behaviour is `--max-requests-inflight`
and `--max-mutating-requests-inflight`, which answer 429 with `Retry-After`.

Worst case against the 128 MiB control-plane target, everything at once:

| Term | Arithmetic | Documented before | Now |
|---|---|---|---|
| idle apiserver RSS | measured | ~34 MiB | ~34 MiB |
| streamed upload pipelines (incl. their stream windows) | 16 x 552 KiB | ~8.6 MiB | ~8.6 MiB |
| shared in-flight body budget | fixed | 6 MiB | 6 MiB |
| h2 pre-admission: window DATA plus small-frame overhead | 128 connections x 1.5 x 256 KiB | not counted; 1-byte frames projected ~180 MiB | 48 MiB (analytical bound) |
| unread-body budget (h2 windows, queued bodies) | 728 x 64 KiB | 45.5 MiB | in the row above for h2 (charged bytes are window bytes) |
| h1 read buffers, adversarial | 128 x 64 KiB, each filled with an unfinished request head | 8 MiB | in the row above (a connection is h1 or h2; 64 KiB < 384 KiB) |
| total, no overlap | | ~102 MiB (understated) | ~97 MiB |

The worst case fits 128 MiB with ~31 MiB of headroom. The connection max
bounds the h1 buffers and, with the connection window, the h2 term. The caps
are sized from one full 1-node conformance run (peak 54
total connections; the e2e service account, 16 ginkgo processes, peaked 38;
system identities at most 2 each; unauthenticated peaked 9). Source-IP spread
could not be measured (loopback only).

| Cap | Value | Measured peak | Headroom and why |
|---|---|---|---|
| total connections | 128 | 54 | 2.4x; the 74 spare connections cover rolling client restarts and bursts above one full run |
| per identity | 64 | 38 (e2e SA), 2 (system) | 1.7x the busiest identity, 32x a system identity; 2 identities cannot take the 128 |
| per source IP | 64 | not measurable | equals the per-identity cap: a NAT address fronting one node's clients holds at most one identity's worth, and it is at most half the total |
| charged requests per identity, per pool | 64 (4 MiB) | not measured | equals the connection cap; 10 identities to fill the shared pool, 3 nodes the reserved pool |

An h1 connection's 64 KiB read buffer is the same memory its request is
charged for, so the unread and h1 terms overlap on h1 connections; they add
only where an attacker mixes h1 connections with h2 streams. A warm rig with
real traffic sits near 49 MiB (idle plus the upload and body-budget terms).
None of the terms grows with the number of requests in flight beyond the
budget.

Exec and attach over h1 upgrade, and websocket logs, carry no request body and
are never charged, so an idle interactive session holds no budget; a
body-carrying request (an h2 POST) is charged `min(Content-Length, 64 KiB)`
for the life of its body, because the unread bytes of an h2 stream are not
observable above hyper.

The same 3 MiB cap stays on aggregated-API request bodies (they are not a
`/proxy` subresource and are buffered before being forwarded).

Once the headers have arrived the response body is streamed with no time
limit. The one exception is `text/html`: it is buffered (at most 3 MiB) to
rewrite links and must finish within 60 s, else 504.
