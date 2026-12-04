# Post-quantum crypto coverage audit

Bead: mayor-vi99r
Date: 2026-12-04 (read-only audit, no code changed)

**Answer: key exchange is genuinely hybrid-PQ on every Rust-owned TLS link
and the apiserver fails startup if the process-default provider is
classical, but everything that authenticates (certificate signatures, SA
tokens, release signing) is quantum-vulnerable; the Rust side of ML-DSA is
already unblocked in the pinned crates, and the real blocker for certificates
is Kubernetes 1.37.3's Go 1.26.11 toolchain (kubelet, kube-proxy, kubectl,
Go KCM cannot verify ML-DSA), which disappears at Kubernetes 1.38 (built
with Go 1.27.3).**

Two corrections to the inherited picture (mayor-452pq, mayor-xdw6u):

1. mayor-452pq blocker (b) "rustls-webpki supports ML-DSA" is already met:
   rustls 0.23.47's default aws-lc-rs provider lists ML_DSA_44/65/87 in
   `SUPPORTED_SIG_ALGS` and loads ML-DSA PKCS#8 keys
   (`rustls-0.23.47/src/crypto/aws_lc_rs/{mod.rs:180,sign.rs:37}`), and
   rustls-webpki 0.103.16 exports `aws_lc_rs::ML_DSA_{44,65,87}`
   (`lib.rs:126`). rcgen 0.14.10 can generate/sign with `PKCS_ML_DSA_*`
   when built with its `aws_lc_rs` feature (`sign_algo.rs:234`); u7s builds
   rcgen with the default `ring` backend instead, which cannot.
2. mayor-452pq blocker (a) is dated: Go 1.27 (tags go1.27.4 exist) has
   ML-DSA in crypto/x509 and crypto/tls (`MLDSA44/65/87`,
   `tls.MLDSA44 = 0x0904`; golang/go#78888 closed, milestone Go1.27) and
   Kubernetes v1.38.0-beta.0 / alpha.3 `.go-version` is 1.27.3. u7s pins
   1.37.3, `.go-version` 1.26.11 (`go.mod`: `godebug default=go1.26`), so
   the gate is the Kubernetes minor bump, not a Go release.

Sources cached in `temp/research/` (gitignored): `k8s-1.37.3-go-version.txt`,
`go1.27.4-x509.go`.

## Gap table

Status legend: READY = PQ-ready; SAFE = classical but quantum-safe
(symmetric >=128-bit post-Grover, SHA-2); VULN = quantum-vulnerable;
GAP = missing coverage/guard.

| # | Surface | file:line | Algorithm today | Status | Blocker | Effort | Land now? |
|---|---|---|---|---|---|---|---|
| 1 | apiserver serving (inbound from kubelet, kubectl, kube-proxy, KCM, scheduler) | `crates/apiserver/src/tls.rs:706` (`builder_with_provider(pq_provider())`), `:625-660`, `lib.rs:233` | X25519MLKEM768 first; X25519/P-256/P-384 and TLS 1.2 still accepted (`with_safe_default_protocol_versions`) | READY offer, but downgradable; GAP: no server-side PQ-only-client test, no negotiated-group metric (only a debug log, `serve.rs:277-287`) | none | S | Yes: server-side test + `tls_handshakes_total{group,version}` counter |
| 2 | Rust clients: scheduler, migrate (politeia v0.5.0 -> rustls-post-quantum 0.2) | `crates/scheduler/tests/pq_kx.rs:35-92`, `crates/migrate/tests/pq_kx.rs:35-92` | X25519MLKEM768, pinned by PQ-only server | READY | none | - | - |
| 3 | Rust client: KCM (politeia) | none; `crates/kcm/Cargo.toml:15` | same provider by construction | READY but GAP: no test | none | S | Yes: mayor-x65t2.20 |
| 4 | apiserver outbound reqwest: admission webhooks, aggregated APIs, pod/node/svc proxy, bootstrap_apply, kubelet log proxy | `admission.rs:7873`, `handlers/aggregation.rs:2148`, `handlers/proxy.rs:9624`, `state.rs:3024,3044`, `bootstrap_apply.rs:513`, `tls.rs:3488` (all PQ-only server tests); reqwest 0.13.5 takes `CryptoProvider::get_default()` (`async_impl/client.rs:721`) | X25519MLKEM768 via process default, guarded by `ensure_pq_first` (`tls.rs:647`) | READY | none | - | - |
| 5 | apiserver outbound rustls-direct: kubelet exec/attach/portforward/WS, insecure proxy | `handlers/proxy.rs:860,957` (`builder_with_provider(pq_provider())`), tungstenite via `Connector::Rustls` `:982,1404,2218` | X25519MLKEM768 | READY | none | - | - |
| 6 | apiserver -> konnectivity (HTTPS CONNECT proxy for aggregated APIs) | `handlers/aggregation.rs:315-318` (`reqwest::Proxy::all("https://addr")`) | process default provider; no PQ test for the proxy hop | READY by construction, GAP: untested | none | S | Yes: PQ-only-proxy test |
| 7 | Go peers -> apiserver and apiserver -> kubelet: kubelet, kube-proxy, kubectl, Go KCM, sonobuoy/e2e, konnectivity (v0.35.0, built with local Go 1.26.3 per `aqua.yaml:9`) | `lima/kubelet.yaml:174`, `scripts/download-konnectivity.sh:4,31` | Go >=1.24 `crypto/tls` offers/accepts X25519MLKEM768 by default; K8s 1.37.3 sets no `tlsmlkem=0` godebug | READY by upstream docs, GAP: never measured in a real cluster | none | S | Yes: e2e assertion on the new handshake counter (row 1) |
| 8 | Certificate signatures: root CA, intermediate, leaves (apiserver serving, admin, KCM, scheduler), front-proxy CA, cert rotation, root succession | `crates/apiserver/src/pki.rs:127-137` (single-variant `KeyAlgorithm::EcdsaP256`), `pki.rs:359-381` (`ensure_signed_by` hardcodes ECDSA P-256 OID + verifier), `tls.rs:138,251,409` (`KeyPair::from_pem`), `crates/apiserver/Cargo.toml:30` (rcgen default = ring) | ECDSA P-256 / SHA-256 | VULN | Rust: none (needs rcgen `aws_lc_rs` feature + code). Fleet: kubelet/kube-proxy/kubectl/Go KCM built with Go 1.26.11 cannot verify ML-DSA until K8s 1.38 (Go 1.27.3) | M (2-4 d Rust); fleet = wait for 1.38 | Partly: ML-DSA behind the algorithm parameter, default stays ECDSA (mayor-452pq) |
| 9 | CSR signing for kubelet client/serving certs | `scripts/install.sh:2839` (Go KCM `--cluster-signing-{cert,key}-file`= intermediate) | signature by intermediate ECDSA P-256; subject keys ECDSA P-256 from kubelet | VULN | same as 8 plus Go KCM must load and sign with an ML-DSA PKCS#8 key (Go 1.27 `crypto/mldsa` exists; KCM key loading not verified) | in 8 | No (gated on 1.38) |
| 10 | CSR public-key validation (inbound CSRs) | `handlers/certificates.rs:567-611`, `handlers/csr.rs:102-133` | accepts Ed25519, ECDSA P-256/384/521, RSA >=2048; rejects SHA-1/MD5 | VULN (no ML-DSA SPKI) | K8s 1.38 kubelet still generates ECDSA keys; nothing requests ML-DSA | S | Defer |
| 11 | Handshake authentication (TLS CertificateVerify) | follows rows 8-10 | ECDSA P-256 | VULN (online forgery only; not harvest-now-decrypt-later) | same as 8 | in 8 | in 8 |
| 12 | SA token signing + OIDC/JWKS discovery | `sa_keys.rs:119,138,343-352`, `auth.rs:583`, `handlers/oidc.rs:47,82`, `Cargo.toml:46` (jsonwebtoken 12.0.0, `aws_lc_rs`) | ES256 (ECDSA P-256), `kid`-keyed, rotated | VULN | JOSE ML-DSA not a standard (not verified here); jsonwebtoken#534 open (updated 2026-12-03); OIDC consumers (cloud IAM, go-oidc) accept RS/ES/EdDSA only | M once standardized | No: DEFER (mayor-452pq) |
| 13 | Bootstrap tokens | `scripts/install.sh:1300-1301` (`openssl rand -hex 3 / -hex 8`), `bootstrap_token.rs:25,116` (constant-time compare) | 64-bit secret (16 hex); upstream charset gives ~82 bits; `usage-bootstrap-signing: true` makes cluster-info an HS256 JWS keyed by that secret, so 2^64 offline work forges/verifies it | GAP (short key; 32-bit post-Grover) | none | XS | Yes: generate 16 chars of `[a-z0-9]` (or longer; server accepts only `TOKEN_SECRET_LEN=16`, so keep length, widen charset) and/or drop `usage-bootstrap-signing` for single-use tokens |
| 14 | Secrets at rest | `crates/store/src/sqlite.rs:1401` ("they hold every Secret in plaintext"), no provider code | none (owner-only file mode) | GAP (not PQ-specific; no confidentiality) | none | L (mayor-93inq) | Annotate mayor-93inq: AES-256-GCM only, key >=32 B, no AES-CBC/128-bit; KMS key wrapping stays out of scope |
| 15 | Hash/MAC/random | `state.rs:1175` continue-token HMAC-SHA256 32 B key (`handlers/generic.rs:880`); SA kid SHA-256 (`sa_keys.rs:134`); CA pin SHA-256 (`install.sh:1316`); `sa_sig_cache.rs:275` SHA-256; keys from aws-lc `SystemRandom`/getrandom | SHA-256, HMAC-SHA256, 256-bit keys | SAFE | none | - | - |
| 16 | SHA-1/MD5 | `sha1` 0.10/0.11 only via tungstenite/axum (RFC 6455 `Sec-WebSocket-Accept`); CSR SHA1/MD5 signatures rejected `csr.rs:102-104` | SHA-1 protocol-mandated, not security-bearing | SAFE (no action) | none | - | - |
| 17 | Release signing | `scripts/install.sh:447-452,481` (Ed25519 via `openssl pkeyutl -rawin`, requires OpenSSL >=3.0), `.github/workflows/release-tarball.yaml:99` (cosign keyless, ECDSA) | Ed25519 / ECDSA | VULN (long-lived embedded key) | OpenSSL >=3.5 needed for ML-DSA; sigstore has no PQ | M | Dual-sign path possible; needs operator decision (min OpenSSL, dual vs replace) |
| 18 | Scripts minting certs | `scripts/u7s-start.sh:232-251,443-460` (`openssl ecparam prime256v1`, signed by `ca.key`), `scripts/test-install-refresh-ca.sh`, `scripts/conformance/test-kubelet-node-identity-logic.sh:56-61`, `scripts/e2e-pki-rotation/*.sh` | ECDSA P-256 | VULN (dev/e2e only) | follows row 8; OpenSSL >=3.5 | S | Defer; follow the algorithm parameter |
| 19 | Non-rustls TLS stacks / own providers | none found: `cargo tree -i ring` shows only `rcgen` (cert generation, not TLS); no openssl/native-tls crate; every `ClientConfig`/`ServerConfig::builder_with_provider` in non-test code uses `pq_provider()`; bare `builder()` calls are tests relying on the installed default | - | READY | none | - | - |
| 20 | Stale comment | `handlers/tokens.rs:3` says "RS256 JWT" while the code is ES256 | - | doc nit | - | XS | Fold into any tokens.rs change |

## Verified (no gap)

- Provider guard: `install_pq_provider()` (`tls.rs:632`) installs
  `rustls_post_quantum::provider()` and fails startup if an existing
  default does not prefer X25519MLKEM768 (`non_pq_default_provider_is_rejected`,
  `tls.rs:3374`).
- `rustls-post-quantum` is used without `aws-lc-rs-unstable`; its
  `provider()` is rustls' default aws-lc-rs provider, which already includes
  ML-DSA verification and key loading in 0.23.47. The crate's own test
  `ml_dsa` (`rustls-post-quantum-0.2.4/src/lib.rs:300`) builds an ML-DSA
  chain with rcgen's `aws_lc_rs` feature, the template for row 8.
- No `ring` in any TLS path (only rcgen). Switching rcgen to `aws_lc_rs`
  would drop ring from the tree (rcgen selects `ring` only when
  `aws_lc_rs` is off, `key_pair.rs:138`).

## Not verified

- Go peer negotiation was read from Go/K8s source and docs, not captured
  from a live cluster (row 7).
- JOSE/COSE ML-DSA standards status and Go KCM loading ML-DSA PKCS#8 keys.
- Whether the Lima VMs' OpenSSL is >= 3.5.

## Severity summary

- HIGH (0): nothing is exploitable harvest-now-decrypt-later today; all
  Rust-owned key exchange is hybrid.
- MED (4): row 1 (classical/TLS 1.2 downgrade is accepted and unobserved),
  row 7 (Go peers' group never measured), row 8/9 (ECDSA-only PKI with
  ML-DSA unblocked on the Rust side; needs the issuance-parameter work
  ready before 1.38), row 14 (secrets in plaintext; existing mayor-93inq).
- LOW (6): rows 3 (KCM test), 6 (konnectivity hop test), 13 (64-bit
  bootstrap secret), 17 (release signing), 18 (scripts), 20.
- DEFER (3): rows 10-11 (CSR key types, handshake auth), 12 (SA tokens).
- OK: rows 2, 4, 5, 15, 16, 19.

## What would close each gap

- Row 1: add a server-side test (PQ-only client against `build_server_config`)
  and a `tls_handshakes_total{group,version}` counter at `serve.rs:284`.
  Whether to require TLS 1.3 + hybrid-only (breaks curl/openssl <3.5 and
  other non-hybrid clients) is an operator decision: file as a decision bead.
- Row 8: (1) `rcgen` feature `aws_lc_rs` replacing `ring`; (2) add
  `KeyAlgorithm::MlDsa65` to `pki.rs:127` and a CLI/issuance parameter;
  (3) make `ensure_signed_by` pick the verifier from the signature OID
  (webpki `ML_DSA_65` vs ECDSA) instead of hardcoding P-256; (4) handshake
  test of a full ML-DSA chain through `build_server_config` and
  `build_kubelet_tls_config_for`; (5) turn it on only when every kubelet,
  kube-proxy and the Go KCM are 1.38+. Cost note: ML-DSA-65 public key 1952 B
  and signature 3309 B, so a leaf+intermediate chain is ~11 KB per handshake.
- Row 12: nothing to land; track JOSE ML-DSA and jsonwebtoken#534.
