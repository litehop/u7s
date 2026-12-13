//! Delegated authentication (`DelegatingAuthenticationOptions`): request-header and client
//! certificate identities, bearer tokens reviewed by the apiserver, and anonymous otherwise.

use super::{
    cache::TtlCache,
    review,
    tls::{verifies, ClientCas},
};
use crate::{
    client::ApiClient,
    csr::{atv_string, OID_CN, OID_ORG},
};
use hyper::{header, HeaderMap};
use rustls::pki_types::CertificateDer;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, sync::Arc};
use tokio::time::Duration;
use x509_cert::{der::Decode, Certificate};

pub const AUTHENTICATED: &str = "system:authenticated";
pub const UNAUTHENTICATED: &str = "system:unauthenticated";
pub const ANONYMOUS: &str = "system:anonymous";

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct User {
    pub name: String,
    pub uid: String,
    pub groups: Vec<String>,
    pub extra: BTreeMap<String, Vec<String>>,
}

impl User {
    fn anonymous() -> User {
        User {
            name: ANONYMOUS.into(),
            groups: vec![UNAUTHENTICATED.into()],
            ..User::default()
        }
    }

    /// `group.NewAuthenticatedGroupAdder`.
    fn authenticated(mut self) -> User {
        if self.name != ANONYMOUS
            && !self
                .groups
                .iter()
                .any(|g| g == UNAUTHENTICATED || g == AUTHENTICATED)
        {
            self.groups.push(AUTHENTICATED.into());
        }
        self
    }
}

pub struct TokenReview {
    pub client: Arc<ApiClient>,
    pub cache: TtlCache<Option<User>>,
    pub ttl: Duration,
}

pub struct Authenticator {
    pub token: Option<TokenReview>,
    pub cas: Arc<ClientCas>,
}

/// `Err(())` is a 401.
impl Authenticator {
    pub async fn authenticate(
        &self,
        headers: &HeaderMap,
        certs: &[CertificateDer<'static>],
    ) -> Result<User, ()> {
        let mut failed = false;
        let trust = self.cas.current();
        if !certs.is_empty() {
            if let Some(rh) = &trust.request_header {
                if verifies(&rh.verifier, certs) {
                    let cn = subject(&certs[0]).map(|(cn, _)| cn).unwrap_or_default();
                    if rh.allowed_names.is_empty() || rh.allowed_names.contains(&cn) {
                        if let Some(u) = header_user(headers, rh) {
                            return Ok(u.authenticated());
                        }
                    } else {
                        failed = true;
                    }
                } else {
                    failed = true;
                }
            }
            if let Some(client) = &trust.client {
                if verifies(client, certs) {
                    if let Some((cn, orgs)) = subject(&certs[0]).filter(|(cn, _)| !cn.is_empty()) {
                        return Ok(User {
                            name: cn,
                            groups: orgs,
                            ..User::default()
                        }
                        .authenticated());
                    }
                } else {
                    failed = true;
                }
            }
        }
        if let (Some(t), Some(token)) = (&self.token, bearer(headers)) {
            return match t.review(token).await {
                Some(u) => Ok(u.authenticated()),
                None => Err(()),
            };
        }
        if failed {
            return Err(());
        }
        Ok(User::anonymous())
    }
}

/// The token of an `Authorization: Bearer` header; an empty one counts as absent.
fn bearer(h: &HeaderMap) -> Option<&str> {
    let v = h.get(header::AUTHORIZATION)?.to_str().ok()?;
    let (scheme, token) = v.split_once(' ')?;
    let token = token.split(' ').next().unwrap_or("");
    (scheme.eq_ignore_ascii_case("bearer") && !token.is_empty()).then_some(token)
}

fn subject(der: &CertificateDer<'_>) -> Option<(String, Vec<String>)> {
    let cert = Certificate::from_der(der).ok()?;
    let (mut cn, mut orgs) = (String::new(), Vec::new());
    for atv in cert.tbs_certificate().subject().iter() {
        if atv.oid != OID_CN && atv.oid != OID_ORG {
            continue;
        }
        let v = atv_string(&atv.value)?;
        if atv.oid == OID_CN {
            cn = v;
        } else {
            orgs.push(v);
        }
    }
    Some((cn, orgs))
}

fn header_values(h: &HeaderMap, names: &[String]) -> Vec<String> {
    names
        .iter()
        .flat_map(|n| h.get_all(n.as_str()))
        .filter_map(|v| v.to_str().ok())
        .map(str::to_owned)
        .collect()
}

/// The identity a front proxy asserts in headers: the first non-empty username header, every
/// group header value, and `<prefix><key>` headers as extra (key lowercased, percent-decoded).
fn header_user(h: &HeaderMap, rh: &super::tls::RequestHeader) -> Option<User> {
    let name = rh
        .username_headers
        .iter()
        .filter_map(|n| h.get(n.as_str()))
        .filter_map(|v| v.to_str().ok())
        .find(|v| !v.is_empty())?
        .to_owned();
    let mut extra: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (k, v) in h {
        let k = k.as_str();
        for p in &rh.extra_prefixes {
            if let Some(key) = k.strip_prefix(&p.to_ascii_lowercase()) {
                if let Ok(v) = v.to_str() {
                    extra
                        .entry(percent_decode(key))
                        .or_default()
                        .push(v.to_owned());
                }
            }
        }
    }
    Some(User {
        name,
        uid: String::new(),
        groups: header_values(h, &rh.group_headers),
        extra,
    })
}

pub(super) fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let hex = |c: u8| (c as char).to_digit(16);
        match (
            b[i],
            b.get(i + 1).and_then(|c| hex(*c)),
            b.get(i + 2).and_then(|c| hex(*c)),
        ) {
            (b'%', Some(h), Some(l)) => {
                out.push((h * 16 + l) as u8);
                i += 3;
            }
            (c, ..) => {
                out.push(c);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

impl TokenReview {
    /// The user a token belongs to, or `None` for a rejected token or a failed review. Both
    /// answers a review gives are cached for the TTL; a failure to ask is not.
    async fn review(&self, token: &str) -> Option<User> {
        let key = hex(&Sha256::digest(token.as_bytes()));
        if let Some(hit) = self.cache.get(&key) {
            return hit;
        }
        let body = json!({
            "apiVersion": "authentication.k8s.io/v1",
            "kind": "TokenReview",
            "spec": {"token": token},
        });
        let status = match review::post(
            &self.client,
            "/apis/authentication.k8s.io/v1/tokenreviews",
            &body,
        )
        .await
        {
            Ok(v) => v["status"].clone(),
            Err(e) => {
                tracing::error!("Unable to authenticate the request due to an error: {e}");
                return None;
            }
        };
        let user = if status["authenticated"].as_bool() == Some(true) {
            Some(User {
                name: status["user"]["username"].as_str().unwrap_or("").to_owned(),
                uid: status["user"]["uid"].as_str().unwrap_or("").to_owned(),
                groups: strings(&status["user"]["groups"]),
                extra: status["user"]["extra"]
                    .as_object()
                    .map(|m| m.iter().map(|(k, v)| (k.clone(), strings(v))).collect())
                    .unwrap_or_default(),
            })
        } else {
            if let Some(e) = status["error"].as_str().filter(|e| !e.is_empty()) {
                tracing::error!("Unable to authenticate the request due to an error: {e}");
                return None;
            }
            None
        };
        self.cache.put(key, user.clone(), self.ttl);
        user
    }
}

fn strings(v: &Value) -> Vec<String> {
    v.as_array()
        .map(|a| {
            a.iter()
                .filter_map(|s| s.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_empty_or_foreign_authorization_header_is_no_credential() {
        let h = |v: &str| {
            let mut m = HeaderMap::new();
            m.insert(header::AUTHORIZATION, v.parse().unwrap());
            m
        };
        assert_eq!(bearer(&h("Bearer abc")), Some("abc"));
        assert_eq!(
            bearer(&h("bearer abc")),
            Some("abc"),
            "the scheme is case-insensitive"
        );
        assert_eq!(
            bearer(&h("Bearer ")),
            None,
            "an empty token is not a credential"
        );
        assert_eq!(bearer(&h("Basic abc")), None);
    }

    #[test]
    fn a_front_proxy_extra_header_key_is_percent_decoded() {
        assert_eq!(percent_decode("scopes%2Fx"), "scopes/x");
        assert_eq!(percent_decode("100%"), "100%", "a stray percent is kept");
    }

    #[test]
    fn authenticated_users_join_the_authenticated_group_but_anonymous_does_not() {
        let u = User {
            name: "alice".into(),
            ..User::default()
        }
        .authenticated();
        assert_eq!(u.groups, [AUTHENTICATED]);
        assert_eq!(
            User::anonymous().authenticated().groups,
            [UNAUTHENTICATED],
            "an anonymous caller must never be granted what system:authenticated is bound to"
        );
    }
    struct Pki {
        issuer: rcgen::Issuer<'static, rcgen::KeyPair>,
        pem: String,
    }

    fn pki() -> Pki {
        use rcgen::{BasicConstraints, CertificateParams, IsCa, KeyPair};
        let key = KeyPair::generate().unwrap();
        let mut params = CertificateParams::default();
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        let cert = params.self_signed(&key).unwrap();
        Pki {
            pem: cert.pem(),
            issuer: rcgen::Issuer::new(params, key),
        }
    }

    fn leaf(pki: &Pki, cn: &str, orgs: &[&str]) -> CertificateDer<'static> {
        use rcgen::{CertificateParams, DnType, ExtendedKeyUsagePurpose, KeyPair};
        let mut p = CertificateParams::default();
        p.distinguished_name.push(DnType::CommonName, cn);
        for o in orgs {
            p.distinguished_name.push(DnType::OrganizationName, *o);
        }
        p.extended_key_usages = vec![ExtendedKeyUsagePurpose::ClientAuth];
        p.signed_by(&KeyPair::generate().unwrap(), &pki.issuer)
            .unwrap()
            .der()
            .clone()
    }

    fn authenticator(client: Option<&Pki>, rh: Option<(&Pki, &[&str])>) -> Authenticator {
        let provider = super::super::tls::provider();
        let cas = ClientCas::new(provider.clone());
        cas.set(super::super::tls::Trust {
            client: client.map(|p| {
                super::super::tls::bundle_verifier(&p.pem, &provider)
                    .unwrap()
                    .unwrap()
            }),
            request_header: rh.map(|(p, names)| super::super::tls::RequestHeader {
                verifier: super::super::tls::bundle_verifier(&p.pem, &provider)
                    .unwrap()
                    .unwrap(),
                allowed_names: names.iter().map(|s| (*s).to_owned()).collect(),
                username_headers: vec!["x-remote-user".into()],
                group_headers: vec!["x-remote-group".into()],
                extra_prefixes: vec!["x-remote-extra-".into()],
            }),
        });
        Authenticator { token: None, cas }
    }

    fn headers(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut m = HeaderMap::new();
        for (k, v) in pairs {
            m.append(
                hyper::header::HeaderName::from_bytes(k.as_bytes()).unwrap(),
                v.parse().unwrap(),
            );
        }
        m
    }

    #[tokio::test]
    async fn a_client_certificate_is_the_user_named_by_its_subject() {
        let ca = pki();
        let a = authenticator(Some(&ca), None);
        let u = a
            .authenticate(&HeaderMap::new(), &[leaf(&ca, "alice", &["ops"])])
            .await
            .unwrap();
        assert_eq!(
            (u.name.as_str(), u.groups),
            ("alice", vec!["ops".to_owned(), AUTHENTICATED.into()]),
            "RBAC bindings to the CN and O of a client certificate are how kubeadm users reach /metrics"
        );
    }

    #[tokio::test]
    async fn no_certificate_and_no_token_is_anonymous_not_rejected() {
        let a = authenticator(Some(&pki()), None);
        let u = a.authenticate(&HeaderMap::new(), &[]).await.unwrap();
        assert_eq!(
            (u.name.as_str(), u.groups),
            (ANONYMOUS, vec![UNAUTHENTICATED.to_owned()]),
            "a probe without credentials must reach the always-allowed paths"
        );
    }

    #[tokio::test]
    async fn a_certificate_from_an_unknown_ca_is_unauthorized_not_anonymous() {
        let a = authenticator(Some(&pki()), None);
        let stranger = leaf(&pki(), "mallory", &[]);
        assert_eq!(
            a.authenticate(&HeaderMap::new(), &[stranger]).await,
            Err(()),
            "falling back to anonymous would hide a credential problem as a 403"
        );
    }

    #[tokio::test]
    async fn the_front_proxy_certificate_vouches_for_identity_headers() {
        let rh = pki();
        let a = authenticator(None, Some((&rh, &["front-proxy"])));
        let h = headers(&[
            ("x-remote-user", "bob"),
            ("x-remote-group", "g1"),
            ("x-remote-group", "g2"),
            ("x-remote-extra-scopes", "a"),
        ]);
        let u = a
            .authenticate(&h, &[leaf(&rh, "front-proxy", &[])])
            .await
            .unwrap();
        assert_eq!(u.name, "bob");
        assert_eq!(u.groups, ["g1", "g2", AUTHENTICATED]);
        assert_eq!(u.extra["scopes"], ["a"]);
    }

    #[tokio::test]
    async fn a_front_proxy_name_outside_the_allowed_list_cannot_assert_identities() {
        let rh = pki();
        let a = authenticator(None, Some((&rh, &["front-proxy"])));
        let h = headers(&[("x-remote-user", "root")]);
        assert_eq!(
            a.authenticate(&h, &[leaf(&rh, "someone-else", &[])]).await,
            Err(()),
            "any holder of a cert from that CA could otherwise impersonate any user"
        );
    }

    #[tokio::test]
    async fn identity_headers_without_a_front_proxy_certificate_are_ignored() {
        let a = authenticator(Some(&pki()), None);
        let h = headers(&[
            ("x-remote-user", "root"),
            ("x-remote-group", "system:masters"),
        ]);
        let u = a.authenticate(&h, &[]).await.unwrap();
        assert_eq!(
            u.name, ANONYMOUS,
            "a client sending X-Remote-User itself must not become that user"
        );
    }
}
