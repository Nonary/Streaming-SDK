//! Reusable streaming client. Start with [Application] for the complete CLI or [Client] for embedding.
#![deny(unsafe_code, unsafe_op_in_unsafe_fn)]
#[cfg(target_os = "android")]
#[allow(unsafe_code)]
mod android;
mod application;
#[allow(unsafe_code)]
#[cfg(legacy_stereo)]
mod audio;
#[allow(unsafe_code)]
mod audio_fixture;
mod calibration;
mod cli;
pub use application::*;
mod stream;
pub use stream::{PostProcess, Stream, VaapiDevice};
mod fixture_options;
use application::application;
pub use fixture_options::FixtureOptions;
mod browse;
mod control;
mod hosts;
#[cfg(any(target_os = "linux", windows))]
mod library_view;
#[cfg(any(target_os = "linux", windows))]
pub use library_view::{LibraryDecoration, LibraryTitle, project_library};
#[cfg(any(windows, test))]
mod launcher_worker;
mod plugins;
pub use hosts::*;
#[cfg(any(target_os = "linux", windows, target_os = "macos"))]
pub use plugins::native::protocol::peer::{
    ProtocolPeer, ProtocolRequest, ProtocolRevocation, install_protocol_peer_resolver,
};
#[allow(unsafe_code)]
mod desktop;
mod diagnostics;
pub(crate) use streaming_client_plugins::incident;
#[allow(unsafe_code)]
#[cfg_attr(not(streaming_media), allow(dead_code))]
mod input;
#[allow(unsafe_code)]
mod local_audio;
mod rgb_oracle;
#[allow(unsafe_code)]
mod session;
mod storage;
#[allow(unsafe_code)]
mod video;
mod viewer;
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

pub use streaming_client_sdk::{cooperative, participation};
static HOOKS: std::sync::OnceLock<participation::ViewerHooks> = std::sync::OnceLock::new();
// Per-attempt plans are secondary to any linked application policy.
fn viewer_constraints(
    extra: Option<&participation::ViewerHooks>,
) -> Option<(
    &participation::ViewerHooks,
    Option<&participation::ViewerHooks>,
)> {
    match HOOKS.get() {
        Some(primary) => Some((primary, extra)),
        None => extra.map(|hooks| (hooks, None)),
    }
}
/// Install the trusted application's linked contributors once at startup.
/// Run the same registration before dispatching an audio worker entry point.
pub fn install_viewer_hooks(hooks: participation::ViewerHooks) -> Result<()> {
    HOOKS
        .set(hooks)
        .map_err(|_| "viewer hooks already installed".into())
}
/// Resolve contributions for a shell-owned surface. The shell owns activation.
pub fn ui_elements(surface: &str) -> Vec<participation::Element> {
    HOOKS.get().map_or_else(Vec::new, |h| h.elements(surface))
}

/// Dispatch a shell-selected action after checking it is still advertised.
pub fn activate_ui_element(surface: &str, id: &str) -> bool {
    HOOKS.get().is_some_and(|hooks| hooks.activate(surface, id))
}

pub const RUNTIME_VERSION: &str = env!("CARGO_PKG_VERSION");
pub use streaming_client_sdk::{PresentHook, Submission, timing_feed, with_present_hook};

const USAGE: &str = "Usage: {program} <command>\n\
    modules list | modules status|check|update|rollback ID\n\
    modules updater status|tick|check|update|rollback|policy [ID_OR_MODE]\n\
    modules updater channel stable|pre-release\n\
    plugins manage COMMAND [ARGS]\n\
    plugins check-pacing [--require-timing-proposals]\n\
    plugins check-workers\n\
    plugins check-media\n\
    plugins lock [COMMIT]\n\
    plugins list\n\
    plugins connected-v1 inspect FILE | plugins connected-v1 run FILE RECEIPT COMMAND TARGET [APP] (Linux, Windows, macOS)\n\
    plugins peers-v1 inspect FILE | plugins peers-v1 run FILE APPROVED_RECEIPT (Linux, Windows)\n\
    plugins peers-v1 library FILE APPROVED_RECEIPT [and FILE APPROVED_RECEIPT]... (approved display rows on stdin)\n\
    plugins peers-v1 limits FILE APPROVED_RECEIPT AXES [and FILE APPROVED_RECEIPT AXES]... preview KBPS STEP HORIZON_US\n\
    plugins peers-v1 limits FILE APPROVED_RECEIPT AXES [and FILE APPROVED_RECEIPT AXES]... stream CONFIRMATION ADDRESS APP-ID [STREAM OPTIONS]\n\
        AXES = transport, pacing or both. Linux and Windows only.\n\
    plugins peers-v1 stream FILE APPROVED_RECEIPT ADDRESS APP-ID [STREAM OPTIONS] (Linux, Windows)\n\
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
    stream ADDRESS APP-ID [--launch | --resume] [--display-name=SCREEN (Linux)] [--display-origin=X,Y (Linux)] [--profile=CODEC] [--mode=WIDTHxHEIGHTxFPS]
      [--decoder=auto|software|hardware] [--packet-pace=MBPS] [--bitrate=KBPS]
      [--presentation=MODE,VSYNC,PACING] [--vrr=SETTINGS] [--ultra-low-latency | --fixed-composition-control (Windows)]
      [--stats] [--overlay] [--stats-layout=JSON-FILE] [--timing-feed=NEW-FILE] [--trace-dir=DIR]
      [--audio | --channels=N | --channel-mask=MASK] [--host-speakers] [--mute-inactive] [--optimize]
      [--pad=SWAP,FORCE,BACKGROUND,MOUSE] [--desktop=ABSOLUTE,SWAP,REVERSE,GRAB,TRACKPAD]
      [--managed-plugins] [--grayscale | --post-process=DIR --plugin-key=TRUSTED-PUBLIC.pem]
      [--pad-map=DIR (requires --plugin-key)]
      SDL options [--repair-tolerance-us=US] [--verify-rgb] Linux options [--vaapi[=DEVICE]] [--wayland-feedback]\n\
    demo-video [--timing-feed=NEW-FILE] [--trace-dir=DIR] [--stats-layout=JSON-FILE] [--stats] [--overlay] [--pacing-sweep] [--check-backbuffer] [--presentation=MODE,VSYNC,PACING --vrr=SETTINGS --decoder=POLICY --ultra-low-latency | --fixed-composition-control]\n\
    video-fixture LENGTH-PREFIXED-VIDEO [--planar-only | --absolute-pacing] [--benchmark-seconds=1..600] [--stats] [--presentation=MODE,VSYNC,PACING] [--mode=WIDTHxHEIGHTxFPS] [--decoder=auto|software|hardware] [--profile=CODEC] [--vaapi[=DEVICE] (Linux)] [--wayland-feedback (Linux)] [--managed-plugins] [--grayscale | --post-process=DIR --plugin-key=TRUSTED-PUBLIC.pem] [--overlay]\n\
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
            match env::args_os()
                .nth(1)
                .and_then(|cmd| cmd.into_string().ok())
                .as_deref()
            {
                Some("stream") => incident::emit(
                    incident::Level::Error,
                    "stream.run",
                    "Stream failed",
                    error,
                    "Local stream stopped",
                ),
                Some("--local-audio-worker") => incident::emit(
                    incident::Level::Error,
                    "audio.sink",
                    "Local audio worker failed",
                    error,
                    "Local audio output stopped",
                ),
                _ => eprintln!("{}: {error}", application().id),
            }
            ExitCode::FAILURE
        }
    }
}

fn stats_layout(path: &str) -> control::Result<streaming_client_sdk::timing_feed::StatsLayout> {
    use std::io::Read;
    let mut bytes = Vec::new();
    std::fs::File::open(path)?
        .take(4097)
        .read_to_end(&mut bytes)?;
    Ok(streaming_client_sdk::timing_feed::StatsLayout::parse(
        &bytes,
    )?)
}

fn usage() -> String {
    // A modular launcher preserves its public name in argv[0]. Only display it.
    let arg0 = env::args_os().next();
    let name = arg0
        .as_deref()
        .map(Path::new)
        .and_then(if cfg!(windows) {
            Path::file_stem
        } else {
            Path::file_name
        })
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty());
    USAGE.replace("{program}", name.unwrap_or_else(|| application().id))
}

fn run() -> control::Result<()> {
    let args: Vec<String> = env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    use plugins::native::protocol::peer::review;
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    let (args, peer_review) = match args.as_slice() {
        ["plugins", "connected-v1", "inspect", file] => return review::inspect(Path::new(file)),
        ["plugins", "connected-v1", "run", file, receipt, rest @ ..]
            if matches!(
                rest,
                ["probe" | "list-apps" | "resume-status", _] | ["stream", _, _]
            ) =>
        {
            (rest.to_vec(), Some((Path::new(*file), *receipt)))
        }
        ["plugins", "connected-v1", ..] => return Err(
            "expected plugins connected-v1 inspect FILE or run FILE RECEIPT COMMAND ADDRESS [APP]"
                .into(),
        ),
        _ => (args, None),
    };
    #[cfg(any(windows, target_os = "linux"))]
    enum Approval<'a> {
        Group(&'a Path, &'a str),
        Limits(session::limits::Reviews<'a>, &'a str),
    }
    #[cfg(any(windows, target_os = "linux"))]
    let (args, approved) = match args.as_slice() {
        ["plugins", "peers-v1", "limits", args @ ..] => {
            let (review, rest) = session::limits::Reviews::parse(args)?;
            match rest {
                ["preview", rate, step, horizon] => return review.preview(rate, step, horizon),
                ["stream", confirmed, address, app, flags @ ..] => {
                    if !plugins::authority::isolated() {
                        return Err("stream constraints require isolated core providers".into());
                    }
                    let mut stream = vec!["stream", *address, *app];
                    stream.extend_from_slice(flags);
                    (stream, Some(Approval::Limits(review, confirmed)))
                }
                _ => return Err(usage().into()),
            }
        }
        [
            "plugins",
            "peers-v1",
            "stream",
            file,
            receipt,
            address,
            app,
            flags @ ..,
        ] => {
            // Operator entry point only. No session option, provider message
            // or launcher command can request an approval or group deployment.
            if !plugins::authority::isolated() {
                return Err("peer streams require isolated core providers".into());
            }
            let mut stream = vec!["stream", *address, *app];
            stream.extend_from_slice(flags);
            (stream, Some(Approval::Group(Path::new(*file), receipt)))
        }
        ["plugins", "peers-v1", "library", args @ ..] => {
            return library_view::command(args);
        }
        ["plugins", "peers-v1", rest @ ..] => {
            return streaming_plugin_groups::command(application().id, rest);
        }
        _ => (args, None),
    };
    let _scope = plugins::authority::enter(&args)?;
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    if let (Some((file, receipt)), ["stream", address, app]) = (peer_review, args.as_slice()) {
        // A peer receipt is good for one session. No automatic Play retry
        // or transition to an ordinary provider after withdrawal.
        let options = Stream::cli(&[])?;
        return session::reviewed_stream(address, app, &interrupt()?, options, file, receipt);
    }
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    let _peer_grant = peer_review
        .map(|(file, receipt)| review::activate(file, receipt, &args))
        .transpose()?;
    if plugins::manager().run_command(&args)? || plugins::native::preflight(&args)? {
        return Ok(());
    }
    match args.as_slice() {
        [] | ["--help" | "-h"] => println!("{}", usage()),
        #[cfg(target_os = "linux")]
        ["--native-filter-worker"] => plugins::sandbox::worker::serve()?,
        #[cfg(windows)]
        ["--isolated-launcher" | "--isolated-launcher-smoke", id] => {
            launcher_worker::run(id, args[0] == "--isolated-launcher-smoke")?;
        }
        #[cfg(any(windows, target_os = "linux"))]
        ["plugins", "check-workers"] => plugins::sdk_worker::check()?,
        #[cfg(any(windows, target_os = "linux"))]
        ["plugins", "launcher-scene"] => {
            use std::io::Write;
            if let Some(scene) = plugins::manager().isolated_scene()? {
                #[cfg(target_os = "linux")]
                std::io::stdout().write_all(&scene)?;
                // AppContainer startup re-verifies and seals the scene itself.
                #[cfg(windows)]
                if !scene.is_empty() {
                    std::io::stdout().write_all(b"selected")?;
                }
            }
        }
        ["plugins", mode @ ("launcher-layout" | "launcher-input")] => {
            use std::io::{Read, Write};
            let mut request = Vec::new();
            std::io::stdin().take(65).read_to_end(&mut request)?;
            if request.len() > 64 {
                return Err("oversized launcher request".into());
            }
            let owner = if *mode == "launcher-layout" {
                "core.launcher-ui"
            } else {
                "core.launcher-input"
            };
            let mut worker = plugins::sdk_worker::Builtin::new(owner)?;
            std::io::stdout().write_all(&worker.request(&request, 512)?)?;
        }
        ["data-stream-v1", target] => plugins::native::extra::transfer(target)?,
        ["fixture"] if fixture() => {}
        ["fixture"] => return Err("unexpected fixture output".into()),
        #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
        [command @ ("ui-controllers-v1" | "ui-controllers-set-v1" | "ui-controller-policy-v1")] => {
            input::profile::command(command)?;
        }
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
                viewer::listen(Arc::clone(&stop))?;
            }
            let mut first = Some(options);
            plugins::launch::play(
                || {
                    #[allow(unused_mut)]
                    let mut options = match first.take() {
                        Some(options) => options,
                        None => Stream::cli(flags)?,
                    };
                    #[cfg(any(windows, target_os = "linux"))]
                    match &approved {
                        // A retry requires the same approved deployment and
                        // a fresh broker. No port or proposal survives it.
                        Some(Approval::Group(file, receipt)) => {
                            options.approve_peers(file, receipt)?
                        }
                        Some(Approval::Limits(review, confirmed)) => {
                            review.approve(confirmed, &mut options)?
                        }
                        None => {}
                    }
                    session::stream(addr, app, &stop, options)
                },
                |stage, seconds| {
                    println!("ui-stage {stage}");
                    for _ in 0..u64::from(seconds) * 10 {
                        if stop.load(Ordering::Acquire) {
                            return false;
                        }
                        std::thread::sleep(std::time::Duration::from_millis(100));
                    }
                    !stop.load(Ordering::Acquire)
                },
            )?;
        }
        ["--local-audio-worker", ch] => local_audio::sink(ch.parse()?, false)?,
        ["--local-audio-worker", ch, "--pcm"] => local_audio::sink(ch.parse()?, true)?,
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
                } else if cfg!(streaming_media)
                    && let Some(p) = flag.strip_prefix("--stats-layout=")
                {
                    config.layout = stats_layout(p)?;
                    stats = true;
                } else if cfg!(streaming_media)
                    && timing_file.is_none()
                    && let Some(p) = flag.strip_prefix("--timing-feed=")
                {
                    timing_file = Some(Path::new(p));
                } else if cfg!(streaming_media)
                    && trace_dir.is_none()
                    && let Some(p) = flag.strip_prefix("--trace-dir=")
                {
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
                } else if (cfg!(windows)
                    || (cfg!(target_os = "linux") && *flag == "--ultra-low-latency"))
                    && config.ultra_low_latency == video::Ullm::Off
                    && let Some(mode) = video::Ullm::parse(flag)
                {
                    config.ultra_low_latency = mode;
                } else if let Some(value) = flag.strip_prefix("--decoder=") {
                    config.decoder = video::DecoderPolicy::parse(value)?;
                } else {
                    return Err(usage().into());
                }
            }
            video::demo(
                &interrupt()?,
                config,
                check,
                stats,
                graph,
                sweep,
                trace_dir,
                timing_file,
            )?;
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

#[cfg(all(test, any(windows, target_os = "linux")))]
fn fixture_compiler() -> control::Result<std::process::Command> {
    let cc = env::var_os("CC").unwrap_or_else(|| if cfg!(windows) { "gcc" } else { "cc" }.into());
    let mut child = std::process::Command::new(&cc);
    // A packaged test can have a System32-only PATH. Give just its compiler
    // access to the specified toolchain's adjacent assembler and linker.
    if cfg!(windows)
        && let Some(bin) = Path::new(&cc).parent().filter(|p| p.is_absolute())
    {
        let path = env::var_os("PATH");
        let inherited = path.iter().flat_map(env::split_paths);
        child.env(
            "PATH",
            env::join_paths(std::iter::once(bin.to_owned()).chain(inherited))?,
        );
    }
    Ok(child)
}
