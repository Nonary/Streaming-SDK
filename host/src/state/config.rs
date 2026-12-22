//! Live, revisioned configuration in a host-provisioned StateStore namespace.
use super::{Change, Check, StateError, StateResult, StateStore, validate_key};
use serde::{Serialize, de::DeserializeOwned};
use std::marker::PhantomData;
use std::sync::{Arc, Mutex, mpsc};

/// The value and monotonic revision of one committed configuration record.
pub struct ConfigSnapshot<T> {
    pub revision: u64,
    pub value: T,
}

/// Share an instance among a module's settings API and its runtime consumers.
/// An absent record reads as revision zero with the module's defaults. The
/// module owns its value schema and supplies validation in its update closure.
pub struct ConfigRecord<T> {
    store: Arc<dyn StateStore>,
    key: String,
    listeners: Mutex<Vec<mpsc::SyncSender<()>>>,
    schema: PhantomData<fn() -> T>,
}

impl<T: Default + Serialize + DeserializeOwned + PartialEq> ConfigRecord<T> {
    pub fn new(store: Arc<dyn StateStore>, key: &str) -> StateResult<Self> {
        validate_key(key, false)?;
        Ok(Self {
            store,
            key: key.into(),
            listeners: Mutex::default(),
            schema: PhantomData,
        })
    }

    fn decode(bytes: Option<&[u8]>) -> StateResult<ConfigSnapshot<T>> {
        let (revision, value) = match bytes {
            Some(bytes) => serde_json::from_slice(bytes).map_err(|_| StateError::InvalidValue)?,
            None => (0, T::default()),
        };
        Ok(ConfigSnapshot { revision, value })
    }

    /// Includes commits from other handles or processes using the same store.
    pub fn snapshot(&self) -> StateResult<ConfigSnapshot<T>> {
        Self::decode(self.store.get(&self.key)?.as_deref())
    }

    /// Read a configuration value and capture an exact state check for an
    /// atomic update of another record in the same store.
    pub fn snapshot_with_check(&self) -> StateResult<(ConfigSnapshot<T>, Check)> {
        let bytes = self.store.get(&self.key)?;
        let snapshot = Self::decode(bytes.as_deref())?;
        Ok((
            snapshot,
            Check {
                key: self.key.clone(),
                expected: bytes,
            },
        ))
    }

    /// A coalescing wake-up for successful changes through this instance.
    /// Subscribe before reading the initial snapshot, then read again on wake-up.
    pub fn subscribe(&self) -> mpsc::Receiver<()> {
        let (tx, rx) = mpsc::sync_channel(1);
        self.listeners.lock().unwrap().push(tx);
        rx
    }

    /// Commit only if the durable record still matches the value read before
    /// editing. Callers may additionally pin the revision seen by an editor.
    pub fn update(
        &self,
        expected_revision: Option<u64>,
        edit: impl FnOnce(&T) -> StateResult<T>,
    ) -> StateResult<ConfigSnapshot<T>> {
        self.update_with_checks(expected_revision, &[], edit)
    }

    /// Commit with additional exact checks on records in the same store.
    /// Checks are evaluated atomically with the write; unchanged values do
    /// not write and therefore do not evaluate additional checks.
    pub fn update_with_checks(
        &self,
        expected_revision: Option<u64>,
        checks: &[Check],
        edit: impl FnOnce(&T) -> StateResult<T>,
    ) -> StateResult<ConfigSnapshot<T>> {
        let bytes = self.store.get(&self.key)?;
        let current = Self::decode(bytes.as_deref())?;
        if expected_revision.is_some_and(|rev| rev != current.revision) {
            return Err(StateError::Conflict);
        }
        let value = edit(&current.value)?;
        if value == current.value {
            return Ok(current);
        }
        let revision = current
            .revision
            .checked_add(1)
            .ok_or(StateError::LimitExceeded)?;
        let encoded =
            serde_json::to_vec(&(revision, &value)).map_err(|_| StateError::InvalidValue)?;
        let mut all_checks = Vec::with_capacity(checks.len() + 1);
        all_checks.extend_from_slice(checks);
        all_checks.push(Check {
            key: self.key.clone(),
            expected: bytes,
        });
        self.store.apply(
            &all_checks,
            &[Change::Put {
                key: self.key.clone(),
                value: encoded,
            }],
        )?;
        self.listeners
            .lock()
            .unwrap()
            .retain(|tx| !matches!(tx.try_send(()), Err(mpsc::TrySendError::Disconnected(()))));
        Ok(ConfigSnapshot { revision, value })
    }
}
