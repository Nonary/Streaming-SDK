//! Host-owned catalog and registration of settings for built-in and signed plugins.
use crate::{Database, VerifiedModule, database::SETTINGS_KEY, module::validate_id};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
};
use vibeshine_sdk::{
    settings::{Error, MAX_SAFE_INTEGER, Reader, Schema, Snapshot, Values},
    state::{
        StateError,
        config::{ConfigRecord, ConfigSnapshot},
    },
};

const MAX_BUILTIN_SETTINGS: usize = 64;
const PUBLISHER_PREFIX: &str = "publisher-";

pub(crate) fn validate_builtin_id(id: &str) -> Result<(), Error> {
    if validate_id(id).is_err() || id.starts_with(PUBLISHER_PREFIX) {
        return Err(Error::InvalidSchema);
    }
    Ok(())
}

pub(crate) fn worker_settings_id(publisher: &str, id: &str) -> String {
    format!("{PUBLISHER_PREFIX}{publisher}.{id}")
}

/// Persistent per-host plugin manager. Clones share registrations and storage.
/// Give a linked plugin only its own [`Reader`], never this administrative handle.
#[derive(Clone)]
pub struct Manager {
    db: Database,
    builtins: Arc<Mutex<BTreeMap<String, Registration>>>,
}

#[derive(Default, Clone, PartialEq, Serialize, Deserialize)]
struct Stored {
    schema: Option<Schema>,
    values: Values,
}

#[derive(Clone)]
struct Registration {
    id: String,
    builtin: Option<Arc<Schema>>,
    record: Arc<ConfigRecord<Stored>>,
}

/// A sparse edit. Use the revision from the last successful read of this plugin.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SettingsUpdate {
    pub revision: u64,
    pub values: Values,
}

/// Validated values, schema and revision for a single settings page.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct CatalogEntry {
    pub id: String,
    #[serde(flatten)]
    pub schema: Schema,
    #[serde(flatten)]
    pub snapshot: Snapshot,
    #[serde(rename = "invalidFields", skip_serializing_if = "Vec::is_empty")]
    pub invalid_fields: Vec<String>,
}

impl Manager {
    /// Open or create the private database in an existing application data directory.
    /// Register the host's linked plugins on each startup.
    pub fn open(path: &std::path::Path) -> Result<Self, crate::Error> {
        Ok(Self::new(Database::open(path)?))
    }

    /// Share an existing database with the embedding host's services.
    pub fn new(db: Database) -> Self {
        Self {
            db,
            builtins: Arc::default(),
        }
    }

    /// Shared database for trusted host services associated with this registry.
    pub fn database(&self) -> &Database {
        &self.db
    }

    /// Enable a declaration from a trusted built-in plugin. The plugin receives
    /// a reader for its own scope. A storage failure is reported on read or save.
    pub fn register_builtin(&self, id: &str, schema: Schema) -> Result<Reader, Error> {
        self.register_group(vec![(id.to_owned(), schema)])?;
        let registration = self.registration(id)?;
        Ok(Reader::new(move || registration.snapshot()))
    }

    /// Validate the entire set before publishing any page to other handles.
    pub(crate) fn register_group(&self, pages: Vec<(String, Schema)>) -> Result<(), Error> {
        if pages.len() > MAX_BUILTIN_SETTINGS {
            return Err(Error::LimitExceeded);
        }
        let mut group = BTreeMap::new();
        for (id, schema) in pages {
            validate_builtin_id(&id)?;
            schema.validate()?;
            let registration = Registration::new(
                &self.db,
                id.clone(),
                format!("settings:builtin:{id}"),
                Some(Arc::new(schema)),
            )?;
            if group.insert(id, registration).is_some() {
                return Err(Error::AlreadyRegistered);
            }
        }
        let mut registry = self.builtins.lock().map_err(|_| Error::Unavailable)?;
        if registry.len() + group.len() > MAX_BUILTIN_SETTINGS {
            return Err(Error::LimitExceeded);
        }
        if group.keys().any(|id| registry.contains_key(id)) {
            return Err(Error::AlreadyRegistered);
        }
        registry.append(&mut group);
        Ok(())
    }

    /// Publish a schema for an already verified package from a trusted loader.
    pub fn register_verified(
        &self,
        module: &VerifiedModule,
        schema: Schema,
    ) -> Result<Reader, Error> {
        let registration = Self::for_worker(&self.db, module)?;
        registration.publish(schema)?;
        Ok(Reader::new(move || registration.snapshot()))
    }

    pub(crate) fn for_worker(
        db: &Database,
        module: &VerifiedModule,
    ) -> Result<impl WorkerRegistration + use<>, Error> {
        // No worker input selects this namespace or the administrative ID.
        let owner = format!("settings:{}", module.owner());
        let (publisher, id) = split_owner(&owner).ok_or(Error::InvalidSchema)?;
        Ok(WorkerSettings {
            registration: Registration::new(db, worker_settings_id(publisher, id), owner, None)?,
            schema: Mutex::default(),
        })
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn grant(
        &self,
        module: &VerifiedModule,
    ) -> Result<Arc<dyn WorkerRegistration>, Error> {
        Ok(Arc::new(Self::for_worker(&self.db, module)?))
    }

    /// Read active built-ins and settings registered by admitted signed plugins.
    pub fn catalog(&self) -> Result<Vec<CatalogEntry>, Error> {
        let builtin = self
            .builtins
            .lock()
            .map_err(|_| Error::Unavailable)?
            .values()
            .cloned()
            .collect::<Vec<_>>();
        let owners = self.db.configured_settings_owners().map_err(state_error)?;
        let external = owners.into_iter().filter_map(|owner| {
            let (publisher, id) = split_owner(&owner)?;
            Registration::new(&self.db, worker_settings_id(publisher, id), owner, None).ok()
        });
        let logger = crate::diagnostic_logger("plugin-settings");
        let mut entries = builtin
            .into_iter()
            .chain(external)
            .filter_map(|entry| {
                match entry.catalog_entry() {
                    Ok(view) => Some(view),
                    Err(Error::UnknownPlugin) => None, // Removed concurrently.
                    Err(error) => {
                        let _ = logger.log_warning(
                            &format!("Could not open settings for {}", entry.id),
                            &error.to_string(),
                            "These plugin settings are unavailable in the console.",
                        );
                        None
                    }
                }
            })
            .collect::<Vec<_>>();
        entries.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(entries)
    }

    /// Apply a revisioned subset of fields to exactly one registered plugin.
    pub fn save(&self, id: &str, revision: u64, edits: Values) -> Result<CatalogEntry, Error> {
        if revision > MAX_SAFE_INTEGER as u64 {
            return Err(Error::InvalidValue);
        }
        self.registration(id)?.save(revision, edits)
    }

    /// Read one page without scanning the catalog.
    pub fn entry(&self, id: &str) -> Result<CatalogEntry, Error> {
        self.registration(id)?.catalog_entry()
    }

    /// Read validated runtime values. Unlike the editable catalog, this
    /// refuses stale overrides that are invalid under a newer schema.
    pub fn snapshot(&self, id: &str) -> Result<Snapshot, Error> {
        self.registration(id)?.snapshot()
    }

    /// Revise a declared Boolean `enabled` setting. Existing registrations that
    /// do not offer the switch reject the edit. Running snapshots stay unchanged.
    pub fn set_enabled(
        &self,
        id: &str,
        revision: u64,
        enabled: bool,
    ) -> Result<CatalogEntry, Error> {
        self.save(
            id,
            revision,
            Values::from([("enabled".into(), enabled.into())]),
        )
    }

    /// Create the shared update queue once per host, then clone it for the
    /// console and service timer. Local repositories need no HTTP transport.
    pub fn updates(
        &self,
        inventory: crate::queue::Inventory,
    ) -> Result<crate::queue::PackageUpdates, crate::Error> {
        Ok(crate::queue::PackageUpdates::new(
            self.update_records()?,
            inventory,
        )?)
    }

    /// Connect a host-supplied HTTPS transport to the same queue and policy.
    pub fn updates_with_https(
        &self,
        inventory: crate::queue::Inventory,
        get: impl Fn(crate::queue::HttpsRequest<'_>) -> Result<Vec<u8>, crate::Error>
        + Send
        + Sync
        + 'static,
    ) -> Result<crate::queue::PackageUpdates, crate::Error> {
        Ok(crate::queue::PackageUpdates::with_https(
            self.update_records()?,
            inventory,
            get,
        )?)
    }

    fn update_records(&self) -> Result<Arc<dyn vibeshine_sdk::state::StateStore>, crate::Error> {
        let (_, records) = self
            .db
            .initialize_builtin("plugin-updates", |_, _| Ok(()))?;
        Ok(records)
    }

    fn registration(&self, id: &str) -> Result<Registration, Error> {
        if let Some(external) = id.strip_prefix(PUBLISHER_PREFIX) {
            let (publisher, module) = external
                .split_once('.')
                .filter(|(publisher, id)| valid_publisher(publisher) && validate_id(id).is_ok())
                .ok_or(Error::UnknownPlugin)?;
            Registration::new(
                &self.db,
                id.into(),
                format!("settings:publisher:{publisher}:{module}"),
                None,
            )
        } else {
            self.builtins
                .lock()
                .map_err(|_| Error::Unavailable)?
                .get(id)
                .cloned()
                .ok_or(Error::UnknownPlugin)
        }
    }
}

fn valid_publisher(publisher: &str) -> bool {
    publisher.len() == 64
        && publisher
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn split_owner(owner: &str) -> Option<(&str, &str)> {
    owner
        .strip_prefix("settings:publisher:")?
        .split_once(':')
        .filter(|(publisher, id)| valid_publisher(publisher) && validate_id(id).is_ok())
}

fn state_error(error: StateError) -> Error {
    match error {
        StateError::Conflict => Error::Conflict,
        StateError::LimitExceeded => Error::LimitExceeded,
        _ => Error::Unavailable,
    }
}

impl Registration {
    fn new(
        db: &Database,
        id: String,
        owner: String,
        builtin: Option<Arc<Schema>>,
    ) -> Result<Self, Error> {
        let record =
            ConfigRecord::new(Arc::new(db.scoped(owner)), SETTINGS_KEY).map_err(state_error)?;
        Ok(Self {
            id,
            builtin,
            record: Arc::new(record),
        })
    }

    fn declare(&self, schema: &Schema) -> Result<ConfigSnapshot<Stored>, Error> {
        // Independent workers can register at the same time, including from
        // separate host processes. Retry against the latest operator edits.
        for _ in 0..8 {
            let current = self.record.snapshot().map_err(state_error)?;
            if current.value.schema.as_ref() == Some(schema) {
                return Ok(current);
            }
            if current.revision >= MAX_SAFE_INTEGER as u64 {
                return Err(Error::Unavailable);
            }
            match self.record.update(Some(current.revision), |old| {
                Ok(Stored {
                    schema: Some(schema.clone()),
                    values: old.values.clone(),
                })
            }) {
                Err(StateError::Conflict) => continue,
                result => return result.map_err(state_error),
            }
        }
        Err(Error::Conflict)
    }

    fn current(&self) -> Result<ConfigSnapshot<Stored>, Error> {
        let current = if let Some(schema) = &self.builtin {
            self.declare(schema)?
        } else {
            self.record.snapshot().map_err(state_error)?
        };
        if current.revision > MAX_SAFE_INTEGER as u64 {
            return Err(Error::Unavailable);
        }
        let schema = current.value.schema.as_ref().ok_or(Error::UnknownPlugin)?;
        // A declaration loaded from persistent storage still has to satisfy the
        // same rendering bounds as a newly registered schema.
        if self.builtin.is_none() {
            schema.validate().map_err(|_| Error::Unavailable)?;
        }
        Ok(current)
    }

    fn view(&self, current: ConfigSnapshot<Stored>) -> Result<CatalogEntry, Error> {
        let schema = current.value.schema.ok_or(Error::UnknownPlugin)?;
        let mut invalid_fields = Vec::new();
        let values = schema
            .fields
            .iter()
            .map(|field| {
                let value = match current.value.values.get(&field.key) {
                    Some(value) if field.kind.accepts_value(value) => value.clone(),
                    Some(_) => {
                        invalid_fields.push(field.key.clone());
                        field.kind.default_value()
                    }
                    None => field.kind.default_value(),
                };
                (field.key.clone(), value)
            })
            .collect();
        let snapshot = Snapshot {
            revision: current.revision,
            values,
        };
        Ok(CatalogEntry {
            id: self.id.clone(),
            schema,
            snapshot,
            invalid_fields,
        })
    }

    fn catalog_entry(&self) -> Result<CatalogEntry, Error> {
        self.view(self.current()?)
    }

    fn save(&self, revision: u64, edits: Values) -> Result<CatalogEntry, Error> {
        let current = self.current()?;
        if current.revision != revision {
            return Err(Error::Conflict);
        }
        let schema = current.value.schema.as_ref().ok_or(Error::UnknownPlugin)?;
        schema.validate_edits(&edits)?;
        if schema.fields.iter().any(|field| {
            !edits.contains_key(&field.key)
                && current
                    .value
                    .values
                    .get(&field.key)
                    .is_some_and(|value| !field.kind.accepts_value(value))
        }) {
            return Err(Error::InvalidValue);
        }
        if edits
            .iter()
            .all(|(key, value)| current.value.values.get(key) == Some(value))
        {
            return self.view(current);
        }
        if revision == MAX_SAFE_INTEGER as u64 {
            return Err(Error::Unavailable);
        }
        let saved = self
            .record
            .update(Some(revision), |latest| {
                if latest.schema.as_ref() != Some(schema) {
                    return Err(StateError::Conflict);
                }
                let mut stored = latest.clone();
                stored.values.extend(edits);
                Ok(stored)
            })
            .map_err(state_error)?;
        self.view(saved)
    }

    fn snapshot(&self) -> Result<Snapshot, Error> {
        let current = self.current()?;
        let schema = current.value.schema.ok_or(Error::UnknownPlugin)?;
        Ok(Snapshot {
            revision: current.revision,
            values: schema.effective_values(&current.value.values)?,
        })
    }
}

pub(crate) use vibeshine_sdk::state::worker::SettingsRegistration as WorkerRegistration;

/// Each launched worker interprets live operator values using its own declaration.
struct WorkerSettings {
    registration: Registration,
    schema: Mutex<Option<Schema>>,
}

impl WorkerRegistration for WorkerSettings {
    fn publish(&self, schema: Schema) -> Result<(), Error> {
        schema.validate()?;
        let mut pinned = self.schema.lock().map_err(|_| Error::Unavailable)?;
        self.registration.declare(&schema)?;
        *pinned = Some(schema);
        Ok(())
    }

    fn snapshot(&self) -> Result<Snapshot, Error> {
        let mut pinned = self.schema.lock().map_err(|_| Error::Unavailable)?;
        let current = self.registration.current()?;
        // A restarted worker may read its persisted declaration before republishing.
        let declared = current.value.schema.ok_or(Error::UnknownPlugin)?;
        let values = pinned
            .as_ref()
            .unwrap_or(&declared)
            .effective_values(&current.value.values)?;
        pinned.get_or_insert(declared);
        Ok(Snapshot {
            revision: current.revision,
            values,
        })
    }
}

#[cfg(test)]
pub(crate) mod tests;
