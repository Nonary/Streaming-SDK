use crate::{Error, VerifiedModule};
use rusqlite::{
    Connection, OpenFlags, OptionalExtension, Transaction, TransactionBehavior, params,
};
use std::{
    fs::OpenOptions,
    path::Path,
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};
use vibeshine_sdk::drivers::{DriverDependency, Requirement};
use vibeshine_sdk::state::{
    Change, Check, MAX_VALUE_BYTES, StateError, StateResult, StateStore, StateTransaction,
    validate_batch, validate_key,
};

const MAX_MODULE_BYTES: u64 = 16 * 1024 * 1024;
const MAX_MODULE_KEYS: u64 = 4096;
pub(crate) const MAX_EXTERNAL_SETTINGS: usize = 64;
pub(crate) const SETTINGS_KEY: &str = "config/v1";
const EXTERNAL_SETTINGS: &str = "settings:publisher:*";
const DRIVER_OWNERS: &str = "drivers:publisher:*";
const MAX_DRIVER_CLAIMS: usize = 2048;

pub struct DriverClaim {
    pub module: String,
    pub publisher: String,
    pub dependency: DriverDependency,
}

#[derive(Clone)]
pub struct Database(Arc<Mutex<Connection>>);

impl Database {
    #[cfg(target_os = "linux")]
    pub(crate) fn shares_connection(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }

    /// The path is private host configuration. Only the broker opens this file.
    pub fn open(path: &Path) -> Result<Self, Error> {
        // SQLite NOFOLLOW also rejects an intermediate symlink. macOS
        // hands out temporary paths under /var and /tmp, both aliases.
        // Resolve only the system prefix, keeping the user-supplied suffix
        // (including the database filename) subject to NOFOLLOW.
        #[cfg(target_os = "macos")]
        let path = {
            let prefix = ["/var", "/tmp"]
                .into_iter()
                .find(|root| path.starts_with(root));
            match prefix {
                Some(root) => Path::new(root)
                    .canonicalize()?
                    .join(path.strip_prefix(root)?),
                None => path.to_owned(),
            }
        };
        #[cfg(target_os = "macos")]
        let path = path.as_path();
        let mut options = OpenOptions::new();
        options.write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
            let file = options.mode(0o600).open(path)?;
            if !file.metadata()?.is_file() || file.metadata()?.permissions().mode() & 0o077 != 0 {
                return Err("state database must be a regular file private to its owner".into());
            }
        }
        #[cfg(not(unix))]
        options.open(path)?;
        let db = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?;
        db.busy_timeout(Duration::from_secs(5))?;
        db.execute_batch(
            "PRAGMA synchronous=FULL;
            PRAGMA secure_delete=ON;
            PRAGMA temp_store=MEMORY;
            CREATE TABLE IF NOT EXISTS module_records (
                owner TEXT NOT NULL, key TEXT NOT NULL, value BLOB NOT NULL,
                PRIMARY KEY (owner, key)
            ) WITHOUT ROWID;",
        )?;
        Ok(Self(Arc::new(Mutex::new(db))))
    }

    // Checkpoint any previous WAL before erasing the legacy private key. DELETE
    // journaling removes the rollback journal after the migration commits.
    pub fn prepare_secret_migration(&self) -> Result<(), Error> {
        let db = self.connection()?;
        let legacy: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='host')",
            [],
            |r| r.get(0),
        )?;
        if legacy {
            let mode: String = db.query_row("PRAGMA journal_mode=DELETE", [], |r| r.get(0))?;
            if mode != "delete" {
                return Err("cannot retire legacy key journal".into());
            }
        }
        Ok(())
    }

    pub(crate) fn scoped(&self, owner: String) -> Store {
        Store {
            db: self.clone(),
            owner,
            limited: true,
        }
    }

    fn connection(&self) -> StateResult<MutexGuard<'_, Connection>> {
        self.0.lock().map_err(|_| StateError::Unavailable)
    }

    /// Trusted host read transaction. Worker state remains limited to the
    /// scoped SDK operations and cannot access this SQLite connection.
    pub fn read_builtin<T>(
        &self,
        read: impl FnOnce(&Transaction<'_>) -> Result<T, Error>,
    ) -> Result<T, Error> {
        let mut db = self.connection()?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Deferred)?;
        let result = read(&tx)?;
        tx.commit()?;
        Ok(result)
    }

    /// Trusted start-up hook for migrating built-in tables in the same SQLite transaction.
    /// The worker protocol exposes only the resulting scoped store operations.
    pub fn initialize_builtin<T>(
        &self,
        id: &str,
        migrate: impl FnOnce(&Transaction<'_>, &dyn StateTransaction) -> Result<T, Error>,
    ) -> Result<(T, Arc<dyn StateStore>), Error> {
        crate::module::validate_id(id)?;
        let owner = format!("builtin:{id}");
        let mut db = self.connection()?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let result = migrate(
            &tx,
            &BuiltInImport {
                db: &tx,
                owner: &owner,
            },
        )?;
        tx.commit()?;
        Ok((
            result,
            Arc::new(Store {
                db: self.clone(),
                owner,
                limited: false,
            }),
        ))
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn worker_store(&self, module: &VerifiedModule) -> impl StateStore + use<> {
        self.scoped(module.owner().into())
    }

    pub(crate) fn configured_settings_owners(&self) -> StateResult<Vec<String>> {
        let db = self.connection()?;
        let mut query = db
            .prepare(
                "SELECT owner FROM module_records WHERE owner GLOB ?1 AND key=?2 ORDER BY owner",
            )
            .map_err(unavailable)?;
        query
            .query_map(params![EXTERNAL_SETTINGS, SETTINGS_KEY], |r| r.get(0))
            .map_err(unavailable)?
            .collect::<rusqlite::Result<_>>()
            .map_err(unavailable)
    }

    /// Replace the driver declarations attached to an operator-approved,
    /// verified package. Workers cannot write to this catalog namespace.
    pub fn record_driver_dependencies(
        &self,
        module: &VerifiedModule,
        declarations: &[DriverDependency],
    ) -> Result<(), Error> {
        if !DriverDependency::valid_list(declarations) {
            return Err("invalid or duplicate plugin driver declaration".into());
        }
        let owner = format!("drivers:{}", module.owner());
        let mut db = self.connection()?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute("DELETE FROM module_records WHERE owner=?1", [&owner])?;
        if !declarations.is_empty() {
            let claims: usize = tx.query_row(
                "SELECT count(*) FROM module_records WHERE owner GLOB ?1",
                [DRIVER_OWNERS],
                |row| row.get(0),
            )?;
            if claims + declarations.len() > MAX_DRIVER_CLAIMS {
                return Err("plugin driver catalog limit reached".into());
            }
            for dependency in declarations {
                let mut data = match dependency.requirement {
                    Requirement::Required => vec![b'R'],
                    Requirement::Optional => vec![b'O'],
                };
                if let Some(package) = &dependency.install_package {
                    data.extend_from_slice(package.as_bytes());
                }
                write(&tx, &owner, &dependency.id, &data)?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub fn driver_dependencies(&self) -> Result<Vec<DriverClaim>, Error> {
        let db = self.connection()?;
        let mut statement = db.prepare(
            "SELECT owner,key,value FROM module_records WHERE owner GLOB ?1
             ORDER BY owner,key LIMIT ?2",
        )?;
        let rows = statement.query_map(params![DRIVER_OWNERS, MAX_DRIVER_CLAIMS], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Vec<u8>>(2)?,
            ))
        })?;
        rows.map(|row| {
            let (owner, id, data) = row?;
            let (publisher, module) = owner
                .strip_prefix("drivers:publisher:")
                .and_then(|value| value.split_once(':'))
                .ok_or("invalid persisted driver identity")?;
            let (requirement, package) = match data.split_first() {
                Some((b'R', package)) => (Requirement::Required, package),
                Some((b'O', package)) => (Requirement::Optional, package),
                _ => return Err("invalid persisted driver declaration".into()),
            };
            let mut dependency = DriverDependency::new(&id, requirement);
            if !package.is_empty() {
                dependency.install_package = Some(std::str::from_utf8(package)?.into());
            }
            if !DriverDependency::valid_list(std::slice::from_ref(&dependency)) {
                return Err("invalid persisted driver declaration".into());
            }
            Ok(DriverClaim {
                module: module.into(),
                publisher: publisher.into(),
                dependency,
            })
        })
        .collect()
    }

    /// Explicit host/operator removal. Stopping or updating a worker retains its state.
    pub fn remove_module_data(&self, module: &VerifiedModule) -> Result<(), Error> {
        self.connection()?.execute(
            "DELETE FROM module_records WHERE owner IN (?1, ?2, ?3)",
            params![
                module.owner(),
                format!("settings:{}", module.owner()),
                format!("drivers:{}", module.owner())
            ],
        )?;
        Ok(())
    }
}

struct BuiltInImport<'a> {
    db: &'a Connection,
    owner: &'a str,
}
impl StateTransaction for BuiltInImport<'_> {
    fn get(&self, key: &str) -> StateResult<Option<Vec<u8>>> {
        validate_key(key, false)?;
        read(self.db, self.owner, key).map_err(unavailable)
    }

    fn put(&self, key: &str, value: &[u8]) -> StateResult<()> {
        validate_key(key, false)?;
        if value.len() > MAX_VALUE_BYTES {
            return Err(StateError::LimitExceeded);
        }
        write(self.db, self.owner, key, value).map_err(unavailable)?;
        Ok(())
    }
}

pub(crate) struct Store {
    db: Database,
    owner: String,
    limited: bool,
}

fn unavailable(_: rusqlite::Error) -> StateError {
    StateError::Unavailable
}

fn read(db: &Connection, owner: &str, key: &str) -> rusqlite::Result<Option<Vec<u8>>> {
    db.query_row(
        "SELECT value FROM module_records WHERE owner=?1 AND key=?2",
        params![owner, key],
        |r| r.get(0),
    )
    .optional()
}

fn write(db: &Connection, owner: &str, key: &str, value: &[u8]) -> rusqlite::Result<usize> {
    db.execute(
        "INSERT INTO module_records(owner,key,value) VALUES (?1,?2,?3)
        ON CONFLICT(owner,key) DO UPDATE SET value=excluded.value",
        params![owner, key, value],
    )
}

impl StateStore for Store {
    fn get(&self, key: &str) -> StateResult<Option<Vec<u8>>> {
        validate_key(key, false)?;
        let db = self.db.connection()?;
        read(&db, &self.owner, key).map_err(unavailable)
    }

    fn list(&self, prefix: &str) -> StateResult<Vec<String>> {
        validate_key(prefix, true)?;
        let db = self.db.connection()?;
        let mut statement = db
            .prepare(
                "SELECT key FROM module_records
            WHERE owner=?1 AND instr(key,?2)=1 ORDER BY key",
            )
            .map_err(unavailable)?;
        statement
            .query_map(params![self.owner, prefix], |r| r.get(0))
            .map_err(unavailable)?
            .collect::<rusqlite::Result<_>>()
            .map_err(unavailable)
    }

    fn apply(&self, checks: &[Check], changes: &[Change]) -> StateResult<()> {
        validate_batch(checks, changes)?;
        self.commit(|tx| {
            for check in checks {
                self.check(tx, &check.key, check.expected.as_deref())?;
            }
            for change in changes {
                match change {
                    Change::Put { key, value } => self.change(tx, key, Some(value))?,
                    Change::Delete { key } => self.change(tx, key, None)?,
                }
            }
            Ok(())
        })
    }
}

impl Store {
    #[cfg(all(
        feature = "amaterasu-protected-state",
        any(target_os = "linux", windows)
    ))]
    pub(crate) fn compare_exchange(
        &self,
        key: &str,
        expected: Option<&[u8]>,
        value: Option<&[u8]>,
    ) -> StateResult<()> {
        validate_key(key, false)?;
        if [expected, value]
            .into_iter()
            .flatten()
            .any(|v| v.len() > MAX_VALUE_BYTES)
        {
            return Err(StateError::LimitExceeded);
        }
        self.commit(|tx| {
            self.check(tx, key, expected)?;
            self.change(tx, key, value)
        })
    }

    fn check(&self, tx: &Transaction<'_>, key: &str, expected: Option<&[u8]>) -> StateResult<()> {
        // A missing scalar result is NULL. Compare inside SQLite to avoid
        // copying an existing sensitive value into a host-side scratch buffer.
        let matches: bool = tx
            .query_row(
                "SELECT (SELECT value FROM module_records WHERE owner=?1 AND key=?2) IS ?3",
                params![self.owner, key, expected],
                |r| r.get(0),
            )
            .map_err(unavailable)?;
        if matches {
            Ok(())
        } else {
            Err(StateError::Conflict)
        }
    }

    fn change(&self, tx: &Transaction<'_>, key: &str, value: Option<&[u8]>) -> StateResult<()> {
        match value {
            Some(value) => {
                if key == SETTINGS_KEY && self.owner.starts_with("settings:publisher:") {
                    self.check_settings_capacity(tx)?;
                }
                write(tx, &self.owner, key, value)
            }
            None => tx.execute(
                "DELETE FROM module_records WHERE owner=?1 AND key=?2",
                params![self.owner, key],
            ),
        }
        .map_err(unavailable)?;
        Ok(())
    }

    fn check_settings_capacity(&self, tx: &Transaction<'_>) -> StateResult<()> {
        // Existing registrations stay writable in a database with older or
        // damaged catalog data. Only the insertion of a new owner can use a slot.
        let admitted: bool = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM module_records WHERE owner=?1 AND key=?2)
                     OR (SELECT count(*) FROM module_records WHERE owner GLOB ?3 AND key=?2) < ?4",
                params![
                    self.owner,
                    SETTINGS_KEY,
                    EXTERNAL_SETTINGS,
                    MAX_EXTERNAL_SETTINGS
                ],
                |r| r.get(0),
            )
            .map_err(unavailable)?;
        if !admitted {
            return Err(StateError::LimitExceeded);
        }
        Ok(())
    }

    fn commit(&self, mutate: impl FnOnce(&Transaction<'_>) -> StateResult<()>) -> StateResult<()> {
        let mut db = self.db.connection()?;
        let tx = db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(unavailable)?;
        mutate(&tx)?;
        if self.limited {
            let (count, size): (u64,u64) = tx.query_row("SELECT count(*),
                coalesce(sum(length(CAST(key AS BLOB)) + length(value)),0) FROM module_records WHERE owner=?1",
                [&self.owner], |r| Ok((r.get(0)?, r.get(1)?))).map_err(unavailable)?;
            if count > MAX_MODULE_KEYS || size > MAX_MODULE_BYTES {
                return Err(StateError::LimitExceeded);
            }
        }
        tx.commit().map_err(unavailable)
    }
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    #[test]
    fn database_rejects_a_symbolic_link_to_an_existing_file() {
        let db = crate::settings::tests::TempDb::new();
        drop(db.open());
        let path = db.path();
        let alias = path.with_extension("alias");
        std::os::unix::fs::symlink(path, &alias).unwrap();
        let opened = super::Database::open(&alias);
        std::fs::remove_file(alias).unwrap();
        assert!(opened.is_err());
    }

    use super::*;

    #[test]
    fn verified_driver_declarations_persist_and_purge_by_publisher() -> Result<(), Error> {
        use ed25519_dalek::{Signer, SigningKey, pkcs8::EncodePublicKey};

        let mut nonce = [0; 16];
        getrandom::fill(&mut nonce)?;
        let path = std::env::temp_dir().join(format!(
            "vibeshine-driver-catalog-{}.sqlite",
            data_encoding::HEXLOWER.encode(&nonce)
        ));
        let verify = |publisher| -> Result<VerifiedModule, Error> {
            let key = SigningKey::from_bytes(&[publisher; 32]);
            let artifact = b"approved build";
            let signature = key
                .sign(&crate::signing_message("display", artifact)?)
                .to_bytes();
            VerifiedModule::verify(
                "display",
                &key.verifying_key().to_public_key_pem(Default::default())?,
                artifact.to_vec(),
                &signature,
            )
        };
        let first = verify(2)?;
        let second = verify(3)?;
        let db = Database::open(&path)?;
        let mut claimed = DriverDependency::new("linux.module.example", Requirement::Required);
        claimed.install_package = Some("example-dkms".into());
        db.record_driver_dependencies(&first, std::slice::from_ref(&claimed))?;
        db.record_driver_dependencies(&second, std::slice::from_ref(&claimed))?;
        let mut invalid = claimed.clone();
        invalid.install_package = Some("example-dkms && call".into());
        assert!(db.record_driver_dependencies(&first, &[invalid]).is_err());
        drop(db);
        let db = Database::open(&path)?;
        let claims = db.driver_dependencies()?;
        assert_eq!(claims.len(), 2);
        assert_ne!(claims[0].publisher, claims[1].publisher);
        assert_eq!(claims[0].module, "display");
        assert_eq!(claims[0].dependency, claimed);
        db.remove_module_data(&first)?;
        assert_eq!(db.driver_dependencies()?.len(), 1);
        db.record_driver_dependencies(&second, &[])?;
        assert!(db.driver_dependencies()?.is_empty());
        drop(db);
        std::fs::remove_file(path)?;
        Ok(())
    }

    #[test]
    fn quota_failure_rolls_back_the_entire_batch() -> Result<(), Error> {
        let mut nonce = [0; 16];
        getrandom::fill(&mut nonce)?;
        let path = std::env::temp_dir().join(format!(
            "vibeshine-quota-{}.sqlite",
            data_encoding::HEXLOWER.encode(&nonce)
        ));
        let store = Store {
            db: Database::open(&path)?,
            owner: "test".into(),
            limited: true,
        };
        store.put("saved", b"original")?;
        let chunk = vec![0; MAX_VALUE_BYTES - 256];
        for i in 0..16 {
            store.put(&format!("quota/{i}"), &chunk)?;
        }
        let over = store.apply(
            &[],
            &[
                Change::Delete {
                    key: "saved".into(),
                },
                Change::Put {
                    key: "extra".into(),
                    value: chunk,
                },
            ],
        );
        assert_eq!(over, Err(StateError::LimitExceeded));
        assert_eq!(store.get("saved")?.as_deref(), Some(b"original".as_slice()));
        assert!(store.get("extra")?.is_none());
        drop(store);
        std::fs::remove_file(path)?;
        Ok(())
    }
}
