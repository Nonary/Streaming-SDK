//! Per-invocation data never becomes a saved preference or an editable identity.
use super::*;
use crate::routes::{Route, Scope};

#[derive(Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Parameter {
    pub(super) on: On,
    pub(super) field: String,
    #[serde(default)]
    pub(super) opaque: bool,
}
#[derive(Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
struct Instance {
    source: String,
    field: String,
    echo: String,
    #[serde(default)]
    reject: Vec<String>,
    #[serde(default)]
    require_start: bool,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Invocation {
    pub values: BTreeMap<String, String>,
    pub run: Option<String>,
    pub refresh_millihz: Option<u32>,
    pub announce: BTreeMap<String, u32>,
    // The client UI supplies arguments only to the declared lifecycle operations.
    pub prepare: Option<crate::routes::Call>,
    pub release: Option<crate::routes::Call>,
}

#[derive(Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(super) struct Declarations {
    server_fields: Vec<String>,
    start_fields: Vec<String>,
    repeated: Vec<String>,
    list_limits: BTreeMap<String, usize>,
    refresh_millihz: bool,
    pub(super) announce: Vec<String>,
    check_prepare: bool,
    pub(super) parameters: Vec<Parameter>,
    app_uuid: Option<String>,
    instance: Option<Instance>,
    routes: Vec<Route>,
    pub transport: crate::negotiation::Plan,
}

fn public(s: &str) -> bool {
    public_query(s)
        && ![
            "sessionurl",
            "cert",
            "secret",
            "password",
            "token",
            "privatekey",
            "challenge",
            "proof",
            "credential",
            "nonce",
            "fingerprint",
            "pairing",
            "apikey",
        ]
        .iter()
        .any(|p| s.to_ascii_lowercase().contains(p))
}

impl Declarations {
    pub(super) fn guards(&self) -> bool {
        self.check_prepare || self.instance.is_some() || self.app_uuid.is_some()
    }

    /// Preparations whose reply a session hook must accept.
    pub(super) fn checked(&self) -> Vec<String> {
        let routes = self.routes.iter().filter(|r| r.scope == Scope::Prepare);
        routes
            .filter(|_| self.check_prepare)
            .map(|r| r.operation.clone())
            .collect()
    }

    pub(super) fn merge(&mut self, other: &Self, owner: u16) -> Result<()> {
        share(&mut self.server_fields, &other.server_fields);
        share(&mut self.start_fields, &other.start_fields);
        share(&mut self.repeated, &other.repeated);
        share(&mut self.parameters, &other.parameters);
        share(&mut self.announce, &other.announce);
        share(&mut self.routes, &other.routes);
        for (key, limit) in &other.list_limits {
            let kept = self.list_limits.entry(key.clone()).or_default();
            *kept = (*kept).max(*limit);
        }
        self.refresh_millihz |= other.refresh_millihz;
        self.check_prepare |= other.check_prepare;
        one(&mut self.app_uuid, &other.app_uuid)?;
        one(&mut self.instance, &other.instance)?;
        self.transport.merge(&other.transport, owner);
        Ok(())
    }

    pub(super) fn validate(&self, query: &[Query], announce: &[Video], files: usize) -> Result<()> {
        for names in [&self.server_fields, &self.start_fields, &self.repeated] {
            if names.len() > 16 * files
                || names.iter().any(|n| !public(n))
                || names.iter().collect::<BTreeSet<_>>().len() != names.len()
            {
                return Err("invalid public metadata declaration".into());
            }
        }
        if self.list_limits.iter().any(|(key, n)| {
            !self.repeated.contains(key)
                || !self.server_fields.contains(key)
                || !(1..=256).contains(n)
        }) || self.announce.len() + announce.len() > 4 * files
            || self.announce.iter().any(|key| {
                key.len() > 64
                    || !key.strip_prefix("x-ml-video.").is_some_and(name)
                    || matches!(
                        key.to_ascii_lowercase().as_str(),
                        "x-ml-video.capturetiming" | "x-ml-video.configuredbitratekbps"
                    )
            })
            || self
                .announce
                .iter()
                .chain(announce.iter().map(|a| &a.field))
                .map(|k| k.to_ascii_lowercase())
                .collect::<BTreeSet<_>>()
                .len()
                != self.announce.len() + announce.len()
        {
            return Err("invalid list or announce binding".into());
        }
        if self.app_uuid.as_ref().is_some_and(|s| !name(s)) || self.parameters.len() > 16 * files {
            return Err("invalid invocation binding".into());
        }
        let mut keys: BTreeSet<_> = query
            .iter()
            .map(|q| (&q.on, q.field.to_ascii_lowercase()))
            .collect();
        for p in &self.parameters {
            if !public_query(&p.field) || !keys.insert((&p.on, p.field.to_ascii_lowercase())) {
                return Err("invalid or duplicate invocation parameter".into());
            }
        }
        if let Some(i) = &self.instance
            && (!public(&i.source)
                || !public(&i.echo)
                || i.reject.len() > 16
                || i.reject.iter().any(|v| !token(v))
                || !public_query(&i.field)
                || keys.contains(&(&On::Resume, i.field.to_ascii_lowercase()))
                || self.server_fields.contains(&i.source)
                || self.start_fields.contains(&i.echo))
        {
            return Err("invalid run binding".into());
        }
        crate::routes::validate(&self.routes, files)?;
        self.transport.validate(
            announce
                .iter()
                .map(|a| a.field.as_str())
                .chain(self.announce.iter().map(String::as_str)),
            &self.server_fields,
            files,
        )
    }

    fn project(
        &self,
        root: Node<'_, '_>,
        names: &[String],
        server: bool,
        files: usize,
    ) -> Option<Vec<u8>> {
        let mut fields = BTreeMap::new();
        let mut overflow = Vec::new();
        for key in names {
            let declared = server.then(|| self.list_limits.get(key)).flatten();
            let max = declared
                .copied()
                .unwrap_or_else(|| if self.repeated.contains(key) { 8 } else { 1 });
            if let Some(items) = root
                .children()
                .filter(|n| matches_tag(*n, key))
                .take(max + 1)
                .map(scalar)
                .collect::<Option<Vec<_>>>()
                .filter(|v| !v.is_empty())
            {
                if items.len() <= max {
                    fields.insert(key, items);
                } else if declared.is_some() {
                    overflow.push(key);
                }
            }
        }
        if fields.is_empty() && overflow.is_empty() {
            return None;
        }
        let mut value = serde_json::json!({"fields":fields});
        if !overflow.is_empty() {
            value["overflow"] = serde_json::json!(overflow);
        }
        serde_json::to_vec(&value).ok().filter(|v| {
            v.len()
                <= if server && !self.list_limits.is_empty() {
                    256 * 1024
                } else {
                    4096 * files.max(1)
                }
        })
    }
}

impl Instance {
    fn valid(&self, s: &str) -> bool {
        token(s) && !self.reject.iter().any(|v| v == s)
    }
}

fn stamp(host: &str, app: u32, value: &str) -> String {
    hex::encode(openssl::sha::sha256(
        format!("{host}\0{app}\0{value}").as_bytes(),
    ))
}

impl Protocol {
    pub fn check_prepare(&self) -> bool {
        self.invocation.prepare.as_ref().is_some_and(|call| {
            self.files
                .iter()
                .any(|file| file.checked.iter().any(|op| op == call.operation()))
        })
    }
    pub fn mode_rate(&self, fps: i32) -> Result<String> {
        let Some(mhz) = self.invocation.refresh_millihz else {
            return Ok(fps.to_string());
        };
        if !(10_000..=9_999_000).contains(&mhz) || mhz.abs_diff(fps as u32 * 1000) > 1000 {
            return Err("refresh incompatible with selected mode".into());
        }
        Ok(format!("{}.{:03}", mhz / 1000, mhz % 1000))
    }
    pub fn routes(&self) -> &[Route] {
        &self.spec.extensions.routes
    }
    pub fn invocation(&self) -> &Invocation {
        &self.invocation
    }
    pub fn transport(&self) -> &crate::negotiation::Plan {
        &self.spec.extensions.transport
    }
    pub fn bind(&mut self, invocation: Invocation) -> Result<()> {
        let e = &self.spec.extensions;
        if invocation.values.iter().any(|(k, v)| {
            !e.parameters.iter().any(|p| p.field == *k)
                || e.parameters.iter().filter(|p| p.field == *k).any(|p| {
                    if p.opaque {
                        !manifest::text(v, 512, false)
                    } else {
                        !token(v)
                    }
                })
        }) || invocation.refresh_millihz.is_some() && !e.refresh_millihz
            || invocation.announce.keys().any(|k| !e.announce.contains(k))
            || invocation.run.is_some() && e.instance.is_none()
            || invocation.prepare.is_some() != invocation.release.is_some()
        {
            return Err("undeclared or incomplete invocation".into());
        }
        for (call, scope) in [
            (&invocation.prepare, Scope::Prepare),
            (&invocation.release, Scope::Release),
        ] {
            if let Some(call) = call {
                call.check(self.routes(), scope)?;
            }
        }
        self.invocation = invocation;
        Ok(())
    }
    pub fn server_fields(&self, root: Node<'_, '_>) -> Option<Vec<u8>> {
        self.spec.extensions.project(
            root,
            &self.spec.extensions.server_fields,
            true,
            self.files.len(),
        )
    }
    pub fn public_values(&self, root: Node<'_, '_>, key: &str) -> Option<Vec<String>> {
        let fields: Value = serde_json::from_slice(&self.server_fields(root)?).ok()?;
        serde_json::from_value(fields["fields"].get(key)?.clone()).ok()
    }
    pub fn run_selection(&self, root: Node<'_, '_>, host: &str, app: u32) -> Option<String> {
        let i = self.spec.extensions.instance.as_ref()?;
        Some(stamp(
            host,
            app,
            unique(root, &i.source).filter(|s| i.valid(s))?,
        ))
    }
    pub fn verify_selection(&self, resume: bool, from_library: bool) -> Result<()> {
        if from_library
            && resume
            && self.spec.extensions.instance.is_some()
            && self.invocation.run.is_none()
        {
            return Err("no verified run in the selected library".into());
        }
        Ok(())
    }
    pub fn select_run(&mut self, root: Node<'_, '_>, host: &str, app: u32) -> Result<()> {
        if let Some(i) = &self.spec.extensions.instance {
            let value = unique(root, &i.source)
                .filter(|s| i.valid(s))
                .ok_or("missing or ambiguous run")?;
            if self
                .invocation
                .run
                .as_ref()
                .is_some_and(|s| s != &stamp(host, app, value))
            {
                return Err("the selected run changed".into());
            }
            self.run = Some(value.into());
        }
        Ok(())
    }
    pub fn app_identity(&self, node: Node<'_, '_>) -> Option<String> {
        unique(node, self.spec.extensions.app_uuid.as_ref()?)
            .filter(|s| token(s))
            .map(str::to_owned)
    }
    pub fn select_app(&mut self, id: Option<String>) -> Result<()> {
        if self.spec.extensions.app_uuid.is_some() && id.is_none() {
            return Err("missing or ambiguous app identity".into());
        }
        self.app_uuid = id;
        Ok(())
    }
    pub fn check_current_run(&self, root: Node<'_, '_>) -> Result<()> {
        if let (Some(i), Some(run)) = (
            &self.spec.extensions.instance,
            self.run.as_ref().or_else(|| self.issued.get()),
        ) && unique(root, &i.source) != Some(run.as_str())
        {
            return Err("selected run changed".into());
        }
        Ok(())
    }
    pub fn checked_start(&self, root: Node<'_, '_>, resume: bool) -> Result<String> {
        let mut parts = vec![self.start_query(root, resume)];
        if let Some(uuid) = &self.app_uuid {
            parts.push(format!("appuuid={uuid}"));
        }
        if resume && let Some(i) = &self.spec.extensions.instance {
            let run = self.run.as_deref().ok_or("no run selected")?;
            self.check_current_run(root)?;
            parts.push(format!("{}={run}", i.field));
        }
        Ok(parts
            .into_iter()
            .filter(|p| !p.is_empty())
            .collect::<Vec<_>>()
            .join("&"))
    }
    pub fn completed(&self, root: Node<'_, '_>, resume: bool) -> Result<Option<Vec<u8>>> {
        let e = &self.spec.extensions;
        if resume
            && let Some(i) = &e.instance
            && (self.run.is_none() || unique(root, &i.echo) != self.run.as_deref())
        {
            return Err("peer did not confirm selected run".into());
        }
        if !resume
            && let Some(i) = &e.instance
            && i.require_start
        {
            let value = unique(root, &i.echo)
                .filter(|s| i.valid(s))
                .ok_or("missing or invalid issued instance")?;
            self.issued
                .set(value.into())
                .map_err(|_| "instance already issued")?;
        }
        Ok(e.project(root, &e.start_fields, false, self.files.len()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use roxmltree::Document;
    use serde_json::json;

    #[test]
    fn values_are_bound_to_the_selected_app_and_run() -> Result<()> {
        let mut p = Protocol::fixture(
            br#"{"extensions":{
          "instance":{"source":"Instance","field":"runId","echo":"Confirmed"},
          "app_uuid":"UUID","start_fields":["Warning"],
          "parameters":[{"on":"launch","field":"monitor"},{"on":"resume","field":"hz"}]
        }}"#,
            &[],
        );
        let fresh = Document::parse("<root><Instance>r1</Instance><UUID>u7</UUID></root>")?;
        let root = fresh.root_element();
        let stamp = p.run_selection(root, "host", 42).unwrap();
        let invocation = json!({"run":stamp,"values":{"monitor":"d1","hz":"119.88"}});
        assert!(p.verify_selection(true, true).is_err());
        p.bind(serde_json::from_value(invocation)?)?;
        p.verify_selection(true, true)?;
        assert!(p.select_run(root, "other", 42).is_err());
        assert!(p.select_run(root, "host", 43).is_err());
        p.select_run(root, "host", 42)?;
        assert!(p.select_app(None).is_err());
        p.select_app(p.app_identity(root))?;
        assert_eq!(p.checked_start(root, false)?, "monitor=d1&appuuid=u7");
        assert_eq!(
            p.checked_start(root, true)?,
            "hz=119.88&appuuid=u7&runId=r1"
        );
        let changed =
            Document::parse("<root><Instance>r2</Instance><Confirmed>r2</Confirmed></root>")?;
        assert!(p.checked_start(changed.root_element(), true).is_err());
        assert!(p.completed(changed.root_element(), true).is_err());
        let ok = Document::parse(
            "<root><Confirmed>r1</Confirmed><Warning>fallback</Warning><sessionUrl0>private</sessionUrl0></root>",
        )?;
        assert_eq!(
            serde_json::from_slice::<Value>(&p.completed(ok.root_element(), true)?.unwrap())?,
            json!({"fields":{"Warning":["fallback"]}})
        );
        for v in [
            json!({"values":{"monitor":"x&appid=2"}}),
            json!({"values":{"id":"5"}}),
            json!({"prepare":{}}),
        ] {
            assert!(p.bind(serde_json::from_value(v)?).is_err());
        }
        assert_eq!(Protocol::default().checked_start(root, false)?, "");
        Ok(())
    }

    #[test]
    fn reject_reserved_or_overlapping_bindings() {
        for object in [
            json!({"server_fields":["SessionURL0"]}),
            json!({"start_fields":["HostToken"]}),
            json!({"parameters":[{"on":"resume","field":"appuuid"}]}),
            json!({"routes":[{"operation":"op","path":"pair","scope":"paired","method":"GET","max_reply":32,"write":false}]}),
            json!({"routes":[{"operation":"op","path":"test","scope":"paired","method":"POST","max_reply":32,"write":false}]}),
            json!({"transport":{"max_h264_level":88}}),
        ] {
            let doc = json!({"extensions":object}).to_string();
            assert!(Bindings::parse(doc.as_bytes(), &[]).is_err(), "{doc}");
        }
    }
}
