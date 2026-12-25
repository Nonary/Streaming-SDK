//! Application-scoped host credentials in the signed-in user's local Keychain.
//! Enable the `macos-keychain` feature on macOS to use this module.
use crate::Error;
use core_foundation::data::CFData;
use data_encoding::HEXLOWER;
use security_framework::{
    item::{
        ItemAddOptions, ItemAddValue, ItemClass, ItemSearchOptions, ItemUpdateOptions,
        ItemUpdateValue, Location, SearchResult, update_item,
    },
    os::macos::keychain::{SecKeychain, SecPreferencesDomain},
};
use security_framework_sys::base::{errSecDuplicateItem, errSecItemNotFound};
use sha2::{Digest, Sha256};
use std::{
    fs::{File, TryLockError},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    sync::Arc,
    time::{Duration, Instant},
};
use vibeshine_sdk::state::{
    MAX_VALUE_BYTES, ProtectedStateStore, StateError, StateResult, validate_key,
};
use zeroize::{Zeroize, Zeroizing};

struct KeychainStore {
    keychain: SecKeychain,
    service: String,
}

// Keychain attributes are visible metadata and may use different text
// comparison rules than the SDK. Encode the owner and literal key separately.
fn name(text: &str) -> String {
    HEXLOWER.encode(&Sha256::digest(text.as_bytes()))
}

fn application_owner(id: &str) -> Result<String, Error> {
    crate::module::validate_id(id).map_err(|_| "invalid Keychain application ID")?;
    Ok(format!("application:{id}"))
}

/// Open this host application's protected namespace on the user's default
/// local Keychain. Use a stable ID from trusted host configuration, such as
/// `com.example.host`. It must begin with a lowercase ASCII letter and contain
/// up to 128 lowercase ASCII letters, digits, dots, hyphens or underscores.
///
/// The ID scopes record names. macOS controls access to each Keychain item.
/// Hand a scoped store only to code authorized to read all its credentials.
pub fn open(application_id: &str) -> Result<Arc<dyn ProtectedStateStore>, Error> {
    Ok(Arc::new(KeychainStore::new(&application_owner(
        application_id,
    )?)?))
}

#[cfg(feature = "amaterasu-protected-state")]
pub(crate) fn core_store() -> Result<Arc<dyn ProtectedStateStore>, Error> {
    Ok(Arc::new(KeychainStore::new(crate::protected::CORE)?))
}

// The opt-in native test can report numeric platform failures. Never include
// Keychain attributes, values, system messages or paths in its diagnostics.
fn unavailable(_stage: &str, _code: Option<i32>) -> StateError {
    #[cfg(test)]
    eprintln!("macOS protected store: {_stage}, status={_code:?}");
    StateError::Unavailable
}

// SecItemUpdate is atomic, but cannot predicate the write on the old bytes.
// Serialize SDK writers, including separate host processes. The empty lock
// file never contains a locator, credential or keychain data. Each acquisition
// needs its own open file description so this also works across threads.
fn writer_lock() -> StateResult<File> {
    let home = std::env::home_dir()
        .filter(|path| path.is_absolute())
        .ok_or_else(|| unavailable("locate home", None))?;
    let path = home.join("Library/Application Support/org.streaming-sdk.host.protected.lock");
    let file = File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(|e| unavailable("open writer lock", e.raw_os_error()))?;
    let st = file
        .metadata()
        .map_err(|e| unavailable("inspect writer lock", e.raw_os_error()))?;
    if !st.is_file() || st.nlink() != 1 || st.mode() & 0o7777 != 0o600 {
        return Err(unavailable("writer lock metadata", None));
    }
    let start = Instant::now();
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(TryLockError::WouldBlock) if start.elapsed() < Duration::from_secs(5) => {
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(e) => {
                return Err(unavailable(
                    "acquire writer lock",
                    std::io::Error::from(e).raw_os_error(),
                ));
            }
        }
    }
}

impl KeychainStore {
    fn new(owner: &str) -> Result<Self, Error> {
        // Pin reads and writes to one keychain, independent of the search list.
        Ok(Self {
            keychain: SecKeychain::default_for_domain(SecPreferencesDomain::User)?,
            service: format!("org.streaming-sdk.host.protected.v1.{}", name(owner)),
        })
    }

    fn query(&self, account: &str) -> ItemSearchOptions {
        let mut query = ItemSearchOptions::new();
        query
            .keychains(std::slice::from_ref(&self.keychain))
            .class(ItemClass::generic_password())
            .service(&self.service)
            .account(account);
        query
    }

    fn read(&self, account: &str) -> StateResult<Option<Vec<u8>>> {
        let mut result = match self.query(account).load_data(true).search() {
            Ok(result) => result,
            Err(e) if e.code() == errSecItemNotFound => return Ok(None),
            Err(e) => return Err(unavailable("SecItemCopyMatching", Some(e.code()))),
        };
        // An unreadable credential must never look like a new installation.
        let Some(SearchResult::Data(mut bytes)) = result.pop() else {
            return Err(unavailable("SecItemCopyMatching result", None));
        };
        if bytes.len() > MAX_VALUE_BYTES {
            bytes.zeroize();
            return Err(StateError::LimitExceeded);
        }
        Ok(Some(bytes))
    }
}

impl ProtectedStateStore for KeychainStore {
    fn get_secret(&self, key: &str) -> StateResult<Option<Vec<u8>>> {
        validate_key(key, false)?;
        self.read(&name(key))
    }

    fn compare_exchange_secret(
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
        let account = name(key);
        let _lock = writer_lock()?;
        let current = self.read(&account)?.map(Zeroizing::new);
        if current.as_ref().map(|bytes| bytes.as_slice()) != expected {
            return Err(StateError::Conflict);
        }
        let data = value.map(|bytes| CFData::from_arc(Arc::new(Zeroizing::new(bytes.to_vec()))));
        let (stage, result) = match (expected, data) {
            (None, None) => return Ok(()),
            (None, Some(data)) => (
                "SecItemAdd",
                ItemAddOptions::new(ItemAddValue::Data {
                    class: ItemClass::generic_password(),
                    data,
                })
                .set_location(Location::FileKeychain(self.keychain.clone()))
                .set_service(&self.service)
                .set_account_name(&account)
                .set_label("Streaming-SDK host credential")
                .add(),
            ),
            (Some(_), Some(data)) => (
                "SecItemUpdate",
                update_item(
                    &self.query(&account),
                    ItemUpdateOptions::new().set_value(ItemUpdateValue::Data(data)),
                ),
            ),
            (Some(_), None) => ("SecItemDelete", self.query(&account).delete()),
        };
        result.map_err(|e| {
            if (expected.is_none() && e.code() == errSecDuplicateItem)
                || (expected.is_some() && e.code() == errSecItemNotFound)
            {
                StateError::Conflict
            } else {
                unavailable(stage, Some(e.code()))
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: &str = "identity/test";

    // Arm only after inserting a fresh, randomly scoped fixture. If access to
    // password data is subsequently unavailable, cleanup still has the exact
    // query and can request deletion without first reading the credential.
    struct Fixture<'a>(&'a KeychainStore);

    impl Drop for Fixture<'_> {
        fn drop(&mut self) {
            if let Err(e) = self.0.query(&name(KEY)).delete()
                && e.code() != errSecItemNotFound
            {
                eprintln!("Keychain test fixture cleanup failed, status={}", e.code());
            }
        }
    }

    #[test]
    fn application_namespaces_are_distinct_from_the_builtin_host() -> Result<(), Error> {
        assert_eq!(
            application_owner("vibeshine-core")?,
            "application:vibeshine-core"
        );
        assert!(application_owner("builtin:vibeshine-core").is_err());
        assert!(application_owner("").is_err());
        assert!(application_owner(&"a".repeat(129)).is_err());
        Ok(())
    }

    #[test]
    #[ignore = "requires an unlocked macOS user Keychain"]
    fn keychain_provisions_reopens_scopes_and_retires() -> Result<(), Error> {
        let mut nonce = [0; 16];
        getrandom::fill(&mut nonce)?;
        let id = format!("org.streaming-sdk.test.{}", HEXLOWER.encode(&nonce));
        let first = KeychainStore::new(&application_owner(&id)?)?;
        let second = KeychainStore::new(&application_owner(&format!("{id}-other"))?)?;
        assert!(matches!(first.get_secret(""), Err(StateError::InvalidKey)));
        assert_eq!(
            first.compare_exchange_secret(KEY, None, Some(&vec![0; MAX_VALUE_BYTES + 1])),
            Err(StateError::LimitExceeded)
        );
        // Exercise the size of a serialized host identity and embedded NULs.
        let initial = [0x00, 0xff, 0x42, 0x81].repeat(2048);
        first.compare_exchange_secret(KEY, None, Some(&initial))?;
        let _first_cleanup = Fixture(&first);
        assert!(second.get_secret(KEY)?.is_none());
        second.compare_exchange_secret(KEY, None, Some(b"other"))?;
        let _second_cleanup = Fixture(&second);

        let reopened = open(&id)?;
        assert!(reopened.get_secret(KEY)?.as_deref() == Some(initial.as_slice()));
        assert!(reopened.get_secret("identity/Test")?.is_none());
        assert_eq!(
            reopened.compare_exchange_secret(KEY, None, Some(b"duplicate")),
            Err(StateError::Conflict)
        );
        assert_eq!(
            reopened.compare_exchange_secret(KEY, Some(b"other"), None),
            Err(StateError::Conflict)
        );

        let peer = open(&id)?;
        let barrier = std::sync::Barrier::new(2);
        let rotate = |store: &dyn ProtectedStateStore, value: &[u8]| {
            barrier.wait();
            store.compare_exchange_secret(KEY, Some(&initial), Some(value))
        };
        let (a, b) = std::thread::scope(|scope| {
            let a = scope.spawn(|| rotate(reopened.as_ref(), b"first"));
            let b = rotate(peer.as_ref(), b"second");
            (a.join().unwrap(), b)
        });
        let winner: &[u8] = match (a, b) {
            (Ok(()), Err(StateError::Conflict)) => b"first",
            (Err(StateError::Conflict), Ok(())) => b"second",
            _ => return Err("expected exactly one successful rotation".into()),
        };
        reopened.compare_exchange_secret(KEY, Some(winner), None)?;
        assert!(peer.get_secret(KEY)?.is_none());
        second.compare_exchange_secret(KEY, Some(b"other"), None)?;
        assert!(second.get_secret(KEY)?.is_none());
        Ok(())
    }
}
