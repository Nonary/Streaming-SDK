//! Declarations for a paired peer. Core selects the peer, identities and keys.
mod extensions;
use super::{
    claims::{self, Claimant, Supports},
    manifest::{self, Config, Setting},
    packaged::{Preferences, Slot},
    settings,
};
use crate::Result;
pub use extensions::Invocation;
use roxmltree::Node;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "lowercase")]
enum On {
    Applist,
    Launch,
    Resume,
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct Query {
    on: On,
    field: String,
    setting: String,
    #[serde(default, deserialize_with = "present")]
    omit: Option<Value>,
    #[serde(default)]
    requires: Vec<String>,
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct Video {
    field: String,
    setting: String,
    #[serde(default, deserialize_with = "present")]
    omit: Option<u32>,
}

#[derive(Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
struct Cancel {
    advertisement: String,
    field: String,
}

#[derive(Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Bindings {
    query: Vec<Query>,
    app_fields: Vec<String>,
    #[serde(default, deserialize_with = "present")]
    artwork_revision: Option<String>,
    #[serde(default, deserialize_with = "present")]
    cancel: Option<Cancel>,
    announce: Vec<Video>,
    extensions: extensions::Declarations,
}

// Omission opts out. An explicit null is a malformed declaration, especially
// for cancel, where silently dropping the guard would change the operation.
fn present<'de, T: Deserialize<'de>, D: serde::Deserializer<'de>>(
    d: D,
) -> std::result::Result<Option<T>, D::Error> {
    match Option::<T>::deserialize(d)? {
        Some(value) => Ok(Some(value)),
        None => Err(serde::de::Error::custom("expected a non-null field")),
    }
}

fn name(s: &str) -> bool {
    s.len() <= 64
        && s.starts_with(|c: char| c.is_ascii_alphabetic())
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

fn public_query(key: &str) -> bool {
    name(key)
        && !matches!(
            key.to_ascii_lowercase().as_str(),
            "uniqueid"
                | "uuid"
                | "devicename"
                | "appid"
                | "appuuid"
                | "pairedsessionapp"
                | "mode"
                | "hdrmode"
                | "additionalstates"
                | "sops"
                | "rikey"
                | "rikeyid"
                | "localaudioplaymode"
                | "surroundaudioinfo"
                | "remotecontrollersbitmap"
                | "gcmap"
                | "psmap"
                | "gcpersist"
                | "corever"
                | "phrase"
                | "salt"
                | "token"
                | "pin"
                | "clientcert"
                | "clientchallenge"
                | "serverchallengeresp"
                | "clientpairingsecret"
        )
}

fn token(s: &str) -> bool {
    (1..=64).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._~-".contains(&b))
}

impl Bindings {
    pub(crate) fn parse(bytes: &[u8], settings: &[Setting]) -> Result<Self> {
        let spec: Self =
            serde_json::from_slice(bytes).map_err(|_| "invalid client protocol artifact")?;
        let setting = |key: &str| {
            settings
                .iter()
                .find(|s| s.key == key)
                .ok_or("unknown protocol setting")
        };
        for q in &spec.query {
            let s = setting(&q.setting)?;
            if !public_query(&q.field)
                || q.requires.len() > 4
                || !q.requires.iter().all(|k| name(k))
                || q.omit
                    .as_ref()
                    .is_some_and(|value| !settings::accepts(s, value))
                || !s.choices.iter().all(|v| token(v))
            {
                return Err("invalid or repeated client query binding".into());
            }
        }
        for a in &spec.announce {
            let s = setting(&a.setting)?;
            let key = a.field.to_ascii_lowercase();
            if a.field.len() > 64
                || !a.field.strip_prefix("x-ml-video.").is_some_and(name)
                || matches!(
                    key.as_str(),
                    "x-ml-video.capturetiming" | "x-ml-video.configuredbitratekbps"
                )
                || s.kind != "integer"
                || s.min.is_none_or(|n| n < 0)
                || a.omit.is_some_and(|v| !settings::accepts(s, &v.into()))
            {
                return Err("invalid or reserved video preference".into());
            }
        }
        spec.check(1)?;
        Ok(spec)
    }

    /// What has to hold for one file and again for all of them together.
    /// Limits are per file.
    fn check(&self, files: usize) -> Result<()> {
        let mut keys = BTreeSet::new();
        if self.query.len() > 16 * files
            || self.announce.len() > 4 * files
            || self.app_fields.len() > 16 * files
            || self
                .app_fields
                .iter()
                .chain(&self.artwork_revision)
                .any(|tag| {
                    !name(tag) || matches!(tag.as_str(), "ID" | "AppTitle") || !keys.insert(tag)
                })
            || self
                .cancel
                .as_ref()
                .is_some_and(|c| !name(&c.advertisement) || !public_query(&c.field))
        {
            return Err("invalid client protocol field declaration".into());
        }
        let mut params = BTreeSet::new();
        if !self
            .query
            .iter()
            .all(|q| params.insert((&q.on, q.field.to_ascii_lowercase())))
        {
            return Err("invalid or repeated client query binding".into());
        }
        self.extensions.validate(&self.query, &self.announce, files)
    }

    /// Dropping one of these would turn a checked request into an unchecked one.
    fn guards(&self) -> bool {
        self.cancel.is_some() || self.extensions.guards()
    }

    /// Equal declarations are shared, so two plugins can read the same field
    /// or offer the same call. `check` finds whatever really clashes.
    fn merge(&mut self, other: &Self, id: &str, owner: u16) -> Result<()> {
        // Settings belong to one plugin. Fields on the wire are shared.
        self.query.extend(other.query.iter().cloned().map(|mut q| {
            q.setting = scoped(id, &q.setting);
            q
        }));
        self.announce
            .extend(other.announce.iter().cloned().map(|mut a| {
                a.setting = scoped(id, &a.setting);
                a
            }));
        share(&mut self.app_fields, &other.app_fields);
        one(&mut self.artwork_revision, &other.artwork_revision)?;
        one(&mut self.cancel, &other.cancel)?;
        self.extensions.merge(&other.extensions, owner)
    }

    /// Give way to a plugin that supports this one and sets the same fields.
    /// Checks, calls and messages stay. Their author has to avoid those.
    fn behind(&self, front: &Self) -> Self {
        let mut own = self.clone();
        let sets = |on: &On, field: &str| {
            front
                .query
                .iter()
                .map(|q| (&q.on, &q.field))
                .chain(
                    front
                        .extensions
                        .parameters
                        .iter()
                        .map(|p| (&p.on, &p.field)),
                )
                .any(|(o, f)| o == on && f.eq_ignore_ascii_case(field))
        };
        let sends = |field: &str| {
            front
                .announce
                .iter()
                .map(|a| &a.field)
                .chain(&front.extensions.announce)
                .any(|f| f.eq_ignore_ascii_case(field))
        };
        own.query.retain(|q| !sets(&q.on, &q.field));
        own.extensions.parameters.retain(|p| !sets(&p.on, &p.field));
        own.announce.retain(|a| !sends(&a.field));
        own.extensions.announce.retain(|a| !sends(a));
        if front.artwork_revision.is_some()
            || own
                .artwork_revision
                .as_ref()
                .is_some_and(|r| front.app_fields.contains(r))
        {
            own.artwork_revision = None;
        }
        own.app_fields
            .retain(|f| front.artwork_revision.as_ref() != Some(f));
        own
    }

    /// Why these two cannot both be used, if so.
    fn clash(&self, other: &Self) -> Option<String> {
        let mut both = Self::default();
        both.merge(self, "a", 1)
            .and_then(|()| both.merge(other, "b", 2))
            .and_then(|()| both.check(2))
            .err()
            .map(|e| e.to_string())
    }
}

/// A protocol file and the binding it came with.
#[derive(Clone)]
struct Source<'a> {
    who: Claimant<'a>,
    spec: std::borrow::Cow<'a, Bindings>,
}

/// Two files that cannot both be used, and the reason.
struct Clash {
    claim: String,
    pair: [usize; 2],
    reason: String,
}

/// Let supporting files replace what they share with the ones they support,
/// then list the pairs that still clash. By pair, since three plugins can have
/// two unrelated disagreements.
fn clashes(files: &mut [Source<'_>]) -> Vec<Clash> {
    files.sort_by_key(|f| f.who.id);
    let mut found = Vec::new();
    for a in 0..files.len() {
        for b in a + 1..files.len() {
            let Some(mut reason) = files[a].spec.clash(&files[b].spec) else {
                continue;
            };
            let lead = claims::settle(&[files[a].who, files[b].who], None).lead;
            if let Some(front) = lead.filter(|l| !l.next.is_empty()) {
                let (front, back) = if front.id == files[a].who.id {
                    (a, b)
                } else {
                    (b, a)
                };
                let own = files[back].spec.behind(&files[front].spec);
                match own.clash(&files[front].spec) {
                    Some(e) => reason = e,
                    None => {
                        files[back].spec = std::borrow::Cow::Owned(own);
                        continue;
                    }
                }
            }
            found.push(Clash {
                claim: format!("{PAIR}{}|{}", files[a].who.id, files[b].who.id),
                pair: [a, b],
                reason,
            });
        }
    }
    found
}
const PAIR: &str = "client-protocol:";
static NO_SUPPORT: Supports = Supports::new();

pub(super) fn title(claim: &str) -> String {
    if claim.starts_with(PAIR) {
        "The same host field, call or message"
    } else {
        claim
    }
    .into()
}

pub(super) fn choices(
    providers: &[super::packaged::Provider],
    picks: &super::packaged::Picks,
) -> Vec<claims::Choice> {
    let mut files: Vec<_> = providers
        .iter()
        .filter_map(|p| {
            Some(Source {
                who: p.claimant(),
                spec: std::borrow::Cow::Borrowed(p.protocol.as_ref()?),
            })
        })
        .collect();
    clashes(&mut files)
        .into_iter()
        .filter_map(|c| {
            // Declared support did not cover this one, so it takes a person.
            let who = c.pair.map(|i| Claimant {
                supports: &NO_SUPPORT,
                ..files[i].who
            });
            claims::choice(&c.claim, &who, picks.get(&c.claim).map(String::as_str))
        })
        .collect()
}

fn ending(id: &str) -> &str {
    id.strip_prefix("core.client-protocol").unwrap_or(id)
}

fn scoped(id: &str, setting: &str) -> String {
    format!("{id}/{setting}")
}

fn share<T: Clone + PartialEq>(into: &mut Vec<T>, from: &[T]) {
    for item in from {
        if !into.contains(item) {
            into.push(item.clone());
        }
    }
}

fn one<T: Clone + PartialEq>(into: &mut Option<T>, from: &Option<T>) -> Result<()> {
    match (&*into, from) {
        (Some(a), Some(b)) if a != b => Err("only one plugin can declare this check".into()),
        (None, Some(b)) => {
            *into = Some(b.clone());
            Ok(())
        }
        _ => Ok(()),
    }
}

/// One plugin's part of the merged declarations.
struct File {
    /// `.example` of `core.client-protocol.example`. Its session hook has the
    /// same ending.
    name: String,
    /// Its bit in `Message::owners`. Zero if the file was left out.
    owner: u16,
    plan: crate::negotiation::Plan,
    checked: Vec<String>,
}

/// What one session hook asked for. A hook without a protocol file of its own
/// sees everything, as the only hook always did.
pub struct Share {
    pub owners: u16,
    pub plan: crate::negotiation::Plan,
    pub reviews: bool,
}

#[derive(Default)]
pub struct Protocol {
    spec: Bindings,
    files: Vec<File>,
    config: Config,
    invocation: Invocation,
    app_uuid: Option<String>,
    run: Option<String>,
    issued: std::sync::OnceLock<String>,
}

// Validated extension fields, borrowed during session setup.
#[repr(C)]
pub struct Attribute {
    name: [u8; 65],
    value: u32,
}

impl Attribute {
    pub fn key(&self) -> Result<&str> {
        Ok(std::ffi::CStr::from_bytes_until_nul(&self.name)?.to_str()?)
    }
    pub fn value(&self) -> u32 {
        self.value
    }
}

fn matches_tag(node: Node<'_, '_>, name: &str) -> bool {
    node.has_tag_name(name) && node.tag_name().namespace().is_none()
}

fn scalar<'a>(node: Node<'a, '_>) -> Option<&'a str> {
    let child = node.first_child()?;
    if !child.is_text() || child.next_sibling().is_some() {
        return None;
    }
    child.text().filter(|v| manifest::text(v, 256, false))
}

fn unique<'a>(root: Node<'a, '_>, key: &str) -> Option<&'a str> {
    let mut matches = root.children().filter(|n| matches_tag(*n, key));
    let first = matches.next()?;
    if matches.next().is_some() {
        return None;
    }
    scalar(first)
}

impl Protocol {
    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn fixture(bytes: &[u8], settings: &[Setting]) -> Self {
        assert!(settings::supported(settings));
        let spec = Bindings::parse(bytes, settings).unwrap();
        Self {
            files: vec![File::new("", 1, &spec)],
            spec,
            config: settings::effective(settings, &Config::new()),
            ..Default::default()
        }
    }

    /// Files by the end of their ID, "" for the plain binding. "b>a" reads b
    /// supports a.
    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn fixtures(
        files: &[(&str, Value)],
        settings: &[Setting],
        supports: &[&str],
        picks: &[(&str, &str)],
    ) -> Result<Self> {
        let id = |name: &str| {
            if name.is_empty() {
                "core.client-protocol".into()
            } else {
                format!("core.client-protocol.{name}")
            }
        };
        let ids: Vec<_> = files.iter().map(|(name, _)| id(name)).collect();
        let declared: Vec<_> = files
            .iter()
            .map(|(name, _)| {
                supports
                    .iter()
                    .filter_map(|s| s.split_once('>'))
                    .filter(|(by, _)| by == name)
                    .map(|(_, of)| (id(of), semver::VersionReq::STAR))
                    .collect::<Supports>()
            })
            .collect();
        let sources = files
            .iter()
            .enumerate()
            .map(|(i, (name, spec))| {
                (
                    Source {
                        who: Claimant {
                            id: &ids[i],
                            version: None,
                            supports: &declared[i],
                            incumbent: name.is_empty(),
                        },
                        spec: std::borrow::Cow::Owned(
                            Bindings::parse(spec.to_string().as_bytes(), settings).unwrap(),
                        ),
                    },
                    settings::effective(settings, &Config::new()),
                )
            })
            .collect();
        let picks = picks
            .iter()
            .map(|(pair, pick)| {
                let (a, b) = pair.split_once('|').unwrap();
                (format!("{PAIR}{}|{}", id(a), id(b)), id(pick))
            })
            .collect();
        Self::build(sources, &picks)
    }

    /// Merge the client's trusted protocol declarations and saved claim choices.
    /// This step does not contact a peer or open a streaming session.
    pub fn select(prefs: &mut Preferences) -> Result<Self> {
        let selected = prefs.arrange(Slot::ClientProtocol)?.plugins;
        let files = selected
            .iter()
            .map(|s| {
                let spec = s
                    .provider
                    .protocol
                    .as_ref()
                    .ok_or("missing client protocol artifact")?;
                Ok((
                    Source {
                        who: s.provider.claimant(),
                        spec: std::borrow::Cow::Borrowed(spec),
                    },
                    s.config.clone(),
                ))
            })
            .collect::<Result<Vec<_>>>()?;
        if files.len() < 2 {
            return Self::build(files, &Default::default());
        }
        Self::build(files, prefs.picks()?)
    }

    /// A clash leaves out one whole file. Half a plugin would be harder to
    /// understand than none, and its hook can see that its messages are gone.
    fn build(files: Vec<(Source<'_>, Config)>, picks: &super::packaged::Picks) -> Result<Self> {
        let (mut files, configs): (Vec<_>, Vec<_>) = files
            .into_iter()
            .map(|(f, config)| (f.clone(), (f.who.id, config)))
            .unzip();
        let mut configs: BTreeMap<_, _> = configs.into_iter().collect();
        let mut left = Vec::new();
        loop {
            let original = files.clone();
            let mut found = clashes(&mut files);
            // An answer can take a file out of another, still open clash.
            let answered = |c: &Clash| picks.contains_key(&c.claim);
            if found.iter().any(answered) {
                found.retain(answered);
            }
            let mut out = BTreeSet::new();
            for c in found {
                let who = c.pair.map(|i| Claimant {
                    supports: &NO_SUPPORT,
                    ..files[i].who
                });
                let now = claims::settle(&who, picks.get(&c.claim).map(String::as_str));
                let kept = now.lead.map(|l| l.id);
                for i in c
                    .pair
                    .into_iter()
                    .filter(|i| kept.as_deref() != Some(files[*i].who.id))
                {
                    let other = c.pair[usize::from(i == c.pair[0])];
                    let (id, by) = (files[i].who.id, files[other].who.id);
                    if now.clash && files[i].spec.guards() {
                        // Going on would send a request it wanted to check.
                        return Err(format!(
                            "{id} checks requests before they are sent, but clashes with {by} ({}). Pick one of them under Settings, Plugins, Core",
                            c.reason).into());
                    }
                    if out.insert(id) && now.clash {
                        crate::incident::warn(
                            "session.protocol.clash",
                            "Plugin left out",
                            format!(
                                "{id} and {by} use the same host field, call or message differently ({})",
                                c.reason
                            ),
                            "The other plugins continue. Pick one of them under Settings, Plugins, Core",
                        );
                    }
                }
            }
            if out.is_empty() {
                break;
            }
            // Undo replacements made for a file that is now gone.
            files = original
                .into_iter()
                .filter(|f| !out.contains(f.who.id))
                .collect();
            left.extend(out);
        }
        let mut all = Self::default();
        for (i, file) in files.iter().enumerate() {
            let owner = 1u16
                .checked_shl(i as u32)
                .ok_or("too many client protocol files")?;
            all.spec.merge(&file.spec, file.who.id, owner)?;
            let config = configs.remove(file.who.id).unwrap_or_default();
            all.config.extend(
                config
                    .into_iter()
                    .map(|(k, v)| (scoped(file.who.id, &k), v)),
            );
            all.files
                .push(File::new(ending(file.who.id), owner, &file.spec));
        }
        all.spec.check(files.len().max(1))?;
        all.files.extend(
            left.into_iter()
                .map(|id| File::new(ending(id), 0, &Bindings::default())),
        );
        Ok(all)
    }

    pub fn share(&self, hook: &str) -> Share {
        let name = hook.strip_prefix("core.session-hooks").unwrap_or(hook);
        let prepare = self
            .invocation
            .prepare
            .as_ref()
            .map(|call| call.operation());
        let reviews = |file: &File| prepare.is_some_and(|op| file.checked.iter().any(|c| c == op));
        match self.files.iter().find(|file| file.name == name) {
            Some(file) => Share {
                owners: file.owner,
                plan: file.plan.clone(),
                reviews: reviews(file),
            },
            None => Share {
                owners: u16::MAX,
                plan: self.transport().clone(),
                reviews: self.files.iter().any(reviews),
            },
        }
    }

    fn query(&self, on: On, root: Node<'_, '_>) -> String {
        let mut fields = Vec::new();
        for q in &self.spec.query {
            if q.on != on {
                continue;
            }
            let value = &self.config[&q.setting];
            if q.omit.as_ref() == Some(value)
                || !q.requires.iter().all(|k| {
                    unique(root, k).is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
                })
            {
                continue;
            }
            // Effective values passed the setting schema. Choice strings are
            // single URL tokens, so one binding can never create two fields.
            let wire = match value {
                Value::Bool(v) => u8::from(*v).to_string(),
                Value::String(s) => s.clone(),
                _ => value.to_string(),
            };
            fields.push(format!("{}={wire}", q.field));
        }
        for value in &self.spec.extensions.parameters {
            if value.on == on
                && let Some(v) = self.invocation.values.get(&value.field)
            {
                fields.push(format!("{}={}", value.field, crate::routes::escape(v)));
            }
        }
        fields.join("&")
    }

    pub fn list_query(&self, root: Node<'_, '_>) -> String {
        self.query(On::Applist, root)
    }

    pub fn start_query(&self, root: Node<'_, '_>, resume: bool) -> String {
        self.query(if resume { On::Resume } else { On::Launch }, root)
    }

    // Keep a supplied guard mandatory. Never downgrade to an unconditional
    // cancel when the host does not advertise this binding.
    pub fn cancel_query(&self, root: Node<'_, '_>, app: u32) -> Result<Option<String>> {
        let Some(c) = &self.spec.cancel else {
            return Ok(None);
        };
        if app == 0
            || !unique(root, &c.advertisement).is_some_and(|s| {
                s.bytes().all(|b| b.is_ascii_digit()) && s.parse::<u32>().is_ok_and(|v| v > 0)
            })
        {
            return Err(
                "the paired host did not confirm conditional quit support; no quit sent".into(),
            );
        }
        Ok(Some(format!("{}={app}", c.field)))
    }

    pub fn announce(&self) -> Vec<Attribute> {
        self.spec
            .announce
            .iter()
            .filter_map(|a| {
                let value = self.config[&a.setting].as_u64()? as u32;
                if a.omit == Some(value) {
                    return None;
                }
                Some((&a.field, value))
            })
            .chain(
                self.invocation
                    .announce
                    .iter()
                    .map(|(field, value)| (field, *value)),
            )
            .map(|(field, value)| {
                let mut name = [0; 65];
                name[..field.len()].copy_from_slice(field.as_bytes());
                Attribute { name, value }
            })
            .collect()
    }

    pub fn details(&self, app: Node<'_, '_>) -> Option<Vec<u8>> {
        #[derive(Serialize)]
        struct Row<'a> {
            #[serde(skip_serializing_if = "BTreeMap::is_empty")]
            fields: BTreeMap<&'a str, Vec<&'a str>>,
            #[serde(rename = "artworkRevision", skip_serializing_if = "Option::is_none")]
            revision: Option<&'a str>,
        }
        let mut fields = BTreeMap::new();
        for tag in &self.spec.app_fields {
            let values = app
                .children()
                .filter(|n| matches_tag(*n, tag))
                .take(9)
                .map(scalar)
                .collect::<Option<Vec<_>>>();
            if let Some(values) = values.filter(|v| (1..=8).contains(&v.len())) {
                fields.insert(tag.as_str(), values);
            }
        }
        let revision = self
            .spec
            .artwork_revision
            .as_ref()
            .and_then(|tag| unique(app, tag));
        if fields.is_empty() && revision.is_none() {
            return None;
        }
        serde_json::to_vec(&Row { fields, revision })
            .ok()
            .filter(|bytes| bytes.len() <= 4096 * self.files.len().max(1))
    }
}

impl File {
    fn new(name: &str, owner: u16, spec: &Bindings) -> Self {
        Self {
            name: name.into(),
            owner,
            plan: spec.extensions.transport.clone(),
            checked: spec.extensions.checked(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use roxmltree::Document;
    use serde_json::json;

    fn fields() -> Vec<Setting> {
        serde_json::from_value(json!([
            {"key":"amount","kind":"integer","label":"Amount","min":0,"max":100,"default":15},
            {"key":"mode","kind":"choice","label":"Mode","choices":["auto","0","1"],"default":"auto"},
            {"key":"enabled","kind":"boolean","label":"Enabled","default":false}
        ])).unwrap()
    }

    #[test]
    fn bindings_cannot_replace_core_fields_or_add_requests() {
        let query = |field: &str| json!({"on":"launch","field":field,"setting":"mode"});
        let video = |field: &str| json!({"field":field,"setting":"amount"});
        let fields = fields();
        let invalid = |spec: Value| {
            assert!(
                Bindings::parse(&spec.to_string().into_bytes(), &fields).is_err(),
                "{spec}"
            );
        };
        for key in [
            "AppID",
            "RIKEYID",
            "uniqueid",
            "PairedSessionApp",
            "uuid",
            "corever",
            "mode",
            "gcmap",
            "x&b",
            "name=value",
            "word%00",
        ] {
            invalid(json!({"query":[query(key)]}));
            invalid(json!({"cancel":{"advertisement":"Ready","field":key}}));
        }
        for key in [
            "x-nv-video.option",
            "x-ml-video.captureTiming",
            "x-ml-video.configuredBitrateKbps",
            "x-ml-video.a\r\n",
            "x-ml-video.",
        ] {
            invalid(json!({"announce":[video(key)]}));
        }
        invalid(json!({"query":[query("Same"), query("same")]}));
        invalid(json!({"query":[{"on":"cancel","field":"extra","setting":"mode"}]}));
        invalid(json!({"query":[{"on":"applist","field":"extra","setting":"absent"}]}));
        invalid(json!({"query":[{"on":"launch","field":"extra","setting":"mode","omit":0}]}));
        invalid(json!({"query":(0..17).map(|i|query(&format!("x{i}"))).collect::<Vec<_>>()}));
        invalid(
            json!({"announce":(0..5).map(|i|video(&format!("x-ml-video.x{i}"))).collect::<Vec<_>>()}),
        );
        invalid(json!({"announce":[video("x-ml-video.a"),video("x-ml-video.A")]}));
        invalid(json!({"announce":[{"field":"x-ml-video.x","setting":"enabled"}]}));
        invalid(json!({"cancel":null}));
        invalid(json!({"query":[{"on":"launch","field":"hint","setting":"enabled","omit":null}]}));
        invalid(json!({"app_fields":["ID"]}));
        invalid(json!({"app_fields":["Local"],"artwork_revision":"Local"}));
        invalid(json!({"url":"https://example.invalid"}));
        let mut unsafe_choice = fields.clone();
        unsafe_choice[1].choices.push("a&b=1".into());
        assert!(
            Bindings::parse(
                json!({"query":[query("Option")]}).to_string().as_bytes(),
                &unsafe_choice
            )
            .is_err()
        );
    }

    fn stacked(files: &[(&str, Value)]) -> Result<Protocol> {
        Protocol::fixtures(files, &fields(), &[], &[])
    }

    #[test]
    fn a_package_choice_changes_routes_and_offers_together_on_next_selection() -> Result<()> {
        use crate::routes::{Call, Scope};

        let data = tempfile::tempdir()?;
        let bundle = tempfile::tempdir()?;
        let manager = crate::Manager::new(
            "org.example.player",
            "1.0.0",
            crate::Paths {
                private_data: Some(data.path().to_owned()),
                bundled_plugins: Some(bundle.path().to_owned()),
            },
        )?;
        for (name, flag) in [("left", 64), ("right", 128)] {
            let id = format!("core.client-protocol.{name}");
            let binding = json!({"contract":"client-protocol/1", "id":id, "name":name});
            let spec = json!({"extensions":{
                "routes":[{"operation":"layout","path":name,"method":"GET",
                           "scope":"paired","write":false,"max_reply":32}],
                "transport":{"channels":[{"offer":"x-pad","value":1,"flags":flag}]}
            }});
            std::fs::write(
                bundle.path().join(format!("client-protocol.{name}.json")),
                binding.to_string(),
            )?;
            std::fs::write(bundle.path().join(format!("{id}.json")), spec.to_string())?;
        }

        let snapshot = manager.state()?;
        let question = &snapshot["choices"][0];
        assert_eq!(question["needed"], true);
        let claim = question["claim"].as_str().unwrap();
        let select = |id| -> Result<Protocol> {
            manager.choose(claim, id)?;
            Protocol::select(&mut manager.preferences())
        };
        let left = select("core.client-protocol.left")?;
        let right = select("core.client-protocol.right")?;
        let call: Call = serde_json::from_value(json!({"operation":"layout"}))?;
        for (protocol, path, flags) in [(left, "left", 64), (right, "right", 128)] {
            assert_eq!(call.request(&protocol, Scope::Paired)?.path, path);
            let answer = protocol
                .transport()
                .negotiate("a=x-pad:1", &[], false, &Value::Null);
            assert_eq!(answer.flags, flags);
        }
        Ok(())
    }

    #[test]
    fn protocol_files_merge_without_sharing_settings() {
        let prepare = |op: &str| json!({"operation":op,"path":format!("{op}/x"),"method":"POST","scope":"prepare","write":true,"max_reply":64});
        let mut p = stacked(&[
            ("menu", json!({
                "query":[{"on":"launch","field":"menu","setting":"mode"}],
                "app_fields":["Tag"], "announce":[{"field":"x-ml-video.a","setting":"amount"}],
                "extensions":{"server_fields":["Entry","Shared"],"repeated":["Entry"],"list_limits":{"Entry":16},
                    "check_prepare":true,"routes":[prepare("menu")],
                    "parameters":[{"on":"resume","field":"monitor"}],
                    "transport":{"samples":true,"poll_ms":5,"max_h264_level":42}}})),
            ("stats", json!({
                "query":[{"on":"launch","field":"stats","setting":"mode"}],
                "app_fields":["Tag","Rank"], "artwork_revision":"Rev",
                "extensions":{"server_fields":["Shared","Entry"],"repeated":["Entry"],"list_limits":{"Entry":32},
                    "routes":[prepare("stats")], "parameters":[{"on":"resume","field":"monitor"}],
                    "transport":{"units":true,"poll_us":900,"max_h264_level":31}}})),
        ]).unwrap();
        // Both use a setting called "mode". They are still two settings.
        p.config
            .insert("core.client-protocol.stats/mode".into(), json!("1"));
        let doc = Document::parse("<root/>").unwrap();
        assert_eq!(
            p.start_query(doc.root_element(), false),
            "menu=auto&stats=1"
        );
        assert_eq!(p.announce().len(), 1);
        let app = Document::parse("<App><Tag>a</Tag><Rank>b</Rank><Rev>7</Rev></App>").unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&p.details(app.root_element()).unwrap()).unwrap(),
            json!({"fields":{"Tag":["a"],"Rank":["b"]},"artworkRevision":"7"})
        );
        // Shared list, larger limit.
        let xml = format!("<root>{}</root>", "<Entry>x</Entry>".repeat(20));
        let doc = Document::parse(&xml).unwrap();
        assert_eq!(
            p.public_values(doc.root_element(), "Entry").unwrap().len(),
            20
        );

        // Each hook keeps its own plan. An unrelated hook sees all of it.
        let us = |hook: &str| p.share(hook).plan.poll_interval().as_micros();
        assert_eq!(
            (
                us("core.session-hooks.menu"),
                us("core.session-hooks.stats")
            ),
            (5000, 900)
        );
        assert_eq!(us("core.session-hooks.other"), 900);
        assert_eq!(p.share("core.session-hooks.menu").owners, 1);
        assert_eq!(p.share("core.session-hooks.stats").owners, 2);
        assert_eq!(p.share("core.session-hooks.other").owners, u16::MAX);
        assert!(!p.check_prepare());
        // Only the plugin that owns the prepared call reviews its reply.
        let call = |op: &str| serde_json::from_value(json!({"operation":op,"write":true})).unwrap();
        p.invocation.prepare = Some(call("stats"));
        assert!(!p.check_prepare()); // it did not ask for a review
        p.invocation.prepare = Some(call("menu"));
        assert!(p.check_prepare());
        assert!(
            p.share("core.session-hooks.menu").reviews
                && p.share("core.session-hooks.other").reviews
        );
        assert!(!p.share("core.session-hooks.stats").reviews);
    }

    #[test]
    fn a_clash_waits_for_the_user_but_never_skips_a_check() {
        let message = |flags: u32, max: u32| {
            json!({"extensions":{"transport":{"samples":true,"channels":[
            {"offer":"x-a","value":1,"flags":flags,"messages":[{"id":6000,"max":max,"send":true,"reliable":true}]}]}}})
        };
        // The same file twice is not a clash. Both plugins own the message.
        let same = stacked(&[("a", message(64, 8)), ("b", message(64, 8))]).unwrap();
        assert_eq!((same.files[0].owner, same.files[1].owner), (1, 2));
        let doc = Document::parse("<root/>").unwrap();
        let root = doc.root_element();
        for other in [
            message(128, 8), // one ID, two channels
            message(64, 9),  // one flag, two meanings
            json!({"query":[{"on":"launch","field":"Menu","setting":"mode"}]}),
            json!({"announce":[{"field":"x-ml-video.A","setting":"amount"}]}),
            json!({"artwork_revision":"Other"}),
            json!({"extensions":{"routes":[{"operation":"op","path":"other","scope":"paired","method":"GET","max_reply":32,"write":false}]}}),
        ] {
            let mut one = message(64, 8);
            one["query"] = json!([{"on":"launch","field":"menu","setting":"mode"}]);
            one["announce"] = json!([{"field":"x-ml-video.a","setting":"amount"}]);
            one["artwork_revision"] = json!("Rev");
            one["extensions"]["routes"] = json!([{"operation":"op","path":"test","scope":"paired","method":"GET","max_reply":32,"write":false}]);
            let free = json!({"query":[{"on":"launch","field":"free","setting":"mode"}]});
            let used = |files: &[(&str, Value)], picks: &[(&str, &str)]| {
                let p = Protocol::fixtures(files, &fields(), &[], picks).unwrap();
                let left: Vec<_> = p
                    .files
                    .iter()
                    .filter(|f| f.owner == 0)
                    .map(|f| f.name.clone())
                    .collect();
                (p.start_query(root, false), left, p)
            };
            let three = |a: &'static str| {
                [
                    (a, one.clone()),
                    ("low", other.clone()),
                    ("free", free.clone()),
                ]
            };
            for files in [three("one"), {
                let [a, b, c] = three("one");
                [c, b, a]
            }] {
                // Unanswered, neither runs. The third never notices.
                let (query, left, p) = used(&files, &[]);
                assert_eq!(
                    (query.as_str(), left),
                    ("free=auto", vec![".low".into(), ".one".into()]),
                    "{other}"
                );
                let low = p.share("core.session-hooks.low");
                assert!(low.owners == 0 && !low.plan.needs_worker());
                assert_eq!(
                    used(&files, &[("low|one", "one")]).0,
                    "free=auto&menu=auto",
                    "{other}"
                );
                assert_eq!(used(&files, &[("low|one", "low")]).1, [".one"]);
            }
            // The one that was there first stays until the user decides.
            assert_eq!(used(&three(""), &[]).1, [".low"]);
            // A clash with a file that also checks requests is an error, unless
            // the user left it out.
            let mut guarded = other;
            guarded["cancel"] = json!({"advertisement":"Ready","field":"app"});
            let files = [("one", one), ("low", guarded)];
            let error = Protocol::fixtures(&files, &fields(), &[], &[])
                .err()
                .unwrap()
                .to_string();
            assert!(error.contains("core.client-protocol.low"), "{error}");
            assert_eq!(used(&files, &[("low|one", "one")]).1, [".low"]);
        }
        let cancel = |field: &str| json!({"cancel":{"advertisement":"Ready","field":field}});
        assert!(stacked(&[("a", cancel("x")), ("b", cancel("x"))]).is_ok());
        assert!(stacked(&[("a", cancel("x")), ("b", cancel("y"))]).is_err());
        // A guard also applies to a file without one.
        let p = stacked(&[("a", json!({})), ("b", cancel("x"))]).unwrap();
        assert!(p.cancel_query(root, 5).is_err());
    }

    #[test]
    fn a_supporting_file_replaces_only_the_shared_fields() {
        let old = json!({"query":[{"on":"launch","field":"menu","setting":"mode"},{"on":"launch","field":"keep","setting":"mode"}],
            "announce":[{"field":"x-ml-video.a","setting":"amount"}], "artwork_revision":"Old"});
        let new = json!({"query":[{"on":"launch","field":"Menu","setting":"enabled"},{"on":"resume","field":"keep","setting":"mode"}],
            "artwork_revision":"New"});
        let third = json!({"query":[{"on":"launch","field":"third","setting":"mode"}]});
        let doc = Document::parse("<root/>").unwrap();
        for files in [
            [
                ("old", old.clone()),
                ("new", new.clone()),
                ("x", third.clone()),
            ],
            [("x", third), ("new", new.clone()), ("old", old.clone())],
        ] {
            let p = Protocol::fixtures(&files, &fields(), &["new>old"], &[]).unwrap();
            assert!(p.files.iter().all(|f| f.owner != 0));
            let query = p.start_query(doc.root_element(), false);
            let mut query: Vec<_> = query.split('&').collect();
            query.sort();
            assert_eq!(query, ["Menu=0", "keep=auto", "third=auto"]);
            assert_eq!(p.announce().len(), 1);
            assert_eq!(p.spec.artwork_revision.as_deref(), Some("New"));
        }
        // Support does not reach a check. Those have to agree.
        let guard = |mut v: Value, field: &str| {
            v["cancel"] = json!({"advertisement":"Ready","field":field});
            v
        };
        let files = [("old", guard(old, "x")), ("new", guard(new, "y"))];
        assert!(Protocol::fixtures(&files, &fields(), &["new>old"], &[]).is_err());
    }

    #[test]
    fn settings_distinguish_omission_from_zero_and_keep_action_scope() {
        let mut p = Protocol::fixture(br#"{
            "query":[{"on":"launch","field":"display","setting":"mode","omit":"auto","requires":["Ready","Active"]},
                     {"on":"resume","field":"switch","setting":"enabled"},
                     {"on":"applist","field":"opt","setting":"enabled","omit":false}],
            "announce":[{"field":"x-ml-video.option","setting":"amount","omit":0}]
        }"#, &fields());
        let doc = Document::parse("<root><Ready>TRue</Ready><Active>1</Active></root>").unwrap();
        let root = doc.root_element();
        assert_eq!(p.start_query(root, false), "");
        assert_eq!(p.start_query(root, true), "switch=0");
        assert_eq!(p.list_query(root), "");
        let a = p.announce();
        assert_eq!(a.len(), 1);
        assert_eq!(&a[0].name[..18], b"x-ml-video.option\0");
        assert_eq!(a[0].value, 15);
        p.config.insert("mode".into(), json!("0"));
        p.config.insert("amount".into(), json!(0));
        assert_eq!(p.start_query(root, false), "display=0");
        assert!(p.announce().is_empty());
        for flag in [
            "",
            "<Active>0</Active>",
            "<Active>1</Active><Active>1</Active>",
            "<Active>1<x/></Active>",
            "<Active xmlns='other'>1</Active>",
        ] {
            let xml = format!("<root><Ready>1</Ready>{flag}</root>");
            let doc = Document::parse(&xml).unwrap();
            assert_eq!(p.start_query(doc.root_element(), false), "");
        }
    }

    #[test]
    fn library_fields_are_bounded_flat_text_and_never_partial() {
        let p = Protocol::fixture(
            br#"{"app_fields":["Tag","Flag"],"artwork_revision":"Rev"}"#,
            &[],
        );
        let details = |body: &str| {
            let xml = format!("<App>{body}</App>");
            let doc = Document::parse(&xml).unwrap();
            p.details(doc.root_element())
                .map(|data| serde_json::from_slice::<Value>(&data).unwrap())
        };
        assert_eq!(
            details("<Tag>a&amp;b</Tag><Tag>01</Tag><Rev>r</Rev><Flag><x/></Flag>"),
            Some(json!({"fields":{"Tag":["a&b","01"]},"artworkRevision":"r"}))
        );
        for bad in [
            "<Rev>1</Rev><Rev>2</Rev>",
            "<Tag>good</Tag><Tag/>",
            "<Tag>a\nb</Tag>",
            "<Tag xmlns='other'>a</Tag>",
            "<Unknown>ok</Unknown>",
        ] {
            assert!(details(bad).is_none(), "{bad}");
        }
        assert!(details(&"<Tag>a</Tag>".repeat(9)).is_none());
        assert!(details(&format!("<Tag>{}</Tag>", "a".repeat(257))).is_none());
        let values = format!("<Tag>{0}</Tag><Flag>{0}</Flag>", "a".repeat(256));
        assert!(details(&values.repeat(8)).is_none());
    }
}
