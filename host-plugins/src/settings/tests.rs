use super::*;
use crate::database::MAX_EXTERNAL_SETTINGS;
use ed25519_dalek::{Signer, SigningKey, pkcs8::EncodePublicKey};
use std::path::PathBuf;
use vibeshine_sdk::settings::{Choice, Component, Field, FieldKind};

pub(crate) struct TempDb(PathBuf);

impl TempDb {
    pub(crate) fn new() -> Self {
        let mut nonce = [0; 16];
        getrandom::fill(&mut nonce).unwrap();
        Self(std::env::temp_dir().join(format!(
            "vibeshine-settings-{}.sqlite",
            data_encoding::HEXLOWER.encode(&nonce)
        )))
    }

    #[cfg(unix)]
    pub(crate) fn path(&self) -> &std::path::Path {
        &self.0
    }

    pub(crate) fn open(&self) -> Database {
        Database::open(&self.0).unwrap()
    }
}

impl Drop for TempDb {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn schema(sources: &[&str]) -> Schema {
    Schema {
        title: "Capture".into(),
        fields: vec![Field {
            key: "source".into(),
            label: "Source".into(),
            description: None,
            kind: FieldKind::Choice {
                default: sources[0].into(),
                options: sources
                    .iter()
                    .map(|&source| Choice {
                        value: source.into(),
                        label: source.into(),
                    })
                    .collect(),
            },
        }],
        components: vec![Component::Field {
            key: "source".into(),
        }],
    }
}

fn edits(key: &str, value: &str) -> Values {
    [(key.into(), value.into())].into()
}

fn verified(id: &str) -> VerifiedModule {
    verified_by(id, 1)
}

fn verified_by(id: &str, key: u8) -> VerifiedModule {
    let publisher = SigningKey::from_bytes(&[key; 32]);
    let artifact = b"approved test worker";
    let signed = publisher.sign(&crate::signing_message(id, artifact).unwrap());
    VerifiedModule::verify(
        id,
        &publisher
            .verifying_key()
            .to_public_key_pem(Default::default())
            .unwrap(),
        artifact.to_vec(),
        &signed.to_bytes(),
    )
    .unwrap()
}

#[test]
fn edits_are_scoped_validated_revisioned_and_durable() {
    let file = TempDb::new();
    let db = file.open();
    let (_, unrelated) = db.initialize_builtin("capture", |_, _| Ok(())).unwrap();
    unrelated.put(SETTINGS_KEY, b"unrelated").unwrap();
    let registry = Manager::new(db);
    let first = registry
        .register_builtin("capture", schema(&["single", "dual"]))
        .unwrap();
    let other = registry
        .register_builtin("backup", schema(&["dual", "single"]))
        .unwrap();
    let revision = first.snapshot().unwrap().revision;
    assert!(matches!(
        registry.save("capture", revision, edits("source", "unknown")),
        Err(Error::InvalidValue)
    ));
    assert!(matches!(
        registry.save("capture", revision, edits("extra", "dual")),
        Err(Error::InvalidValue)
    ));

    let race = std::sync::Barrier::new(2);
    std::thread::scope(|scope| {
        let save = || {
            race.wait();
            registry.save("capture", revision, edits("source", "dual"))
        };
        let a = scope.spawn(save);
        let b = scope.spawn(save);
        let results = [a.join().unwrap(), b.join().unwrap()];
        assert_eq!(results.iter().filter(|result| result.is_ok()).count(), 1);
        assert!(
            results
                .iter()
                .any(|result| matches!(result, Err(Error::Conflict)))
        );
    });
    assert_eq!(other.snapshot().unwrap().revision, revision);
    assert_eq!(
        unrelated.get(SETTINGS_KEY).unwrap().as_deref(),
        Some(&b"unrelated"[..])
    );

    let reopened = Manager::new(file.open());
    let reader = reopened
        .register_builtin("capture", schema(&["single", "dual"]))
        .unwrap();
    let saved = reader.snapshot().unwrap();
    assert_eq!(saved.revision, revision + 1);
    assert_eq!(saved.get::<String>("source").unwrap(), "dual");
}

#[test]
fn a_retired_choice_requires_an_explicit_repair() {
    let file = TempDb::new();
    let first = Manager::new(file.open());
    let reader = first
        .register_builtin("capture", schema(&["windows", "retired"]))
        .unwrap();
    let current = reader.snapshot().unwrap();
    let saved = first
        .save("capture", current.revision, edits("source", "retired"))
        .unwrap();

    let reopened = Manager::new(file.open());
    let reader = reopened
        .register_builtin("capture", schema(&["windows", "other"]))
        .unwrap();
    assert_eq!(reader.snapshot(), Err(Error::InvalidValue));
    let catalog = reopened.catalog().unwrap();
    assert_eq!(catalog.len(), 1);
    let current = &catalog[0];
    assert_eq!(current.invalid_fields, ["source"]);
    assert_eq!(current.snapshot.get::<String>("source").unwrap(), "windows");
    assert!(matches!(
        reopened.save(
            "capture",
            saved.snapshot.revision,
            edits("source", "windows")
        ),
        Err(Error::Conflict)
    ));
    assert!(matches!(
        reopened.save("capture", current.snapshot.revision, Values::new()),
        Err(Error::InvalidValue)
    ));
    reopened
        .save(
            "capture",
            current.snapshot.revision,
            edits("source", "other"),
        )
        .unwrap();
    assert_eq!(
        reader.snapshot().unwrap().get::<String>("source").unwrap(),
        "other"
    );
}

#[test]
fn a_corrupt_external_registration_leaves_other_plugins_visible() {
    use vibeshine_sdk::state::StateStore;

    let file = TempDb::new();
    let db = file.open();
    let registry = Manager::new(db.clone());
    registry
        .register_builtin("capture", schema(&["windows"]))
        .unwrap();
    let malformed = db.scoped(format!(
        "settings:publisher:{}:example.broken",
        "a".repeat(64)
    ));
    malformed
        .put(SETTINGS_KEY, b"corrupt stored bytes")
        .unwrap();
    let catalog = registry.catalog().unwrap();
    assert_eq!(catalog.len(), 1);
    assert_eq!(catalog[0].id, "capture");
}

#[test]
fn catalog_admission_is_atomic_and_never_hides_committed_entries() {
    let file = TempDb::new();
    let first = Manager::new(file.open());
    let second = Manager::new(file.open());
    let declaration = schema(&["one", "two"]);
    let original = verified("display");
    first
        .register_verified(&original, declaration.clone())
        .unwrap();
    for index in 1..MAX_EXTERNAL_SETTINGS - 1 {
        first
            .register_verified(&verified(&format!("worker-{index}")), declaration.clone())
            .unwrap();
    }

    let race = std::sync::Barrier::new(2);
    let register = |registry: &Manager, id: &str| {
        let module = verified(id);
        race.wait();
        registry.register_verified(&module, declaration.clone())
    };
    std::thread::scope(|scope| {
        let a = scope.spawn(|| register(&first, "race-a"));
        let b = scope.spawn(|| register(&second, "race-b"));
        let results = [a.join().unwrap(), b.join().unwrap()];
        assert_eq!(results.iter().filter(|result| result.is_ok()).count(), 1);
        assert!(
            results
                .iter()
                .any(|result| matches!(result, Err(Error::LimitExceeded)))
        );
    });
    assert_eq!(first.catalog().unwrap().len(), MAX_EXTERNAL_SETTINGS);
    let mut revised_declaration = declaration.clone();
    revised_declaration.title = "Revised display".into();
    first
        .register_verified(&original, revised_declaration)
        .unwrap();

    // An owner that sorts first used to consume a slot in the public query.
    // Simulate a database edited by an older tool outside the broker's limits.
    let raw = rusqlite::Connection::open(&file.0).unwrap();
    let corrupt = format!("settings:publisher:{}:broken", "0".repeat(64));
    raw.execute(
        "INSERT INTO module_records VALUES (?1, ?2, ?3)",
        rusqlite::params![corrupt, SETTINGS_KEY, &b"invalid record"[..]],
    )
    .unwrap();
    let existing = format!("settings:{}", original.owner());
    let overflow = format!("settings:publisher:{}:overflow", "f".repeat(64));
    raw.execute("INSERT INTO module_records SELECT ?1, key, value FROM module_records WHERE owner=?2 AND key=?3", rusqlite::params![overflow, existing, SETTINGS_KEY]).unwrap();
    let catalog = second.catalog().unwrap();
    assert_eq!(catalog.len(), MAX_EXTERNAL_SETTINGS + 1);
    let display = catalog
        .iter()
        .find(|entry| entry.id.ends_with(".display"))
        .unwrap();
    second
        .save(
            &display.id,
            display.snapshot.revision,
            edits("source", "two"),
        )
        .unwrap();
    assert!(matches!(
        second.register_verified(&verified("over-cap"), declaration),
        Err(Error::LimitExceeded)
    ));
}

#[test]
fn overlapping_schemas_keep_explicit_choices_for_reintroduced_fields() {
    let file = TempDb::new();
    let first = Manager::new(file.open());
    let second = Manager::new(file.open());
    let module = verified("display");
    let original_schema = schema(&["one", "two"]);
    let original_reader = first
        .register_verified(&module, original_schema.clone())
        .unwrap();
    let original = first.catalog().unwrap().pop().unwrap();
    first
        .save(
            &original.id,
            original.snapshot.revision,
            edits("source", "two"),
        )
        .unwrap();

    let renamed_schema = |key: &str| {
        let mut declaration = original_schema.clone();
        declaration.fields[0].key = key.into();
        declaration.components[0] = Component::Field { key: key.into() };
        declaration
    };
    let alternate = renamed_schema("alternate");
    let another = renamed_schema("another");
    let race = std::sync::Barrier::new(2);
    std::thread::scope(|scope| {
        let a = scope.spawn(|| {
            race.wait();
            first.register_verified(&module, alternate.clone())
        });
        let b = scope.spawn(|| {
            race.wait();
            second.register_verified(&module, another)
        });
        let a = a.join().unwrap().unwrap().snapshot().unwrap();
        let b = b.join().unwrap().unwrap().snapshot().unwrap();
        assert!(a.values.contains_key("alternate"));
        assert!(b.values.contains_key("another"));
    });

    first.register_verified(&module, alternate.clone()).unwrap();
    let active = second.catalog().unwrap().pop().unwrap();
    assert!(!active.snapshot.values.contains_key("source"));
    assert!(matches!(
        second.save(&active.id, active.snapshot.revision, edits("source", "one")),
        Err(Error::InvalidValue)
    ));
    second
        .save(
            &active.id,
            active.snapshot.revision,
            edits("alternate", "two"),
        )
        .unwrap();

    let old_view = original_reader.snapshot().unwrap();
    assert_eq!(old_view.get::<String>("source").unwrap(), "two");
    assert!(!old_view.values.contains_key("alternate"));
    assert_eq!(second.catalog().unwrap()[0].schema, alternate);

    let registry = Manager::new(file.open());
    let again = registry
        .register_verified(&module, original_schema)
        .unwrap()
        .snapshot()
        .unwrap();
    assert_eq!(again.get::<String>("source").unwrap(), "two");
    let again = registry
        .register_verified(&module, alternate)
        .unwrap()
        .snapshot()
        .unwrap();
    assert_eq!(again.get::<String>("alternate").unwrap(), "two");
}

#[test]
fn matching_module_ids_have_independent_publisher_settings_after_restart() {
    let file = TempDb::new();
    let registry = Manager::new(file.open());
    let register = |key| {
        let module = verified_by("capture", key);
        let reader = registry
            .register_verified(&module, schema(&["one", "two", "three"]))
            .unwrap();
        let (publisher, id) = module
            .owner()
            .strip_prefix("publisher:")
            .unwrap()
            .split_once(':')
            .unwrap();
        (worker_settings_id(publisher, id), reader)
    };
    let (a, first) = register(3);
    let (b, second) = register(4);
    let previous = second.snapshot().unwrap();
    let revision = first.snapshot().unwrap().revision;
    let changed = registry.save(&a, revision, edits("source", "two")).unwrap();
    assert_eq!(first.snapshot().unwrap(), changed.snapshot);
    assert_eq!(second.snapshot().unwrap(), previous);
    assert_eq!(
        registry.save(&a, revision, edits("source", "one")),
        Err(Error::Conflict)
    );
    drop((registry, first, second));
    let reopened = Manager::new(file.open());
    assert_eq!(reopened.catalog().unwrap().len(), 2);
    assert_eq!(reopened.entry(&a).unwrap(), changed);
    assert_eq!(reopened.entry(&b).unwrap().snapshot, previous);
    let other = reopened
        .save(&b, previous.revision, edits("source", "three"))
        .unwrap();
    assert_eq!(changed.snapshot.revision, revision + 1);
    assert_eq!(other.snapshot.revision, previous.revision + 1);
    assert_eq!(reopened.entry(&a).unwrap(), changed);
    drop(reopened);

    let restored = Manager::new(file.open());
    assert_eq!(restored.entry(&a).unwrap(), changed);
    assert_eq!(restored.entry(&b).unwrap(), other);
    assert_eq!(
        restored
            .snapshot(&a)
            .unwrap()
            .get::<String>("source")
            .unwrap(),
        "two"
    );
    assert_eq!(
        restored
            .snapshot(&b)
            .unwrap()
            .get::<String>("source")
            .unwrap(),
        "three"
    );
    assert_eq!(
        restored.save(&b, previous.revision, edits("source", "one")),
        Err(Error::Conflict)
    );
}
