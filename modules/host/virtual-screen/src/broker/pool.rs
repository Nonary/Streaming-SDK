use crate::VirtualScreenSource;
use rustix::fs::{FlockOperation, OFlags, fgetxattr, flock};
use rustix::time::{ClockId, clock_gettime};
use std::fs::{self, File, OpenOptions};
use std::io::{self, ErrorKind, Read};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

const POOL_SIZE: u32 = 8;

#[derive(Debug)]
struct VerifiedDenial(String);

impl std::fmt::Display for VerifiedDenial {
    fn fmt(&self, output: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        output.write_str(&self.0)
    }
}

impl std::error::Error for VerifiedDenial {}

pub(super) fn denied(message: impl Into<String>) -> io::Error {
    io::Error::new(ErrorKind::PermissionDenied, VerifiedDenial(message.into()))
}

pub(super) fn verified_denial(error: &io::Error) -> bool {
    error
        .get_ref()
        .is_some_and(|cause| cause.is::<VerifiedDenial>())
}

pub(super) fn require_trusted_dir(path: &Path, uid: u32) -> io::Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_dir() || metadata.uid() != uid || metadata.mode() & 0o022 != 0 {
        return Err(denied("untrusted virtual display directory"));
    }
    Ok(())
}

fn read_only_file(path: &Path, uid: u32, private: bool) -> io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK).bits() as i32)
        .open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file()
        || metadata.uid() != uid
        || metadata.nlink() != 1
        || metadata.mode() & 0o022 != 0
        || (private && metadata.mode() & 0o7777 != 0o600)
    {
        return Err(denied("untrusted virtual display attribute or lease file"));
    }
    Ok(file)
}

fn read_value(file: &File) -> io::Result<String> {
    let mut value = String::new();
    file.take(64).read_to_string(&mut value)?;
    if value.len() == 64 {
        return Err(denied("invalid virtual display attribute or lease value"));
    }
    Ok(value)
}

pub(super) struct Pool<'a> {
    /// These paths identify the same root-provisioned libvirtualdisplay device.
    drm_class: &'a Path,
    device: &'a Path,
    connectors: &'a Path,
    leases: &'a Path,
    trusted_uid: u32,
}

impl Pool<'static> {
    pub(super) fn system() -> io::Result<Self> {
        let pool = Self {
            drm_class: Path::new("/sys/class/drm"),
            device: Path::new("/sys/devices/faux/vibeshine/drm"),
            connectors: Path::new("/sys/kernel/config/vibeshine-drm/vibeshine/connectors"),
            leases: Path::new("/run/vibeshine/vkms-leases"),
            trusted_uid: 0,
        };
        for path in [pool.device, pool.connectors, pool.leases] {
            for directory in path.ancestors() {
                require_trusted_dir(directory, pool.trusted_uid)?;
            }
        }
        Ok(pool)
    }
}

impl Pool<'_> {
    fn card(&self, requested: Option<u32>) -> io::Result<u32> {
        let mut card = None;
        for entry in fs::read_dir(self.device)? {
            let name = entry?.file_name();
            let name = name.to_string_lossy();
            let Some(number) = name
                .strip_prefix("card")
                .and_then(|n| n.parse::<u32>().ok())
            else {
                continue;
            };
            if format!("card{number}") == name && card.replace(number).is_some() {
                return Err(denied("managed DRM card is ambiguous"));
            }
        }
        let card = card.ok_or_else(|| denied("managed DRM card is unavailable"))?;
        if requested.is_some_and(|requested| requested != card) {
            return Err(denied(
                "requested DRM card does not identify the managed pool",
            ));
        }
        self.verify_card(card)?;
        Ok(card)
    }

    fn verify_card(&self, card: u32) -> io::Result<()> {
        let name = format!("card{card}");
        if fs::canonicalize(self.drm_class.join(&name))? != self.device.join(name) {
            return Err(denied(
                "DRM card is outside the managed virtual display pool",
            ));
        }
        Ok(())
    }

    pub(super) fn authorize(&self, source: VirtualScreenSource, uid: u32) -> io::Result<Lease<'_>> {
        let card = self.card(source.card)?;
        let public_name = format!("Virtual-{}", source.connector);
        let mut local = None;
        for index in 1..=POOL_SIZE {
            let name = format!("Virtual-{index}");
            let directory = self.connectors.join(&name);
            match require_trusted_dir(&directory, self.trusted_uid) {
                Ok(()) => (),
                Err(error) if error.kind() == ErrorKind::NotFound => continue,
                Err(error) => return Err(error),
            }
            let mapped = self.attribute(&directory.join("drm_name"))?;
            if mapped.trim_end_matches('\n') == public_name && local.replace(name).is_some() {
                return Err(denied("ambiguous virtual display pool connector"));
            }
        }
        Ok(Lease {
            pool: self,
            card,
            connector: source.connector,
            local: local
                .ok_or_else(|| denied("requested connector is outside the managed pool"))?,
            uid,
        })
    }

    fn attribute(&self, path: &Path) -> io::Result<String> {
        read_value(&read_only_file(path, self.trusted_uid, false)?)
    }
}

pub(super) struct Lease<'a> {
    pool: &'a Pool<'a>,
    card: u32,
    connector: u32,
    local: String,
    uid: u32,
}

impl Lease<'_> {
    pub(super) fn source(&self) -> VirtualScreenSource {
        VirtualScreenSource {
            card: Some(self.card),
            connector: self.connector,
        }
    }

    fn file(&self, extension: &str) -> PathBuf {
        self.pool.leases.join(format!("{}.{extension}", self.local))
    }

    /// The privileged control broker takes this same flock exclusively before
    /// disconnecting, changing configuration, or reassigning the connector.
    pub(super) fn lock(&self, pinned_owner: Option<&File>) -> io::Result<LockedLease> {
        let lock = read_only_file(&self.file("lock"), self.pool.trusted_uid, true)?;
        flock(&lock, FlockOperation::NonBlockingLockShared)?;
        let owner = read_only_file(&self.file("owner"), self.pool.trusted_uid, true)?;
        if read_value(&owner)?.trim_end_matches('\n') != self.uid.to_string() {
            return Err(denied("virtual display is owned by a different user"));
        }
        if let Some(pinned_owner) = pinned_owner {
            // The control broker replaces this file by rename. Holding an open
            // descriptor prevents reuse of its inode for a subsequent lease.
            let before = pinned_owner.metadata()?;
            let current = owner.metadata()?;
            if (before.dev(), before.ino()) != (current.dev(), current.ino()) {
                return Err(denied("virtual display ownership changed"));
            }
        }
        let directory = self.pool.connectors.join(&self.local);
        require_trusted_dir(&directory, self.pool.trusted_uid)?;
        let name = self.pool.attribute(&directory.join("drm_name"))?;
        let status = self.pool.attribute(&directory.join("status"))?;
        if name.trim_end_matches('\n') != format!("Virtual-{}", self.connector)
            || status.trim_end_matches('\n') != "1"
        {
            return Err(denied("virtual display mapping changed or disconnected"));
        }
        self.pool.verify_card(self.card)?;
        Ok(LockedLease { _lock: lock, owner })
    }
}

pub(super) struct LockedLease {
    _lock: File,
    pub(super) owner: File,
}

const CAPTURE_EPOCH: &str = "user.vibeshine_capture_epoch";

impl LockedLease {
    pub(super) fn capture_epoch(&self) -> Option<u64> {
        // Only the privileged v2 control helper stamps a managed owner file,
        // after checking ownership and before connecting the display. Read
        // from that verified inode, not a separate or caller-supplied path.
        let mut value = [0_u8; 16];
        if fgetxattr(&self.owner, CAPTURE_EPOCH, &mut value[..]).ok()? != value.len() {
            return None;
        }
        let epoch = u64::from_str_radix(std::str::from_utf8(&value).ok()?, 16).ok()?;
        let now = clock_gettime(ClockId::Monotonic);
        let now_ns = u64::try_from(now.tv_sec)
            .ok()?
            .checked_mul(1_000_000_000)?
            .checked_add(u64::try_from(now.tv_nsec).ok()?)?;
        (epoch != 0 && epoch <= now_ns).then_some(epoch)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustix::process::geteuid;
    use std::os::unix::fs::symlink;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Fixture(PathBuf);

    impl Fixture {
        fn new() -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let root = std::env::temp_dir().join(format!(
                "vibeshine-capture-lease-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed),
            ));
            fs::create_dir(&root).unwrap();
            let fixture = Self(root);
            for directory in ["drm/card2", "class", "connectors/Virtual-3", "leases"] {
                fs::create_dir_all(fixture.0.join(directory)).unwrap();
            }
            symlink(fixture.0.join("drm/card2"), fixture.0.join("class/card2")).unwrap();
            fs::write(
                fixture.0.join("connectors/Virtual-3/drm_name"),
                "Virtual-19\n",
            )
            .unwrap();
            fs::write(fixture.0.join("connectors/Virtual-3/status"), "1").unwrap();
            fixture.private_file("Virtual-3.lock", "");
            fixture.private_file("Virtual-3.owner", "1234\n");
            fixture
        }

        fn private_file(&self, name: &str, contents: &str) {
            use std::io::Write;
            let mut file = OpenOptions::new()
                .mode(0o600)
                .write(true)
                .create_new(true)
                .open(self.0.join("leases").join(name))
                .unwrap();
            file.write_all(contents.as_bytes()).unwrap();
        }

        fn with_pool(&self, test: impl FnOnce(Pool<'_>)) {
            test(Pool {
                drm_class: &self.0.join("class"),
                device: &self.0.join("drm"),
                connectors: &self.0.join("connectors"),
                leases: &self.0.join("leases"),
                trusted_uid: geteuid().as_raw(),
            });
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    const SOURCE: VirtualScreenSource = VirtualScreenSource {
        card: None,
        connector: 19,
    };

    #[test]
    fn only_the_managed_card_and_live_owner_can_lock_the_output() {
        Fixture::new().with_pool(|pool| {
            let held = pool.authorize(SOURCE, 1234).unwrap();
            assert_eq!(held.source().card, Some(2));
            assert!(held.lock(None).is_ok());
            assert!(pool.authorize(SOURCE, 4321).unwrap().lock(None).is_err());
            assert!(
                pool.authorize(
                    VirtualScreenSource {
                        card: Some(1),
                        ..SOURCE
                    },
                    1234
                )
                .is_err()
            );
            // Public Virtual-19 maps to the pool's local Virtual-3 slot.
            assert!(
                pool.authorize(
                    VirtualScreenSource {
                        connector: 3,
                        ..SOURCE
                    },
                    1234
                )
                .is_err()
            );
        });
    }

    #[test]
    fn export_lock_excludes_control_and_new_lease_invalidates_old_connection() {
        let fixture = Fixture::new();
        fixture.with_pool(|pool| {
            let lease = pool.authorize(SOURCE, 1234).unwrap();
            let locked = lease.lock(None).unwrap();
            let owner = locked.owner.try_clone().unwrap();
            let control = OpenOptions::new()
                .write(true)
                .open(lease.file("lock"))
                .unwrap();
            assert_eq!(
                flock(&control, FlockOperation::NonBlockingLockExclusive),
                Err(rustix::io::Errno::WOULDBLOCK)
            );
            drop(locked);
            flock(&control, FlockOperation::NonBlockingLockExclusive).unwrap();
            assert_eq!(
                lease.lock(Some(&owner)).err().unwrap().kind(),
                ErrorKind::WouldBlock
            );
            fixture.private_file("replacement.owner", "1234\n");
            fs::rename(
                fixture.0.join("leases/replacement.owner"),
                lease.file("owner"),
            )
            .unwrap();
            drop(control);
            assert_eq!(
                lease.lock(Some(&owner)).err().unwrap().kind(),
                ErrorKind::PermissionDenied
            );
            assert!(lease.lock(None).is_ok());
        });
    }

    #[test]
    fn capture_epoch_cannot_follow_a_replaced_owner_file() {
        use rustix::fs::{XattrFlags, fsetxattr};
        let fixture = Fixture::new();
        fixture.with_pool(|pool| {
            let lease = pool.authorize(SOURCE, 1234).unwrap();
            let locked = lease.lock(None).unwrap();
            assert_eq!(locked.capture_epoch(), None);
            for invalid in [
                b"fabc000000000123",
                b"0000000000000000",
                b"not a hex number",
            ] {
                fsetxattr(&locked.owner, CAPTURE_EPOCH, invalid, XattrFlags::empty()).unwrap();
                assert_eq!(locked.capture_epoch(), None);
            }
            fsetxattr(
                &locked.owner,
                CAPTURE_EPOCH,
                b"000000000000007b",
                XattrFlags::empty(),
            )
            .unwrap();
            assert_eq!(locked.capture_epoch(), Some(123));
            let prior = locked.owner.try_clone().unwrap();
            drop(locked);
            fixture.private_file("replacement.owner", "1234\n");
            fs::rename(
                fixture.0.join("leases/replacement.owner"),
                lease.file("owner"),
            )
            .unwrap();
            assert!(lease.lock(Some(&prior)).is_err());
            assert_eq!(lease.lock(None).unwrap().capture_epoch(), None);
        });
    }

    #[test]
    fn disconnected_or_untrusted_lease_files_fail_closed() {
        let fixture = Fixture::new();
        fixture.with_pool(|pool| {
            let lease = pool.authorize(SOURCE, 1234).unwrap();
            let status = pool.connectors.join("Virtual-3/status");
            fs::write(&status, "2").unwrap();
            assert!(lease.lock(None).is_err());
            fs::write(status, "1").unwrap();
            let owner = lease.file("owner");
            fs::rename(&owner, lease.file("backup")).unwrap();
            symlink(lease.file("backup"), owner).unwrap();
            assert!(lease.lock(None).is_err());
        });
    }
}
