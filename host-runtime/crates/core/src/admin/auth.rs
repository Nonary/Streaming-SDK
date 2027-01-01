mod security;
use super::wire::Fault;
use aws_lc_rs::{digest, pbkdf2, rand};
use data_encoding::HEXLOWER;
pub(super) use security::{Action, Audience, Certificates, Role, management_tls, security_origin};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, VecDeque},
    num::NonZeroU32,
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use streaming_host_sdk::state::{ProtectedStateStore, StateError};
use subtle::ConstantTimeEq;
use zeroize::Zeroizing;

const COOKIE: &str = "__Host-vibeshine_admin";
const ROUNDS: NonZeroU32 = NonZeroU32::new(600_000).unwrap();
// Token-management and account-management operations require a browser session.
const GRANTABLE: &[(&str, &[&str])] = &[
    ("/api/apps", &["GET"]),
    ("/api/config", &["GET", "PATCH"]),
    ("/api/metadata", &["GET"]),
    ("/api/clients/list", &["GET"]),
    ("/api/session/status", &["GET"]),
    ("/api/host/info", &["GET"]),
    ("/api/host/stats", &["GET"]),
    ("/api/logs", &["GET"]),
    ("/api/diagnostics", &["GET"]),
    ("/api/history/sessions", &["GET"]),
    ("/api/rtsp/sessions", &["GET"]),
    ("/api/webrtc/sessions", &["GET"]),
    ("/api/pairing/pending", &["GET"]),
];
#[derive(Serialize, Deserialize)]
struct Account {
    #[serde(default)]
    security: security::Owner,
    username: String,
    salt: [u8; 16],
    hash: [u8; 32],
    // Old hosts use "sessions" and "tokens" with different guarantees.
    // Never import those grants, or export current ones on rollback.
    #[serde(default, rename = "owner_sessions")]
    sessions: BTreeMap<String, Session>,
    #[serde(default, rename = "owner_tokens")]
    tokens: BTreeMap<String, ApiToken>,
}
#[derive(Serialize, Deserialize)]
struct Session {
    #[serde(default)]
    audience: Option<Audience>,
    #[serde(default)]
    pairing_only: bool,
    csrf: String,
    created_at: u64,
    #[serde(default)]
    last_seen: u64,
    expires_at: u64,
    remember_me: bool,
    instance: String,
    user_agent: String,
}
#[derive(Serialize, Deserialize)]
struct ApiToken {
    #[serde(default)]
    expires_at: u64,
    created_at: u64,
    scopes: Vec<Scope>,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Scope {
    path: String,
    methods: Vec<String>,
}

pub(super) struct SessionPolicy {
    pub audience: Audience,
    pub remember: bool,
    pub ttl: u64,
    pub pairing_only: bool,
}

pub(super) struct Auth {
    store: Arc<dyn ProtectedStateStore>,
    key: String,
    setup_csrf: String,
    attempts: Mutex<VecDeque<(Instant, std::net::IpAddr)>>,
    pending: Mutex<BTreeMap<String, security::Pending>>,
    audit_lock: Mutex<()>,
    writes: Mutex<()>,
}
pub(super) fn token() -> Result<String, Fault> {
    let mut bytes = [0; 32];
    rand::fill(&mut bytes).map_err(|_| Fault::Unavailable)?;
    Ok(HEXLOWER.encode(&bytes))
}
fn fingerprint(raw: &str) -> String {
    HEXLOWER.encode(digest::digest(&digest::SHA256, raw.as_bytes()).as_ref())
}
pub(super) fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}
pub(super) fn cookie_id(header: &str) -> &str {
    header
        .split(';')
        .map(str::trim)
        .find_map(|s| s.strip_prefix(COOKIE)?.strip_prefix('='))
        .unwrap_or("")
}
impl Account {
    fn new(name: &str, password: &str, confirm: &str) -> Result<Self, Fault> {
        if name.trim().is_empty()
            || name.len() > 128
            || name.chars().any(char::is_control)
            || password.is_empty()
            || password.len() > 1024
            || password != confirm
        {
            return Err(Fault::Invalid);
        }
        if !security::strong(password, name) {
            return Err(Fault::WeakPassword);
        }
        let mut account = Self {
            security: Default::default(),
            username: name.into(),
            salt: [0; 16],
            hash: [0; 32],
            sessions: BTreeMap::new(),
            tokens: BTreeMap::new(),
        };
        rand::fill(&mut account.salt).map_err(|_| Fault::Unavailable)?;
        pbkdf2::derive(
            pbkdf2::PBKDF2_HMAC_SHA256,
            ROUNDS,
            &account.salt,
            password.as_bytes(),
            &mut account.hash,
        );
        Ok(account)
    }
    fn verify(&self, name: &str, password: &str) -> Result<(), Fault> {
        if pbkdf2::verify(
            pbkdf2::PBKDF2_HMAC_SHA256,
            ROUNDS,
            &self.salt,
            password.as_bytes(),
            &self.hash,
        )
        .is_err()
            || self.username != name
        {
            Err(Fault::Unauthorized)
        } else {
            Ok(())
        }
    }
}
impl Auth {
    pub fn open(store: Arc<dyn ProtectedStateStore>, host_id: &str) -> Result<Self, Fault> {
        Ok(Self {
            store,
            key: format!("admin/{host_id}/account-v1"),
            setup_csrf: token()?,
            attempts: Mutex::default(),
            pending: Mutex::default(),
            audit_lock: Mutex::default(),
            writes: Mutex::default(),
        })
    }
    pub(super) fn configured(&self) -> Result<bool, Fault> {
        Ok(self.read()?.is_some())
    }
    fn read(&self) -> Result<Option<Account>, Fault> {
        self.store
            .get_secret(&self.key)?
            .map(|b| serde_json::from_slice(&Zeroizing::new(b)).map_err(|_| Fault::Unavailable))
            .transpose()
    }
    fn edit<T>(&self, f: impl FnOnce(&mut Account) -> Result<T, Fault>) -> Result<T, Fault> {
        let _guard = self.writes.lock().unwrap();
        let bytes = Zeroizing::new(
            self.store
                .get_secret(&self.key)?
                .ok_or(Fault::Unauthorized)?,
        );
        let mut account: Account =
            serde_json::from_slice(&bytes).map_err(|_| Fault::Unavailable)?;
        account.sessions.retain(|_, s| self.active(s));
        let result = f(&mut account)?;
        let data = Zeroizing::new(serde_json::to_vec(&account).map_err(|_| Fault::Unavailable)?);
        self.store
            .compare_exchange_secret(&self.key, Some(&bytes), Some(&data))?;
        Ok(result)
    }
    fn active(&self, s: &Session) -> bool {
        let Some(audience) = &s.audience else {
            return false;
        };
        let idle = if audience.role == Role::Local {
            3600
        } else {
            900
        };
        s.expires_at > now()
            && now().saturating_sub(s.last_seen.max(s.created_at)) < idle
            && (s.remember_me || s.instance == self.setup_csrf)
    }
    pub fn password(&self, authenticated: bool, b: &Value) -> Result<Value, Fault> {
        let get = |key: &str| b[key].as_str().ok_or(Fault::Invalid);
        let name = get("newUsername")?;
        let password = get("newPassword")?;
        let confirm = get("confirmNewPassword")?;
        if self.read()?.is_some() {
            if !authenticated {
                return Err(Fault::Unauthorized);
            }
            self.edit(|a| {
                a.verify(get("currentUsername")?, get("currentPassword")?)?;
                let mut next = Account::new(name, password, confirm)?;
                next.security = std::mem::take(&mut a.security);
                *a = next;
                Ok(json!({"status":true}))
            })
        } else {
            let mut account = Account::new(name, password, confirm)?;
            let codes = account.security.rotate()?;
            let bytes =
                Zeroizing::new(serde_json::to_vec(&account).map_err(|_| Fault::Unavailable)?);
            self.store
                .compare_exchange_secret(&self.key, None, Some(&bytes))?;
            Ok(json!({"status":true,"ownerCodes":codes}))
        }
    }
    pub fn login(
        &self,
        name: &str,
        password: &str,
        previous: &str,
        agent: &str,
        policy: SessionPolicy,
    ) -> Result<String, Fault> {
        let SessionPolicy {
            remember,
            ttl,
            pairing_only,
            audience,
        } = policy;
        let local = audience.role == Role::Local;
        let remember = remember && local;
        let ttl = ttl.min(if remember {
            604800
        } else if local {
            86400
        } else {
            3600
        });
        let id = token()?;
        self.edit(|a| {
            a.verify(name, password)?;
            if !local && !security::strong(password, name) {
                return Err(Fault::WeakPassword);
            }
            a.sessions.retain(|_, s| self.active(s));
            a.sessions.remove(&fingerprint(previous));
            if a.sessions.len() >= 128 {
                let oldest = a
                    .sessions
                    .iter()
                    .min_by_key(|(_, s)| s.created_at)
                    .unwrap()
                    .0
                    .clone();
                a.sessions.remove(&oldest);
            }
            a.sessions.insert(
                fingerprint(&id),
                Session {
                    audience: Some(audience),
                    pairing_only,
                    csrf: token()?,
                    created_at: now(),
                    last_seen: now(),
                    expires_at: now().saturating_add(ttl),
                    remember_me: remember,
                    instance: self.setup_csrf.clone(),
                    user_agent: agent.chars().take(256).collect(),
                },
            );
            Ok(())
        })?;
        let mut cookie = format!("{COOKIE}={id}; Path=/; Secure; HttpOnly; SameSite=Strict");
        if remember {
            cookie.push_str(&format!("; Max-Age={ttl}"))
        }
        Ok(cookie)
    }
    pub fn context(&self, id: &str, audience: &Audience) -> Result<(bool, bool, String), Fault> {
        let a = self.read()?;
        let session = a
            .as_ref()
            .and_then(|a| a.sessions.get(&fingerprint(id)))
            .filter(|s| {
                self.active(s)
                    && s.audience.as_ref() == Some(audience)
                    && s.pairing_only == (audience.role == Role::Phone)
            });
        if session.is_some_and(|s| now().saturating_sub(s.last_seen.max(s.created_at)) >= 60) {
            self.edit(|a| {
                let s = a
                    .sessions
                    .get_mut(&fingerprint(id))
                    .ok_or(Fault::Unauthorized)?;
                s.last_seen = now();
                Ok(())
            })?;
        }
        Ok((
            a.is_some(),
            session.is_some(),
            session.map(|s| &s.csrf).unwrap_or(&self.setup_csrf).clone(),
        ))
    }
    pub fn sessions(&self, id: &str) -> Result<Value, Fault> {
        let a = self.read()?.ok_or(Fault::Unauthorized)?;
        let current = fingerprint(id);
        Ok(
            json!({"sessions":a.sessions.iter().filter(|(_,s)|self.active(s)).map(|(key,s)|json!({"id":key,"username":a.username,"created_at":s.created_at,"last_seen":s.last_seen.max(s.created_at),"expires_at":s.expires_at,"remember_me":s.remember_me,"current":key==&current,"user_agent":s.user_agent,"role":s.audience.as_ref().map(|v|v.role)})).collect::<Vec<_>>()}),
        )
    }
    pub fn revoke_session(&self, key: &str) -> Result<(), Fault> {
        self.edit(|a| a.sessions.remove(key).map(|_| ()).ok_or(Fault::NotFound))
    }
    pub fn logout(&self, id: &str) -> Result<String, Fault> {
        self.revoke_session(&fingerprint(id))?;
        Ok(format!(
            "{COOKIE}=; Path=/; Secure; HttpOnly; SameSite=Strict; Max-Age=0"
        ))
    }
    pub fn verify_csrf(expected: &str, actual: &str) -> Result<(), Fault> {
        if bool::from(expected.as_bytes().ct_eq(actual.as_bytes())) {
            Ok(())
        } else {
            Err(Fault::Csrf)
        }
    }
    pub fn routes() -> Value {
        json!({"routes":GRANTABLE.iter().map(|(p,m)|json!({"path":p,"methods":m})).collect::<Vec<_>>()})
    }
    pub fn tokens(&self) -> Result<Value, Fault> {
        let a = self.read()?.ok_or(Fault::Unauthorized)?;
        Ok(
            json!({"tokens":a.tokens.iter().filter(|(_,t)|t.expires_at>now()).map(|(id,t)|json!({"hash":id,"username":a.username,"expires_at":t.expires_at,"created_at":t.created_at,"scopes":t.scopes})).collect::<Vec<_>>()}),
        )
    }
    pub fn mint(&self, b: &Value) -> Result<Value, Fault> {
        let scopes: Vec<Scope> =
            serde_json::from_value(b["scopes"].clone()).map_err(|_| Fault::Invalid)?;
        if scopes.is_empty()
            || scopes.len() > GRANTABLE.len()
            || scopes.iter().any(|s| {
                s.methods.is_empty()
                    || !GRANTABLE.iter().any(|(p, m)| {
                        s.path == *p && s.methods.iter().all(|x| m.contains(&x.as_str()))
                    })
            })
        {
            return Err(Fault::Invalid);
        }
        let raw = token()?;
        self.edit(|a| {
            a.tokens.retain(|_, t| t.expires_at > now());
            if a.tokens.len() >= 64 {
                return Err(Fault::Conflict);
            }
            a.tokens.insert(
                fingerprint(&raw),
                ApiToken {
                    expires_at: now().saturating_add(b.get("ttl_seconds").map_or(
                        Ok(86400),
                        |v| {
                            v.as_u64()
                                .filter(|t| (60..=604800).contains(t))
                                .ok_or(Fault::Invalid)
                        },
                    )?),
                    created_at: now(),
                    scopes,
                },
            );
            Ok(())
        })?;
        Ok(json!({"status":true,"token":raw}))
    }
    pub fn revoke_token(&self, id: &str) -> Result<(), Fault> {
        self.edit(|a| a.tokens.remove(id).map(|_| ()).ok_or(Fault::NotFound))
    }
    pub fn authorize_token(&self, raw: &str, path: &str, method: &str) -> Result<(), Fault> {
        let a = self.read()?.ok_or(Fault::Unauthorized)?;
        let t = a.tokens.get(&fingerprint(raw)).ok_or(Fault::Unauthorized)?;
        if t.expires_at > now()
            && t.scopes
                .iter()
                .any(|s| s.path == path && s.methods.iter().any(|m| m == method))
        {
            Ok(())
        } else {
            Err(Fault::Forbidden)
        }
    }
}
impl From<StateError> for Fault {
    fn from(e: StateError) -> Self {
        match e {
            StateError::Conflict => Self::Conflict,
            StateError::InvalidValue | StateError::InvalidKey => Self::Invalid,
            _ => Self::Unavailable,
        }
    }
}
