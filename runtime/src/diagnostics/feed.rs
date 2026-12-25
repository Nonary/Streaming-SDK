use tsuki_sdk::timing_feed::TimingSnapshot;
use std::{
    fs::File,
    io::{self, Write},
    path::Path,
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

/// A slow consumer loses snapshots, never frames. Files are local opt-in
/// captures, never reused; stop writing at 64 MiB even in a long session.
pub struct Feed {
    tx: Option<mpsc::SyncSender<TimingSnapshot>>,
    done: mpsc::Receiver<()>,
    next: Instant,
}
impl Feed {
    pub fn open(path: &Path) -> io::Result<Self> {
        let mut file = File::create_new(path)?;
        let (tx, rx) = mpsc::sync_channel::<TimingSnapshot>(4);
        let (finished, done) = mpsc::channel();
        thread::Builder::new()
            .name("timing-feed".into())
            .spawn(move || {
                let write = || -> io::Result<()> {
                    let mut bytes = 0;
                    for snapshot in rx {
                        let mut line = serde_json::to_vec(&snapshot)?;
                        line.push(b'\n');
                        bytes += line.len();
                        if bytes > 64 * 1024 * 1024 {
                            eprintln!("[timing-feed] capture size limit reached");
                            break;
                        }
                        file.write_all(&line)?;
                    }
                    file.flush()
                };
                if let Err(e) = write() {
                    eprintln!("[timing-feed] recording stopped: {e}");
                }
                let _ = finished.send(());
            })?;
        Ok(Self {
            tx: Some(tx),
            done,
            next: Instant::now(),
        })
    }
    pub fn poll(&mut self, snapshot: impl FnOnce() -> Option<TimingSnapshot>) {
        let now = Instant::now();
        if self.tx.is_none() || now < self.next {
            return;
        }
        // Retry after handoff if the presentation worker owns the observations.
        let Some(s) = snapshot() else { return };
        self.next = now + Duration::from_millis(250);
        if matches!(
            self.tx.as_ref().unwrap().try_send(s),
            Err(mpsc::TrySendError::Disconnected(_))
        ) {
            self.tx = None;
        }
    }
}
impl Drop for Feed {
    fn drop(&mut self) {
        self.tx.take();
        let _ = self.done.recv_timeout(Duration::from_millis(250));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn local_feed_is_create_only_rate_limited_and_parsable() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("timing.jsonl");
        let mut feed = Feed::open(&path).unwrap();
        assert!(Feed::open(&path).is_err());
        feed.poll(|| {
            Some(TimingSnapshot {
                contract: tsuki_sdk::timing_feed::CONTRACT.into(),
                observed_us: 1,
                epoch: 2, fixed_one_pending_active: None, fixed_refresh: None,
                presenter: "dxgi-standard".into(),
                stream_fps: 60,
                output_mode_hz: 120,
                buffer_busy_skips: 0,
                flip_age_us: None,
                cpu_submit_interval: None,
                cpu_prepare: None,
                independent_flip_interval: None,
                flip_minus_target: None,
                vrr_policy: None, capture_latency: None, stream_stats: None, graph_frames: vec![],
            })
        });
        feed.poll(|| panic!("producer exceeded refresh cap"));
        drop(feed);
        let text = std::fs::read_to_string(path).unwrap();
        assert_eq!(text.lines().count(), 1);
        let decoded: TimingSnapshot = serde_json::from_str(&text).unwrap();
        assert_eq!(decoded.contract, tsuki_sdk::timing_feed::CONTRACT);
        assert!(decoded.independent_flip_interval.is_none());
    }
}
