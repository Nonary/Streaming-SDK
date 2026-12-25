use super::*;
use crate::Database;
use data_encoding::HEXLOWER;
use ed25519_dalek::{Signer, SigningKey, pkcs8::EncodePublicKey};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{
    fs,
    path::PathBuf,
    sync::mpsc,
    time::{Duration, Instant},
};

const HOST: &str = "example-host";
const IMAGE: &[u8] = b"example-host release";
const TIMEOUT: Duration = Duration::from_secs(10);

struct Fixture {
    root: PathBuf,
    key: SigningKey,
}

impl Fixture {
    fn new() -> Self {
        let mut nonce = [0; 16];
        getrandom::fill(&mut nonce).unwrap();
        let root = std::env::temp_dir().join(format!("sdk-queue-{}", HEXLOWER.encode(&nonce)));
        fs::create_dir(&root).unwrap();
        let key = SigningKey::from_bytes(&[37; 32]);
        fs::write(
            root.join("publisher.pem"),
            key.verifying_key()
                .to_public_key_pem(Default::default())
                .unwrap(),
        )
        .unwrap();
        Self { root, key }
    }

    fn records(&self) -> Arc<dyn StateStore> {
        Database::open(&self.root.join("state.db"))
            .unwrap()
            .initialize_builtin(HOST, |_, _| Ok(()))
            .unwrap()
            .1
    }

    fn package(&self, id: &str, repository: &str) -> Package {
        let config = self.root.join("bundle.json");
        fs::write(
            &config,
            json!({
                "pinned_key": "publisher.pem",
                "updates": {"version": "1.0.0", "directory": "store", "repository": repository}
            })
            .to_string(),
        )
        .unwrap();
        Package::bundle_named(id, &config).unwrap()
    }

    fn release(&self, package: &Package) -> (Vec<u8>, String) {
        let sha256 = HEXLOWER.encode(&Sha256::digest(IMAGE));
        let message = format!(
            "vibeshine.package.v1\n{}\n2.0.0\n{sha256}\n\n",
            package.target()
        );
        let proof = HEXLOWER.encode(&self.key.sign(message.as_bytes()).to_bytes());
        let metadata = json!({"version":"2.0.0","sha256":sha256,"proof":proof});
        (
            serde_json::to_vec(&metadata).unwrap(),
            format!("{sha256}.bin"),
        )
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn inventory(package: &Package) -> Inventory {
    let mut inventory = Inventory::new();
    inventory.add(package.clone());
    inventory
}

fn settled(queue: &PackageUpdates) -> Status {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let status = queue.status().unwrap();
        if status.busy.is_none() {
            return status;
        }
        assert!(Instant::now() < deadline, "{status:?}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn standalone_local_updates_resume_offline_after_reopening() {
    let fixture = Fixture::new();
    let repository = fixture.root.join("repository");
    let package = fixture.package(HOST, repository.to_str().unwrap());
    let target = repository.join(package.target());
    fs::create_dir_all(&target).unwrap();
    let (metadata, filename) = fixture.release(&package);
    fs::write(target.join("latest.json"), metadata).unwrap();
    fs::write(target.join(filename), IMAGE).unwrap();

    let queue = PackageUpdates::new(fixture.records(), inventory(&package)).unwrap();
    queue.tick_at(u64::MAX);
    assert_eq!(queue.status().unwrap().mode, Mode::Off);
    assert_eq!(
        queue.request(Action::Install, None).unwrap_err(),
        StateError::Conflict
    );
    let policy = queue.save(0, Mode::Check).unwrap();
    assert_eq!(
        queue.save(0, Mode::Install).unwrap_err(),
        StateError::Conflict
    );
    let due = policy.next_check.unwrap();
    queue.tick_at(due - 1);
    assert!(!queue.status().unwrap().packages[0].checked);
    queue.tick_at(due);
    let checked = settled(&queue);
    assert_eq!(checked.packages[0].id, HOST);
    assert_eq!(checked.packages[0].available.as_deref(), Some("2.0.0"));
    assert!(!checked.packages[0].downloaded);
    assert_eq!(
        checked.next_check,
        Some(checked.last_check.unwrap() + INTERVAL)
    );
    assert_eq!(queue.notices().available, 1);
    let job = queue.request(Action::Download, Some(HOST)).unwrap();
    assert_eq!(job.busy, Some(Action::Download));
    assert_eq!(job.processing.as_deref(), Some(HOST));
    assert!(settled(&queue).packages[0].downloaded);
    assert!(package.installed_bundle().unwrap().is_none());
    drop(queue);
    fs::remove_dir_all(repository).unwrap();

    let queue = PackageUpdates::new(fixture.records(), inventory(&package)).unwrap();
    let restored = queue.status().unwrap();
    assert_eq!(restored.mode, Mode::Check);
    assert_eq!(restored.revision, policy.revision);
    assert!(restored.packages[0].downloaded);
    queue.request(Action::Install, Some(HOST)).unwrap();
    let installed = settled(&queue);
    assert_eq!(installed.packages[0].installed.as_deref(), Some("2.0.0"));
    assert!(queue.notices().restart);
    assert!(!queue.notices().failed);
    assert_eq!(
        fs::read(package.installed_bundle().unwrap().unwrap()).unwrap(),
        IMAGE
    );
}

#[test]
fn host_transport_reports_progress_without_blocking_management() {
    let fixture = Fixture::new();
    let package = fixture.package(HOST, "https://updates.example.org/channel/");
    let (metadata, filename) = fixture.release(&package);
    let base = format!("/channel/{}", package.target());
    let limit = package.limit();
    let (ready, waiting) = mpsc::channel();
    let (resume, paused) = mpsc::channel();
    let paused = Mutex::new(paused);
    let queue =
        PackageUpdates::with_https(fixture.records(), inventory(&package), move |request| {
            assert_eq!(request.origin, "updates.example.org");
            if request.path == format!("{base}/latest.json") {
                assert_eq!(request.limit, MAX_RELEASE);
                assert!(request.progress.is_none());
                return Ok(metadata.clone());
            }
            assert_eq!(request.path, format!("{base}/{filename}"));
            assert_eq!(request.limit, limit);
            request.progress.unwrap()(3, IMAGE.len());
            ready.send(()).unwrap();
            paused.lock().unwrap().recv_timeout(TIMEOUT).unwrap();
            Ok(IMAGE.to_vec())
        })
        .unwrap();
    let policy = queue.save(0, Mode::Install).unwrap();
    queue.tick_at(policy.next_check.unwrap());
    waiting.recv_timeout(TIMEOUT).unwrap();
    let state = queue.clone().status().unwrap();
    assert_eq!(state.busy, Some(Action::Install));
    assert_eq!(
        state.progress.unwrap().phase,
        Phase::Download {
            received: 3,
            size: Some(IMAGE.len())
        }
    );
    assert_eq!(
        queue.request(Action::Check, None).unwrap_err(),
        StateError::Conflict
    );
    assert_eq!(
        queue.save(policy.revision, Mode::Off).unwrap_err(),
        StateError::Conflict
    );
    resume.send(()).unwrap();
    assert!(settled(&queue).packages[0].restart_required);
    assert_eq!(package.verified_version().unwrap(), "2.0.0");
}

#[test]
fn https_is_opt_in_and_checks_response_limits() {
    let fixture = Fixture::new();
    let package = fixture.package(HOST, "https://updates.example.org");
    let queue = PackageUpdates::new(fixture.records(), inventory(&package)).unwrap();
    queue.request(Action::Check, None).unwrap();
    assert_eq!(settled(&queue).packages[0].error, Some("repository"));
    let queue = PackageUpdates::with_https(fixture.records(), inventory(&package), |request| {
        Ok(vec![0; request.limit + 1])
    })
    .unwrap();
    queue.request(Action::Check, None).unwrap();
    assert_eq!(settled(&queue).packages[0].error, Some("repository"));
}

#[test]
fn conflicting_sources_disable_only_the_ambiguous_package() {
    let fixture = Fixture::new();
    let first = fixture.package(HOST, "https://updates.example.org");
    let mut sources = inventory(&first);
    sources.add(first);
    sources.add(fixture.package(HOST, "https://other.example.org"));
    sources.add(fixture.package("another-host", "https://updates.example.org"));
    let records = fixture.records();
    let queue = PackageUpdates::new(records.clone(), sources).unwrap();
    let status = queue.status().unwrap();
    assert_eq!(status.packages.len(), 2);
    assert!(!status.packages[0].managed);
    assert_eq!(status.packages[0].error, Some("configuration"));
    assert!(status.packages[1].managed);
    assert_eq!(
        queue.request(Action::Check, Some(HOST)).unwrap_err(),
        StateError::Conflict
    );
    records
        .put("packages/automatic-v1", b"invalid policy")
        .unwrap();
    assert_eq!(queue.status().unwrap_err(), StateError::InvalidValue);
}

#[test]
fn unmanaged_distribution_keeps_the_host_version_and_disables_scheduling() {
    let fixture = Fixture::new();
    let sources = Inventory::distribution(None, "3.2.1");
    let queue = PackageUpdates::new(fixture.records(), sources).unwrap();
    let status = queue.status().unwrap();
    assert_eq!(status.packages[0].id, BUNDLE_ID);
    assert_eq!(status.packages[0].installed.as_deref(), Some("3.2.1"));
    assert!(!status.packages[0].managed);
    assert!(status.next_check.is_none());
    assert_eq!(
        queue.save(0, Mode::Check).unwrap_err(),
        StateError::InvalidValue
    );
}

#[cfg(target_os = "linux")]
#[test]
fn worker_discovery_shares_overlapping_packages_and_reports_missing_config() {
    let fixture = Fixture::new();
    let package = json!({
        "id":"sample.observer", "pinned_key":"publisher.pem",
        "signature":"worker.sig", "executable":"worker",
        "updates":{"version":"1.0.0","directory":"store","repository":fixture.root}
    });
    let session = fixture.root.join("providers.json");
    let capture = fixture.root.join("capture.json");
    fs::write(
        &session,
        json!({"providers":[{
            "interface":"sample","major":1,"package":package
        }]})
        .to_string(),
    )
    .unwrap();
    fs::write(&capture, json!({"hooks":[package]}).to_string()).unwrap();
    let mut sources = Inventory::new();
    sources.add_session(&session);
    sources.add_observers(&capture);
    sources.add_session(&fixture.root.join("missing.json"));
    let queue = PackageUpdates::new(fixture.records(), sources).unwrap();
    let status = queue.status().unwrap();
    assert!(status.discovery_failed);
    assert!(queue.notices().failed);
    assert_eq!(status.packages.len(), 1);
    let entry = &status.packages[0];
    assert!(entry.managed);
    assert!(
        entry
            .settings_id
            .as_deref()
            .unwrap()
            .ends_with(".sample.observer")
    );
}

#[test]
fn manager_opens_relative_inventory_and_shares_policy_across_transports() {
    let fixture = Fixture::new();
    let package = fixture.package(HOST, "https://updates.example.org/releases");
    let (metadata, _) = fixture.release(&package);
    let path = fixture.root.join("inventory.json");
    fs::write(
        &path,
        r#"{"bundles":{"example-host":"bundle.json","missing":"gone.json"}}"#,
    )
    .unwrap();
    let manager = crate::Manager::open(&fixture.root.join("host.db")).unwrap();
    let queue = manager
        .updates(Inventory::from_config(&path).unwrap())
        .unwrap();
    let initial = queue.status().unwrap();
    assert_eq!(initial.packages.len(), 2);
    assert_eq!(initial.packages[0].installed.as_deref(), Some("1.0.0"));
    assert_eq!(initial.packages[1].error, Some("configuration"));
    let saved = queue.save(initial.revision, Mode::Check).unwrap();
    drop(queue);
    let queue = manager
        .updates_with_https(Inventory::from_config(&path).unwrap(), move |request| {
            assert_eq!(request.origin, "updates.example.org");
            assert_eq!(
                request.path,
                format!("/releases/{}/latest.json", package.target())
            );
            Ok(metadata.clone())
        })
        .unwrap();
    let restored = queue.status().unwrap();
    assert_eq!(restored.mode, Mode::Check);
    assert_eq!(restored.revision, saved.revision);
    queue.request(Action::Check, Some(HOST)).unwrap();
    assert_eq!(
        settled(&queue).packages[0].available.as_deref(),
        Some("2.0.0")
    );
    fs::write(&path, r#"{"bundles":{"invalid/name":"bundle.json"}}"#).unwrap();
    assert!(Inventory::from_config(&path).is_err());
}
