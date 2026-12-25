//! Bounded, asynchronous storage for host-provided plugin diagnostics.
pub mod diagnostics;
#[cfg(unix)]
mod ipc;
use std::collections::VecDeque;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use vibeshine_sdk::logging::{Diagnostic, Logger};

const SEGMENT_BYTES: u64 = 5 * 1024 * 1024;
const TOTAL_BYTES: u64 = 50 * 1024 * 1024;
const MAX_RECORD_BYTES: usize = 4096;
const QUEUE_RECORDS: usize = 256;
const BYTES_PER_SECOND: u64 = 4096;
const BURST_BYTES: u64 = 32 * 1024;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StoredLog {
    pub timestamp_ms: u64,
    pub level: String,
    pub plugin: String,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub outcome: Option<String>,
    pub audit_id: Option<u64>,
    #[serde(default)]
    pub operation: Option<String>,
    #[serde(default)]
    pub action: Option<String>,
}

impl StoredLog {
    fn normalize_reason(&mut self) {
        if !matches!(self.level.as_str(), "warn" | "warning" | "error" | "fatal") {
            self.reason = None;
        }
    }
}

enum Command {
    Record(Vec<u8>),
    Flush(mpsc::SyncSender<bool>),
}

struct LogReaders {
    segments: Vec<(File, u64)>,
    fallback: Vec<Vec<u8>>,
}

struct WriterStatus<'a> {
    dropped: &'a Arc<AtomicU64>,
    healthy: &'a AtomicBool,
    policy_set: &'a AtomicBool,
    is_writer: &'a AtomicBool,
    connected: &'a AtomicBool,
}

#[derive(Clone)]
pub struct LogStore {
    sender: mpsc::SyncSender<Command>,
    directory: Arc<PathBuf>,
    disk: Arc<Mutex<()>>,
    dropped: Arc<AtomicU64>,
    healthy: Arc<AtomicBool>,
    minimum_level: Arc<Mutex<(u64, u8)>>,
    policy_set: Arc<AtomicBool>,
    is_writer: Arc<AtomicBool>,
    connected: Arc<AtomicBool>,
    fallback: Arc<Mutex<VecDeque<Vec<u8>>>>,
}

impl LogStore {
    pub fn new(directory: impl AsRef<Path>) -> io::Result<Self> {
        let directory = Arc::new(directory.as_ref().to_owned());
        let acquisition = try_acquire(&directory);
        let other_writer = acquisition
            .as_ref()
            .err()
            .is_some_and(|error| error.kind() == io::ErrorKind::WouldBlock);
        let owner = acquisition.ok();
        let initialized = owner.as_ref().is_some_and(|_| recover(&directory).is_ok());
        let healthy = Arc::new(AtomicBool::new(initialized));
        let disk = Arc::new(Mutex::new(()));
        let dropped = Arc::new(AtomicU64::new(0));
        let (sender, receiver) = mpsc::sync_channel(QUEUE_RECORDS);
        let writer_directory = directory.clone();
        let writer_disk = disk.clone();
        let writer_dropped = dropped.clone();
        let writer_healthy = healthy.clone();
        let minimum_level = Arc::new(Mutex::new((0, if other_writer { 0 } else { 2 })));
        let writer_minimum_level = minimum_level.clone();
        let policy_set = Arc::new(AtomicBool::new(false));
        let writer_policy_set = policy_set.clone();
        let is_writer = Arc::new(AtomicBool::new(owner.is_some()));
        let writer_is_writer = is_writer.clone();
        #[cfg(unix)]
        let connected = Arc::new(AtomicBool::new(
            other_writer && ipc::probe(&directory).is_ok(),
        ));
        #[cfg(not(unix))]
        let connected = Arc::new(AtomicBool::new(false));
        let writer_connected = connected.clone();
        let fallback = Arc::new(Mutex::new(VecDeque::new()));
        let writer_fallback = fallback.clone();
        let spawned = thread::Builder::new()
            .name("plugin-log-writer".into())
            .spawn(move || {
                run_writer(
                    &writer_directory,
                    &writer_disk,
                    &writer_fallback,
                    &writer_minimum_level,
                    WriterStatus {
                        dropped: &writer_dropped,
                        healthy: &writer_healthy,
                        policy_set: &writer_policy_set,
                        is_writer: &writer_is_writer,
                        connected: &writer_connected,
                    },
                    owner,
                    receiver,
                );
            });
        if spawned.is_err() {
            healthy.store(false, Ordering::Relaxed);
            is_writer.store(false, Ordering::Relaxed);
        }
        Ok(Self {
            sender,
            directory,
            disk,
            dropped,
            healthy,
            minimum_level,
            policy_set,
            is_writer,
            connected,
            fallback,
        })
    }

    pub fn submit(&self, mut record: StoredLog) -> io::Result<()> {
        record.normalize_reason();
        if !self.connected.load(Ordering::Relaxed)
            && !accepts(
                &record,
                self.minimum_level
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .1,
            )
        {
            return Ok(());
        }
        let mut encoded = serde_json::to_vec(&record)?;
        encoded.push(b'\n');
        if encoded.len() > MAX_RECORD_BYTES {
            self.dropped.fetch_add(1, Ordering::Relaxed);
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "log record exceeds size limit",
            ));
        }
        match self.sender.try_send(Command::Record(encoded)) {
            Ok(()) => Ok(()),
            Err(mpsc::TrySendError::Full(_)) => {
                self.dropped.fetch_add(1, Ordering::Relaxed);
                Err(io::ErrorKind::WouldBlock.into())
            }
            Err(mpsc::TrySendError::Disconnected(Command::Record(encoded))) => {
                self.healthy.store(false, Ordering::Relaxed);
                let mut fallback = self
                    .fallback
                    .lock()
                    .unwrap_or_else(|error| error.into_inner());
                if fallback.len() == QUEUE_RECORDS {
                    fallback.pop_front();
                    self.dropped.fetch_add(1, Ordering::Relaxed);
                }
                fallback.push_back(encoded);
                Ok(())
            }
            Err(mpsc::TrySendError::Disconnected(Command::Flush(_))) => unreachable!(),
        }
    }

    /// Wait briefly for already queued diagnostics to reach the writer.
    pub fn flush(&self) -> io::Result<()> {
        let (sender, receiver) = mpsc::sync_channel(1);
        self.sender
            .try_send(Command::Flush(sender))
            .map_err(|_| io::Error::from(io::ErrorKind::WouldBlock))?;
        match receiver.recv_timeout(Duration::from_secs(5)) {
            Ok(true) => Ok(()),
            Ok(false) => Err(io::Error::other("log flush did not reach disk")),
            Err(_) => Err(io::Error::from(io::ErrorKind::TimedOut)),
        }
    }

    /// Set the minimum ordinary diagnostic level, where 0 is trace and 6 is off.
    pub fn set_minimum_level(&self, revision: u64, level: u8) {
        self.policy_set.store(true, Ordering::Relaxed);
        let mut policy = self
            .minimum_level
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if revision >= policy.0 {
            *policy = (revision, level.min(6));
        }
    }

    /// Whether this process owns the persistent writer and its health counters.
    pub fn is_writer(&self) -> bool {
        self.is_writer.load(Ordering::Relaxed)
    }

    pub fn healthy(&self) -> bool {
        self.healthy.load(Ordering::Relaxed)
    }

    pub fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    pub fn logger(&self, owner: impl Into<String>) -> Logger {
        let owner = owner.into();
        let store = self.clone();
        let bound_owner = owner.clone();
        Logger::with_diagnostics(move |event| {
            let timestamp_ms = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis()
                .min(u64::MAX as u128) as u64;
            let (level, message, reason, outcome, audit_id, operation, action) = match event {
                Diagnostic::Warning(w) => (
                    "warn".to_owned(),
                    w.warning.clone(),
                    Some(w.reason.clone()),
                    Some(w.outcome.clone()),
                    w.audit_id,
                    Some(w.operation.clone()),
                    Some(format!("{:?}", w.action)),
                ),
                Diagnostic::Failure(f) => (
                    "error".to_owned(),
                    f.operation.clone(),
                    Some(f.reason.clone()),
                    Some(format!("{:?}", f.action)),
                    f.audit_id,
                    Some(f.operation.clone()),
                    Some(format!("{:?}", f.action)),
                ),
                Diagnostic::Log(record) => (
                    format!("{:?}", record.level).to_lowercase(),
                    record.message.clone(),
                    None,
                    None,
                    None,
                    None,
                    None,
                ),
            };
            store.submit(StoredLog {
                timestamp_ms,
                level,
                plugin: owner.clone(),
                message,
                reason,
                outcome,
                audit_id,
                operation,
                action,
            })
        })
        .with_owner(&bound_owner)
    }

    fn readers(&self) -> io::Result<LogReaders> {
        let _guard = self
            .disk
            .lock()
            .map_err(|_| io::Error::other("log storage lock poisoned"))?;
        let files = match segments(&self.directory) {
            Ok(files) => files,
            Err(_) if !self.healthy() => Vec::new(),
            Err(error) => return Err(error),
        };
        let mut readers = Vec::with_capacity(files.len());
        for (_, path) in files {
            // A separate process may rotate a segment during this snapshot.
            match File::open(path) {
                Ok(file) => {
                    let length = file.metadata()?.len();
                    readers.push((file, length));
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error),
            }
        }
        let fallback = self
            .fallback
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .iter()
            .cloned()
            .collect();
        Ok(LogReaders {
            segments: readers,
            fallback,
        })
    }

    /// Visit a stable snapshot of persisted records, oldest first.
    pub fn visit(&self, mut visitor: impl FnMut(StoredLog) -> io::Result<()>) -> io::Result<()> {
        let mut visitor = |mut record: StoredLog| {
            record.normalize_reason();
            visitor(record)
        };
        let LogReaders { segments, fallback } = self.readers()?;
        for (file, length) in segments {
            for line in BufReader::new(file.take(length)).lines() {
                let line = line?;
                if let Ok(record) = serde_json::from_str(&line) {
                    visitor(record)?;
                }
            }
        }
        for line in fallback {
            if let Ok(record) = serde_json::from_slice(&line) {
                visitor(record)?;
            }
        }
        Ok(())
    }

    /// Visit the newest records first, stopping when the visitor returns false.
    pub fn visit_reverse(
        &self,
        mut visitor: impl FnMut(StoredLog) -> io::Result<bool>,
    ) -> io::Result<()> {
        let mut visitor = |mut record: StoredLog| {
            record.normalize_reason();
            visitor(record)
        };
        let LogReaders { segments, fallback } = self.readers()?;
        for line in fallback.iter().rev() {
            if let Ok(record) = serde_json::from_slice(line)
                && !visitor(record)?
            {
                return Ok(());
            }
        }
        for (mut file, mut position) in segments.into_iter().rev() {
            let mut line = Vec::new();
            let mut oversized = false;
            let mut buffer = [0u8; 8192];
            while position > 0 {
                let count = position.min(buffer.len() as u64) as usize;
                position -= count as u64;
                file.seek(SeekFrom::Start(position))?;
                file.read_exact(&mut buffer[..count])?;
                for byte in buffer[..count].iter().rev() {
                    if *byte == b'\n' {
                        if !line.is_empty() && !oversized {
                            line.reverse();
                            if let Ok(record) = serde_json::from_slice(&line)
                                && !visitor(record)?
                            {
                                return Ok(());
                            }
                        }
                        line.clear();
                        oversized = false;
                    } else if line.len() < MAX_RECORD_BYTES {
                        line.push(*byte);
                    } else {
                        oversized = true;
                    }
                }
            }
            if !line.is_empty() && !oversized {
                line.reverse();
                if let Ok(record) = serde_json::from_slice(&line)
                    && !visitor(record)?
                {
                    return Ok(());
                }
            }
        }
        Ok(())
    }

    pub fn snapshot(&self) -> io::Result<Vec<StoredLog>> {
        let mut records = Vec::new();
        self.visit(|record| {
            records.push(record);
            Ok(())
        })?;
        Ok(records)
    }
}

fn accepts(record: &StoredLog, threshold: u8) -> bool {
    record.operation.is_some()
        || match record.level.as_str() {
            "trace" => 0,
            "debug" => 1,
            "info" => 2,
            "warn" => 3,
            "error" => 4,
            "fatal" => 5,
            _ => 0,
        } >= threshold
}

fn try_acquire(dir: &Path) -> io::Result<File> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(dir)?;
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let lock = options.open(dir.join(".writer.lock"))?;
    lock.try_lock().map_err(io::Error::from)?;
    Ok(lock)
}

fn segments(dir: &Path) -> io::Result<Vec<(u64, PathBuf)>> {
    let mut files = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let Some(number) = name
            .strip_prefix("log-")
            .and_then(|s| s.strip_suffix(".jsonl"))
            .and_then(|s| s.parse::<u64>().ok())
        else {
            continue;
        };
        if entry.file_type()?.is_file() {
            files.push((number, entry.path()));
        }
    }
    files.sort_by_key(|(number, _)| *number);
    Ok(files)
}

fn recover(dir: &Path) -> io::Result<()> {
    let mut files = segments(dir)?;
    if let Some((_, path)) = files.last() {
        let mut file = OpenOptions::new().read(true).write(true).open(path)?;
        let length = file.metadata()?.len();
        // A record is bounded, so at most one record needs inspection.
        let start = length.saturating_sub(MAX_RECORD_BYTES as u64);
        file.seek(SeekFrom::Start(start))?;
        let mut tail = Vec::new();
        file.read_to_end(&mut tail)?;
        if !tail.is_empty() && tail.last() != Some(&b'\n') {
            let end = tail
                .iter()
                .rposition(|b| *b == b'\n')
                .map(|p| start + p as u64 + 1)
                .unwrap_or(start);
            file.set_len(end)?;
            file.sync_data()?;
        }
    }
    let mut total = files.iter().try_fold(0u64, |n, (_, p)| {
        Ok::<_, io::Error>(n.saturating_add(fs::metadata(p)?.len()))
    })?;
    while total > TOTAL_BYTES && !files.is_empty() {
        let (_, path) = files.remove(0);
        total = total.saturating_sub(fs::metadata(&path)?.len());
        fs::remove_file(path)?;
    }
    Ok(())
}

fn append(dir: &Path, records: &[Vec<u8>]) -> io::Result<()> {
    let mut files = segments(dir)?;
    let mut total = files.iter().try_fold(0u64, |n, (_, p)| {
        Ok::<_, io::Error>(n.saturating_add(fs::metadata(p)?.len()))
    })?;
    let mut current = files
        .last()
        .map(|(id, path)| Ok::<_, io::Error>((*id, fs::metadata(path)?.len())))
        .transpose()?;
    let mut open: Option<File> = None;
    let mut directory_changed = false;
    for bytes in records {
        let rotate = current.is_none_or(|(_, size)| size + bytes.len() as u64 > SEGMENT_BYTES);
        if rotate {
            if let Some(file) = open.take() {
                file.sync_data()?;
            }
            let id = match current {
                Some((id, _)) => id
                    .checked_add(1)
                    .ok_or_else(|| io::Error::other("log segment sequence exhausted"))?,
                None => 0,
            };
            let path = dir.join(format!("log-{id:020}.jsonl"));
            let mut options = OpenOptions::new();
            options.create_new(true).append(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            open = Some(options.open(&path)?);
            files.push((id, path));
            current = Some((id, 0));
            directory_changed = true;
        }
        while total + bytes.len() as u64 > TOTAL_BYTES {
            if files.len() <= 1 {
                return Err(io::Error::other("log retention limit exceeded"));
            }
            let (_, path) = files.remove(0);
            total = total.saturating_sub(fs::metadata(&path)?.len());
            fs::remove_file(path)?;
            directory_changed = true;
        }
        if open.is_none() {
            let path = &files.last().expect("active segment exists").1;
            open = Some(OpenOptions::new().append(true).open(path)?);
        }
        open.as_mut()
            .expect("active file exists")
            .write_all(bytes)?;
        current.as_mut().expect("active segment exists").1 += bytes.len() as u64;
        total += bytes.len() as u64;
    }
    if let Some(file) = open {
        file.sync_data()?;
    }
    #[cfg(unix)]
    if directory_changed {
        File::open(dir)?.sync_all()?;
    }
    #[cfg(not(unix))]
    let _ = directory_changed;
    Ok(())
}

fn run_writer(
    dir: &Path,
    disk: &Mutex<()>,
    fallback: &Mutex<VecDeque<Vec<u8>>>,
    minimum_level: &Arc<Mutex<(u64, u8)>>,
    status: WriterStatus<'_>,
    mut owner: Option<File>,
    receiver: mpsc::Receiver<Command>,
) {
    let WriterStatus {
        dropped,
        healthy,
        policy_set,
        is_writer,
        connected,
    } = status;
    let mut tokens = 0u64;
    let mut last = Instant::now();
    let mut pending = Vec::new();
    let mut flushes = Vec::new();
    #[cfg(unix)]
    let mut ipc_owner: Option<(ipc::Owner, mpsc::Receiver<Command>)> = None;
    loop {
        #[cfg(unix)]
        if owner.is_some() && ipc_owner.is_none() {
            ipc_owner = ipc::Owner::bind(dir, dropped.clone(), minimum_level.clone()).ok();
        }
        let elapsed = last.elapsed();
        let timeout = Duration::from_secs(1).saturating_sub(elapsed);
        let command = receiver.recv_timeout(timeout);
        let mut disconnected = false;
        match command {
            Ok(Command::Record(bytes)) => {
                if pending.len() < QUEUE_RECORDS {
                    pending.push(bytes);
                } else {
                    dropped.fetch_add(1, Ordering::Relaxed);
                }
            }
            Ok(Command::Flush(reply)) => flushes.push(reply),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => disconnected = true,
        }
        if last.elapsed() < Duration::from_secs(1) && !disconnected {
            continue;
        }
        // Include forwarded records and their flush acknowledgements in
        // this tick. Draining before the wait could defer them a second tick.
        #[cfg(unix)]
        if let Some((_, remote)) = &ipc_owner {
            for command in remote.try_iter() {
                match command {
                    Command::Record(bytes) if pending.len() < QUEUE_RECORDS => pending.push(bytes),
                    Command::Record(_) => {
                        dropped.fetch_add(1, Ordering::Relaxed);
                    }
                    Command::Flush(reply) => flushes.push(reply),
                }
            }
        }
        #[cfg(unix)]
        if owner.is_none() {
            connected.store(ipc::probe(dir).is_ok(), Ordering::Relaxed);
        }
        #[cfg(unix)]
        if owner.is_none() && policy_set.load(Ordering::Relaxed) {
            let policy = *minimum_level
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            let _ = ipc::send_policy(dir, policy);
        }
        let now = Instant::now();
        let millis = now.duration_since(last).as_millis().min(u64::MAX as u128) as u64;
        tokens = tokens
            .saturating_add(millis.saturating_mul(BYTES_PER_SECOND) / 1000)
            .min(BURST_BYTES);
        last = now;
        let mut batch = Vec::new();
        let mut old = fallback.lock().unwrap_or_else(|error| error.into_inner());
        for record in pending.drain(..) {
            if old.len() == QUEUE_RECORDS {
                old.pop_front();
                dropped.fetch_add(1, Ordering::Relaxed);
            }
            old.push_back(record);
        }
        while let Some(record) = old.front() {
            if record.len() as u64 > tokens {
                break;
            }
            tokens -= record.len() as u64;
            batch.push(old.pop_front().expect("front exists"));
        }
        drop(old);
        if !batch.is_empty() {
            if owner.is_none() {
                owner = try_acquire(dir).ok();
                if owner.is_some() {
                    is_writer.store(true, Ordering::Relaxed);
                    connected.store(false, Ordering::Relaxed);
                    if !policy_set.load(Ordering::Relaxed) {
                        *minimum_level
                            .lock()
                            .unwrap_or_else(|error| error.into_inner()) = (0, 2);
                    }
                    healthy.store(recover(dir).is_ok(), Ordering::Relaxed);
                }
            }
            if owner.is_some() {
                let threshold = minimum_level
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .1;
                batch.retain(|encoded| {
                    serde_json::from_slice::<StoredLog>(encoded)
                        .is_ok_and(|record| accepts(&record, threshold))
                });
            }
            #[cfg(unix)]
            if owner.is_none() {
                if policy_set.load(Ordering::Relaxed) {
                    let policy = *minimum_level
                        .lock()
                        .unwrap_or_else(|error| error.into_inner());
                    let _ = ipc::send_policy(dir, policy);
                }
                // The owner applies the shared write budget. Only unsent records
                // return to this process's bounded fallback queue.
                batch.retain(|record| ipc::send(dir, record).is_err());
            }
            let result = if batch.is_empty() && owner.is_some() && !healthy.load(Ordering::Relaxed)
            {
                recover(dir)
            } else if batch.is_empty() {
                Ok(())
            } else if owner.is_none() {
                Err(io::Error::other("log writer is unavailable"))
            } else {
                disk.lock()
                    .map_err(|_| io::Error::other("log storage lock poisoned"))
                    .and_then(|_guard| {
                        if !healthy.load(Ordering::Relaxed) {
                            recover(dir)?;
                        }
                        append(dir, &batch)
                    })
            };
            healthy.store(result.is_ok(), Ordering::Relaxed);
            if result.is_err() {
                let mut old = fallback.lock().unwrap_or_else(|error| error.into_inner());
                for record in batch.into_iter().rev() {
                    old.push_front(record);
                }
                while old.len() > QUEUE_RECORDS {
                    old.pop_front();
                    dropped.fetch_add(1, Ordering::Relaxed);
                }
            }
        }
        let flushed = healthy.load(Ordering::Relaxed)
            && fallback
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .is_empty();
        #[cfg(unix)]
        let flushed = if owner.is_none() && !flushes.is_empty() {
            ipc::flush(dir).is_ok() && flushed
        } else {
            flushed
        };
        for reply in flushes.drain(..) {
            let _ = reply.try_send(flushed);
        }
        if disconnected {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Production drops are nonblocking. Before deleting a fixture, wait for
    // the last writer to finish its batch and retire its socket.
    fn close(store: LogStore) {
        let writer = Arc::downgrade(&store.disk);
        drop(store);
        let until = Instant::now() + Duration::from_secs(5);
        while writer.strong_count() != 0 {
            assert!(Instant::now() < until, "log writer did not retire");
            thread::sleep(Duration::from_millis(5));
        }
    }

    fn directory() -> PathBuf {
        // Parallel tests can observe the same wall-clock tick on macOS.
        let mut nonce = [0; 16];
        getrandom::fill(&mut nonce).unwrap();
        let path = std::env::temp_dir().join(format!(
            "vibeshine-logs-{}",
            data_encoding::HEXLOWER.encode(&nonce)
        ));
        fs::create_dir(&path).unwrap();
        path
    }

    #[cfg(unix)]
    #[test]
    fn independent_process_forwards_and_flushes_to_owner() {
        if let Some(path) = std::env::var_os("VIBESHINE_LOG_TEST_CHILD") {
            let store = LogStore::new(PathBuf::from(path)).unwrap();
            let logger = store.logger("child");
            logger.debug("child debug").unwrap();
            logger.info("child info").unwrap();
            logger
                .log_warning("child warning", "cause", "outcome")
                .unwrap();
            store.flush().unwrap();
            return;
        }
        let root = directory();
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        let dir = root.join("deep-path-".repeat(12));
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        let dir = root.clone();
        fs::create_dir_all(&dir).unwrap();
        let store = LogStore::new(&dir).unwrap();
        store.set_minimum_level(1, 1);
        for _ in 0..50 {
            if dir.join(".writer.sock").exists() {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        // A cross-target test runner also has to launch the child process.
        let exe = std::env::current_exe().unwrap();
        let mut child = if let Some(runner) = std::env::var_os("STREAMING_SDK_TEST_RUNNER") {
            let mut cmd = std::process::Command::new(runner);
            cmd.arg(exe);
            cmd
        } else {
            std::process::Command::new(exe)
        };
        let result = child
            .arg("--exact")
            .arg("logging::tests::independent_process_forwards_and_flushes_to_owner")
            .env("VIBESHINE_LOG_TEST_CHILD", &dir)
            .status()
            .unwrap();
        assert!(result.success());
        let records = store.snapshot().unwrap();
        assert!(records.iter().any(|event| event.message == "child debug"));
        assert!(records.iter().any(|event| event.message == "child info"));
        assert!(records.iter().any(|event| event.message == "child warning"));
        close(store);
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn connected_secondary_uses_live_owner_threshold() {
        let dir = directory();
        let owner = LogStore::new(&dir).unwrap();
        owner.set_minimum_level(1, 6);
        for _ in 0..100 {
            if dir.join(".writer.sock").exists() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let secondary = LogStore::new(&dir).unwrap();
        secondary.set_minimum_level(1, 6);
        assert!(secondary.connected.load(Ordering::Relaxed));
        owner.set_minimum_level(2, 1);
        secondary.logger("secondary").debug("live debug").unwrap();
        secondary.flush().unwrap();
        assert!(
            owner
                .snapshot()
                .unwrap()
                .iter()
                .any(|r| r.message == "live debug")
        );
        close(secondary);
        close(owner);
        fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn new_log_directory_is_private() {
        use std::os::unix::fs::PermissionsExt;
        let root = directory();
        let dir = root.join("logs");
        let writer_lock = try_acquire(&dir).unwrap();
        assert_eq!(fs::metadata(&dir).unwrap().permissions().mode() & 0o077, 0);
        drop(writer_lock);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn recovery_truncates_incomplete_record() {
        let dir = directory();
        let path = dir.join("log-00000000000000000000.jsonl");
        fs::write(&path, b"{\"valid\":true}\n{\"partial\"").unwrap();
        recover(&dir).unwrap();
        assert_eq!(fs::read(path).unwrap(), b"{\"valid\":true}\n");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn rotation_keeps_total_below_limit() {
        let dir = directory();
        for i in 0..10 {
            let path = dir.join(format!("log-{i:020}.jsonl"));
            File::create(path).unwrap().set_len(SEGMENT_BYTES).unwrap();
        }
        append(&dir, &[b"{}\n".to_vec()]).unwrap();
        let files = segments(&dir).unwrap();
        let total: u64 = files
            .iter()
            .map(|(_, p)| fs::metadata(p).unwrap().len())
            .sum();
        assert!(total <= TOTAL_BYTES);
        assert_eq!(files.first().unwrap().0, 1);
        assert_eq!(files.last().unwrap().0, 10);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn flush_persists_and_reopens_warning() {
        let dir = directory();
        let store = LogStore::new(&dir).unwrap();
        store
            .logger("test")
            .log_warning("Unavailable", "Timeout", "Fallback")
            .unwrap();
        store.flush().unwrap();
        close(store);
        let reopened = LogStore::new(&dir).unwrap();
        let records = reopened.snapshot().unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].reason.as_deref(), Some("Timeout"));
        assert_eq!(records[0].outcome.as_deref(), Some("Fallback"));
        close(reopened);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn flood_stays_within_write_budget() {
        let dir = directory();
        let store = LogStore::new(&dir).unwrap();
        let logger = store.logger("flood");
        for _ in 0..10_000 {
            let _ = logger.log_warning("Unavailable", "Timeout", "Fallback");
        }
        let _ = store.flush();
        let size: u64 = segments(&dir)
            .unwrap()
            .iter()
            .map(|(_, p)| fs::metadata(p).unwrap().len())
            .sum();
        assert!(size <= 8192, "wrote {size} bytes");
        assert!(store.dropped() > 0);
        drop(logger);
        close(store);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn unavailable_disk_respects_off_threshold_and_keeps_warnings() {
        let dir = directory();
        let path = dir.join("blocked");
        fs::write(&path, b"file").unwrap();
        let store = LogStore::new(&path).unwrap();
        store.set_minimum_level(1, 6);
        let logger = store.logger("test");
        logger.debug("ignored").unwrap();
        logger.info("ignored").unwrap();
        logger.log_warning("required", "cause", "outcome").unwrap();
        assert!(store.flush().is_err());
        let records = store.snapshot().unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].message, "required");
        drop(logger);
        close(store);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn unavailable_disk_retains_bounded_records_and_recovers() {
        let dir = directory();
        let path = dir.join("blocked");
        fs::write(&path, b"file").unwrap();
        let store = LogStore::new(&path).unwrap();
        store
            .logger("test")
            .log_warning("Unavailable", "Timeout", "Fallback")
            .unwrap();
        assert!(store.flush().is_err());
        assert!(!store.healthy());
        assert_eq!(store.snapshot().unwrap().len(), 1);
        fs::remove_file(&path).unwrap();
        store.flush().unwrap();
        assert!(store.healthy());
        assert_eq!(store.snapshot().unwrap().len(), 1);
        close(store);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn prolonged_outage_preserves_new_records_during_retries() {
        let dir = directory();
        let path = dir.join("blocked");
        fs::write(&path, b"file").unwrap();
        let store = LogStore::new(&path).unwrap();
        let logger = store.logger("test");
        for message in ["First", "Second", "Third"] {
            logger.log_warning(message, "Timeout", "Fallback").unwrap();
            assert!(store.flush().is_err());
        }
        let records = store.snapshot().unwrap();
        assert_eq!(
            records
                .iter()
                .map(|r| r.message.as_str())
                .collect::<Vec<_>>(),
            ["First", "Second", "Third"]
        );
        fs::remove_file(&path).unwrap();
        store.flush().unwrap();
        assert!(store.healthy());
        assert_eq!(store.snapshot().unwrap().len(), 3);
        drop(logger);
        close(store);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn failed_batch_retains_fifo_order_with_remaining_backlog() {
        let dir = directory();
        let path = dir.join("blocked");
        fs::write(&path, b"file").unwrap();
        let store = LogStore::new(&path).unwrap();
        for timestamp_ms in 1..=3 {
            store
                .submit(StoredLog {
                    timestamp_ms,
                    level: "info".into(),
                    plugin: "test".into(),
                    message: "x".repeat(1800),
                    reason: None,
                    outcome: None,
                    audit_id: None,
                    operation: None,
                    action: None,
                })
                .unwrap();
        }
        assert!(store.flush().is_err());
        assert_eq!(
            store
                .snapshot()
                .unwrap()
                .iter()
                .map(|record| record.timestamp_ms)
                .collect::<Vec<_>>(),
            [1, 2, 3]
        );
        close(store);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn writer_lock_excludes_other_owners_and_recovers_after_release() {
        let dir = directory();
        let first = try_acquire(&dir).unwrap();
        assert!(try_acquire(&dir).is_err());
        drop(first);
        assert!(try_acquire(&dir).is_ok());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn reverse_snapshot_stops_early_and_does_not_block_writes() {
        let dir = directory();
        let store = LogStore::new(&dir).unwrap();
        store
            .logger("test")
            .log_warning("First", "Cause", "Effect")
            .unwrap();
        store.flush().unwrap();
        let (started, ready) = mpsc::channel();
        let (resume, wait) = mpsc::channel();
        let reader = store.clone();
        let handle = thread::spawn(move || {
            reader
                .visit_reverse(|record| {
                    assert_eq!(record.message, "First");
                    started.send(()).unwrap();
                    wait.recv().unwrap();
                    Ok(false)
                })
                .unwrap();
        });
        ready.recv().unwrap();
        store
            .logger("test")
            .log_warning("Second", "Cause", "Effect")
            .unwrap();
        assert!(store.flush().is_ok());
        resume.send(()).unwrap();
        handle.join().unwrap();
        let mut seen = Vec::new();
        store
            .visit_reverse(|record| {
                seen.push(record.message);
                Ok(false)
            })
            .unwrap();
        assert_eq!(seen, ["Second"]);
        close(store);
        fs::remove_dir_all(dir).unwrap();
    }
}
