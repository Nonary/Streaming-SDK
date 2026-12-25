//! Optional bounded observer. Only the writer thread touches capture files; its
//! queue, disk or export failures cannot determine the stream outcome.
pub mod feed;
use crate::control::Result;
use std::{
    collections::VecDeque,
    fs::{self, File},
    io::{self, BufWriter, Read, Write},
    path::{Path, PathBuf},
    sync::mpsc::{self, SyncSender},
    time::Duration,
};
use tempfile::{Builder, NamedTempFile};

const LIMIT: u64 = 64 * 1024 * 1024;
#[derive(Default, Debug, Clone, Copy)]
#[repr(C)]
pub struct Sample {
    pub decoded_us: u64,
    pub target_us: u64,
    pub submitted_us: u64,
    pub immediate: u32,
    pub adaptive_eligible: u32,
    pub receive_us: u64,
    pub reassembled_us: u64,
    pub decode_submit_us: u64,
    pub epoch: u32,
    pub lost_packets: u32,
    pub fixed_mode: u32,
    pub period_us: u32,
    pub present_id: u64,
    pub prepared_us: u64,
    pub planned_refresh_us: u64,
    pub display_us: u64,
    pub observed_us: u64,
    pub interpolated: u32,
    pub repair_rtp: u32,
    pub repair_period_us: u32,
}
// M7_SYNC_* in presentation_timing.h. Keep the feed and CSV labels identical.
pub fn fixed_mode(mode: u32) -> Option<&'static str> {
    match mode {
        1 => Some("dxgi_vsync"),
        2 => Some("qualifying"),
        3 => Some("ullm"),
        4 => Some("composition_control"),
        _ => None,
    }
}
struct Record {
    id: u64,
    sequence: u32,
    rtp: u32,
    status: i32,
    sample: Sample,
}
pub struct Trace {
    #[cfg(linux_pyrowave)]
    pub(crate) directory: PathBuf,
    pending: VecDeque<Record>,
    queue: Option<SyncSender<Record>>,
    done: mpsc::Receiver<()>,
    lost: u64,
}
impl Trace {
    pub fn start(root: &Path, description: String) -> Result<Self> {
        fs::create_dir_all(root)?;
        let dir = Builder::new().prefix("session-").tempdir_in(root)?;
        #[cfg(linux_pyrowave)]
        let directory = dir.path().to_owned();
        let mut log = File::create(dir.path().join("session.txt"))?;
        writeln!(
            log,
            "{} presentation diagnostics\n{description}\nTimes are monotonic microseconds. display_us is a matched OS flip for Composition or a projected refresh for dxgi_vsync. Zero means unavailable. No optical timing.", crate::application().name
        )?;
        let mut csv = BufWriter::new(File::create(dir.path().join("frames.csv"))?);
        let (queue, rx) = mpsc::sync_channel::<Record>(256);
        let (finished, done) = mpsc::channel();
        std::thread::Builder::new().name("trace-writer".into()).spawn(move || {
            let write=||->Result<()> {
                // Append fields so tools reading the original named columns still work.
                let header = "frame,sequence,rtp,decoded_us,target_us,submitted_us,immediate,adaptive_eligible,result,epoch,receive_us,reassembled_us,decode_submit_us,lost_packets,fixed_mode,period_us,present_id,prepared_us,planned_refresh_us,display_us,observed_us,interpolated,repair_rtp,repair_period_us\n";
                csv.write_all(header.as_bytes())?;
                let mut bytes = header.len() as u64;
                let (mut rows, mut written) = (0u64, 0u64);
                let mut row = Vec::with_capacity(256);
                let mut full = false;
                for Record{id,sequence,rtp,status,sample:s} in rx {
                    rows += 1;
                    if full { continue; }
                    row.clear();
                    writeln!(row,"{id},{sequence},{rtp},{},{},{},{},{},{status},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{}",
                        s.decoded_us,s.target_us,s.submitted_us,s.immediate,s.adaptive_eligible,
                        s.epoch,s.receive_us,s.reassembled_us,s.decode_submit_us,s.lost_packets,
                        fixed_mode(s.fixed_mode).unwrap_or(""),s.period_us,s.present_id,s.prepared_us,
                        s.planned_refresh_us,s.display_us,s.observed_us,s.interpolated,s.repair_rtp,s.repair_period_us)?;
                    if cfg!(target_os = "linux") || bytes + row.len() as u64 <= LIMIT {
                        csv.write_all(&row)?;
                        bytes += row.len() as u64;
                        written += 1;
                    } else {
                        full = true;
                    }
                }
                csv.flush()?;
                writeln!(log,"Recorded {written} of {rows} presentation reports received by the writer ({bytes} bytes).")?;
                log.flush()?;
                File::create(dir.path().join("closed"))?;let _=dir.keep();Ok(())
            };
            if let Err(e)=write(){eprintln!("[diagnostics] recording failed: {e}; streaming is unaffected")}
            let _=finished.send(());
        })?;
        Ok(Self {
            #[cfg(linux_pyrowave)]
            directory,
            pending: VecDeque::with_capacity(64),
            queue: Some(queue),
            done,
            lost: 0,
        })
    }
    pub fn observe(&mut self, id: u64, meta: [u32; 4], status: i32, sample: Sample) {
        // Same bound as the presenter's ID ring. Preserve CSV order even
        // when a skipped frame follows a still-pending submission.
        if self.pending.len() == 64 {
            self.emit_front();
        }
        self.pending.push_back(Record { id, sequence: meta[0], rtp: meta[1], status, sample });
    }
    pub fn resolve(&mut self, mut lookup: impl FnMut(u64, &mut Sample) -> bool) {
        while let Some(r) = self.pending.front_mut() {
            // Timed VRR uses the same present IDs as fixed Composition.
            // The renderer immediately retires IDs it cannot correlate.
            if r.status == 0 && r.sample.present_id != 0
                && !lookup(r.id, &mut r.sample)
            {
                break;
            }
            self.emit_front();
        }
    }
    fn emit_front(&mut self) {
        let record = self.pending.pop_front().unwrap();
        if self.queue.as_ref().is_some_and(|q| q.try_send(record).is_err()) {
            self.lost += 1;
        }
    }
}
impl Drop for Trace {
    fn drop(&mut self) {
        // Never block teardown waiting for a final display confirmation.
        self.resolve(|_, _| true);
        drop(self.queue.take());
        if self.done.recv_timeout(Duration::from_millis(250)).is_err() {
            eprintln!("[diagnostics] writer has not finished; viewer teardown continues");
        }
        if self.lost > 0 {
            eprintln!("[diagnostics] {} reports not recorded", self.lost);
        }
    }
}

pub fn export(root: &Path) -> Result<PathBuf> {
    let latest=fs::read_dir(root)?.filter_map(|e|{
        let entry=e.ok()?; if !entry.file_type().ok()?.is_dir() || !entry.file_name().to_string_lossy().starts_with("session-"){return None}
        let path=entry.path();let closed=fs::symlink_metadata(path.join("closed")).ok()?;closed.is_file().then(||(closed.modified().ok(),path))
    }).max().ok_or("no completed presentation recording; enable tracing, reconnect, then disconnect before exporting")?.1;
    let mut tmp = NamedTempFile::new_in(root)?;
    {
        let mut archive = zip::ZipWriter::new(tmp.as_file_mut());
        for name in ["session.txt", "frames.csv", "fsr.log.gz"] {
            let path = latest.join(name);
            let meta = match fs::symlink_metadata(&path) {
                Err(e) if name == "fsr.log.gz" && e.kind() == io::ErrorKind::NotFound => continue,
                other => other?,
            };
            let limit = if cfg!(target_os = "linux") && name != "session.txt" {
                meta.len()
            } else { LIMIT };
            if !meta.is_file() || meta.len() > limit {
                return Err("invalid recording file".into());
            }
            let file = File::open(path)?;
            archive.start_file(
                name,
                zip::write::SimpleFileOptions::default()
                    .compression_method(zip::CompressionMethod::Stored)
                    .large_file(meta.len() >= u32::MAX as u64),
            )?;
            if io::copy(&mut file.take(limit.saturating_add(1)), &mut archive)? != meta.len() {
                return Err("recording changed during export".into());
            }
        }
        archive.finish()?;
    }
    let path = latest.with_extension("zip");
    tmp.persist(&path)?;
    Ok(path)
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn timed_vrr_waits_for_matching_flip_without_a_fixed_mode() {
        let dir = tempfile::tempdir().unwrap();
        let mut t = Trace::start(dir.path(), "VRR".into()).unwrap();
        let sample = Sample {
            adaptive_eligible: 1, present_id: 85, submitted_us: 110000,
            target_us: 116000, repair_period_us: 11905, ..Default::default()
        };
        t.observe(80, [0; 4], 0, sample);
        t.resolve(|_, _| false);
        assert_eq!(t.pending.len(), 1);
        t.resolve(|id, s| {
            assert_eq!((id, s.present_id), (80, 85));
            s.display_us = 116002;
            s.observed_us = 117000;
            true
        });
        assert!(t.pending.is_empty());
        drop(t);
        let mut a = zip::ZipArchive::new(File::open(export(dir.path()).unwrap()).unwrap()).unwrap();
        let mut text = String::new();
        a.by_name("frames.csv").unwrap().read_to_string(&mut text).unwrap();
        assert!(text.lines().nth(1).unwrap().ends_with(",,0,85,0,0,116002,117000,0,0,11905"));
    }
    #[test]
    fn delayed_feedback_keeps_frame_order_and_unmatched_rows() {
        let dir = tempfile::tempdir().unwrap();
        let mut t = Trace::start(dir.path(), "fixed test".into()).unwrap();
        let s = Sample {
            fixed_mode: 3, period_us: 8333, present_id: 43, epoch: 1,
            decoded_us: 99000, prepared_us: 100000, submitted_us: 100100,
            planned_refresh_us: 105000, ..Default::default()
        };
        t.observe(10, [0; 4], 0, s);
        t.observe(11, [0; 4], 1, Sample { fixed_mode: 3, ..Default::default() });
        t.resolve(|_, _| false);
        assert_eq!(t.pending.len(), 2);
        t.observe(12, [0; 4], 0, Sample { present_id: 44, ..s });
        t.resolve(|id, sample| {
            if id == 12 { return false; }
            assert_eq!((id, sample.present_id), (10, 43));
            sample.display_us = 105002;
            sample.observed_us = 105180;
            true
        });
        assert_eq!(t.pending.len(), 1);
        drop(t);
        let mut a = zip::ZipArchive::new(File::open(export(dir.path()).unwrap()).unwrap()).unwrap();
        let mut text = String::new();
        a.by_name("frames.csv").unwrap().read_to_string(&mut text).unwrap();
        let rows = text.lines().skip(1).collect::<Vec<_>>();
        assert_eq!(rows.len(), 3);
        assert!(rows[0].starts_with("10,") && rows[0].ends_with("ullm,8333,43,100000,105000,105002,105180,0,0,0"));
        assert!(rows[1].starts_with("11,") && rows[1].ends_with("ullm,0,0,0,0,0,0,0,0,0"));
        assert!(rows[2].starts_with("12,") && rows[2].ends_with("ullm,8333,44,100000,105000,0,0,0,0,0"));
    }
    #[test]
    fn export_only_closed_two_files_and_verify_content() {
        let dir = tempfile::tempdir().unwrap();
        assert!(export(dir.path()).is_err());
        let mut t = Trace::start(dir.path(), "test session".into()).unwrap();
        assert!(export(dir.path()).is_err());
        t.observe(
            5,
            [7, 90000, 1, 0],
            0,
            Sample {
                decoded_us: 110,
                submitted_us: 123,
                epoch: 2,
                receive_us: 60,
                reassembled_us: 80,
                decode_submit_us: 90,
                lost_packets: 3,
                interpolated: 1,
                repair_rtp: 90225,
                repair_period_us: 16667,
                ..Default::default()
            },
        );
        drop(t);
        let z = export(dir.path()).unwrap();
        let mut a = zip::ZipArchive::new(File::open(z).unwrap()).unwrap();
        assert_eq!(a.len(), 2);
        let mut text = String::new();
        a.by_name("frames.csv")
            .unwrap()
            .read_to_string(&mut text)
            .unwrap();
        assert!(text.lines().next().unwrap().ends_with("lost_packets,fixed_mode,period_us,present_id,prepared_us,planned_refresh_us,display_us,observed_us,interpolated,repair_rtp,repair_period_us"));
        assert_eq!(text.lines().nth(1), Some("5,7,90000,110,0,123,0,0,0,2,60,80,90,3,,0,0,0,0,0,0,1,90225,16667"));
        assert!(a.by_name("session.txt").is_ok());
    }
}
