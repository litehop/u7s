# Connection limits: accept-time vs request-level, and body backpressure

Bead: mayor-82vn8
Date: 2026-12-04 (read at main 16ef855a, PR #2422 merged; upstream pinned 1.37.3)
Shape: 3 (read-only design audit, no code changed)

**Answer: split it. Fairness and the admin exemption belong in request-level
code, because identity exists only per request (an h2 connection can carry
several), but admission of the first bytes must stay at accept time as a small
pre-auth pool, because memory accrues before any request exists; and bodies
cannot be backpressured until admission on h2 (up to one 64 KiB stream window
per stream is accepted before any handler runs), only on h1, so the unread-body
budget cannot shrink on that account.**

## 1. Where memory accrues per connection before authentication

Identity is known late: the client cert is parsed at handshake end
(`serve.rs:318`) but is only a candidate (a bearer token wins over the cert in
`authenticate`, `auth.rs:289-310`), and `tls.rs:704` uses
`allow_unauthenticated()` so a handshake never rejects a peer. The settled
identity (token, cert or `system:anonymous`) exists only after `AuthLayer`
runs on a request's headers (`auth.rs:1458+`). Everything below is therefore
spent before identity is known.

| Stage | Memory / bound | Source | Deadline |
|---|---|---|---|
| kernel backlog, then TCP accept | fd, kernel socket buffers (not in RSS, but charged to a cgroup); beyond the 128 permit the loop does not call `accept()` | `serve.rs:244-246` | none (waits in backlog) |
| per-IP slot | a map entry; loopback exempt (`serve.rs:110`) | `serve.rs:259` | refused at accept |
| tokio task + `conn_stats` handle | few KiB (unmeasured) | `serve.rs:274` | - |
| TLS handshake (rustls) | handshake state plus deframer/ClientHello buffers; estimate <= ~70 KiB (unmeasured) | `serve.rs:282-286` | 10 s (`tls_handshake_timeout`) |
| protocol detect (auto builder reads h2 preface) | a few bytes | `serve.rs:375` | `first_request_deadline` 10 s from handshake end (`serve.rs:380`) |
| h1 request head | read buffer <= 64 KiB (`H1_MAX_BUF_BYTES`, `serve.rs:224`), 100 header lines | hyper | `header_read_timeout` 10 s (`serve.rs:223`); hyper restarts it after each response |
| h2 per-connection | header list <= 16 KiB (hyper default), HPACK table, connection window 6.4 MiB, <= 100 streams | `serve.rs:227-231` | none until the first stream; then `idle_for` 90 s only when no stream is open |
| h2 per-stream | receive window 64 KiB advertised at stream open | `serve.rs:228` | none |

The h2 settings in force: `initial_stream_window_size(64 KiB)`,
`initial_connection_window_size(64 KiB x 101 = 6.4 MiB)`,
`adaptive_window(false)`, `max_concurrent_streams(100)`
(`serve.rs:227-231`, constants `serve.rs:72-77`). Not set (hyper/h2
defaults): max frame size 16 KiB, header list 16 KiB, no keep-alive PING
(dead h2 peers with an open stream rely on TCP keepalive 60 s + 15 s probes,
`lib.rs:4420`).

## 2. Is any request body byte read before authn/authz/admission?

Layer order, outermost first (`lib.rs:822-838`): DefaultBodyLimit, AuthLayer,
ConnIdentityLayer, UnreadBudgetLayer, InflightLayer, BodyBudgetLayer,
ContentTypeLayer, router and handlers. Authentication and authorization are
header-only (no `.await` on the body anywhere in `AuthLayer`; the only awaits
are the credential verification, bounded by `MAX_PRE_AUTH_VERIFICATIONS` = 32,
`sa_sig_cache.rs:104`, `auth.rs:1535`).

Per handler path, who consumes the body and when (all after inflight admission):

| Path | First body read |
|---|---|
| normal REST (axum extractors, `DefaultBodyLimit` 3 MiB) | handler, after inflight seat; `BodyBudgetLayer` meters per chunk |
| proxy subresources (pods/services/nodes) | handler streams chunks to upstream with backpressure; 16 upload slots |
| aggregated APIs | `aggregation.rs:564` `to_bytes(.., MAX_BODY_BYTES)` in the handler, after admission |
| exec/attach/portforward over h1 upgrade | bodyless; the splice starts after the 101 |
| exec/attach/portforward/log as h2 POST | like REST, charged by `UnreadBudgetLayer` |
| health, watch, GET | bodyless (END_STREAM on HEADERS) |

So **no handler or layer reads a body byte before authn/authz/admission.**
But "read" is not "received":

- **h1: yes, true backpressure.** hyper's dispatcher only polls the socket for
  body bytes when the `Incoming` consumer wants them (`dispatch.rs:233`
  `poll_ready`), and `Expect: 100-continue` is answered only when the body is
  first polled (`conn.rs:411-416`). What can be parked is whatever already sat
  in the 64 KiB read buffer with the head: <= 64 KiB per connection regardless
  of pipelined requests.
- **h2: no.** A stream's window is advertised in SETTINGS before any request
  exists, so a client may send 64 KiB of DATA per stream right after HEADERS,
  before `AuthLayer` has run. The h2 crate buffers it per stream until the
  handler polls. hyper returns capacity only as the handler reads
  (`share.rs:519`), and a receiver cannot release more than was received
  (`share.rs:523-529`), so there is no way to open a window after admission
  (the window cannot start at 0 and be granted later). Pre-admission h2 bytes
  = 64 KiB x streams opened, <= 100 per connection (6.4 MiB), the connection
  window being sized to allow exactly that.

In practice the uncharged interval (HEADERS arrival to `UnreadBudgetLayer`
charge) is one poll of the service future: AuthLayer plus ConnIdentityLayer
are synchronous for static tokens, certs and anonymous. Only a request in
`authenticate().await` (<= 32 concurrent verifications, the rest 429 at once)
sits there longer. The ceiling by construction is nevertheless
128 conns x 6.4 MiB = 819 MiB, and **the ~102 MiB worst case in
`docs/apiserver-request-limits.md` does not include this term**; it is bounded
by scheduling latency, not by construction. Unmeasured; see follow-on bead.

Second unmeasured term: the h2 crate keeps one slab event per DATA frame
(`recv.rs:70` `DataEvent { payload: Bytes, is_budgeted }`, pushed per frame
at `recv.rs:771`, no coalescing) and flow control counts payload bytes only.
A 64 KiB window filled with 1-byte frames is ~65 536 events (tens of bytes
each, plus the pinned read-buffer chunks they slice), so one stream could
park ~several MiB rather than 64 KiB; the 45.5 MiB unread budget charges
64 KiB per request and would understate this by one to two orders of
magnitude. Hypothesis from reading, not reproduced; needs a raw-frame test.

## 3. Body bytes after admission; was #2422's round-1 conclusion right?

After admission the accumulation points are: (a) requests queued in the
mutating queue (<= 512, up to `MUTATING_WAIT_TIMEOUT` 30 s,
`inflight.rs:105`) with unread bodies; (b) seats running a handler that is
slow to read; (c) proxy uploads where the upstream drains slowly (16 slots x
~552 KiB). For (a) and (b) the bytes sit in h2 stream windows (or the h1
read buffer), uncharged by hyper, so the budget must be charged before the
queue (`lib.rs:818-819`), which is why #2422 needed a global unread-byte
budget: the window was already open when the request arrived.

Re-examination of "drain-paced proxying is infeasible in h2 because streams
share the connection window":

- **The arithmetic still holds.** `release_capacity` returns stream and
  connection window together (`share.rs:519`, "Both window sizes will be
  increased"), so a stalled stream holding `u` unread bytes pins `u` of the
  connection window `W`. With `W < 100 x 64 KiB` a connection whose stalled
  streams hold >= W unread bytes is head-of-line blocked. Small initial
  windows and no adaptive window change the constants, not this: 64 KiB per
  stream is already the minimum useful and adaptive is already off
  (`serve.rs:230`). Per-stream-only release is not exposed (spike in the
  bead trail; the h2 public API has no connection-only release).
- **What the earlier rounds did not weigh: HOL is connection-scoped.** A small
  `W` starves only streams on the same connection. An attacker blocking
  their own connection costs nobody else anything. The pinned amount is the
  unread bytes actually received (typically KiB, `Content-Length`-declared),
  not 64 KiB per stream, so siblings starve only when several stalled streams
  each hold large unread bodies; the legitimate case is a shared client
  connection (the KCM's single h2 connection) whose own large writes queue in
  the 30 s mutating wait. That is a narrow, self-inflicted failure, not a
  cross-tenant one.
- **Even so, a small `W` does not let the budget shrink.** Bound = (connections
  that may park) x `W`. With `W` = 1 MiB and 192 connections that is 192 MiB,
  worse than the 45.5 MiB budget; to beat it `W` must be < 237 KiB, i.e.
  <= 3 full streams before HOL. So drain-paced-by-construction is workable only
  with a low connection count or a small `W` that HOLs on any concurrent
  multi-stream large upload. The operator's round-3/4 rejection stands; the
  only change is that "infeasible" should read "possible but trades a
  connection-local HOL for a smaller bound, and does not beat the global
  budget at 128+ connections".

## 4. The accept-time cap and the partitions today

- `serve.rs:235,244-246`: a plain `Semaphore(128)`, permit taken before
  `accept()`, moved into the connection task and held for its whole life, even
  after the handshake and a long idle. No class or identity: 128 held
  connections (2 non-loopback IPs at 64, or any loopback client) leave no slot
  for the admin or the control plane.
- `serve.rs:259`: per-IP 64 (loopback exempt, v6 /64).
- `conn_identity.rs:21,95`: 64 per identity, counted against the identity of
  the connection's latest request, refused with 429 + close (`evict`). Exempt
  only for `Caller::Exempt` (the admin); `Caller::of` maps no-UserInfo to
  `Other("")` and anonymous to `Other("system:anonymous")`
  (`inflight.rs:162-171`), one shared bucket for every unauthenticated peer.
  ConnIdentityLayer sits outside inflight, so the **health-probe bypass
  (`inflight.rs:454`) does not apply to it**: a hostile anonymous client
  holding 64 connections gets `/livez` and `/readyz` probes answered 429.
- `inflight.rs`: two pools (200 / 100 mutating) with exempt admin, a reserved
  20% for control-plane identities (strict: they cannot use ordinary seats),
  per-user shares, health and long-running requests bypass.
- `unread_budget.rs`: same exempt/reserved/shared split over 728 x 64 KiB.

So connection admission is the one limiter that lacks the partitions, and
that is why a connection flood can lock out the admin.

## 5. Proposed design: two layers

### Layer (a): pre-auth pool, at accept (connection-level)

- A connection takes a pre-auth slot at accept and keeps it until the first
  request has been authenticated. Slots: remote pool 32 (per-IP 8 while
  unpromoted) plus a loopback pool 16 (reserved; the source address of
  127.0.0.1 cannot be spoofed off-host, and the control plane and the VM
  port-forward arrive there today).
- Deadlines (mostly present): handshake 10 s, first request 10 s
  (`serve.rs:380`), h1 header timeout 10 s. Add: an unpromoted h2 connection
  idles for 10 s, not 90 s. Add a total unpromoted lifetime (suggest 30 s) so
  probe-only or trickling clients cannot hold a slot indefinitely.
- At the cap: `try_acquire` fails, drop the socket (RST). Today's wait in the
  kernel backlog is FIFO, so an admin connection queues behind the attack
  traffic; with accept-and-drop a slot freed by a deadline is available to
  whoever arrives next, including the admin.
- Pre-auth slots cannot give the admin a guarantee (identity unknown), only a
  loopback reservation and short deadlines. A remote admin still contends
  with a distributed slowloris; see decisions.

### Layer (b): post-auth connection pool, request-level (extend `ConnIdentityLayer`)

On the first authenticated request of a connection, `ConnIdentity` takes a
post-auth slot by `Caller` class and drops the pre-auth permit (carried in the
`ConnIdentity` extension). Classes mirror `inflight.rs`:

| Class | Slots | Rule |
|---|---|---|
| Exempt (`system:masters`) | own ceiling 16, never competes | no per-identity cap; fd ceiling stays bounded |
| Reserved (nodes, KCM, scheduler, controller SAs) | floor 32, may spill into shared | per-identity 64 (unchanged); differs from inflight, where reserved is a strict ceiling, because connections scale with node count (~3 per node) |
| Shared (everyone else) | 96 | per-identity 64; anonymous bucket 16 |
| Total (non-exempt) | 128 | |

A refused switch keeps today's behaviour (429 + `evict` + bounded drain).
Per-IP stays at accept for the connection lifetime.

Health probes: `ConnIdentityLayer` skips promotion for `is_health_probe`
paths (the predicate is private in `inflight.rs:342`; share it). A
probe-only connection therefore never takes a post-auth slot and is never
429'd by an identity cap; it lives in the pre-auth pool, bounded by the idle
and lifetime deadlines. Anonymous non-probe traffic (`/version`, discovery,
bare `kubectl`) is charged to the anonymous bucket of 16, which is a
sub-partition of shared: a hostile anonymous client can fill 16 slots, not 64,
and cannot touch probes or other identities. The remaining exposure is the
pre-auth pool itself (see decisions).

### Worst-case memory

Terms that scale with connections (everything else is unchanged from
`docs/apiserver-request-limits.md`: idle 34, uploads 8.6, body budget 6,
unread budget 45.5 = 94.1 MiB):

| Layer | Arithmetic | Worst case |
|---|---|---|
| today: h1 read buffers, 128 conns | 128 x 64 KiB | 8.0 MiB |
| (a) pre-auth: 32 remote + 16 loopback, max(handshake ~70 KiB est., h1 head 64 KiB) | 48 x 70 KiB | 3.3 MiB |
| (b) post-auth: 128 + 16 exempt, h1 buffer | 144 x 64 KiB | 9.0 MiB |
| total connection-scaled | | 12.3 MiB |
| total worst case | 94.1 + 12.3 | ~106 MiB (today ~102) |

About +4 MiB, ~22 MiB under the 128 MiB target. A pre-auth connection that
becomes post-auth is the same socket, so (a) and (b) never both hold it; the
sum counts the pool maxima, a safe upper bound. Not included (as today): the
uncharged h2 pre-charge window (<= 6.4 MiB/conn by construction, scheduling-
bounded in practice) and the tiny-frame amplification hypothesis (section 2).
If measured to be real, the fix is a per-connection or global limit on
buffered DATA events, not more partitioning.

**Does backpressure let the unread-body budget shrink?** No. On h2 the window
is open before admission, so the budget bounds (admitted + queued requests) x
64 KiB and that product, not the connection count, is what it covers. It can
shrink only by (i) a smaller stream window (16 KiB would cut it to 11.4 MiB at
the cost of one RTT per 16 KiB; operator already accepted 64 vs 256 KiB, this
is a further 4x), or (ii) a smaller mutating queue (512 sized for the
300-DELETE storm). On h1 backpressure is real but already bounded by the
64 KiB read buffer per connection, which the h1 term above covers.

## 6. Options

| Option | What | Fixes admin lockout | Cost / risk |
|---|---|---|---|
| O0 status quo | document; per-IP + identity caps | no (2 remote IPs x 64 hold 128; any loopback client holds it) | none |
| O1 minimal | at accept, split the 128 into loopback-reserved and remote, plus `is_health_probe` skip + anonymous sub-bucket in ConnIdentityLayer | for loopback admin and probes; not for remote admin | ~60 LoC, tests; no new states |
| O2 two-layer (section 5) | pre-auth pool + promoted partitioned post-auth pool, probe exemption | admin exempt after promotion; reaching it relies on the pre-auth loopback reservation and short deadlines | ~250 LoC; promotion on first request across h1/h2/upgrade paths and permit hand-off; ~+4 MiB worst case |
| O3 all request-level | accept everything, limit only in layers | n/a | rejected: tasks, fds and TLS/h1/h2 state are spent before any layer runs; fd exhaustion and unbounded handshake CPU |
| O4 separate admin listener | second port, own pool | by construction | operator workflow and kubeconfig change; extra surface |
| O5 small `W` drain-paced | shrink connection window instead of the budget | no | does not beat the global budget at >= 128 conns (section 3); HOL on large shared-connection uploads |

**Recommendation: O1 now, then O2.** O1 is independently useful and removes
the probe 429 and the loopback lockout, the cases seen on the rig. O2 builds on
it (the loopback pool becomes the loopback pre-auth pool). Do not adopt O3 or
O5. O4 only if the operator needs a remote-admin guarantee.

## 7. Decisions for the operator

1. **Remote admin guarantee.** Pre-auth cannot see identity, so a distributed
   slowloris can still hold the remote pre-auth pool and delay a remote admin;
   only the loopback reservation (O2) or a separate admin listener (O4)
   removes it. Accept the residual, or add O4?
2. **Reject vs wait at pre-auth cap.** O2 drops the socket instead of leaving
   it in the backlog. Legitimate bursts (16 ginkgo processes opening at once)
   would see connection resets and retry; backlog queueing is gentler. Accept?
3. **Reserved class as floor, not ceiling** (diverges from `inflight.rs`
   strictness), and an admin ceiling of 16 instead of truly unbounded.
4. **Slot numbers** (pre-auth 32 + 16, post-auth 96 + 32, anon 16, admin 16) are
   from the 1-node and 2-node conformance peaks (61 total, 40 busiest
   identity, system <= 2). Per-IP promotion at 8 is unmeasured; Lima forwards
   via 127.0.0.1 so per-IP cannot be exercised without a non-loopback rig.
5. **Whether to fix the h2 pre-charge terms** (window events, scheduling
   latency) before, after or instead of the partitions, pending measurement.

## 8. Unverified

Per-connection rustls/handshake RSS (~70 KiB is an estimate; the only data
point is #2422's "+10 MB with 100 h1 connections + 16 uploads"); the h2
tiny-frame amplification; real pre-charge parked bytes under CPU saturation;
anything per-IP. No code was run for this audit; claims are from reading
`serve.rs`, `conn_identity.rs`, `inflight.rs`, `unread_budget.rs`,
`body_budget.rs`, `auth.rs`, hyper 1.12.0 and h2 0.4.20 sources.
