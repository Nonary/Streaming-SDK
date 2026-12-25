//! Two alternating bounded checkpoints. A torn write leaves the previous one readable.
use super::{Arc, AtomicBool, Duration, Incident, Mutex, Ordering, io};
use serde::{Deserialize, Serialize};
use std::{
    fs::{File, OpenOptions},
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::mpsc::{self, Receiver, SyncSender},
    thread,
};

const LIMIT: u64 = 4 * 1024 * 1024;

#[derive(Serialize, Deserialize)]
struct Checkpoint {
    generation: u64,
    incidents: Vec<Incident>,
}

pub(super) struct Journal {
    pending: Arc<Mutex<Option<Vec<Incident>>>>,
    restored: Receiver<VecDeque<Incident>>,
    read: AtomicBool,
    wake: SyncSender<()>,
    healthy: Arc<AtomicBool>,
}

use std::collections::VecDeque;

impl Journal {
    pub fn start(dir: PathBuf) -> io::Result<Self> {
        let (restore, restored) = mpsc::sync_channel(1);
        let (wake, work) = mpsc::sync_channel(1);
        let pending = Arc::new(Mutex::new(None));
        let healthy = Arc::new(AtomicBool::new(false));
        let journal = Self {
            pending: pending.clone(),
            restored,
            wake,
            healthy: healthy.clone(),
            read: AtomicBool::new(false),
        };
        thread::Builder::new()
            .name("diagnostics-journal".into())
            .spawn(move || {
                let mut owner = super::super::try_acquire(&dir).ok();
                let previous = latest(&dir);
                let mut generation = previous.as_ref().map_or(0, |entry| entry.generation);
                let incidents = previous.map_or_else(VecDeque::new, |entry| entry.incidents.into());
                let _ = restore.send(incidents);
                healthy.store(owner.is_some(), Ordering::Relaxed);
                loop {
                    if matches!(
                        work.recv_timeout(Duration::from_secs(1)),
                        Err(mpsc::RecvTimeoutError::Disconnected)
                    ) {
                        break;
                    }
                    let mut slot = pending.lock().unwrap_or_else(|e| e.into_inner());
                    let Some(incidents) = slot.take() else {
                        continue;
                    };
                    drop(slot);
                    if owner.is_none() {
                        owner = super::super::try_acquire(&dir).ok();
                        if owner.is_some() {
                            generation = latest(&dir).map_or(0, |entry| entry.generation);
                        }
                    }
                    let next = generation.saturating_add(1);
                    let data = Checkpoint {
                        generation: next,
                        incidents,
                    };
                    let ok = owner.is_some() && write(&dir, &data).is_ok();
                    healthy.store(ok, Ordering::Relaxed);
                    if ok {
                        generation = next;
                    } else {
                        let mut slot = pending.lock().unwrap_or_else(|e| e.into_inner());
                        if slot.is_none() {
                            *slot = Some(data.incidents);
                        }
                    }
                }
            })?;
        Ok(journal)
    }

    pub fn take_restored(&self) -> Option<VecDeque<Incident>> {
        let restored = self.restored.try_recv().ok()?;
        self.read.store(true, Ordering::Relaxed);
        Some(restored)
    }

    pub fn restored(&self) -> bool {
        self.read.load(Ordering::Relaxed)
    }

    pub fn save(&self, incidents: Vec<Incident>) {
        *self.pending.lock().unwrap_or_else(|e| e.into_inner()) = Some(incidents);
        let _ = self.wake.try_send(());
    }

    pub fn healthy(&self) -> bool {
        self.healthy.load(Ordering::Relaxed)
    }
}

fn path(dir: &Path, generation: u64) -> PathBuf {
    dir.join(format!("incidents-{}.json", generation % 2))
}

fn latest(dir: &Path) -> Option<Checkpoint> {
    (0..2)
        .filter_map(|index| {
            let file = File::open(path(dir, index)).ok()?;
            if file.metadata().ok()?.len() > LIMIT {
                return None;
            }
            let mut data: Checkpoint = serde_json::from_reader(file.take(LIMIT)).ok()?;
            if data.generation % 2 != index {
                return None;
            }
            if data.incidents.len() > super::MAX_INCIDENTS {
                data.incidents
                    .drain(..data.incidents.len() - super::MAX_INCIDENTS);
            }
            Some(data)
        })
        .max_by_key(|data| data.generation)
}

fn write(dir: &Path, data: &Checkpoint) -> io::Result<()> {
    let bytes = serde_json::to_vec(data)?;
    if bytes.len() as u64 > LIMIT {
        return Err(io::Error::other("incident checkpoint exceeds its limit"));
    }
    let mut options = OpenOptions::new();
    options.create(true).write(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path(dir, data.generation))?;
    file.write_all(&bytes)?;
    file.sync_data()?;
    #[cfg(unix)]
    File::open(dir)?.sync_all()?;
    Ok(())
}

#[cfg(all(test, target_os = "linux"))]
pub(super) fn contains(dir: &Path, action_id: u64) -> bool {
    latest(dir).is_some_and(|checkpoint| checkpoint.incidents.iter().any(|item| {
        matches!(item, Incident::Slow { action, .. } if action.id == action_id && action.outcome.is_some())
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_writer_retries_after_storage_recovers() {
        let path = std::env::temp_dir().join(format!(
            "vibeshine-blocked-diagnostics-{}",
            std::process::id()
        ));
        std::fs::write(&path, b"blocked").unwrap();
        let directory = path.join("diagnostics");
        let journal = Journal::start(directory.clone()).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(4);
        while journal.take_restored().is_none() {
            assert!(std::time::Instant::now() < deadline);
            thread::sleep(Duration::from_millis(10));
        }
        assert!(!journal.healthy());
        journal.save(Vec::new());
        std::fs::remove_file(&path).unwrap();
        while !journal.healthy() || latest(&directory).is_none() {
            assert!(std::time::Instant::now() < deadline);
            thread::sleep(Duration::from_millis(10));
        }
        drop(journal);
        std::fs::remove_dir_all(path).unwrap();
    }

    #[test]
    fn a_torn_checkpoint_preserves_the_older_snapshot() {
        let path =
            std::env::temp_dir().join(format!("vibeshine-torn-diagnostics-{}", std::process::id()));
        let _owner = super::super::super::try_acquire(&path).unwrap();
        write(
            &path,
            &Checkpoint {
                generation: 1,
                incidents: Vec::new(),
            },
        )
        .unwrap();
        std::fs::write(super::path(&path, 2), b"{\"generation\":2,\"incidents\":[").unwrap();
        assert_eq!(latest(&path).unwrap().generation, 1);
        write(
            &path,
            &Checkpoint {
                generation: 2,
                incidents: Vec::new(),
            },
        )
        .unwrap();
        assert_eq!(latest(&path).unwrap().generation, 2);
        drop(_owner);
        std::fs::remove_dir_all(path).unwrap();
    }
}
