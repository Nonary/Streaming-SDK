//! Reusable streaming client. Start with [Application] for the complete CLI or [Client] for embedding.
#![deny(unsafe_code, unsafe_op_in_unsafe_fn)]
#[allow(unsafe_code)]
#[cfg_attr(windows, path = "windows_audio.rs")]
mod audio;
#[cfg_attr(windows, allow(unsafe_code))]
mod calibration;
mod cli;
mod application;
pub use application::*;
use application::application;
mod plugins;
mod control;
#[allow(unsafe_code)]
mod desktop;
mod diagnostics;
mod incident;
mod storage;
#[allow(unsafe_code)]
#[cfg_attr(not(any(windows, target_os = "linux")), allow(dead_code))]
mod input;
#[allow(unsafe_code)]
mod local_audio;
mod rgb_oracle;
#[allow(unsafe_code)]
mod session;
#[allow(unsafe_code)]
mod video;
#[cfg(windows)]
#[allow(unsafe_code)]
mod windows_profile;

use std::{
    convert::Infallible,
    env,
    path::Path,
    process::ExitCode,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

pub const RUNTIME_VERSION: &str = env!("CARGO_PKG_VERSION");
pub use tsuki_sdk::{timing_feed, PresentHook, Submission, with_present_hook};

const USAGE: &str = "Usage: moonlight-7 <command>\n\
    modules list | modules status|check|update|rollback ID\n\
    plugins manage COMMAND [ARGS]\n\
    plugins check-pacing [--require-timing-proposals]\n\
    plugins check-media\n\
    plugins list\n\
    plugins verify DIR TRUSTED-PUBLIC.pem\n\
    fixture\n\
    discover\n\
    probe IP[:PORT]\n\
    pair IP[:PORT] (terminal on Linux; enter generated PIN on host)\n\
    pair IP[:PORT] HOST-ID SHA256-FINGERPRINT\n\
    pair [IP[:PORT] | --search] (Windows GUI)\n\
    start (IP[:PORT] | --search) APP-ID-OR-TITLE (Windows GUI)\n\
    list IP[:PORT]\n\
    list-apps IP[:PORT]\n\
    quit IP[:PORT] (paired hosts)\n\
    quit --search (Windows GUI)\n\
    resume-status IP[:PORT]\n\
    stream ADDRESS APP-ID [--launch | --resume] [--profile=CODEC] [--repair-tolerance-us=US (Linux)] [--presentation=MODE,VSYNC,PACING] [--stats] [--timing-feed=NEW-FILE] [--trace-dir=DIR] [--stats-layout=JSON-FILE] [--mode=WIDTHxHEIGHTxFPS] [--bitrate=KBPS] [--audio | --channels=N | --channel-mask=MASK] [--verify-rgb] [--vaapi[=DEVICE]] [--wayland-feedback] [--ultra-low-latency | --fixed-composition-control (Windows only)] [--managed-plugins] [--grayscale | --post-process=DIR --plugin-key=TRUSTED-PUBLIC.pem] [--pad-map=DIR (Linux or Windows, requires --plugin-key)] [--overlay]\n\
    demo-video [--timing-feed=NEW-FILE] [--trace-dir=DIR] [--stats-layout=JSON-FILE] [--stats] [--overlay] [--pacing-sweep] [--check-backbuffer] [--presentation=MODE,VSYNC,PACING --vrr=SETTINGS --decoder=POLICY --ultra-low-latency | --fixed-composition-control]\n\
    video-fixture LENGTH-PREFIXED-VIDEO [--profile=CODEC] [--vaapi[=DEVICE]] [--wayland-feedback] [--managed-plugins] [--grayscale | --post-process=DIR --plugin-key=TRUSTED-PUBLIC.pem] [--overlay]\n\
    data-stream-v1 audio-output|data-output\n\
    audio-fixture";

struct FixtureFrame {
    sequence: u8,
    row: [u8; 4],
}

struct SkipRepeat(Option<u8>);

impl PresentHook<FixtureFrame, Infallible> for SkipRepeat {
    fn submit(
        &mut self,
        frame: FixtureFrame,
        next: impl FnOnce(FixtureFrame) -> std::result::Result<Submission, Infallible>,
    ) -> std::result::Result<Submission, Infallible> {
        if self.0 == Some(frame.sequence) {
            return Ok(Submission::Skipped);
        }
        let sequence = frame.sequence;
        let outcome = next(frame)?;
        if outcome == Submission::Accepted {
            self.0 = Some(sequence);
        }
        Ok(outcome)
    }
}

fn fixture() -> bool {
    let mut observed = Vec::with_capacity(3);
    let mut skipped = 0;
    {
        let sink = |frame: FixtureFrame| {
            observed.push(frame.row);
            Ok(Submission::Accepted)
        };
        let mut submit = with_present_hook(sink, SkipRepeat(None));
        for sequence in [0_u8, 1, 1, 2] {
            let mut row = [0; 4];
            row[usize::from(sequence)] = 1;
            if submit(FixtureFrame { sequence, row }) == Ok(Submission::Skipped) {
                skipped += 1;
            }
        }
    }
    println!(
        "offline fixture: memory sink accepted {}, hook skipped {skipped}",
        observed.len()
    );
    observed == [[1, 0, 0, 0], [0, 1, 0, 0], [0, 0, 1, 0]] && skipped == 1
}

static CLI: AtomicBool = AtomicBool::new(false);

fn backend_main() -> ExitCode {
    CLI.store(true, Ordering::Relaxed);
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            match env::args_os().nth(1).and_then(|cmd| cmd.into_string().ok()).as_deref() {
                Some("stream") => incident::emit(incident::Level::Error, "stream.run", "Stream failed", error, "Local stream stopped"),
                Some("--local-audio-worker") => incident::emit(incident::Level::Error, "audio.sink", "Local audio worker failed", error, "Local audio output stopped"),
                _ => eprintln!("{}: {error}", application().id),
            }
            ExitCode::FAILURE
        }
    }
}

fn stats_layout(path: &str) -> control::Result<tsuki_sdk::timing_feed::StatsLayout> {
    use std::io::Read;
    let mut bytes = Vec::new();
    std::fs::File::open(path)?.take(4097).read_to_end(&mut bytes)?;
    Ok(tsuki_sdk::timing_feed::StatsLayout::parse(&bytes)?)
}

fn usage() -> String {
    USAGE.replace("moonlight-7", application().id)
}

fn run() -> control::Result<()> {
    let args: Vec<String> = env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    match args.as_slice() {
        [] | ["--help" | "-h"] => println!("{}", usage()),
        ["modules", "list"] => plugins::packaged::module_command("list", "")?,
        ["modules", action, id] => plugins::packaged::module_command(action, id)?,
        ["data-stream-v1", target] => plugins::native::extra::transfer(target)?,
        ["plugins", "manage", args @ ..] => plugins::protocol::run(args)?,
        #[cfg(any(windows, target_os = "linux"))]
        ["plugins", "check-pacing"] => video::check_pacing_provider(false)?,
        #[cfg(any(windows, target_os = "linux"))]
        ["plugins", "check-pacing", "--require-timing-proposals"] => video::check_pacing_provider(true)?,
        ["plugins", "check-media"] => plugins::native::check_media()?,
        ["plugins", "list"] => {
            for m in plugins::core() { println!("{}\t{}\tcore\t{}", m.id, m.contract, m.version.as_deref().unwrap_or("unreported")); }
        }
        ["plugins", "verify", dir, key] => {
            let module = plugins::verify(Path::new(dir), Path::new(key))?;
            println!("{}\t{}\tverified", module.id, module.operation.contract());
        }
        ["fixture"] if fixture() => {}
        ["fixture"] => return Err("unexpected fixture output".into()),
        #[cfg(any(windows, target_os = "linux"))]
        ["input-status"] => {
            let source = input::status()?.ok_or("No mapped gamepad connected")?;
            println!("{source}: controller connected");
        }
        ["export-vrr", root] => println!("{}", diagnostics::export(Path::new(root))?.display()),
        ["pair"] | ["pair", "--search"] | ["start", _, _] | ["quit", "--search"] => {
            cli::assist(&args)?;
        }
        #[cfg(windows)]
        ["pair", _] if application().launcher.is_some() => cli::assist(&args)?,
        [cmd, ..] if session::host_operation(cmd) => session::command(&args)?,
        ["stream", addr, app, flags @ ..] => {
            let mut options = session::Options::default();
            options.pad.force = cfg!(windows);
            let mut selection = plugins::Selection::default();
            let mut launcher_pipe = false;
            for flag in flags {
                if selection.accept(flag)? {
                    continue;
                }
                match *flag {
                    _ if options.invocation.is_none()
                        && flag.starts_with("--invocation=")
                        && flag.len() <= 16384 =>
                    {
                        options.invocation = Some(hex::decode(&flag[13..])?);
                    }
                    "--launcher-pipe" if !launcher_pipe => launcher_pipe = true,
                    _ if cfg!(any(windows, target_os = "linux"))
                        && options.presentation.is_none()
                        && flag.starts_with("--presentation=") =>
                    {
                        options.presentation = Some(video::Presentation::parse(&flag[15..])?)
                    }
                    _ if cfg!(windows)
                        && options.decoder_policy.is_none()
                        && flag.starts_with("--decoder=") =>
                    {
                        options.decoder_policy = Some(video::DecoderPolicy::parse(&flag[10..])?)
                    }
                    _ if cfg!(any(windows, target_os = "linux"))
                        && options.trace_dir.is_none()
                        && flag.starts_with("--trace-dir=") =>
                    {
                        let path = Path::new(&flag[12..]);
                        if !path.is_absolute() {
                            return Err("diagnostics requires an absolute local directory".into());
                        }
                        options.trace_dir = Some(path.to_owned());
                    }
                    _ if options.mode.is_none() && flag.starts_with("--mode=") => {
                        options.mode = Some(video::Mode::parse(&flag[7..])?);
                    }
                    _ if options.pace.is_none() && flag.starts_with("--packet-pace=") => {
                        options.pace = Some(flag[14..].parse()?)
                    }
                    _ if options.bitrate_kbps.is_none() && flag.starts_with("--bitrate=") => {
                        options.bitrate_kbps = Some(flag[10..].parse()?);
                    }
                    _ if options.library_host.is_none() && flag.starts_with("--library-host=") => {
                        options.library_host = Some(String::from_utf8(hex::decode(&flag[15..])?)?);
                    }
                    "--launch" | "--resume" if options.resume_requested.is_none() => {
                        options.resume_requested = Some(*flag == "--resume");
                    }
                    "--verify-rgb" if !options.verify_rgb => options.verify_rgb = true,
                    #[cfg(target_os = "linux")]
                    _ if options.repair_tolerance_us.is_none()
                        && let Some(value) = flag.strip_prefix("--repair-tolerance-us=") =>
                    {
                        let us: u32 = value.parse()?;
                        if !(250..=2000).contains(&us) || us % 250 != 0 {
                            return Err("invalid frame smoothing tolerance".into());
                        }
                        options.repair_tolerance_us = Some(us);
                    }
                    _ if cfg!(any(windows, target_os = "linux")) && options.vrr.is_none() && flag.starts_with("--vrr=") => {
                        options.vrr = Some(video::VrrSettings::parse(&flag[6..])?);
                    }
                    _ if matches!(options.decoder, video::DecodePreference::Software)
                        && options.profile_name.is_none()
                        && let Some(name) = flag.strip_prefix("--profile=") =>
                    {
                        options.profile_name = Some(name.to_owned());
                    }
                    a if (cfg!(windows) || (cfg!(target_os = "linux") && a == "--ultra-low-latency")) && options.ultra_low_latency == video::Ullm::Off
                        && let Some(mode) = video::Ullm::parse(a) => options.ultra_low_latency = mode,
                    "--overlay" if !options.overlay => options.overlay = true,
                    a if a.starts_with("--channels=") && options.channels.is_none() && options.channel_layout.is_none() => {
                        options.channels = Some(a[11..].parse()?);
                    }
                    a if a.starts_with("--channel-mask=") && options.channels.is_none() && options.channel_layout.is_none() => {
                        options.channel_layout = Some(a[15..].to_owned());
                    }
                    a if a.starts_with("--desktop=") => {
                        options.desktop = crate::desktop::Intent::parse(&a[10..])
                            .ok_or("invalid mouse and keyboard request")?
                    }
                    a if a.starts_with("--pad=") => {
                        options.pad = crate::input::Intent::parse(&a[6..])
                            .ok_or("invalid controller request")?
                    }
                    a if cfg!(any(windows, target_os = "linux")) && a.starts_with("--stats-layout=") => {
                        options.layout = stats_layout(&a[15..])?;
                        options.stats = true;
                    }
                    a if cfg!(any(windows, target_os = "linux")) && options.timing_file.is_none() && a.starts_with("--timing-feed=") => {
                        options.timing_file = Some(Path::new(&a[14..]).to_owned());
                    }
                    "--stats" => options.stats = true,
                    "--host-speakers" => options.host_speakers = true,
                    "--mute-inactive" => options.mute_inactive = true,
                    "--optimize" => options.optimize = true,
                    "--audio" if !options.stereo => options.stereo = true,
                    "--wayland-feedback" if !options.wayland_feedback => {
                        options.wayland_feedback = true
                    }
                    _ if matches!(options.decoder, video::DecodePreference::Software) && options.profile_name.is_none() => {
                        options.decoder = video::vaapi_option(flag).ok_or_else(usage)?;
                    }
                    _ => return Err(usage().into()),
                }
            }
            application::configure(&mut options, selection)?;
            let stop = interrupt()?;
            if launcher_pipe {
                options.launcher_handoff = true;
                // This child owns one session. A closed launcher pipe is also a
                // local disconnect, never permission to cancel a host game.
                let token = Arc::clone(&stop);
                std::thread::Builder::new()
                    .name("launcher-lifetime".into())
                    .spawn(move || {
                        use std::io::Read;
                        let mut byte = [0];
                        let _ = std::io::stdin().read(&mut byte);
                        token.store(true, Ordering::Release);
                    })?;
            }
            session::stream(
                addr,
                app,
                &stop,
                options,
            )?;
        }
        ["--local-audio-worker", ch] => local_audio::sink(ch.parse()?)?,
        ["--audio-worker"] => audio::sink_process()?,
        ["audio-fixture"] => audio::fixture(interrupt()?.as_ref())?,
        ["demo-video", flags @ ..] => {
            let mut config = video::OutputConfig::default();
            let mut check = false;
            let mut graph = false;
            let mut sweep = false;
            let mut stats = false;
            let mut timing_file = None;
            let mut trace_dir = None;
            for flag in flags {
                if *flag == "--check-backbuffer" && cfg!(windows) {
                    check = true;
                } else if cfg!(any(windows, target_os = "linux")) && let Some(p) = flag.strip_prefix("--stats-layout=") {
                    config.layout = stats_layout(p)?;
                    stats = true;
                } else if cfg!(any(windows, target_os = "linux")) && timing_file.is_none() && let Some(p) = flag.strip_prefix("--timing-feed=") {
                    timing_file = Some(Path::new(p));
                } else if cfg!(windows) && trace_dir.is_none() && let Some(p) = flag.strip_prefix("--trace-dir=") {
                    if !Path::new(p).is_absolute() {
                        return Err("diagnostics requires an absolute local directory".into());
                    }
                    trace_dir = Some(Path::new(p));
                } else if *flag == "--overlay" {
                    graph = true;
                } else if *flag == "--pacing-sweep" && cfg!(windows) {
                    sweep = true;
                } else if *flag == "--stats" {
                    stats = true;
                } else if let Some(value) = flag.strip_prefix("--presentation=") {
                    config.presentation = Some(video::Presentation::parse(value)?);
                } else if let Some(value) = flag.strip_prefix("--vrr=") {
                    config.vrr = Some(video::VrrSettings::parse(value)?);
                } else if (cfg!(windows) || (cfg!(target_os = "linux") && *flag == "--ultra-low-latency")) && config.ultra_low_latency == video::Ullm::Off && let Some(mode) = video::Ullm::parse(flag) {
                    config.ultra_low_latency = mode;
                } else if let Some(value) = flag.strip_prefix("--decoder=") {
                    config.decoder = video::DecoderPolicy::parse(value)?;
                } else { return Err(usage().into()); }
            }
            video::demo(&interrupt()?, config, check, stats, graph, sweep, trace_dir, timing_file.map(diagnostics::feed::Feed::open).transpose()?)?;
        }
        ["video-fixture", path, flags @ ..] => {
            let mut decoder = video::DecodePreference::Software;
            let mut overlay = false;
            let mut selection = plugins::Selection::default();
            let mut feedback = false;
            let mut mode = None;
            for flag in flags {
                if selection.accept(flag)? { continue; }
                match *flag {
                    _ if matches!(decoder, video::DecodePreference::Software)
                        && let Some(name) = flag.strip_prefix("--profile=") =>
                    {
                        decoder = video::DecodePreference::explicit(name)?;
                    }
                    _ if mode.is_none() && flag.starts_with("--mode=") => {
                        mode = Some(video::Mode::parse(&flag[7..])?)
                    }
                    "--overlay" if !overlay => overlay = true,
                    "--wayland-feedback" if !feedback => feedback = true,
                    _ if matches!(decoder, video::DecodePreference::Software) => {
                        decoder = video::vaapi_option(flag).ok_or_else(usage)?;
                    }
                    _ => return Err(usage().into()),
                }
            }
            let (selected, _) = selection.resolve(false)?;
            video::fixture(
                Path::new(path),
                &interrupt()?,
                &decoder,
                mode.unwrap_or_default(),
                feedback,
                selected.filter,
                overlay,
            )?;
        }
        _ => return Err(usage().into()),
    }
    Ok(())
}

fn interrupt() -> control::Result<Arc<AtomicBool>> {
    let signal = Arc::new(AtomicBool::new(false));
    let observer = Arc::clone(&signal);
    ctrlc::set_handler(move || observer.store(true, Ordering::Release))?;
    Ok(signal)
}
