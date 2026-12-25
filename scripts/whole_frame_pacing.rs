// Rust owns each tracker on the single replay thread. The C shim copies
// fixed-size numeric inputs and never stores pointers into Rust.
use std::{
    ffi::c_void,
    io::{self, BufRead},
    ptr::NonNull,
};

type Tracker = *mut c_void;
unsafe extern "C" {
    fn replay_open(config: *const [i32; 9], simulate: i32, baseline: i32) -> Tracker;
    fn ml_feedback_core_slots(t: Tracker) -> i32;
    fn ml_feedback_preview(t: Tracker, motion: u64) -> u64;
    fn ml_feedback_swap_release(t: Tracker, handoff: u64, target: u64) -> u64;
    fn replay_close(t: Tracker);
    fn replay_reset(t: Tracker);
    fn replay_horizon(t: Tracker, now: u64) -> u64;
    fn replay_display(t: Tracker, id: u64, flip: u64, observed: u64);
    fn replay_feedback(t: Tracker, flip: u64, target: u64, refresh: u32);
    fn replay_motion(t: Tracker, flip: u64, swap_target: u64, out: *mut [u64; 6]);
    fn replay_plan(t: Tracker, v: *const [u64; 11]) -> u64;
    fn replay_commit(t: Tracker, id: u64, submit: u64, target: u64, ready: u64);
    fn replay_motion_misses(t: Tracker, duration: *mut u64) -> u64;
    fn replay_score(t: Tracker, now: u64, out: *mut [u64; 3]);
    fn ml_feedback_gpu_service(t: Tracker, decode: u64, draw: u64, projection: u64, now: u64);
    fn ml_feedback_release(
        t: Tracker,
        target: u64,
        now: u64,
        lead: u64,
        earliest: u64,
        minimum: u64,
    ) -> u64;
}

pub struct Policy(NonNull<c_void>);
impl Drop for Policy {
    fn drop(&mut self) {
        unsafe { replay_close(self.0.as_ptr()) }
    }
}
impl Policy {
    fn open(config: [i32; 9], simulate: bool, baseline: bool) -> Result<Self, String> {
        NonNull::new(unsafe { replay_open(&config, simulate.into(), baseline.into()) })
            .map(Self)
            .ok_or_else(|| "cannot open scheduled VRR policy".into())
    }
    pub fn model(fps: u64, hz: u64) -> Self {
        let baseline = std::env::var("SOOKI_REPLAY_BASELINE").as_deref() == Ok("0.3.20");
        let smooth = std::env::var("SOOKI_REPLAY_SMOOTH").as_deref() == Ok("1");
        Self::open(
            [fps as i32, hz as i32, 0, 1, 4000, 9995, 300, 500, smooth.into()],
            true,
            baseline,
        )
        .unwrap()
    }
    pub fn preview(&self, motion: u64) -> u64 {
        unsafe { ml_feedback_preview(self.0.as_ptr(), motion) }
    }
    pub fn swap_release(&self, handoff: u64, target: u64) -> u64 {
        unsafe { ml_feedback_swap_release(self.0.as_ptr(), handoff, target) }
    }
    pub fn motion_coverage(&self) -> (u64, u64) {
        let mut duration = 0;
        let misses = unsafe { replay_motion_misses(self.0.as_ptr(), &mut duration) };
        (duration, misses)
    }
    pub fn gpu(&self, decode: u64, draw: u64, now: u64) {
        unsafe { ml_feedback_gpu_service(self.0.as_ptr(), decode, draw, 0, now) }
    }
    pub fn horizon(&self, now: u64) -> u64 {
        unsafe { replay_horizon(self.0.as_ptr(), now) }
    }
    pub fn display(&self, id: u64, flip: u64, observed: u64) {
        unsafe { replay_display(self.0.as_ptr(), id, flip, observed) }
    }
    pub fn motion(&self, flip: u64, swap_target: u64, out: &mut [u64; 6]) {
        unsafe { replay_motion(self.0.as_ptr(), flip, swap_target, out) }
    }
    pub fn plan(&self, frame: [u64; 11]) -> u64 {
        unsafe { replay_plan(self.0.as_ptr(), &frame) }
    }
    pub fn release(&self, target: u64, now: u64, minimum: u64) -> u64 {
        unsafe { ml_feedback_release(self.0.as_ptr(), target, now, super::PRESENT, 0, minimum) }
    }
    pub fn commit(&self, id: u64, submit: u64, target: u64, ready: u64) {
        unsafe { replay_commit(self.0.as_ptr(), id, submit, target, ready) }
    }
    pub fn score(&self, now: u64) -> [u64; 3] {
        let mut out = [0; 3];
        unsafe { replay_score(self.0.as_ptr(), now, &mut out) }
        out
    }
}

// Verify one captured session up through its last periodic snapshot. Compare
// the ordinary plan before feeding back the actual post-gate handoff.
pub fn verify() -> Result<(), String> {
    let mut policy = None;
    let mut serial = 0;
    let mut checks = 0;
    let mut planned = false;
    let mut interrupted = false;
    let mut ordinary = 0;
    let mut released = None;
    let mut commits = 0;
    let mut checked_commits = 0;
    let mut source = String::new();
    for line in io::stdin().lock().lines() {
        let line = line.map_err(|e| e.to_string())?;
        let Some((_, record)) = line.split_once("[pace-v1] ") else {
            continue;
        };
        let mut fields = record.split_whitespace();
        let invalid = || format!("missing or invalid timing record {serial}");
        if fields.next().and_then(|v| v.parse::<u64>().ok()) != Some(serial) {
            return Err(invalid());
        }
        let event = fields.next().ok_or_else(invalid)?;
        let values = fields
            .map(str::parse::<u64>)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| invalid())?;
        if serial == 0 && matches!(event, "wayland" | "model") {
            source = event.to_owned();
            let mut config = [0; 9];
            if values.len() != config.len() + 1 {
                return Err(invalid());
            }
            let reserve = values[9];
            for (dest, value) in config.iter_mut().zip(values) {
                *dest = value.try_into().map_err(|_| invalid())?;
            }
            policy = Some(Policy::open(config, false, reserve == 0)?);
        } else {
            let p = policy.as_ref().ok_or_else(invalid)?;
            match (event, values.as_slice()) {
                ("reset", []) => {
                    unsafe { replay_reset(p.0.as_ptr()) }
                    // A timeout in ml_feedback_gate resets history but the
                    // presenter can still release the already prepared frame.
                    // A surface transition can instead abandon it entirely.
                    interrupted = planned && released.is_none();
                    planned = false;
                    released = None;
                }
                ("core_slots", &[]) if !planned => {
                    if unsafe { ml_feedback_core_slots(p.0.as_ptr()) } == 0 {
                        return Err("trace requires Core VRR deadline support".into());
                    }
                }
                ("gpu", &[decode, draw, now]) => p.gpu(decode, draw, now),
                ("feedback", &[flip, target, refresh]) => unsafe {
                    replay_feedback(p.0.as_ptr(), flip, target, refresh.try_into().map_err(|_| invalid())?)
                },
                ("display", &[id, flip, observed]) => p.display(id, flip, observed),
                ("plan", [frame @ .., target]) if !planned => {
                    let actual = p.plan(frame.try_into().map_err(|_| invalid())?);
                    if actual != *target {
                        return Err(format!(
                            "event {serial}: planned {actual} us, recorded {target} us"
                        ));
                    }
                    interrupted = false;
                    planned = true;
                    ordinary = actual;
                }
                ("release", &[now, minimum, target]) if (planned || interrupted) && released.is_none() => {
                    interrupted = false;
                    planned = true;
                    let actual = p.release(ordinary, now, minimum);
                    if actual != target {
                        return Err(format!(
                            "event {serial}: release {actual} us, recorded {target} us"
                        ));
                    }
                    released = Some(actual);
                }
                // Pre-forecast traces have no GPU-ready input.
                ("commit", [id, submit, target, ready @ ..])
                    if ready.len() <= 1 && planned && released == Some(*target) =>
                {
                    p.commit(*id, *submit, *target, ready.first().copied().unwrap_or(0));
                    planned = false;
                    released = None;
                    commits += 1;
                }
                ("score", &[at, ppm, us, tolerance]) if planned && released.is_some() => {
                    let actual = p.score(at);
                    if actual != [ppm, us, tolerance] {
                        return Err(format!(
                            "event {serial}: replay {actual:?}, recorded [{ppm}, {us}, {tolerance}]"
                        ));
                    }
                    if us > 0 {
                        checks += 1;
                        checked_commits = commits;
                        println!("{source},{at},{ppm},{us},{tolerance},{commits}");
                    }
                }
                _ => return Err(invalid()),
            }
        }
        serial += 1;
    }
    if checks == 0 || planned {
        return Err(
            "no complete scored timing checkpoint. Aggregate logs cannot be replayed".into(),
        );
    }
    eprintln!(
        "{checks} exact checkpoints through {checked_commits} original submissions. {} later submissions outside the final checkpoint.",
        commits - checked_commits
    );
    Ok(())
}
