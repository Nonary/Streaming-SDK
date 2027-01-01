//! Owner authority belongs to the host. Never derive it from a UI flag,
//! the trusted plugin tier, a forwarded header or the mere fact of login.
use super::super::{
    Error, Pairing,
    wire::{Request, Response},
};
use super::*;
use rustls::{
    client::danger::ServerCertVerifier,
    pki_types::{ServerName, UnixTime},
    sign::CertifiedKey,
};
use std::{fs::File, io::BufReader, net::IpAddr};
use webauthn_rs::prelude::*;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Role {
    Local,
    Lan,
    Internet,
    Phone,
}
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct Audience {
    pub role: Role,
    pub host: String,
    // Supplied only by the host's network broker. A session issued before
    // peer binding is intentionally not accepted by a live connection.
    #[serde(default)]
    pub peer: Option<IpAddr>,
}
#[derive(Serialize, Deserialize, Default)]
pub(super) struct Owner {
    #[serde(default)]
    keys: BTreeMap<String, Vec<Passkey>>,
    #[serde(default)]
    domain: Option<String>,
    #[serde(default)]
    codes: Vec<String>,
    #[serde(default)]
    used_recovery: Vec<String>,
}
impl Owner {
    pub(super) fn rotate(&mut self) -> Result<Vec<String>, Fault> {
        let codes = (0..32)
            .map(|_| token().map(|s| s[..32].to_owned()))
            .collect::<Result<Vec<_>, _>>()?;
        self.codes = codes.iter().map(|s| fingerprint(s)).collect();
        Ok(codes)
    }
}

pub(super) fn strong(password: &str, name: &str) -> bool {
    let p = password.trim().to_lowercase();
    let compact: String = p.chars().filter(|c| c.is_alphanumeric()).collect();
    p.chars().count() >= 15
        && p != name.trim().to_lowercase()
        && ![
            "password",
            "qwerty",
            "letmein",
            "admin",
            "123456789",
            "amaterasu",
            "sunshine",
            "changeme",
            "iloveyou",
            "welcome",
            "passw0rd",
            "vibeshine",
        ]
        .iter()
        .any(|s| compact.starts_with(s))
        && p.chars().collect::<std::collections::BTreeSet<_>>().len() >= 5
}

#[derive(Debug)]
pub(crate) struct Certificates {
    pub(crate) local: Arc<CertifiedKey>,
    pub(crate) public: Option<(String, Arc<CertifiedKey>)>,
}

impl Certificates {
    pub(crate) fn publicly_trusted(&self) -> bool {
        self.public
            .as_ref()
            .is_some_and(|(name, key)| verify_chain(name, &key.cert).is_ok())
    }
}
fn verify_chain(name: &str, chain: &[rustls::pki_types::CertificateDer<'_>]) -> Result<(), Error> {
    let roots = rustls::RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let (leaf, rest) = chain.split_first().ok_or("empty management certificate")?;
    rustls::client::WebPkiServerVerifier::builder_with_provider(Arc::new(roots), provider.clone())
        .build()?
        .verify_server_cert(
            leaf,
            rest,
            &ServerName::try_from(name)?,
            &[],
            UnixTime::now(),
        )?;
    Ok(())
}

// Only the deployment operator selects the RP and private key. Neither a
// settings update nor a proxy header can change the trusted origin.
fn public_certificate() -> Result<(String, Arc<CertifiedKey>), Error> {
    let name = std::env::var("STREAMING_ADMIN_DNS")?;
    if !name.contains('.')
        || name.ends_with('.')
        || name != name.to_ascii_lowercase()
        || !matches!(
            ServerName::try_from(name.as_str()),
            Ok(ServerName::DnsName(_))
        )
    {
        return Err("invalid management DNS name".into());
    }
    let reader = |var: &str| -> Result<_, Error> {
        Ok(BufReader::new(File::open(
            std::env::var_os(var).ok_or("missing management TLS file")?,
        )?))
    };
    let chain = rustls_pemfile::certs(&mut reader("STREAMING_ADMIN_CERT")?)
        .collect::<Result<Vec<_>, _>>()?;
    let key = rustls_pemfile::private_key(&mut reader("STREAMING_ADMIN_KEY")?)?
        .ok_or("missing management key")?;
    verify_chain(&name, &chain)?;
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let cert = CertifiedKey::from_der(chain, key, &provider)?;
    cert.keys_match()?;
    Ok((name, Arc::new(cert)))
}
pub(crate) fn management_tls(pairing: &Pairing) -> Result<(Certificates, Option<String>), Error> {
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let local = Arc::new(CertifiedKey::from_der(
        vec![pairing.host.cert.clone()],
        pairing.host.key.clone_key().into(),
        &provider,
    )?);
    let public = public_certificate().ok();
    let name = public.as_ref().map(|(s, _)| s.clone());
    let tls = Certificates { local, public };
    Ok((tls, name))
}
pub(crate) fn security_origin(host: &str, port: u16, dns: Option<&str>) -> Option<String> {
    ["localhost"]
        .into_iter()
        .chain(dns)
        .find(|s| format!("{s}:{port}") == host)
        .map(str::to_owned)
}
fn verifier(rp: &str, host: &str) -> Result<Webauthn, Fault> {
    let origin = Url::parse(&format!("https://{host}")).map_err(|_| Fault::Forbidden)?;
    WebauthnBuilder::new(rp, &origin)
        .and_then(|b| b.allow_subdomains(false).allow_any_port(false).build())
        .map_err(|_| Fault::Forbidden)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Action {
    Read,
    Preference,
    Login,
    Enroll,
    Identity,
    Devices,
    Applications,
    Exposure,
    Authority,
    Updates,
    Provider,
    System,
}
impl Action {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Preference => "preference",
            Self::Login => "login",
            Self::Enroll => "passkey enrollment",
            Self::Identity => "account or recovery",
            Self::Devices => "device access",
            Self::Applications => "application or command",
            Self::Exposure => "network or security policy",
            Self::Authority => "access grants",
            Self::Updates => "software updates",
            Self::Provider => "provider settings",
            Self::System => "host control",
        }
    }
}
enum Proof {
    Registration(PasskeyRegistration),
    Assertion(PasskeyAuthentication),
    Offline,
}
pub(super) struct Pending {
    created: Instant,
    binding: [u8; 32],
    proof: Proof,
}
impl Pending {
    fn valid(&self) -> bool {
        self.created.elapsed() < Duration::from_secs(90)
    }
}
fn binding(req: &Request, audience: &Audience, peer: IpAddr, action: Action) -> [u8; 32] {
    let context = json!([
        action.name(),
        audience,
        peer,
        req.method,
        req.path,
        req.query,
        req.header("if-match"),
        req.header("content-type"),
        req.header("cookie"),
        req.header("x-csrf-token")
    ]);
    crate::identity::hash(&[context.to_string().as_bytes(), &req.body])
}

impl Auth {
    pub(crate) fn enrolled(&self, rp: Option<&str>) -> Result<bool, Fault> {
        Ok(self.read()?.is_some_and(|a| {
            rp.and_then(|n| a.security.keys.get(n))
                .is_some_and(|k| !k.is_empty())
        }))
    }
    pub(crate) fn internet_ready(&self) -> bool {
        public_certificate()
            .is_ok_and(|(name, _)| self.domain_allowed(Some(&name)).unwrap_or(false))
    }
    pub(crate) fn domain_allowed(&self, dns: Option<&str>) -> Result<bool, Fault> {
        let Some(name) = dns else { return Ok(false) };
        Ok(self.read()?.is_some_and(|a| {
            a.security.domain.as_deref() == Some(name)
                && a.security.keys.get(name).is_some_and(|v| !v.is_empty())
        }))
    }
    pub(crate) fn authorize_domain(&self, dns: Option<&str>) -> Result<(), Fault> {
        self.edit(|a| {
            if let Some(domain) = dns
                && !a
                    .security
                    .keys
                    .get(domain)
                    .is_some_and(|keys| !keys.is_empty())
            {
                return Err(Fault::EnrollmentRequired);
            }
            a.security.domain = dns.map(str::to_owned);
            a.sessions
                .retain(|_, s| s.audience.as_ref().is_some_and(|v| v.role == Role::Local));
            Ok(())
        })
    }
    pub(crate) fn check_password(&self, b: &Value) -> Result<(), Fault> {
        self.read()?.ok_or(Fault::Unauthorized)?.verify(
            b["username"].as_str().ok_or(Fault::Invalid)?,
            b["password"].as_str().ok_or(Fault::Invalid)?,
        )
    }
    pub(crate) fn throttle(&self, peer: IpAddr) -> Result<(), Fault> {
        let mut attempts = self.attempts.lock().map_err(|_| Fault::Unavailable)?;
        attempts.retain(|(at, _)| at.elapsed() < Duration::from_secs(60));
        if attempts.len() >= 10 || attempts.iter().filter(|(_, ip)| *ip == peer).count() >= 5 {
            return Err(Fault::RateLimited);
        }
        attempts.push_back((Instant::now(), peer));
        Ok(())
    }
    pub(crate) fn success(&self, peer: IpAddr) {
        if let Ok(mut attempts) = self.attempts.lock()
            && let Some(i) = attempts.iter().rposition(|(_, ip)| *ip == peer)
        {
            attempts.remove(i);
        }
    }
    pub(crate) fn recover(&self, body: &Value) -> Result<Value, Fault> {
        let get = |name: &str| body[name].as_str().ok_or(Fault::Invalid);
        let mut next = Account::new(
            get("newUsername")?,
            get("newPassword")?,
            get("confirmNewPassword")?,
        )?;
        let codes = next.security.rotate()?;
        self.pending.lock().map_err(|_| Fault::Unavailable)?.clear();
        self.edit(|a| {
            next.security.used_recovery = std::mem::take(&mut a.security.used_recovery);
            *a = next;
            Ok(json!({"status":true,"ownerCodes":codes}))
        })
    }
    pub(crate) fn rotate_codes(&self) -> Result<Value, Fault> {
        self.edit(|a| Ok(json!({"ownerCodes":a.security.rotate()?})))
    }
    pub(crate) fn revoke_all(&self, keys: bool) -> Result<Value, Fault> {
        self.pending.lock().map_err(|_| Fault::Unavailable)?.clear();
        self.edit(|a| {
            a.sessions.clear();
            a.tokens.clear();
            if keys {
                a.security.keys.clear();
                a.security.domain = None;
            }
            Ok(json!({"status":true}))
        })
    }

    // Only local recovery can use offline codes. Each code is 128 random
    // bits and consumed in a protected compare-and-swap before dispatch.
    fn consume_code(&self, raw: &str, recovery: Option<(&str, String)>) -> Result<(), Fault> {
        let hash = fingerprint(raw);
        self.edit(|a| {
            if let Some(i) = a
                .security
                .codes
                .iter()
                .position(|v| bool::from(v.as_bytes().ct_eq(hash.as_bytes())))
            {
                a.security.codes.swap_remove(i);
                return Ok(());
            }
            // Migration/lost kit: a trusted operator provisions a fresh
            // random code digest outside the browser, for one use only.
            if raw.len() == 32
                && raw.bytes().all(|b| b.is_ascii_hexdigit())
                && recovery.is_some_and(|(selector, account)| {
                    #[cfg(any(test, windows, target_os = "macos"))]
                    {
                        super::super::operator::approved(selector, &account, &hash)
                    }
                    #[cfg(all(not(test), target_os = "linux"))]
                    {
                        let _ = (selector, account);
                        std::env::var("STREAMING_ADMIN_RECOVERY_SHA256")
                            .is_ok_and(|v| bool::from(v.as_bytes().ct_eq(hash.as_bytes())))
                    }
                })
                && !a.security.used_recovery.contains(&hash)
            {
                a.security.used_recovery.push(hash);
                return Ok(());
            }
            Err(Fault::ProofFailed)
        })
    }
    pub(crate) fn challenge(
        &self,
        req: &Request,
        audience: &Audience,
        peer: IpAddr,
        rp: Option<&str>,
        action: Action,
        allow_code: bool,
    ) -> Result<Option<Response>, Fault> {
        let local = audience.role == Role::Local;
        let bound = binding(req, audience, peer, action);
        let id = req.header("x-owner-challenge");
        if !id.is_empty() {
            let entry = self
                .pending
                .lock()
                .map_err(|_| Fault::Unavailable)?
                .remove(id)
                .ok_or(Fault::ProofFailed)?;
            if !entry.valid() || entry.binding != bound {
                return Err(Fault::ProofFailed);
            }
            let raw = req.header("x-owner-code");
            if !raw.is_empty() {
                if !allow_code || !local || matches!(entry.proof, Proof::Registration(_)) {
                    return Err(Fault::Forbidden);
                }
                self.throttle(peer)?;
                let recovery = if action == Action::Identity
                    && req.method == "POST"
                    && req.path == "/api/security/recover"
                {
                    Some((
                        id,
                        fingerprint(req.json()?["newUsername"].as_str().ok_or(Fault::Invalid)?),
                    ))
                } else {
                    None
                };
                self.consume_code(raw, recovery)?;
                self.success(peer);
                return Ok(None);
            }
            let rp = rp.ok_or(Fault::OwnerRequired)?;
            let web = verifier(rp, &audience.host)?;
            let bytes = data_encoding::BASE64URL_NOPAD
                .decode(req.header("x-owner-proof").as_bytes())
                .map_err(|_| Fault::ProofFailed)?;
            match entry.proof {
                Proof::Offline => return Err(Fault::ProofFailed),
                Proof::Registration(state) => {
                    if !local {
                        return Err(Fault::Forbidden);
                    }
                    let credential =
                        serde_json::from_slice(&bytes).map_err(|_| Fault::ProofFailed)?;
                    let key = web
                        .finish_passkey_registration(&credential, &state)
                        .map_err(|_| Fault::ProofFailed)?;
                    self.edit(|a| {
                        let keys = a.security.keys.entry(rp.into()).or_default();
                        if keys.len() >= 8 || keys.iter().any(|k| k.cred_id() == key.cred_id()) {
                            return Err(Fault::Conflict);
                        }
                        keys.push(key);
                        Ok(())
                    })?;
                }
                Proof::Assertion(state) => {
                    let credential =
                        serde_json::from_slice(&bytes).map_err(|_| Fault::ProofFailed)?;
                    let result = web
                        .finish_passkey_authentication(&credential, &state)
                        .map_err(|_| Fault::ProofFailed)?;
                    if !result.user_verified() {
                        return Err(Fault::ProofFailed);
                    }
                    self.edit(|a| {
                        let keys = a.security.keys.get_mut(rp).ok_or(Fault::ProofFailed)?;
                        keys.iter_mut()
                            .find_map(|k| k.update_credential(&result))
                            .ok_or(Fault::ProofFailed)?;
                        Ok(())
                    })?;
                }
            }
            return Ok(None);
        }
        let account = self.read()?.ok_or(Fault::Unauthorized)?;
        let keys = rp
            .and_then(|v| account.security.keys.get(v))
            .map(Vec::as_slice)
            .unwrap_or_default();
        let (options, proof) = if action == Action::Enroll {
            if !local || !allow_code {
                return Err(Fault::OwnerRequired);
            }
            let web = verifier(rp.ok_or(Fault::EnrollmentRequired)?, &audience.host)?;
            self.throttle(peer)?;
            self.consume_code(req.header("x-owner-code"), None)?;
            self.success(peer);
            let excluded = keys.iter().map(|k| k.cred_id().clone()).collect();
            let (options, state) = web
                .start_passkey_registration(
                    Uuid::new_v4(),
                    &account.username,
                    "Host owner",
                    Some(excluded),
                )
                .map_err(|_| Fault::Unavailable)?;
            (json!(options), Proof::Registration(state))
        } else if !keys.is_empty() {
            let web = verifier(rp.ok_or(Fault::EnrollmentRequired)?, &audience.host)?;
            let (options, state) = web
                .start_passkey_authentication(keys)
                .map_err(|_| Fault::Unavailable)?;
            (json!(options), Proof::Assertion(state))
        } else if local && allow_code {
            (Value::Null, Proof::Offline)
        } else {
            return Err(Fault::OwnerRequired);
        };
        let mut pending = self.pending.lock().map_err(|_| Fault::Unavailable)?;
        pending.retain(|_, p| p.valid());
        if pending.len() >= 64 {
            return Err(Fault::RateLimited);
        }
        let id = token()?;
        pending.insert(
            id.clone(),
            Pending {
                created: Instant::now(),
                binding: bound,
                proof,
            },
        );
        let mut response = Response::json(
            json!({"challenge":id,"action":action.name(),"registration":action==Action::Enroll,"options":options,"offline":allow_code && local,
                "operatorRecovery":cfg!(any(windows,target_os="macos")) && allow_code && local &&
                    action==Action::Identity && req.method=="POST" && req.path=="/api/security/recover"}),
        );
        response.status = "428 Precondition Required";
        Ok(Some(response))
    }
    pub(crate) fn audit(
        &self,
        role: Role,
        action: Action,
        outcome: &str,
        actor: &str,
    ) -> Result<(), Fault> {
        let _lock = self.audit_lock.lock().map_err(|_| Fault::Unavailable)?;
        let key = format!("{}/events", self.key);
        let old = self.store.get_secret(&key)?;
        let mut events: VecDeque<Value> = match old.as_ref() {
            Some(data) => serde_json::from_slice(data).map_err(|_| Fault::Unavailable)?,
            None => VecDeque::new(),
        };
        if events.len() >= 128 {
            events.pop_front();
        }
        events.push_back(json!({"time":now(),"role":role,"event":action.name(),"outcome":outcome,"actor":&fingerprint(actor)[..12]}));
        let data = serde_json::to_vec(&events).map_err(|_| Fault::Unavailable)?;
        self.store
            .compare_exchange_secret(&key, old.as_deref(), Some(&data))?;
        Ok(())
    }
    pub(crate) fn events(&self) -> Result<Value, Fault> {
        match self.store.get_secret(&format!("{}/events", self.key))? {
            Some(data) => serde_json::from_slice(&data).map_err(|_| Fault::Unavailable),
            None => Ok(json!([])),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::TestVault;
    const PASSWORD: &str = "a dedicated test passphrase";
    fn account() -> (Auth, Vec<String>) {
        let auth = Auth::open(Arc::new(TestVault::default()), "fixture").unwrap();
        let reply=auth.password(false,&json!({"newUsername":"operator","newPassword":PASSWORD,"confirmNewPassword":PASSWORD})).unwrap();
        let codes = serde_json::from_value(reply["ownerCodes"].clone()).unwrap();
        (auth, codes)
    }
    fn audience(role: Role) -> Audience {
        Audience {
            role,
            host: "localhost:5123".into(),
            peer: Some("127.0.0.1".parse().unwrap()),
        }
    }
    fn sign_in(auth: &Auth, role: Role) -> String {
        let cookie = auth
            .login(
                "operator",
                PASSWORD,
                "",
                "fixture",
                SessionPolicy {
                    audience: audience(role),
                    ttl: 86400,
                    remember: true,
                    pairing_only: false,
                },
            )
            .unwrap();
        cookie_id(&cookie).into()
    }
    #[test]
    fn owner_scope_is_single_use_and_fails_closed_on_expiry_or_restart() {
        let (auth, codes) = account();
        let local = audience(Role::Local);
        let peer = "127.0.0.1".parse().unwrap();
        let mut request =
            Request::read(&b"POST /api/token HTTP/1.1\r\nContent-Length: 2\r\n\r\n{}"[..])
                .unwrap()
                .unwrap();
        let issue = |request: &Request| {
            let response = auth
                .challenge(request, &local, peer, None, Action::Authority, true)
                .unwrap()
                .unwrap();
            serde_json::from_slice::<Value>(&response.body).unwrap()["challenge"]
                .as_str()
                .unwrap()
                .to_owned()
        };
        let retry =
            |request: &Request, action| auth.challenge(request, &local, peer, None, action, true);
        request
            .headers
            .insert("x-owner-code".into(), codes[0].clone());
        for scenario in ["changed", "expired", "restart", "accepted", "spent"] {
            request.headers.remove("x-owner-challenge");
            let id = issue(&request);
            request
                .headers
                .insert("x-owner-challenge".into(), id.clone());
            match scenario {
                "changed" => assert!(matches!(
                    retry(&request, Action::Provider),
                    Err(Fault::ProofFailed)
                )),
                "expired" => {
                    auth.pending.lock().unwrap().get_mut(&id).unwrap().created -=
                        Duration::from_secs(91);
                    assert!(retry(&request, Action::Authority).is_err());
                }
                "restart" => {
                    let next = Auth::open(auth.store.clone(), "fixture").unwrap();
                    assert!(
                        next.challenge(&request, &local, peer, None, Action::Authority, true)
                            .is_err()
                    );
                    continue;
                }
                "accepted" => assert!(retry(&request, Action::Authority).unwrap().is_none()),
                _ => assert!(retry(&request, Action::Authority).is_err()),
            }
            assert!(retry(&request, Action::Authority).is_err());
        }
    }
    #[test]
    fn roles_expiry_migration_tokens_and_audit_are_independent() {
        let (auth, _) = account();
        let id = sign_in(&auth, Role::Lan);
        let lan = audience(Role::Lan);
        assert!(auth.context(&id, &lan).unwrap().1);
        let mut moved = lan.clone();
        moved.peer = Some("192.0.2.2".parse().unwrap());
        assert!(!auth.context(&id, &moved).unwrap().1);
        moved.peer = None;
        assert!(!auth.context(&id, &moved).unwrap().1);
        assert!(!auth.context(&id, &audience(Role::Internet)).unwrap().1);
        assert!(!auth.context(&id, &audience(Role::Local)).unwrap().1);
        let minted = auth
            .mint(&json!({"scopes":[{"path":"/api/config","methods":["PATCH"]}],"ttl_seconds":60}))
            .unwrap();
        let raw = minted["token"].as_str().unwrap();
        auth.authorize_token(raw, "/api/config", "PATCH").unwrap();
        assert!(auth.authorize_token(raw, "/api/config", "POST").is_err());
        auth.edit(|a| {
            let session = a.sessions.get_mut(&fingerprint(&id)).unwrap();
            assert!(!session.remember_me);
            session.last_seen = now() - 901;
            session.created_at = session.last_seen;
            a.tokens.get_mut(&fingerprint(raw)).unwrap().expires_at = now();
            Ok(())
        })
        .unwrap();
        assert!(!auth.context(&id, &lan).unwrap().1);
        assert!(auth.authorize_token(raw, "/api/config", "PATCH").is_err());
        let id = sign_in(&auth, Role::Local);
        let mut legacy = json!(auth.read().unwrap().unwrap());
        assert!(legacy.get("sessions").is_none() && legacy.get("tokens").is_none());
        let map = legacy.as_object_mut().unwrap();
        map.remove("security");
        for name in ["sessions", "tokens"] {
            let entries = map.remove(&format!("owner_{name}")).unwrap();
            map.insert(name.into(), entries);
        }
        legacy["sessions"][fingerprint(&id)]
            .as_object_mut()
            .unwrap()
            .remove("audience");
        legacy["tokens"][fingerprint(raw)]
            .as_object_mut()
            .unwrap()
            .remove("expires_at");
        let old = auth.store.get_secret(&auth.key).unwrap();
        auth.store
            .compare_exchange_secret(
                &auth.key,
                old.as_deref(),
                Some(&serde_json::to_vec(&legacy).unwrap()),
            )
            .unwrap();
        assert!(!auth.context(&id, &audience(Role::Local)).unwrap().1);
        assert!(auth.authorize_token(raw, "/api/config", "PATCH").is_err());
        let fresh = sign_in(&auth, Role::Local);
        auth.audit(Role::Local, Action::Authority, "approved", &fresh)
            .unwrap();
        let next = Auth::open(auth.store.clone(), "fixture").unwrap();
        assert!(next.context(&fresh, &audience(Role::Local)).unwrap().1);
        assert!(!next.events().unwrap().to_string().contains(&fresh));
        next.revoke_all(true).unwrap();
        assert!(!auth.context(&fresh, &audience(Role::Local)).unwrap().1);
        assert!(!next.domain_allowed(Some("console.example")).unwrap());
    }
    #[test]
    fn password_policy_and_source_and_account_budgets() {
        assert!(!strong("password123456789", "operator"));
        assert!(!strong("short", "operator"));
        assert!(strong(PASSWORD, "operator"));
        let (auth, _) = account();
        for ip in ["192.0.2.1", "192.0.2.2"] {
            let ip = ip.parse().unwrap();
            for _ in 0..5 {
                auth.throttle(ip).unwrap();
            }
            assert!(matches!(auth.throttle(ip), Err(Fault::RateLimited)));
        }
        assert!(matches!(
            auth.throttle("192.0.2.3".parse().unwrap()),
            Err(Fault::RateLimited)
        ));
        assert_eq!(
            security_origin("owner.example:5123", 5123, Some("owner.example")).as_deref(),
            Some("owner.example")
        );
        assert!(security_origin("owner.example:5124", 5123, Some("owner.example")).is_none());
        assert!(security_origin("sub.owner.example:5123", 5123, Some("owner.example")).is_none());
    }
}
