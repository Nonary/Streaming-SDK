use super::{Applied, Failure, Layout as AppliedLayout, Mode, Request, Stop};
use serde::Deserialize;
use std::{
    io::{self, Read},
    process::Stdio,
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

const RETRY: Duration = Duration::from_millis(60);
const COMPOSITOR_SETTLE: Duration = Duration::from_millis(2600);
const REFRESH_TOLERANCE_MILLIHZ: u32 = 500;

// Match Vibeshine's automatic virtual-display scale: approximately 864
// logical pixels on the short edge, rounded to a supported scale.
fn recommended_scale(mode: Mode) -> f64 {
    const PERCENTAGES: [u32; 12] = [100, 125, 150, 175, 200, 225, 250, 300, 350, 400, 450, 500];
    let ideal = u64::from(mode.width.min(mode.height)) * 100;
    let percent = PERCENTAGES
        .into_iter()
        .min_by_key(|value| (u64::from(*value) * 864).abs_diff(ideal))
        .unwrap_or(100);
    f64::from(percent) / 100.0
}

pub(super) fn refresh_matches(observed: u32, requested: u32) -> bool {
    observed.abs_diff(requested) <= REFRESH_TOLERANCE_MILLIHZ
}

#[derive(Deserialize)]
struct Layout {
    outputs: Vec<Output>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Output {
    #[serde(default)]
    id: u32,
    #[serde(rename = "pos", alias = "position")]
    position: Option<Position>,
    priority: Option<u32>,
    name: String,
    connected: bool,
    enabled: bool,
    #[serde(default)]
    modes: Vec<AdvertisedMode>,
    #[serde(default)]
    preferred_modes: Vec<String>,
    current_mode_id: Option<String>,
    size: Option<Size>,
    scale: Option<f64>,
    rotation: Option<u32>,
    #[serde(default)]
    replication_source: u32,
    hdr: Option<bool>,
    wcg: Option<bool>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AdvertisedMode {
    id: String,
    size: Size,
    refresh_rate: f64,
}

#[derive(Clone, Copy, Deserialize)]
struct Position {
    x: i32,
    y: i32,
}

#[derive(Deserialize)]
struct Size {
    width: u32,
    height: u32,
}

struct Rect {
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
}

impl Rect {
    fn separate(&self, other: Self) -> bool {
        self.right <= other.left
            || self.left >= other.right
            || self.bottom <= other.top
            || self.top >= other.bottom
    }
}

impl AdvertisedMode {
    fn compatible_refresh(&self, requested: Mode) -> Option<u32> {
        let refresh = (self.refresh_rate * 1000.0).round();
        (self.size.width == requested.width
            && self.size.height == requested.height
            && (1.0..=f64::from(u32::MAX)).contains(&refresh)
            && !self.id.is_empty()
            && self.id.bytes().all(|b| b.is_ascii_digit()))
        .then_some(refresh as u32)
    }
}

impl Output {
    fn current_timing(&self) -> Option<Mode> {
        let id = self.current_mode_id.as_ref()?;
        let mode = self.modes.iter().find(|m| &m.id == id)?;
        Some(Mode {
            width: mode.size.width,
            height: mode.size.height,
            refresh_millihz: (mode.refresh_rate * 1000.).round() as u32,
        })
    }

    // KScreen reports the rotated output size in pixels, and its position
    // in logical coordinates. Round up as Vibeshine v2 does at fractional scale.
    fn bounds(&self) -> Option<Rect> {
        let Position { x, y } = self.position?;
        let size = self.size.as_ref()?;
        let scale = self.scale.filter(|s| s.is_finite() && *s > 0.)?;
        let extent = |value| {
            let logical = (f64::from(value) / scale).ceil();
            (1.0..=f64::from(i32::MAX))
                .contains(&logical)
                .then_some(logical as i32)
        };
        Some(Rect {
            left: x,
            top: y,
            right: x.checked_add(extent(size.width)?)?,
            bottom: y.checked_add(extent(size.height)?)?,
        })
    }

    fn preferred_mode(&self, requested: Mode) -> Option<(&AdvertisedMode, Mode)> {
        let target = requested.refresh_millihz;
        self.modes
            .iter()
            .filter_map(|mode| Some((mode, mode.compatible_refresh(requested)?)))
            .min_by_key(|(_, refresh)| {
                // Prefer a matching refresh, then the lowest refresh that can
                // keep up with the stream, then the fastest available below it.
                let rank = if refresh_matches(*refresh, target) {
                    0
                } else if *refresh > target {
                    1
                } else {
                    2
                };
                (rank, refresh.abs_diff(target))
            })
            .map(|(mode, refresh_millihz)| {
                (
                    mode,
                    Mode {
                        refresh_millihz,
                        ..requested
                    },
                )
            })
    }

    fn ready(&self, requested: Mode, require_refresh: bool, hdr: Option<bool>) -> bool {
        self.enabled
            && hdr.is_none_or(|value| {
                if value {
                    self.hdr == Some(true) && self.wcg == Some(true)
                } else {
                    // KWin can keep BT.2020 active after disabling PQ.
                    // Only the default gamut yields a tagged sRGB presentation.
                    self.hdr != Some(true) && self.wcg != Some(true)
                }
            })
            && self.replication_source == 0
            && self.scale == Some(recommended_scale(requested))
            && self.rotation == Some(1)
            && self.modes.iter().any(|mode| {
                self.current_mode_id.as_deref() == Some(mode.id.as_str())
                    && mode.compatible_refresh(requested).is_some_and(|refresh| {
                        !require_refresh || refresh_matches(refresh, requested.refresh_millihz)
                    })
            })
    }
}

impl Layout {
    fn find(&self, name: &str) -> Result<Option<&Output>, Failure> {
        let mut matches = self.outputs.iter().filter(|output| output.name == name);
        let found = matches.next();
        if matches.next().is_some() {
            return Err(Failure::Unverified);
        }
        Ok(found.filter(|output| output.connected))
    }

    fn peers(&self, target: &str) -> impl Iterator<Item = &Output> {
        self.outputs
            .iter()
            .filter(move |o| o.connected && o.enabled && o.name != target)
    }

    fn separate(&self, target: &Output) -> bool {
        target.id != 0
            && target.replication_source == 0
            && target.bounds().is_some_and(|rect| {
                self.peers(&target.name).all(|other| {
                    other.replication_source != target.id
                        && other.bounds().is_some_and(|peer| rect.separate(peer))
                })
            })
    }

    fn monitor_placement(&self, target: &str, prefix: &str) -> Result<[String; 2], Failure> {
        // A freshly connected monitor may initially cover the primary. Give
        // it the right edge and last priority, addressing only our connector.
        let (mut right, mut top, mut priority) = (0, 0, 1);
        for output in self.peers(target) {
            let peer = output.bounds().ok_or(Failure::Unverified)?;
            if peer.right > right {
                right = peer.right;
                top = peer.top;
            }
            priority += 1;
        }
        Ok([
            format!("{prefix}position.{right},{top}"),
            format!("{prefix}priority.{priority}"),
        ])
    }

    fn ready(&self, target: &Output, selected: AppliedLayout) -> bool {
        match selected {
            AppliedLayout::Monitor => self.separate(target),
            AppliedLayout::Exclusive => self.peers(&target.name).next().is_none(),
            _ => true,
        }
    }

    fn applied(&self, target: &Output, selected: AppliedLayout) -> bool {
        // A user may later choose to promote this monitor. Check priority
        // during setup only, so reconnect never needs to rearrange outputs.
        self.ready(target, selected)
            && (selected != AppliedLayout::Monitor
                || self.peers(&target.name).next().is_none()
                || target.priority.is_some_and(|p| p > 1))
    }

    fn select_layout(&self, target: &str, requested: AppliedLayout) -> AppliedLayout {
        if requested != AppliedLayout::Exclusive {
            return requested;
        }
        // An active foreign virtual output can belong to another stream.
        if self.outputs.iter().any(|output| {
            output.connected
                && output.enabled
                && output.name != target
                && output.name.starts_with("Virtual-")
        }) {
            return AppliedLayout::PreservePeer;
        }
        AppliedLayout::Exclusive
    }
}

#[derive(Default)]
pub(super) struct DisabledOutputs(Vec<SavedOutput>);

#[derive(Default)]
pub(super) struct ColorRestore {
    hdr: Option<ColorChange>,
    wcg: Option<ColorChange>,
}

struct ColorChange {
    id: u32,
    name: String,
    original: bool,
    applied: bool,
}

impl ColorChange {
    fn remember(
        change: &mut Option<Self>,
        output: &Output,
        value: Option<bool>,
        applied: bool,
    ) -> Result<(), Failure> {
        let original = value.ok_or(Failure::Unverified)?;
        if original != applied {
            if output.id == 0 {
                return Err(Failure::Unverified);
            }
            let saved = change.get_or_insert_with(|| Self {
                id: output.id,
                name: output.name.clone(),
                original,
                applied,
            });
            if (saved.id, saved.name.as_str()) != (output.id, output.name.as_str()) {
                return Err(Failure::Unverified);
            }
            // If this command restores the original value, keep tracking the
            // first mutation so rollback still works if the command fails.
        }
        Ok(())
    }

    fn owns(&self, output: &Output, value: Option<bool>) -> bool {
        output.id == self.id
            && output.name == self.name
            && output.enabled
            && self.original != self.applied
            && value == Some(self.applied)
    }
}

impl ColorRestore {
    fn enable_hdr(&mut self, output: &Output) -> Result<Vec<String>, Failure> {
        // KWin controls PQ metadata and BT.2020 independently. PyroWave
        // requires both; PQ with the default gamut is unclassified by DRM.
        if output.hdr.is_none() || output.wcg.is_none() {
            return Err(Failure::Unverified);
        }
        let mut args = Vec::new();
        if output.wcg != Some(true) {
            ColorChange::remember(&mut self.wcg, output, output.wcg, true)?;
            args.push(format!("output.{}.wcg.enable", output.id));
        }
        if output.hdr != Some(true) {
            ColorChange::remember(&mut self.hdr, output, output.hdr, true)?;
            args.push(format!("output.{}.hdr.enable", output.id));
        }
        Ok(args)
    }

    fn disable_hdr(&mut self, output: &Output) -> Result<(), Failure> {
        ColorChange::remember(&mut self.hdr, output, output.hdr, false)
    }

    fn prepare_sdr_gamut(
        &mut self,
        output: &Output,
        args: &mut Vec<String>,
    ) -> Result<(), Failure> {
        if output.wcg == Some(true) {
            ColorChange::remember(&mut self.wcg, output, output.wcg, false)?;
            args.push(format!("output.{}.wcg.disable", output.id));
        }
        Ok(())
    }

    pub(super) fn restore(&self, desktop: &super::Desktop) -> io::Result<()> {
        let Some(target) = self.hdr.as_ref().or(self.wcg.as_ref()) else {
            return Ok(());
        };
        let (_alive, receiver) = mpsc::channel();
        let stop = Stop {
            stop: &receiver,
            desktop,
            deadline: Instant::now() + COMPOSITOR_SETTLE,
        };
        let restore = || -> Result<(), Failure> {
            let layout = query(&stop)?;
            let Some(output) = layout.find(&target.name)? else {
                return Ok(());
            };
            // Do not overwrite an output or setting changed by another owner.
            let hdr = self
                .hdr
                .as_ref()
                .filter(|saved| saved.owns(output, output.hdr));
            let wcg = self
                .wcg
                .as_ref()
                .filter(|saved| saved.owns(output, output.wcg));
            let args: Vec<_> = [("hdr", hdr), ("wcg", wcg)]
                .into_iter()
                .filter_map(|(key, saved)| {
                    let saved = saved?;
                    let value = if saved.original { "enable" } else { "disable" };
                    Some(format!("output.{}.{key}.{value}", saved.id))
                })
                .collect();
            if args.is_empty() {
                return Ok(());
            }
            run(&args, &stop)?;
            loop {
                stop.check()?;
                let layout = query(&stop)?;
                if layout.find(&target.name)?.is_some_and(|output| {
                    output.id == target.id
                        && hdr.is_none_or(|s| output.hdr == Some(s.original))
                        && wcg.is_none_or(|s| output.wcg == Some(s.original))
                }) {
                    return Ok(());
                }
                thread::sleep(RETRY);
            }
        };
        restore().map_err(|_| io::Error::other("KScreen did not confirm HDR and gamut restoration"))
    }
}

struct SavedOutput {
    mode: Option<Mode>,
    id: u32,
    name: String,
    position: Position,
    priority: u32,
}

impl DisabledOutputs {
    fn capture(layout: &Layout, target: &str) -> Result<Self, Failure> {
        layout
            .outputs
            .iter()
            .filter(|output| output.connected && output.enabled && output.name != target)
            .map(|output| {
                if output.id == 0 {
                    return Err(Failure::Unverified);
                }
                Ok(SavedOutput {
                    mode: output.current_timing(),
                    id: output.id,
                    name: output.name.clone(),
                    position: output.position.ok_or(Failure::Unverified)?,
                    priority: output.priority.ok_or(Failure::Unverified)?,
                })
            })
            .collect::<Result<Vec<_>, _>>()
            .map(Self)
    }

    pub(super) fn restore(&self, desktop: &super::Desktop) -> io::Result<()> {
        if self.0.is_empty() {
            return Ok(());
        }
        let (_alive, receiver) = mpsc::channel();
        let stop = Stop {
            stop: &receiver,
            desktop,
            deadline: Instant::now() + COMPOSITOR_SETTLE,
        };
        self.restore_with(|| query(&stop), |args| run(args, &stop).map(drop))
            .map_err(|_| {
                io::Error::other(
                    "KScreen did not confirm restoration of the monitors disabled by this stream",
                )
            })
    }

    fn restore_with(
        &self,
        mut observe: impl FnMut() -> Result<Layout, Failure>,
        mut apply: impl FnMut(&[String]) -> Result<(), Failure>,
    ) -> Result<(), Failure> {
        let layout = observe()?;
        let mut args = Vec::new();
        let mut restoring = Vec::new();
        for saved in &self.0 {
            let Some(output) = layout.find(&saved.name)? else {
                continue;
            };
            if output.id != saved.id || output.enabled {
                continue;
            }
            saved.enable(&mut args);
            restoring.push(saved);
        }
        if args.is_empty() {
            return Ok(());
        }
        // KScreen can report failure after committing the change. Read back
        // even on a nonzero exit, under the same compositor deadline.
        let _ = apply(&args);
        let mut layout = observe()?;
        let mut incomplete = false;
        for saved in restoring {
            if saved
                .recover(&mut layout, &mut observe, &mut apply)
                .is_err()
            {
                incomplete = true;
            }
        }
        if incomplete {
            Err(Failure::Unverified)
        } else {
            Ok(())
        }
    }
}

impl SavedOutput {
    fn enable(&self, args: &mut Vec<String>) {
        let prefix = format!("output.{}.", self.id);
        args.extend([
            format!("{prefix}enable"),
            format!("{prefix}position.{},{}", self.position.x, self.position.y),
        ]);
        if self.priority > 0 {
            args.push(format!("{prefix}priority.{}", self.priority));
        }
    }

    fn current<'a>(&self, layout: &'a Layout) -> Result<&'a Output, Failure> {
        layout
            .find(&self.name)?
            .filter(|o| o.id == self.id)
            .ok_or(Failure::Unverified)
    }

    fn recover(
        &self,
        layout: &mut Layout,
        observe: &mut impl FnMut() -> Result<Layout, Failure>,
        apply: &mut impl FnMut(&[String]) -> Result<(), Failure>,
    ) -> Result<(), Failure> {
        if self.current(layout)?.enabled {
            return Ok(());
        }
        thread::sleep(RETRY);
        *layout = observe()?;
        let output = self.current(layout)?;
        if output.enabled {
            return Ok(());
        }
        // Some displays reject a direct high-refresh wake. Use an advertised
        // preferred timing at the same resolution, then restore the saved mode.
        let original = self.mode.ok_or(Failure::Unverified)?;
        let matches_original =
            |m: &AdvertisedMode| m.compatible_refresh(original) == Some(original.refresh_millihz);
        if !output.modes.iter().any(matches_original) {
            return Err(Failure::Unverified);
        }
        let (wake, refresh) = output
            .modes
            .iter()
            .find_map(|m| {
                let refresh = m.compatible_refresh(original)?;
                (refresh < original.refresh_millihz && output.preferred_modes.contains(&m.id))
                    .then_some((&m.id, refresh))
            })
            .ok_or(Failure::Unverified)?;
        let temporary = Mode {
            refresh_millihz: refresh,
            ..original
        };
        let mut args = Vec::new();
        self.enable(&mut args);
        args.push(format!("output.{}.mode.{wake}", self.id));
        let _ = apply(&args);
        thread::sleep(RETRY);
        *layout = observe()?;
        let output = self.current(layout)?;
        if !output.enabled {
            return Err(Failure::Unverified);
        }
        // Mode IDs can change across topology updates. Resolve the saved
        // timing again, and only change a mode we just applied.
        if output.current_timing() == Some(temporary) {
            let target = output
                .modes
                .iter()
                .find(|m| matches_original(m))
                .ok_or(Failure::Unverified)?;
            let _ = apply(&[format!("output.{}.mode.{}", self.id, target.id)]);
            *layout = observe()?;
        }
        let output = self.current(layout)?;
        (output.enabled && output.current_timing() == Some(original))
            .then_some(())
            .ok_or(Failure::Unverified)
    }
}

pub(super) fn apply(
    request: Request,
    stop: &Stop<'_>,
    requested: AppliedLayout,
    disabled: &mut DisabledOutputs,
    hdr: Option<bool>,
    color_restore: &mut ColorRestore,
) -> Result<Applied, Failure> {
    let name = format!("Virtual-{}", request.connector);
    let prefix = format!("output.{name}.");
    let verify_limit = Instant::now() + COMPOSITOR_SETTLE;
    let mut applied: Option<(String, Applied)> = None;
    let mut missing_mode = false;
    loop {
        stop.check()?;
        if Instant::now() >= verify_limit {
            return if applied.is_some() {
                Err(Failure::Unverified)
            } else if missing_mode {
                Err(Failure::ModeUnavailable)
            } else {
                Err(Failure::Compositor)
            };
        }
        let output = query(stop)?;
        if let Some(display) = output.find(&name)? {
            if let Some((id, selected)) = &applied {
                if display.current_mode_id.as_deref() == Some(id)
                    && display.ready(selected.mode, true, hdr)
                    && output.applied(display, selected.layout)
                {
                    return Ok(*selected);
                }
                if hdr == Some(true)
                    && display.current_mode_id.as_deref() == Some(id)
                    && display.ready(selected.mode, true, None)
                    && output.applied(display, selected.layout)
                {
                    let args = color_restore.enable_hdr(display)?;
                    if !args.is_empty() {
                        run(&args, stop)?;
                    }
                }
            } else if let Some((mode, selected_mode)) = display.preferred_mode(request.mode) {
                let selected = Applied {
                    mode: selected_mode,
                    layout: output.select_layout(&name, requested),
                };
                let apply_exclusive = selected.layout == AppliedLayout::Exclusive;
                if display.current_mode_id.as_deref() == Some(&mode.id)
                    && display.ready(selected.mode, true, hdr)
                    && output.applied(display, selected.layout)
                {
                    return Ok(selected);
                }
                let mut args = vec![
                    format!("{prefix}enable"),
                    format!("{prefix}mode.{}", mode.id),
                ];
                if hdr.is_some() && display.hdr == Some(true) {
                    color_restore.disable_hdr(display)?;
                    args.push(format!("{prefix}hdr.disable"));
                }
                if hdr == Some(false) {
                    color_restore.prepare_sdr_gamut(display, &mut args)?;
                }
                if display.replication_source != 0 {
                    args.push(format!("{prefix}mirror.none"));
                }
                let scale = recommended_scale(selected.mode);
                if display.scale != Some(scale) {
                    args.push(format!("{prefix}scale.{scale}"));
                }
                if display.rotation != Some(1) {
                    args.push(format!("{prefix}rotation.none"));
                }
                if selected.layout == AppliedLayout::Monitor {
                    args.extend(output.monitor_placement(&name, &prefix)?);
                } else if apply_exclusive {
                    *disabled = DisabledOutputs::capture(&output, &name)?;
                    args.extend(
                        disabled
                            .0
                            .iter()
                            .map(|saved| format!("output.{}.disable", saved.id)),
                    );
                }
                run(&args, stop)?;
                applied = Some((mode.id.clone(), selected));
            } else {
                missing_mode = true;
            }
        }
        thread::sleep(RETRY);
    }
}

pub(super) fn verify(
    request: Request,
    stop: &Stop<'_>,
    require_refresh: bool,
    selected: AppliedLayout,
    hdr: Option<bool>,
) -> Result<(), Failure> {
    let name = format!("Virtual-{}", request.connector);
    let layout = query(stop)?;
    layout
        .find(&name)?
        .is_some_and(|output| {
            output.ready(request.mode, require_refresh, hdr) && layout.ready(output, selected)
        })
        .then_some(())
        .ok_or(Failure::Unverified)
}

pub(super) fn preflight(stop: &Stop<'_>) -> Result<(), Failure> {
    query(stop).map(|_| ())
}

// Another desktop manager can restore an old HDR layout during game startup.
// Leave geometry, priority and all sibling outputs alone. The original lease
// still owns restoration of any flags it changed during preparation.
pub(super) fn repair_sdr(connector: u32, mode: Mode, stop: &Stop<'_>) -> Result<(), Failure> {
    let name = format!("Virtual-{connector}");
    let layout = query(stop)?;
    let output = layout.find(&name)?.ok_or(Failure::Unverified)?;
    if !output.ready(mode, true, None) || output.id == 0 {
        return Err(Failure::Unverified);
    }
    let mut args = Vec::new();
    if output.hdr == Some(true) {
        args.push(format!("output.{name}.hdr.disable"));
    }
    if output.wcg == Some(true) {
        args.push(format!("output.{name}.wcg.disable"));
    }
    if !args.is_empty() {
        run(&args, stop)?;
    }
    Ok(())
}

fn query(stop: &Stop<'_>) -> Result<Layout, Failure> {
    serde_json::from_slice(&run(&["--json".into()], stop)?).map_err(|_| Failure::Compositor)
}

fn run(args: &[String], stop: &Stop<'_>) -> Result<Vec<u8>, Failure> {
    stop.check()?;
    let mut child = stop
        .desktop
        .command("/usr/bin/kscreen-doctor")?
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| Failure::Compositor)?;
    let result = (|| {
        let mut stdout = child.stdout.take().ok_or(Failure::Compositor)?;
        let flags = rustix::fs::fcntl_getfl(&stdout).map_err(|_| Failure::Compositor)?;
        rustix::fs::fcntl_setfl(&stdout, flags | rustix::fs::OFlags::NONBLOCK)
            .map_err(|_| Failure::Compositor)?;
        let mut bytes = Vec::new();
        let mut chunk = [0_u8; 8192];
        loop {
            stop.check()?;
            match stdout.read(&mut chunk) {
                Ok(0) => {
                    if let Some(status) = child.try_wait().map_err(|_| Failure::Compositor)? {
                        return if status.success() {
                            Ok(bytes)
                        } else {
                            Err(Failure::Compositor)
                        };
                    }
                }
                Ok(count) if bytes.len() + count <= 1024 * 1024 => {
                    bytes.extend_from_slice(&chunk[..count])
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                _ => return Err(Failure::Compositor),
            }
            thread::sleep(Duration::from_millis(8));
        }
    })();
    if result.is_err() {
        let _ = child.kill();
        let _ = child.wait();
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hdmi(id: u32, enabled: bool, mode: &str) -> Layout {
        serde_json::from_value(serde_json::json!({"outputs": [{
            "id": id, "name": "HDMI-A-1", "connected": true, "enabled": enabled,
            "pos": {"x":0, "y":0}, "priority":1, "currentModeId":mode, "preferredModes":["1"],
            "modes":[
                {"id":"1","size":{"width":3840,"height":2160},"refreshRate":60.0},
                {"id":"2","size":{"width":3840,"height":2160},"refreshRate":119.88}
            ]
        }]}))
        .unwrap()
    }

    #[test]
    fn rejected_high_refresh_wake_recovers_even_if_kscreen_reports_failure_after_commit() {
        let saved = DisabledOutputs::capture(&hdmi(1, true, "2"), "Virtual-1").unwrap();
        let mut awake = hdmi(1, true, "1");
        awake.outputs[0].modes[1].id = "48".into();
        let mut restored = hdmi(1, true, "48");
        restored.outputs[0].modes[1].id = "48".into();
        let mut reads = [
            hdmi(1, false, "2"),
            hdmi(1, false, "2"),
            hdmi(1, false, "2"),
            awake,
            restored,
        ]
        .into_iter();
        let mut writes = Vec::new();
        saved
            .restore_with(
                || Ok(reads.next().unwrap()),
                |args| {
                    writes.push(args.to_vec());
                    Err(Failure::Compositor)
                },
            )
            .unwrap();
        assert_eq!(writes.len(), 3);
        assert_eq!(writes[1].last().unwrap(), "output.1.mode.1");
        assert_eq!(writes[2], ["output.1.mode.48"]);
        assert!(reads.next().is_none());
    }

    #[test]
    fn wake_never_retargets_a_replacement_or_overwrites_a_user_mode() {
        let saved = DisabledOutputs::capture(&hdmi(1, true, "2"), "Virtual-1").unwrap();
        for changed in [hdmi(9, true, "1"), hdmi(1, true, "3"), hdmi(1, false, "1")] {
            let mut reads = [
                hdmi(1, false, "2"),
                hdmi(1, false, "2"),
                hdmi(1, false, "2"),
                changed,
            ]
            .into_iter();
            let mut writes = 0;
            assert!(
                saved
                    .restore_with(
                        || Ok(reads.next().unwrap()),
                        |_| {
                            writes += 1;
                            Ok(())
                        }
                    )
                    .is_err()
            );
            assert_eq!(writes, 2);
        }
    }

    #[test]
    fn recommended_scale_matches_vibeshine_for_common_modes() {
        for (width, height, expected) in [
            (1920, 1080, 1.25),
            (2560, 1440, 1.75),
            (3024, 1890, 2.25),
            (3840, 2160, 2.5),
            (1440, 2560, 1.75),
        ] {
            assert_eq!(
                recommended_scale(Mode {
                    width,
                    height,
                    refresh_millihz: 60_000
                }),
                expected
            );
        }
    }

    #[test]
    fn exclusive_layout_tracks_only_enabled_peers_and_preserves_foreign_virtual_outputs() {
        let mut layout: Layout = serde_json::from_value(serde_json::json!({"outputs": [
            {"id": 8, "name": "Virtual-8", "connected": true, "enabled": true},
            {"id": 1, "name": "DP-1", "connected": true, "enabled": true,
             "pos": {"x": 1920, "y": 0}, "priority": 1},
            {"id": 2, "name": "DP-2", "connected": true, "enabled": false},
            {"id": 3, "name": "Virtual-3", "connected": false, "enabled": false}
        ]}))
        .unwrap();
        let target = "Virtual-8";
        assert!(layout.ready(&layout.outputs[0], AppliedLayout::Extended));
        assert!(!layout.ready(&layout.outputs[0], AppliedLayout::Exclusive));
        assert_eq!(
            layout.select_layout(target, AppliedLayout::Exclusive),
            AppliedLayout::Exclusive
        );
        let saved = DisabledOutputs::capture(&layout, target).unwrap();
        assert_eq!(saved.0.len(), 1);
        assert_eq!(saved.0[0].name, "DP-1");
        assert_eq!(saved.0[0].position.x, 1920);
        assert_eq!(saved.0[0].priority, 1);

        layout.outputs[1].enabled = false;
        assert!(layout.ready(&layout.outputs[0], AppliedLayout::Exclusive));
        layout.outputs[3].connected = true;
        layout.outputs[3].enabled = true;
        assert!(!layout.ready(&layout.outputs[0], AppliedLayout::Exclusive));
        assert_eq!(
            layout.select_layout(target, AppliedLayout::Exclusive),
            AppliedLayout::PreservePeer
        );
        assert_eq!(
            layout.select_layout(target, AppliedLayout::Extended),
            AppliedLayout::Extended
        );
    }

    #[test]
    fn private_monitor_extends_fractional_peers_without_moving_or_mirroring_them() {
        let mut layout: Layout = serde_json::from_value(serde_json::json!({"outputs": [
            {"id": 8, "name": "Virtual-8", "connected": true, "enabled": true,
             "pos": {"x": 0, "y": 0}, "priority": 1, "scale": 1, "size":{"width":1280,"height":720}},
            {"id": 1, "name": "HDMI-A-1", "connected": true, "enabled": true,
             "pos": {"x": 0, "y": 0}, "priority": 2, "scale": 1.75, "size":{"width":3840,"height":2160}},
            {"id": 2, "name": "DP-2", "connected": true, "enabled": false},
            {"id": 3, "name": "Virtual-3", "connected": false, "enabled": false}
        ]})).unwrap();
        let mode = AppliedLayout::Monitor;
        let placement =
            |layout: &Layout| layout.monitor_placement("Virtual-8", "output.Virtual-8.");
        assert!(!layout.ready(&layout.outputs[0], mode));
        assert_eq!(
            placement(&layout).unwrap(),
            [
                "output.Virtual-8.position.2195,0",
                "output.Virtual-8.priority.2"
            ]
        );
        layout.outputs[0].position = Some(Position { x: 2195, y: 0 });
        assert!(!layout.applied(&layout.outputs[0], mode));
        assert!(layout.ready(&layout.outputs[0], mode));
        layout.outputs[0].priority = Some(2);
        assert!(layout.applied(&layout.outputs[0], mode));
        layout.outputs[1].replication_source = 8;
        assert!(!layout.ready(&layout.outputs[0], mode));
        layout.outputs[1].replication_source = 0;
        layout.outputs[2].enabled = true;
        assert_eq!(placement(&layout), Err(Failure::Unverified));
        assert!(!layout.ready(&layout.outputs[0], mode));
        layout.outputs[2].enabled = false;
        layout.outputs[1].enabled = false;
        assert_eq!(
            placement(&layout).unwrap(),
            [
                "output.Virtual-8.position.0,0",
                "output.Virtual-8.priority.1"
            ]
        );
    }

    #[test]
    fn refresh_fallback_preserves_resolution_and_prefers_a_mode_that_can_keep_up() {
        let mut output: Output = serde_json::from_value(serde_json::json!({
            "name": "Virtual-8", "connected": true, "enabled": true,
            "scale": 2.5, "rotation": 1, "currentModeId": "2",
            "modes": [
                {"id": "1", "size": {"width": 3840, "height": 2160}, "refreshRate": 60.0},
                {"id": "2", "size": {"width": 3840, "height": 2160}, "refreshRate": 119.88},
                {"id": "3", "size": {"width": 3840, "height": 2160}, "refreshRate": 144.0},
                {"id": "4", "size": {"width": 1280, "height": 720}, "refreshRate": 116.0}
            ]
        }))
        .unwrap();
        let request = Mode {
            width: 3840,
            height: 2160,
            refresh_millihz: 116_000,
        };
        assert!(output.ready(request, false, Some(false)));
        assert!(!output.ready(request, true, Some(false)));
        output.scale = Some(1.0);
        assert!(!output.ready(request, false, Some(false)));
        output.scale = Some(2.5);
        assert_eq!(
            output.preferred_mode(request).unwrap().1.refresh_millihz,
            119_880
        );
        output.modes.truncate(1);
        assert_eq!(
            output.preferred_mode(request).unwrap().1.refresh_millihz,
            60_000
        );
        let request = Mode {
            width: 1920,
            ..request
        };
        assert!(output.preferred_mode(request).is_none());
    }

    #[test]
    fn sdr_requires_default_gamut_and_restores_only_owned_changes() {
        let mut output: Output = serde_json::from_value(serde_json::json!({
            "id": 7, "name": "Virtual-7", "connected": true, "enabled": true,
            "hdr": false, "wcg": true, "scale": 1.0, "rotation": 1, "currentModeId": "1",
            "modes": [{"id": "1", "size": {"width": 1280, "height": 720}, "refreshRate": 60.0}]
        }))
        .unwrap();
        let mode = Mode {
            width: 1280,
            height: 720,
            refresh_millihz: 60_000,
        };
        assert!(output.ready(mode, true, None));
        assert!(!output.ready(mode, true, Some(false)));
        let mut restore = ColorRestore::default();
        let mut args = Vec::new();
        restore.prepare_sdr_gamut(&output, &mut args).unwrap();
        assert_eq!(args, ["output.7.wcg.disable"]);
        assert!(restore.hdr.is_none());
        let wcg = restore.wcg.as_ref().unwrap();
        assert!(!wcg.owns(&output, output.wcg));
        output.wcg = Some(false);
        assert!(output.ready(mode, true, Some(false)));
        assert!(wcg.owns(&output, output.wcg));
        let mut unchanged = ColorRestore::default();
        args.clear();
        unchanged.prepare_sdr_gamut(&output, &mut args).unwrap();
        assert!(args.is_empty() && unchanged.wcg.is_none());
    }

    #[test]
    fn hdr_requires_wide_gamut_and_only_restores_settings_we_changed() {
        let mut output: Output = serde_json::from_value(serde_json::json!({
            "id": 8, "name": "Virtual-8", "connected": true, "enabled": true,
            "hdr": false, "wcg": false, "scale": 1.0, "rotation": 1, "currentModeId": "1",
            "modes": [{"id": "1", "size": {"width": 1280, "height": 720}, "refreshRate": 60.0}]
        }))
        .unwrap();
        let mode = Mode {
            width: 1280,
            height: 720,
            refresh_millihz: 60_000,
        };
        assert!(output.ready(mode, true, Some(false)));
        assert!(!output.ready(mode, true, Some(true)));
        let mut restore = ColorRestore::default();
        assert_eq!(
            restore.enable_hdr(&output).unwrap(),
            ["output.8.wcg.enable", "output.8.hdr.enable"]
        );
        output.hdr = Some(true);
        assert!(!output.ready(mode, true, Some(true)));
        let mut gamut_only = ColorRestore::default();
        assert_eq!(
            gamut_only.enable_hdr(&output).unwrap(),
            ["output.8.wcg.enable"]
        );
        output.wcg = Some(true);
        assert!(output.ready(mode, true, Some(true)));
        assert!(gamut_only.hdr.is_none());
        let wcg = gamut_only.wcg.as_ref().unwrap();
        assert!(wcg.owns(&output, output.wcg));
        output.id = 9;
        assert!(!wcg.owns(&output, output.wcg));
        output.id = 8;
        output.wcg = Some(false);
        assert!(!wcg.owns(&output, output.wcg));
        output.wcg = None;
        assert!(ColorRestore::default().enable_hdr(&output).is_err());
    }

    #[test]
    fn a_modeset_restores_preexisting_hdr_if_reenable_fails() {
        let mut output: Output = serde_json::from_value(serde_json::json!({
            "id": 8, "name": "Virtual-8", "connected": true, "enabled": true,
            "hdr": true, "wcg": true
        }))
        .unwrap();
        let mut staged = ColorRestore::default();
        staged.disable_hdr(&output).unwrap();
        output.hdr = Some(false);
        assert!(staged.hdr.as_ref().unwrap().owns(&output, output.hdr));
        assert_eq!(staged.enable_hdr(&output).unwrap(), ["output.8.hdr.enable"]);
        // If the attempted reenable failed and the modeset's HDR-off state is
        // still present, restoration must still apply.
        assert!(staged.hdr.as_ref().unwrap().owns(&output, output.hdr));
        assert!(staged.wcg.is_none());
        output.hdr = Some(true);
        assert!(!staged.hdr.as_ref().unwrap().owns(&output, output.hdr));
    }
}
