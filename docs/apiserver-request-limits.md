# API server request limits

Limits on request bodies and proxied upstreams, and where they differ from
upstream kube-apiserver.

| Limit | Value | Response |
|---|---|---|
| Request body size | 3 MiB per request (same as upstream), except proxy subresources (pods, services, nodes), which are streamed with no cap | 413 `RequestEntityTooLarge` Status |
| Shared in-flight body budget | 6 MiB across all concurrent requests | 429 with `Retry-After: 1` |
| Body read deadline | 60 s for the body to finish arriving | 504 `Timeout` Status |
| Concurrent streamed proxy uploads (divergence: upstream has no cap) | 16 across the apiserver; bodyless proxy requests take no slot | 429 with `Retry-After: 1` |
| HTTP/2 stream receive window (divergence: upstream 256 KiB) | 64 KiB for every request | slower large writes over high-latency links: one window per round trip, so a 1 MiB body takes ~0.8 s at 50 ms RTT instead of ~0.2 s |
| HTTP/2 streams per connection | 100 (same as upstream) | clients open a further connection above it; one controller-manager connection carries ~21 watches plus requests |
| Connections | 1024 total, 256 per source IP (loopback exempt) | only a flood past the cap queues in the accept backlog; control-plane components use a few hundred at most |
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
| h2 receive window, per connection | 1088 KiB (stream window x (16 upload slots + 1)) | `H2_CONNECTION_WINDOW_BYTES` |
| h2 frame / one body chunk | 16 KiB (h1: up to 64 KiB) | hyper default / `H1_MAX_BUF_BYTES` |
| h1 read buffer, per connection | 64 KiB | `H1_MAX_BUF_BYTES` (hyper default ~400 KiB) |
| body-budget meter, deadline and forwarding wrappers | one chunk each | no queue; the upstream's read pulls the client's |
| upstream client write queue (reqwest/hyper) | ~408 KiB | hyper client default, not configurable through reqwest |
| TLS write buffer (tunnel, kubelet) | 64 KiB | rustls |

One upload therefore holds about 552 KiB in the apiserver (64 KiB window +
16 KiB frame + ~408 KiB client write queue + 64 KiB TLS), and at most
`MAX_STREAMED_UPLOADS` = 16 run at once; a 17th gets 429 with `Retry-After:
1`. Bodyless proxy requests take no slot.

h2 flow control returns window only as a handler reads. Only a streamed upload
(at most 16 at once) can stall a read, for up to the 60 s body deadline;
every other handler reads or drops its body at once. The connection window is
one stream window per upload slot plus one (1088 KiB), so even 16 stalled
uploads on one connection leave a sibling stream its own window. The bytes
parked scale with the 16 upload slots, not with connections or streams: a
stalled upload parks at most its 64 KiB stream window, which the 552 KiB
per-upload figure already includes.

Worst case against the 128 MiB control-plane target, everything at once:

| Term | Arithmetic | Size |
|---|---|---|
| idle apiserver RSS | measured | ~34 MiB |
| streamed upload pipelines (incl. their stream windows) | 16 x 552 KiB | ~8.6 MiB |
| shared in-flight body budget | fixed | 6 MiB |
| h1 read buffers, adversarial | 1024 connections x 64 KiB, each filled with an unfinished request head | 64 MiB |
| total | | ~113 MiB |

About 15 MiB of headroom under 128 MiB. The h1 term is reachable only by a
client that fills every connection with a nearly-full request head (256 per
source IP); a warm rig with real traffic sits near 49 MiB (idle plus the
upload and budget terms). None of the terms grows with the number of
requests in flight.

The same 3 MiB cap stays on aggregated-API request bodies (they are not a
`/proxy` subresource and are buffered before being forwarded).

Once the headers have arrived the response body is streamed with no time
limit. The one exception is `text/html`: it is buffered (at most 3 MiB) to
rewrite links and must finish within 60 s, else 504.
