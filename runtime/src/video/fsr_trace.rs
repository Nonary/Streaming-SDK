//! Full-session timing capture. Only the writer thread touches the gzip stream.
use std::{
    ffi::{c_int, c_void},
    fs::{File, OpenOptions},
    io,
    os::unix::{fs::OpenOptionsExt, io::IntoRawFd},
    sync::{
        RwLock,
        atomic::{AtomicU64, Ordering::Relaxed},
        mpsc::{self, SyncSender},
    },
    thread,
    time::{Duration, Instant},
};

static SENDER: RwLock<Option<SyncSender<Vec<u8>>>> = RwLock::new(None);
static LOST: AtomicU64 = AtomicU64::new(0);

// Record the host header before a complete picture can be evicted. Its
// processing field is in tenths of a millisecond, independent of RTT.
pub(crate) fn trace_ingress(sequence: u32, rtp: u32, processing: u16, bytes: usize) {
    enqueue(|| {
        let host_us = u32::from(processing) * 100;
        format!("[fsr-v1] ingress={sequence} rtp={rtp} host_processing_us={host_us} bytes={bytes}\n")
            .into_bytes()
    });
}

pub(super) fn record(bytes: &[u8]) {
    enqueue(|| bytes.to_vec());
}

fn enqueue(line: impl FnOnce() -> Vec<u8>) {
    if let Ok(guard) = SENDER.try_read() {
        let Some(sender) = guard.as_ref() else { return };
        let bytes = line();
        if !bytes.is_empty() && sender.try_send(bytes).is_ok() {
            return;
        }
    }
    LOST.fetch_add(1, Relaxed);
}

// SAFETY: the native shim supplies a stack buffer valid through this call.
// record copies the bytes before returning to the caller.
#[unsafe(no_mangle)]
unsafe extern "C" fn m7_fsr_line(data: *const u8, len: usize) {
    record(unsafe { std::slice::from_raw_parts(data, len) });
}

#[link(name = "z")]
unsafe extern "C" {
    fn gzdopen(fd: c_int, mode: *const libc::c_char) -> *mut c_void;
    fn gzwrite(stream: *mut c_void, data: *const u8, size: u32) -> c_int;
    fn gzflush(stream: *mut c_void, flush: c_int) -> c_int;
    fn gzclose(stream: *mut c_void) -> c_int;
}

fn write_session(file: File, rx: mpsc::Receiver<Vec<u8>>) -> io::Result<()> {
    let fd = file.into_raw_fd();
    // zlib owns the private descriptor only after a successful open.
    let stream = unsafe { gzdopen(fd, c"wb1".as_ptr()) };
    if stream.is_null() {
        unsafe { libc::close(fd) };
        return Err(io::Error::other("gzip initialization failed"));
    }
    let mut flush = Instant::now();
    let mut count = 0u64;
    let mut failed = false;
    loop {
        let next = rx.recv_timeout(Duration::from_secs(1));
        let end = matches!(next, Err(mpsc::RecvTimeoutError::Disconnected));
        let bytes = match next {
            Ok(line) => line,
            Err(_) if end => format!(
                "[fsr-v1] session=end records={count} lost={}\n",
                LOST.load(Relaxed)
            )
            .into_bytes(),
            Err(_) => Vec::new(),
        };
        if !bytes.is_empty() {
            let written = unsafe { gzwrite(stream, bytes.as_ptr(), bytes.len() as u32) };
            if written != bytes.len() as i32 {
                failed = true;
                break;
            }
            count += 1;
        }
        if end {
            break;
        }
        if flush.elapsed() >= Duration::from_secs(1) {
            if unsafe { gzflush(stream, 2) } != 0 {
                // Z_SYNC_FLUSH
                failed = true;
                break;
            }
            flush = Instant::now();
        }
    }
    if unsafe { gzclose(stream) } != 0 || failed {
        Err(io::Error::other(
            "incomplete trace, gzip write or close failed",
        ))
    } else {
        Ok(())
    }
}

pub(super) struct Session(Option<thread::JoinHandle<()>>);

impl Session {
    pub(super) fn open(dir: &std::path::Path) -> crate::control::Result<Self> {
        let mut guard = SENDER.write().map_err(|_| "trace lock poisoned")?;
        if guard.is_some() {
            return Err("another trace is active".into());
        }
        let path = dir.join("fsr.log.gz");
        let file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&path)?;
        // Bound pending memory only. Never wait for disk or truncate by frame count.
        let (tx, rx) = mpsc::sync_channel(16384);
        LOST.store(0, Relaxed);
        let worker = thread::Builder::new()
            .name("fsr-trace".into())
            .spawn(move || {
                if let Err(e) = write_session(file, rx) {
                    eprintln!("[fsr] {e}");
                }
            })?;
        *guard = Some(tx);
        eprintln!("[fsr] full-session trace {}", path.display());
        Ok(Self(Some(worker)))
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        SENDER.write().unwrap().take();
        if self.0.take().unwrap().join().is_err() {
            eprintln!("[fsr] trace writer stopped unexpectedly");
        }
        eprintln!("[fsr] trace records lost={}", LOST.load(Relaxed));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_exceeds_launcher_limit_and_closes_cleanly() {
        let path = std::env::temp_dir().join(format!("m7-full-trace-{}.gz", std::process::id()));
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
            .unwrap();
        let (tx, rx) = mpsc::sync_channel(128);
        let writer = thread::spawn(move || write_session(file, rx));
        let line = vec![b'x'; 512];
        for _ in 0..20_000 {
            tx.send(line.clone()).unwrap();
        }
        drop(tx);
        writer.join().unwrap().unwrap();
        let output = std::process::Command::new("gzip")
            .arg("-dc")
            .arg(&path)
            .output()
            .unwrap();
        std::fs::remove_file(path).unwrap();
        assert!(output.status.success());
        assert!(
            output.stdout[10_240_000..].starts_with(b"[fsr-v1] session=end records=20000 lost=")
        );
    }
}

#[cfg(test)]
#[test]
#[ignore = "writes and verifies 30 minutes of diagnostic data at accelerated speed"]
fn thirty_minute_diagnostics_export() {
    use std::io::Read;
    let root = tempfile::tempdir().unwrap();
    let mut trace =
        crate::diagnostics::Trace::start(root.path(), "30 minute stress".into()).unwrap();
    let session = Session::open(&trace.directory).unwrap();
    const N: u64 = 30 * 60 * 120;
    record(b"[fsr-v1] session=begin fps=120 tolerance=500 units=us\n");
    let start = Instant::now();
    for id in 1..=N {
        let us = id * 1_000_000 / 120;
        let sample = crate::diagnostics::Sample {
            receive_us: us,
            reassembled_us: us + 500,
            decode_submit_us: us + 600,
            decoded_us: us + 700,
            prepared_us: us + 1000,
            submitted_us: us + 7000,
            target_us: us + 8500,
            present_id: id,
            ..Default::default()
        };
        trace.observe(id, [id as u32, id as u32 * 750, 1, 0], 0, sample);
        trace.resolve(|_, _| true);
        for key in [
            "packet", "kind", "prepared", "vk_enter", "gpu_end", "callback", "result",
        ] {
            record(format!("[fsr-v1] id={id} {key}={us} receive={} assembled={} decode_call={} drawn={} target={} submit={}\n",
                us, us+500, us+600, us+1000, us+8500, us+7000).as_bytes());
        }
        if id % 60 == 0 {
            thread::sleep(Duration::from_millis(5));
        }
    }
    drop(session);
    let path = trace.directory.clone();
    drop(trace);
    let zip = crate::diagnostics::export(root.path()).unwrap();
    let mut archive = zip::ZipArchive::new(File::open(&zip).unwrap()).unwrap();
    assert_eq!(archive.len(), 3);
    let mut csv = String::new();
    archive
        .by_name("frames.csv")
        .unwrap()
        .read_to_string(&mut csv)
        .unwrap();
    assert_eq!(csv.lines().count(), N as usize + 1);
    let mut packed = archive.by_name("fsr.log.gz").unwrap();
    let copy = root.path().join("copy.gz");
    io::copy(&mut packed, &mut File::create(&copy).unwrap()).unwrap();
    assert_eq!(
        std::fs::metadata(path.join("fsr.log.gz")).unwrap().len(),
        packed.size()
    );
    let raw = std::process::Command::new("gzip")
        .arg("-dc")
        .arg(copy)
        .output()
        .unwrap();
    assert!(raw.status.success());
    let expected = format!("[fsr-v1] session=end records={} lost=0\n", N * 7 + 1);
    assert!(raw.stdout.ends_with(expected.as_bytes()));
    eprintln!(
        "frames={N} raw={} compressed={} zip={} elapsed={:?}",
        raw.stdout.len(),
        packed.size(),
        std::fs::metadata(zip).unwrap().len(),
        start.elapsed()
    );
}
