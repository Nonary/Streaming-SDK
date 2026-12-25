//! Local hardware diagnostic, not a clock in the live pipeline. Source time
//! advances independently of delivery jitter, decoder service or GPU feedback.
use super::*;
use std::sync::Mutex;

const CLIP: &[u8] = include_bytes!("../../assets/sweep-720p.h264au");
const RATES: [u32; 9] = [119, 116, 100, 90, 70, 90, 100, 116, 119];
const LEG_US: u64 = 6_000_000;

#[derive(Default)]
struct Leg {
    decoded: u64,
    observed: u64,
    intervals: Vec<u64>,
    min_buffer: Option<u64>,
    max_buffer: u64,
}

pub(super) fn run(playback: &mut Playback<'_>, signal: &AtomicBool) -> Result<()> {
    let queue = Mutex::new(Queue::default());
    let done = AtomicBool::new(false);
    let stop = AtomicBool::new(false);
    let mut legs = RATES.map(|_| Leg::default());
    let mut last_graph_frame = 0;
    // Index by the viewer frame ID (decoded count), not the current sample:
    // OS feedback often completes after the producer enters its next leg.
    let mut frame_legs = vec![0usize];
    thread::scope(|scope| -> Result<()> {
        let producer = scope.spawn(|| -> Result<()> {
            let start = Instant::now();
            let (mut slot, mut seq, mut input) = (0u64, 0u32, CLIP);
            let result = (|| -> Result<()> {
                while let Some(&nominal) = RATES.get((slot / LEG_US) as usize) {
                    if stop.load(Ordering::Acquire) {
                        break;
                    }
                    // Each leg floats around its nominal rate. Arrival jitter
                    // never changes the RTP clock. Delayed frames remain ordered
                    // and catch up in bursts, as a depacketizer releasing a stall.
                    let phase = slot % LEG_US;
                    let fps = nominal as f64 + 0.85 * (phase as f64 / 500_000.).sin();
                    let delay = if phase < 1_000_000 || phase >= 5_000_000 {
                        0
                    } else if seq % 109 == 0 {
                        24_000
                    } else if seq % 11 < 3 {
                        4900 + u64::from(seq % 7) * 280
                    } else {
                        u64::from(seq.wrapping_mul(2654435761) % 1800)
                    };
                    thread::sleep(
                        Duration::from_micros(slot + delay).saturating_sub(start.elapsed()),
                    );
                    if input.is_empty() {
                        input = CLIP;
                    }
                    let mut u = read_fixture_unit(&mut input, seq)?.ok_or("empty sweep fixture")?;
                    u.rtp = (slot * 9 / 100) as u32;
                    u.source_us = slot;
                    let mut q = queue.lock().unwrap();
                    if q.accepts(u.data.len(), u.idr) {
                        q.push(u);
                    }
                    slot += (1_000_000. / fps).round() as u64;
                    seq += 1;
                }
                Ok(())
            })();
            done.store(true, Ordering::Release);
            result
        });
        let result = (|| -> Result<()> {
            loop {
                if playback.quit_requested(signal) {
                    return Err("sweep interrupted".into());
                }
                playback.service_handoff()?;
                let (next, finished) = {
                    let mut q = queue.lock().unwrap();
                    (q.pop(), done.load(Ordering::Acquire))
                };
                let Some((generation, u)) = next else {
                    if finished {
                        break;
                    }
                    thread::sleep(Duration::from_micros(500));
                    continue;
                };
                let index = (u.source_us / LEG_US) as usize;
                let leg = &mut legs[index];
                let before = playback.stats.decoded;
                if playback.process(generation, u)? == DecodeProgress::NeedIdr {
                    queue.lock().unwrap().break_chain();
                }
                frame_legs.resize(playback.stats.decoded as usize + 1, index);
                leg.decoded += playback.stats.decoded - before;
                if leg.decoded % 20 != 0 {
                    continue;
                }
                let s = playback
                    .renderer
                    .timing_snapshot()
                    .ok_or("sweep requires Windows presentation feedback")?;
                if s.presenter != "composition-timed" {
                    return Err(
                        format!("sweep requires composition-timed, got {}", s.presenter).into(),
                    );
                }
                let p = s.vrr_policy.ok_or("sweep has no VRR decision")?;
                if p.applied_us > p.cap_us {
                    return Err("applied budget exceeded the controller cap".into());
                }
                leg.min_buffer = Some(p.applied_us.min(leg.min_buffer.unwrap_or(u64::MAX)));
                leg.max_buffer = leg.max_buffer.max(p.applied_us);
                // Leave the newest few pictures pending so OS feedback can land.
                for f in s
                    .graph_frames
                    .iter()
                    .take(s.graph_frames.len().saturating_sub(5))
                {
                    if f.frame <= last_graph_frame {
                        continue;
                    }
                    last_graph_frame = f.frame;
                    let leg = &mut legs[frame_legs[f.frame as usize]];
                    leg.observed += u64::from(f.valid & 3 == 3);
                    if f.display_kind == 1 && f.display_interval_us > 0 {
                        leg.intervals.push(f.display_interval_us);
                    }
                }
            }
            Ok(())
        })();
        stop.store(true, Ordering::Release);
        producer.join().map_err(|_| "sweep producer stopped")??;
        result
    })?;
    playback.report();
    let mut passed = true;
    for (fps, leg) in RATES.into_iter().zip(&mut legs) {
        leg.intervals.sort_unstable();
        let n = leg.intervals.len();
        let med = leg.intervals.get(n / 2).copied().unwrap_or(0);
        let p95 = leg
            .intervals
            .get(n.saturating_sub(1) * 95 / 100)
            .copied()
            .unwrap_or(0);
        println!(
            "[sweep] {fps} FPS: decoded {}, timed inputs {}, matched intervals {n}, flip median/p95 {med}/{p95} us, applied {}..{} us",
            leg.decoded,
            leg.observed,
            leg.min_buffer.unwrap_or(0),
            leg.max_buffer
        );
        let period = 1_000_000 / u64::from(fps);
        passed &= leg.decoded > u64::from(fps) * 5
            && leg.observed > 40
            && n > 40
            && med.abs_diff(period) < period / 4;
    }
    if !passed {
        return Err(
            "rate sweep failed: insufficient throughput, timed inputs or matched display cadence"
                .into(),
        );
    }
    println!(
        "[sweep] all nine legs passed; ingress queue discarded {} units",
        queue.into_inner().unwrap().dropped
    );
    Ok(())
}
