//! Reusable streaming client. Start with [Application] for the complete CLI or [Client] for embedding.
#![deny(unsafe_code, unsafe_op_in_unsafe_fn)]
#[allow(unsafe_code)]
#[cfg(legacy_stereo)]
mod audio;
#[allow(unsafe_code)]
mod audio_fixture;
#[cfg(target_os = "android")]
#[allow(unsafe_code)]
mod android;
mod calibration;
mod cli;
mod application;
pub use application::*;
mod stream;
pub use stream::{PostProcess, Stream, VaapiDevice};
mod fixture_options;
pub use fixture_options::FixtureOptions;
use application::application;
mod plugins;
mod control;
mod hosts;
mod browse;
pub use hosts::*;
#[allow(unsafe_code)]
mod desktop;
mod diagnostics;
mod incident;
mod storage;
#[allow(unsafe_code)]
#[cfg_attr(not(streaming_media), allow(dead_code))]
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

const USAGE: &str = "Usage: {program} <command>\n\
    modules list | modules status|check|update|rollback ID\n\
    plugins manage COMMAND [ARGS]\n\
    plugins check-pacing [--require-timing-proposals]\n\
    plugins check-media\n\
    plugins list\n\
    plugins verify DIR TRUSTED-PUBLIC.pem\n\
    fixture\n\
    discover\n\
    probe IP[:PORT]\n\
    pair IP[:PORT] (enter the displayed PIN on the host)\n\
    pair IP[:PORT] HOST-ID SHA256-FINGERPRINT\n\
    pair [IP[:PORT] | --search] (configured Windows launcher)\n\
    start (IP[:PORT] | --search) APP-ID-OR-TITLE (configured Windows launcher)\n\
    list IP[:PORT]\n\
    list-apps IP[:PORT]\n\
    quit IP[:PORT] (paired hosts)\n\
    quit --search (configured Windows launcher)\n\
    resume-status IP[:PORT]\n\
    stream ADDRESS APP-ID [--launch | --resume] [--profile=CODEC] [--mode=WIDTHxHEIGHTxFPS]
      [--decoder=auto|software|hardware] [--packet-pace=MBPS] [--bitrate=KBPS]
      [--presentation=MODE,VSYNC,PACING] [--vrr=SETTINGS] [--ultra-low-latency | --fixed-composition-control (Windows)]
      [--stats] [--overlay] [--stats-layout=JSON-FILE] [--timing-feed=NEW-FILE] [--trace-dir=DIR]
      [--audio | --channels=N | --channel-mask=MASK] [--host-speakers] [--mute-inactive] [--optimize]
      [--pad=SWAP,FORCE,BACKGROUND,MOUSE] [--desktop=ABSOLUTE,SWAP,REVERSE,GRAB,TRACKPAD]
      [--managed-plugins] [--grayscale | --post-process=DIR --plugin-key=TRUSTED-PUBLIC.pem]
      [--pad-map=DIR (requires --plugin-key)]
      SDL options [--repair-tolerance-us=US] [--verify-rgb] Linux options [--vaapi[=DEVICE]] [--wayland-feedback]\n\
    demo-video [--timing-feed=NEW-FILE] [--trace-dir=DIR] [--stats-layout=JSON-FILE] [--stats] [--overlay] [--pacing-sweep] [--check-backbuffer] [--presentation=MODE,VSYNC,PACING --vrr=SETTINGS --decoder=POLICY --ultra-low-latency | --fixed-composition-control]\n\
    video-fixture LENGTH-PREFIXED-VIDEO [--mode=WIDTHxHEIGHTxFPS] [--decoder=auto|software|hardware] [--profile=CODEC] [--vaapi[=DEVICE] (Linux)] [--wayland-feedback (Linux)] [--managed-plugins] [--grayscale | --post-process=DIR --plugin-key=TRUSTED-PUBLIC.pem] [--overlay]\n\
    data-stream-v1 audio-output|data-output\n\
    audio-fixture [--channels=2]";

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
    // A modular launcher preserves its public name in argv[0]. Only display it.
    let arg0 = env::args_os().next();
    let name = arg0
        .as_deref()
        .map(Path::new)
        .and_then(if cfg!(windows) { Path::file_stem } else { Path::file_name })
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty());
    USAGE.replace("{program}", name.unwrap_or_else(|| application().id))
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
        #[cfg(streaming_media)]
        ["plugins", "check-pacing"] => video::check_pacing_provider(false)?,
        #[cfg(streaming_media)]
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
        #[cfg(sdl_controllers)]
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
            let options = Stream::cli(flags)?;
            let stop = interrupt()?;
            if options.launcher_handoff {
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
            session::stream(addr, app, &stop, options)?;
        }
        ["--local-audio-worker", ch] => local_audio::sink(ch.parse()?)?,
        #[cfg(legacy_stereo)]
        ["--audio-worker"] => audio::sink_process()?,
        #[cfg(legacy_stereo)]
        ["audio-fixture"] => audio::fixture(interrupt()?.as_ref())?,
        #[cfg(not(legacy_stereo))]
        ["audio-fixture"] => local_audio::fixture(interrupt()?.as_ref())?,
        ["audio-fixture", "--channels=2"] => local_audio::fixture(interrupt()?.as_ref())?,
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
                } else if cfg!(streaming_media) && let Some(p) = flag.strip_prefix("--stats-layout=") {
                    config.layout = stats_layout(p)?;
                    stats = true;
                } else if cfg!(streaming_media) && timing_file.is_none() && let Some(p) = flag.strip_prefix("--timing-feed=") {
                    timing_file = Some(Path::new(p));
                } else if cfg!(streaming_media) && trace_dir.is_none() && let Some(p) = flag.strip_prefix("--trace-dir=") {
                    stream::validate_trace_dir(Path::new(p))?;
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
            video::demo(&interrupt()?, config, check, stats, graph, sweep, trace_dir, timing_file)?;
        }
        ["video-fixture", path, flags @ ..] => {
            let (request, selection) = FixtureOptions::cli(flags)?;
            request.play(Path::new(path), &interrupt()?, Some(selection))?;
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
