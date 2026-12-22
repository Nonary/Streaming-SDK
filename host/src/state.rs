//! Persistent records private to a host-provisioned module identity.
//! Keys are literal UTF-8 strings. Prefix listing is case-sensitive.
use std::fmt;

#[cfg(feature = "json")]
pub mod config;

#[cfg(feature = "worker")]
pub mod worker;

pub const MAX_KEY_BYTES: usize = 256;
pub const MAX_VALUE_BYTES: usize = 1024 * 1024;
pub const MAX_BATCH_ITEMS: usize = 128;
pub const MAX_BATCH_BYTES: usize = 2 * MAX_VALUE_BYTES;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "worker", derive(serde::Serialize, serde::Deserialize))]
pub enum StateError {
    InvalidKey,
    LimitExceeded,
    Conflict,
    Unavailable,
    InvalidValue,
}

impl fmt::Display for StateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "module state: {self:?}")
    }
}
impl std::error::Error for StateError {}
pub type StateResult<T> = Result<T, StateError>;

/// Require an exact previous value, or absence when expected is None.
#[derive(Debug, Clone)]
#[cfg_attr(
    feature = "worker",
    derive(serde::Serialize, serde::Deserialize),
    serde(deny_unknown_fields)
)]
pub struct Check {
    pub key: String,
    pub expected: Option<Vec<u8>>,
}

#[derive(Debug, Clone)]
#[cfg_attr(
    feature = "worker",
    derive(serde::Serialize, serde::Deserialize),
    serde(deny_unknown_fields)
)]
pub enum Change {
    Put { key: String, value: Vec<u8> },
    Delete { key: String },
}

pub fn validate_key(key: &str, prefix: bool) -> StateResult<()> {
    if (!prefix && key.is_empty()) || key.len() > MAX_KEY_BYTES || key.chars().any(char::is_control)
    {
        Err(StateError::InvalidKey)
    } else {
        Ok(())
    }
}

pub fn validate_batch(checks: &[Check], changes: &[Change]) -> StateResult<()> {
    if checks.len().saturating_add(changes.len()) > MAX_BATCH_ITEMS {
        return Err(StateError::LimitExceeded);
    }
    let mut bytes = 0;
    for (key, value) in checks
        .iter()
        .map(|c| (&c.key, c.expected.as_deref()))
        .chain(changes.iter().map(|c| match c {
            Change::Put { key, value } => (key, Some(value.as_slice())),
            Change::Delete { key } => (key, None),
        }))
    {
        validate_key(key, false)?;
        let len = value.map_or(0, <[u8]>::len);
        if len > MAX_VALUE_BYTES {
            return Err(StateError::LimitExceeded);
        }
        bytes += len + key.len();
        if bytes > MAX_BATCH_BYTES {
            return Err(StateError::LimitExceeded);
        }
    }
    Ok(())
}

/// A scoped view inside a host-managed initialization transaction. Writes
/// commit with the transaction; the view is valid only during the callback.
pub trait StateTransaction {
    fn get(&self, key: &str) -> StateResult<Option<Vec<u8>>>;
    fn put(&self, key: &str, value: &[u8]) -> StateResult<()>;
}

pub trait StateStore: Send + Sync {
    fn get(&self, key: &str) -> StateResult<Option<Vec<u8>>>;
    fn list(&self, prefix: &str) -> StateResult<Vec<String>>;
    /// Checks all preconditions and commits the ordered changes in one durable transaction.
    fn apply(&self, checks: &[Check], changes: &[Change]) -> StateResult<()>;
    fn put(&self, key: &str, value: &[u8]) -> StateResult<()> {
        validate_key(key, false)?;
        if value.len() > MAX_VALUE_BYTES {
            return Err(StateError::LimitExceeded);
        }
        self.apply(
            &[],
            &[Change::Put {
                key: key.into(),
                value: value.into(),
            }],
        )
    }
    fn delete(&self, key: &str) -> StateResult<()> {
        validate_key(key, false)?;
        self.apply(&[], &[Change::Delete { key: key.into() }])
    }
}

/// An independently granted store for credentials. The host binds its namespace
/// and enforces administrator-only access to the backing storage. Modules never
/// choose a storage path or owner. Missing grants return [`StateError::Unavailable`].
/// On a native worker the host mediates this capability on the same private
/// channel as [`StateStore`]. Identical keys in the two stores are independent.
pub trait ProtectedStateStore: Send + Sync {
    fn get_secret(&self, key: &str) -> StateResult<Option<Vec<u8>>>;

    /// Atomically replace a record only if it matches `expected`.
    /// Pass None for an absent record, or as the new value to delete a record.
    fn compare_exchange_secret(
        &self,
        key: &str,
        expected: Option<&[u8]>,
        value: Option<&[u8]>,
    ) -> StateResult<()>;
}

/// Optional convenience methods. A plugin owns its serialized schema and migrations.
#[cfg(feature = "json")]
pub trait JsonState: StateStore {
    fn get_json<T: serde::de::DeserializeOwned>(&self, key: &str) -> StateResult<Option<T>> {
        self.get(key)?
            .map(|v| serde_json::from_slice(&v).map_err(|_| StateError::InvalidValue))
            .transpose()
    }
    fn put_json<T: serde::Serialize>(&self, key: &str, value: &T) -> StateResult<()> {
        let bytes = serde_json::to_vec(value).map_err(|_| StateError::InvalidValue)?;
        self.put(key, &bytes)
    }

    /// Read, modify and atomically commit one JSON value. A conflict reruns
    /// the transform on the latest value, up to `retries` additional times.
    /// The transform must be side-effect free. Other errors, including lost
    /// confirmation of a write, are never retried.
    fn update_json<T: serde::Serialize + serde::de::DeserializeOwned>(
        &self,
        key: &str,
        mut retries: u8,
        mut transform: impl FnMut(Option<T>) -> StateResult<T>,
    ) -> StateResult<T> {
        validate_key(key, false)?;
        loop {
            let expected = self.get(key)?;
            let previous = expected
                .as_deref()
                .map(serde_json::from_slice)
                .transpose()
                .map_err(|_| StateError::InvalidValue)?;
            let next = transform(previous)?;
            let value = serde_json::to_vec(&next).map_err(|_| StateError::InvalidValue)?;
            let checks = [Check {
                key: key.into(),
                expected,
            }];
            let changes = [Change::Put {
                key: key.into(),
                value,
            }];
            validate_batch(&checks, &changes)?;
            match self.apply(&checks, &changes) {
                Ok(()) => return Ok(next),
                Err(StateError::Conflict) if retries > 0 => retries -= 1,
                Err(error) => return Err(error),
            }
        }
    }
}
#[cfg(feature = "json")]
impl<T: StateStore + ?Sized> JsonState for T {}

#[cfg(all(test, feature = "json"))]
mod update_tests {
    use super::*;
    use std::sync::{
        Mutex,
        atomic::{AtomicU32, Ordering},
    };

    #[derive(Default)]
    struct Store {
        value: Mutex<Option<Vec<u8>>>,
        writes: AtomicU32,
        failure: Mutex<Option<StateError>>,
    }

    impl StateStore for Store {
        fn get(&self, _: &str) -> StateResult<Option<Vec<u8>>> {
            Ok(self.value.lock().unwrap().clone())
        }
        fn list(&self, _: &str) -> StateResult<Vec<String>> {
            unreachable!()
        }
        fn apply(&self, checks: &[Check], changes: &[Change]) -> StateResult<()> {
            self.writes.fetch_add(1, Ordering::Relaxed);
            if let Some(error) = self.failure.lock().unwrap().take() {
                return Err(error);
            }
            let mut state = self.value.lock().unwrap();
            if checks[0].expected != *state {
                return Err(StateError::Conflict);
            }
            let Change::Put { value, .. } = &changes[0] else {
                unreachable!()
            };
            *state = Some(value.clone());
            Ok(())
        }
    }

    #[test]
    fn compare_and_set_retries_only_known_conflicts_and_preserves_invalid_records() {
        let store = Store::default();
        let actual = store.update_json("count", 1, |previous: Option<u32>| {
            if previous.is_none() {
                *store.value.lock().unwrap() = Some(b" 41 ".to_vec());
            }
            Ok(previous.unwrap_or_default() + 1)
        });
        assert_eq!(actual, Ok(42));
        assert_eq!(store.get_json::<u32>("count"), Ok(Some(42)));
        assert_eq!(store.writes.load(Ordering::Relaxed), 2);
        for (error, retries) in [(StateError::Conflict, 0), (StateError::Unavailable, 9)] {
            *store.failure.lock().unwrap() = Some(error);
            assert_eq!(
                store.update_json("count", retries, |_: Option<u32>| Ok(1)),
                Err(error)
            );
        }
        *store.value.lock().unwrap() = Some(b"obsolete".to_vec());
        assert_eq!(
            store.update_json("count", 5, |_: Option<u32>| unreachable!()),
            Err(StateError::InvalidValue)
        );
        assert_eq!(store.get("count").unwrap().unwrap(), b"obsolete");
        assert_eq!(store.writes.load(Ordering::Relaxed), 4);
    }
}
