//! The player itself, run as a child on local clips: streams the direct path
//! does not take must play through the copy path, or end with exit 3 when
//! zero-copy is required.
//!
//! A plugin filter and a colour change part way force the copy path too.
//!
//! ZEROCOPY_CLIPS names a directory holding the 1440p120-8 and 1440p120-10
//! length-prefixed HEVC clips. Without it the test is skipped.

use super::{Outcome, SKIP};
use std::{
    env,
    path::{Path, PathBuf},
    process::{Command, ExitCode},
};

/// Set in the child, which runs the player's command line.
pub const PLAY: &str = "ZEROCOPY_TEST_PLAY";
const FRAMES: usize = 90;
/// The clips have a key frame each second, where a new SPS can take over.
const SWITCH: usize = 120;

pub fn child() -> ExitCode {
    let data = PathBuf::from(env::var_os(PLAY).expect("child directory"));
    let app = streaming_client::Application::new("Zero-copy test", "zerocopy-test");
    match app.initialize_with_paths(streaming_client::ApplicationPaths {
        private_data: Some(data.join("data")),
        bundled_plugins: Some(data.join("plugins")),
    }) {
        Ok(client) => client.main(),
        Err(e) => {
            println!("{e}");
            ExitCode::FAILURE
        }
    }
}

/// The first `count` access units.
fn units(path: &Path, count: usize) -> Result<Vec<Vec<u8>>, String> {
    let bytes = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut at = 0;
    let mut units = Vec::new();
    while units.len() < count && at + 4 <= bytes.len() {
        let len = u32::from_be_bytes(bytes[at..at + 4].try_into().unwrap()) as usize;
        let unit = bytes.get(at + 4..at + 4 + len).ok_or("truncated clip")?;
        units.push(unit.to_vec());
        at += 4 + len;
    }
    Ok(units)
}

fn write(path: &Path, units: &[Vec<u8>]) -> Result<(), String> {
    let mut bytes = Vec::new();
    for unit in units {
        bytes.extend((unit.len() as u32).to_be_bytes());
        bytes.extend_from_slice(unit);
    }
    std::fs::write(path, bytes).map_err(|e| e.to_string())
}

fn ue(bits: &[u8], at: &mut usize) -> u32 {
    let mut zeros = 0;
    while bits[*at] == 0 {
        zeros += 1;
        *at += 1;
    }
    let mut value = 0;
    for _ in 0..=zeros {
        value = value << 1 | u32::from(bits[*at]);
        *at += 1;
    }
    value - 1
}

fn put_ue(bits: &mut Vec<u8>, value: u32) {
    let code = value + 1;
    let width = 32 - code.leading_zeros();
    bits.extend(std::iter::repeat_n(0, width as usize - 1));
    bits.extend((0..width).rev().map(|i| (code >> i & 1) as u8));
}

/// An SPS as its two header bytes and RBSP bits.
fn unpack(nal: &[u8]) -> (&[u8], Vec<u8>) {
    let mut rbsp = Vec::new();
    let mut zeros = 0;
    for &byte in &nal[2..] {
        if zeros >= 2 && byte == 3 {
            zeros = 0;
            continue;
        }
        zeros = if byte == 0 { zeros + 1 } else { 0 };
        rbsp.push(byte);
    }
    let bits = rbsp
        .iter()
        .flat_map(|b| (0..8).rev().map(move |i| b >> i & 1))
        .collect();
    (&nal[..2], bits)
}

fn pack(header: &[u8], mut bits: Vec<u8>) -> Vec<u8> {
    bits.resize(bits.len().next_multiple_of(8), 0);
    let mut nal = header.to_vec();
    let mut zeros = 0;
    for byte in bits
        .chunks(8)
        .map(|c| c.iter().fold(0, |b, &bit| b << 1 | bit))
    {
        if zeros >= 2 && byte <= 3 {
            nal.push(3);
            zeros = 0;
        }
        zeros = if byte == 0 { zeros + 1 } else { 0 };
        nal.push(byte);
    }
    nal
}

/// An HEVC SPS with a conformance window that crops two columns on the left.
fn crop_sps(nal: &[u8]) -> Result<Vec<u8>, String> {
    let (header, bits) = unpack(nal);
    if nal[2] >> 1 & 7 != 0 {
        return Err("clip has temporal sub-layers".into());
    }
    // VPS id, sub-layers, nesting, then a 96-bit profile_tier_level.
    let mut at = 8 + 96;
    ue(&bits, &mut at); // SPS id
    if ue(&bits, &mut at) != 1 {
        return Err("clip is not 4:2:0".into());
    }
    ue(&bits, &mut at); // width
    ue(&bits, &mut at); // height
    let mut out = bits[..at].to_vec();
    if bits[at] != 0 {
        return Err("clip is cropped already".into());
    }
    out.push(1);
    for offset in [1, 0, 0, 0] {
        put_ue(&mut out, offset);
    }
    let stop = bits.iter().rposition(|&b| b == 1).ok_or("no stop bit")?;
    out.extend_from_slice(&bits[at + 1..=stop]);
    Ok(pack(header, out))
}

/// The same SPS tagged BT.2020 primaries and matrix, BT.709 transfer.
fn wide_sps(nal: &[u8]) -> Result<Vec<u8>, String> {
    let (header, mut bits) = unpack(nal);
    // video_full_range_flag 0, colour_description_present 1, then 1, 1, 1.
    let tags = |p: u8, t: u8, m: u8| {
        let mut out = vec![0, 1];
        for byte in [p, t, m] {
            out.extend((0..8).rev().map(|i| byte >> i & 1));
        }
        out
    };
    let old = tags(1, 1, 1);
    let found: Vec<usize> = (0..bits.len() - old.len())
        .filter(|&i| bits[i..i + old.len()] == old[..])
        .collect();
    let [at] = found[..] else {
        return Err(format!(
            "{} BT.709 colour descriptions in the SPS",
            found.len()
        ));
    };
    bits[at..at + old.len()].copy_from_slice(&tags(9, 1, 9));
    Ok(pack(header, bits))
}

/// Apply `edit` to every SPS of an Annex B access unit.
fn edit(
    unit: &[u8],
    edit: fn(&[u8]) -> Result<Vec<u8>, String>,
) -> Result<(Vec<u8>, usize), String> {
    let starts: Vec<usize> = (0..unit.len().saturating_sub(3))
        .filter(|&i| unit[i..i + 3] == [0, 0, 1])
        .map(|i| i + 3)
        .collect();
    let mut out = unit[..starts.first().map_or(unit.len(), |s| s - 3)].to_vec();
    let mut changed = 0;
    for (i, &start) in starts.iter().enumerate() {
        let mut end = starts.get(i + 1).map_or(unit.len(), |s| s - 3);
        // Zeros before the next start code are not part of this unit.
        let stop = end;
        while end > start && unit[end - 1] == 0 {
            end -= 1;
        }
        out.extend([0, 0, 1]);
        if unit[start] >> 1 & 0x3f == 33 {
            out.extend(edit(&unit[start..end])?);
            changed += 1;
        } else {
            out.extend_from_slice(&unit[start..end]);
        }
        out.extend_from_slice(&unit[end..stop]);
    }
    Ok((out, changed))
}

struct Run {
    code: Option<i32>,
    text: String,
}

impl Run {
    fn lines(&self, part: &str) -> Vec<&str> {
        self.text.lines().filter(|l| l.contains(part)).collect()
    }
    /// A `name=<n>` field of the closing line.
    fn closed(&self, name: &str) -> Option<u64> {
        let line = *self.lines("[zerocopy] closed ").first()?;
        line.split_whitespace()
            .find_map(|w| w.strip_prefix(name)?.strip_prefix('=')?.parse().ok())
    }
    fn tail(&self) -> String {
        let lines: Vec<&str> = self.text.lines().collect();
        lines[lines.len().saturating_sub(6)..].join(" / ")
    }
}

fn play(dir: &Path, clip: &Path, profile: &str, zero_copy: &str) -> Result<Run, String> {
    play_mode(dir, clip, profile, zero_copy, "2560x1440x120")
}

fn play_mode(
    dir: &Path,
    clip: &Path,
    profile: &str,
    zero_copy: &str,
    mode: &str,
) -> Result<Run, String> {
    play_with(dir, clip, profile, zero_copy, mode, &[])
}

fn play_with(
    dir: &Path,
    clip: &Path,
    profile: &str,
    zero_copy: &str,
    mode: &str,
    flags: &[&str],
) -> Result<Run, String> {
    let out = Command::new(env::current_exe().map_err(|e| e.to_string())?)
        .arg("video-fixture")
        .arg(clip)
        .arg(format!("--mode={mode}"))
        .arg("--decoder=hardware")
        .arg(format!("--profile={profile}"))
        .args(flags)
        .env(PLAY, dir)
        .env("STREAMING_SDL_ZEROCOPY", zero_copy)
        .output()
        .map_err(|e| format!("run the player: {e}"))?;
    Ok(Run {
        code: out.status.code(),
        text: String::from_utf8_lossy(&out.stdout).into_owned()
            + &String::from_utf8_lossy(&out.stderr),
    })
}

/// A stream the direct path refuses: it plays, with one line for the whole run.
fn copied(name: &str, run: &Run, reasons: &[&str]) -> Result<String, String> {
    let lines = run.lines("[zerocopy] fallback ");
    if run.code != Some(0) {
        return Err(format!("{name}: exit {:?}: {}", run.code, run.tail()));
    }
    let reason = lines
        .first()
        .and_then(|l| l.split_once("reason=")?.1.split_whitespace().next());
    if lines.len() != 1 || !reason.is_some_and(|r| reasons.contains(&r)) {
        return Err(format!(
            "{name}: want one fallback line with reason {reasons:?}, got {lines:?}"
        ));
    }
    if run.lines("[zerocopy] closed ").len() == 1
        && (run.closed("drawn") != Some(0) || run.closed("live") != Some(0))
    {
        return Err(format!("{name}: {}", run.lines("[zerocopy] closed ")[0]));
    }
    Ok(format!("{name}=copied(reason={})", reason.unwrap()))
}

/// The same stream with `require`.
fn required(name: &str, run: &Run) -> Result<String, String> {
    if run.code != Some(3) || run.lines("zero-copy required: ").is_empty() {
        return Err(format!(
            "{name} require: exit {:?}, want 3 with `zero-copy required:`: {}",
            run.code,
            run.tail()
        ));
    }
    Ok("require=3".into())
}

pub fn fallback() -> Outcome {
    let Some(clips) = env::var_os("ZEROCOPY_CLIPS").map(PathBuf::from) else {
        return Err(format!("{SKIP}set ZEROCOPY_CLIPS to the clip directory"));
    };
    let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
    let eight = units(&clips.join("1440p120-8.h265au"), FRAMES)?;
    let ten = units(&clips.join("1440p120-10.h265au"), FRAMES)?;
    let rewrite = |how: fn(&[u8]) -> Result<Vec<u8>, String>| {
        let mut changed = 0;
        let units = eight
            .iter()
            .map(|unit| {
                edit(unit, how).map(|(unit, n)| {
                    changed += n;
                    unit
                })
            })
            .collect::<Result<Vec<_>, _>>()?;
        if changed == 0 {
            return Err("found no SPS to rewrite".to_string());
        }
        Ok(units)
    };
    let [plain_path, ten_path, cropped_path, wide_path] =
        ["plain", "ten", "cropped", "wide"].map(|n| dir.path().join(n));
    write(&plain_path, &eight)?;
    write(&ten_path, &ten)?;
    write(&cropped_path, &rewrite(crop_sps)?)?;
    write(&wide_path, &rewrite(wide_sps)?)?;

    for sub in ["data", "plugins"] {
        std::fs::create_dir(dir.path().join(sub)).map_err(|e| e.to_string())?;
    }

    let mut detail = Vec::new();
    // The control: the unchanged 8-bit clip goes direct from start to end.
    let run = play(dir.path(), &plain_path, "hevc", "require")?;
    let drawn = run.closed("drawn");
    if run.code != Some(0)
        || run.lines("[zerocopy] enabled ").len() != 1
        || !run.lines("[zerocopy] fallback ").is_empty()
        || drawn.is_none_or(|n| n == 0)
        || run.closed("imported") != drawn
        || run.closed("live") != Some(0)
        || run.closed("owners_created") != run.closed("owners_destroyed")
    {
        return Err(format!(
            "8-bit require: exit {:?}: {}",
            run.code,
            run.tail()
        ));
    }
    detail.push(format!(
        "8bit=direct(drawn={}/{FRAMES} live=0)",
        drawn.unwrap()
    ));

    let copy = play(dir.path(), &wide_path, "hevc", "1")?;
    detail.push(copied("bt2020", &copy, &["metadata"])?);
    detail.push(required(
        "bt2020",
        &play(dir.path(), &wide_path, "hevc", "require")?,
    )?);

    // A switch to BT.2020 part way: direct up to the key frame, copied after.
    let mut switching = units(&clips.join("1440p120-8.h265au"), SWITCH + FRAMES)?;
    let mut changed = 0;
    for unit in &mut switching[SWITCH..] {
        let (wide, n) = edit(unit, wide_sps)?;
        *unit = wide;
        changed += n;
    }
    if changed == 0 {
        return Err("found no SPS at the switch".into());
    }
    let switch_path = dir.path().join("switch");
    write(&switch_path, &switching)?;
    let run = play(dir.path(), &switch_path, "hevc", "1")?;
    let lines = run.lines("[zerocopy] fallback ");
    let (drawn, copies) = (run.closed("drawn"), run.closed("fallback"));
    if run.code != Some(0)
        || lines.len() != 1
        || !lines[0].contains("reason=metadata")
        || drawn != Some(SWITCH as u64)
        || copies != Some(FRAMES as u64)
        || run.closed("live") != Some(0)
    {
        return Err(format!(
            "switch: exit {:?}, want {SWITCH} drawn then {FRAMES} copied: {lines:?} {}",
            run.code,
            run.tail()
        ));
    }
    detail.push(format!("switch=direct({SWITCH})+copied({FRAMES})"));
    detail.push(required(
        "switch",
        &play(dir.path(), &switch_path, "hevc", "require")?,
    )?);

    // A filter reads the pictures' planes, so every one of them is copied.
    let mode = "2560x1440x120";
    let flags = ["--grayscale"];
    let run = play_with(dir.path(), &plain_path, "hevc", "1", mode, &flags)?;
    let copy = copied("filter", &run, &["setup"])?;
    if run.closed("imported") != Some(0) || run.closed("fallback") != Some(FRAMES as u64) {
        return Err(format!("filter: {}", run.tail()));
    }
    detail.push(copy);
    detail.push(required(
        "filter",
        &play_with(dir.path(), &plain_path, "hevc", "require", mode, &flags)?,
    )?);

    // VideoToolbox applies the cropping itself, so the decoder sees a smaller
    // whole picture and there is nothing to fall back from. The design
    // expected a copy with one `metadata` line.
    let run = play_mode(
        dir.path(),
        &cropped_path,
        "hevc",
        "require",
        "2558x1440x120",
    )?;
    if run.code != Some(0)
        || run.closed("drawn").is_none_or(|n| n == 0)
        || run.closed("imported") != run.closed("drawn")
        || run.closed("live") != Some(0)
    {
        return Err(format!("cropped: exit {:?}: {}", run.code, run.tail()));
    }
    detail.push(format!(
        "cropped=direct(2558x1440 drawn={}, no fallback)",
        run.closed("drawn").unwrap()
    ));

    // The built-in renderer takes no 10-bit on any path, so zero-copy can only
    // be asked to leave that refusal as it is.
    let refusal = |run: &Run| run.lines("The built-in SDL renderer supports 8-bit").len();
    for zero_copy in ["0", "1", "require"] {
        let run = play(dir.path(), &ten_path, "hevc10", zero_copy)?;
        if run.code != Some(1) || refusal(&run) != 1 {
            return Err(format!(
                "10-bit with {zero_copy}: exit {:?}: {}",
                run.code,
                run.tail()
            ));
        }
    }
    detail.push("10bit=refused-by-builtin-renderer(0,1,require: exit 1)".into());
    Ok(detail.join(" "))
}
