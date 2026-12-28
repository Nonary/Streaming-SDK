#[cfg(target_os = "linux")]
pub(crate) mod local;
#[cfg(windows)]
#[path = "video/local_windows.rs"]
pub(crate) mod local;
mod mode;
pub use mode::WindowMode;
pub use mode::{DecoderPolicy, MAX_PIXELS, Mode, Presentation, Ullm};
mod hud;
mod profile;
pub use profile::Profile;
#[cfg(windows)]
mod composition;
#[cfg(windows)]
mod dxgi;
#[cfg(linux_pyrowave)]
mod fsr_trace;
mod layers;
#[cfg(sdl_surface)]
mod surface;
#[cfg(sdl_surface)]
pub(crate) use surface::Required as ZeroCopyRequired;
#[cfg(streaming_media)]
mod timing_snapshot;
#[cfg(linux_pyrowave)]
mod vulkan;
#[cfg(all(test, target_os = "linux"))]
mod wayland_lifecycle;
#[cfg(linux_pyrowave)]
pub(crate) use fsr_trace::trace_ingress;
#[cfg(linux_pyrowave)]
pub(crate) use vulkan::Mastering;
#[cfg(any(streaming_media, test))]
mod drawing;
#[cfg(streaming_media)]
pub(crate) mod pacing_plugin;
mod providers;
#[cfg(sdl_presenter)]
mod sdl_hud;
#[cfg(sdl_presenter)]
mod smoothing;
#[cfg(sdl_presenter)]
mod wayland_pacing;
use crate::plugins::native::{Desktop, Factories, Factory, Instance, VideoDecoder};
pub(crate) use providers::Providers;
mod sweep;
mod timing;
pub(crate) const GRAYSCALE_MODULE: crate::plugins::Descriptor = Grayscale::MODULE;
pub(crate) const CORE_MODULES: &[crate::plugins::Descriptor] = &[
    Decoder::MODULE,
    GRAYSCALE_MODULE,
    #[cfg(not(windows))]
    SdlRenderer::MODULE,
    #[cfg(windows)]
    dxgi::Dxgi::MODULE,
];
use crate::{control::Result, rgb_oracle::Oracle};
use layers::{Grayscale, PostProcess, Renderer, SdlRenderer};
use sdl3::sys::pixels::{SDL_COLORSPACE_BT709_LIMITED, SDL_Colorspace};
use sdl3::{
    event::{Event, WindowEvent},
    keyboard::{Keycode, Mod},
    pixels::Color,
    render::{Canvas, Texture, create_renderer},
    video::Window,
};
#[cfg(sdl_presenter)]
use std::ffi::CString;
#[cfg(target_os = "linux")]
use std::path::PathBuf;
use std::{
    collections::{VecDeque, hash_map::DefaultHasher},
    ffi::{c_char, c_void},
    hash::{Hash, Hasher},
    io::{Read, Write},
    path::Path,
    ptr::NonNull,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use tsuki_sdk::{PresentHook, Submission, with_present_hook};

#[cfg(test)]
pub const WIDTH: u32 = 1280;
#[cfg(test)]
pub const HEIGHT: u32 = 720;
#[cfg(test)]
const LUMA_BYTES: usize = (WIDTH * HEIGHT) as usize;
#[cfg(test)]
const FRAME_BYTES: usize = LUMA_BYTES * 3 / 2;
pub const MAX_UNIT_BYTES: usize = 1024 * 1024;
// The live PyroWave transport accepts up to 4096 1024-byte packets.
// Keep the Annex B and digest fixture limits independent.
#[cfg(sdl_presenter)]
const MAX_PYRO_BYTES: usize = 4096 * 1024;
const QUEUE_ITEMS: usize = 4;
// Windows enforces the playout buffer by holding each picture on the
// playback thread, so the buffer waits here as encoded units: two at a
// two-frame allowance, three at four frames. Never let bytes overflow, and
// reset the chain, before the item count the controller's queue model uses.
#[cfg(windows)]
const QUEUE_BYTES: usize = QUEUE_ITEMS * MAX_UNIT_BYTES;
#[cfg(not(windows))]
const QUEUE_BYTES: usize = 2 * MAX_UNIT_BYTES;
const DISPLAY_START_BUDGET: Duration = Duration::from_secs(5);

unsafe extern "C" {
    fn ml_decoder_open(
        vaapi_path: *const c_char,
        native_hardware: i32,
        format: i32,
        width: u32,
        height: u32,
    ) -> *mut c_void;
    #[cfg(linked_decoder)]
    fn ml_decoder_colour(decoder: *const c_void, matrix: *mut i32, full_range: *mut i32);
    fn ml_decoder_surface_counts(decoder: *const c_void, acquired: *mut u64, released: *mut u64);
    fn ml_decoder_close(decoder: *mut c_void);
    fn ml_decoder_reset(decoder: *mut c_void);
    #[cfg(target_os = "android")]
    fn ml_decoder_drain(decoder: *mut c_void) -> i32;
    fn ml_decoder_send(
        decoder: *mut c_void,
        data: *const u8,
        len: i32,
        meta: *const FrameMeta,
    ) -> i32;
    #[cfg(streaming_media)]
    fn ml_stats_input(
        now: u64,
        seq: u32,
        rtp: u32,
        live: i32,
        host: u32,
        rtt: u32,
        variance: u32,
        bytes: u32,
        first: u64,
        assembled: u64,
    );
    fn ml_frame_clock() -> u64;
    #[cfg(any(windows, target_os = "macos", target_os = "android"))]
    fn ml_capture_clock_reset();
    fn ml_decoder_last_failure(decoder: *mut c_void) -> *const std::ffi::c_char;
    fn ml_decoder_receive(
        decoder: *mut c_void,
        output: *mut u8,
        len: i32,
        meta: *mut FrameMeta,
        packets: *const PyroPacket,
        packet_count: usize,
        critical_packets: u32,
    ) -> i32;
}

unsafe extern "C" {
    fn ml_feedback_open(window: *mut c_void, reset_on_suspend: i32) -> *mut c_void;
    fn ml_feedback_enable_logging(tracker: *mut c_void) -> i32;
    #[cfg(not(sdl_presenter))]
    fn ml_feedback_poll(tracker: *mut c_void);
    fn ml_feedback_suspend(tracker: *mut c_void);
    fn ml_feedback_resize(tracker: *mut c_void);
    fn ml_feedback_after_present(tracker: *mut c_void);
    fn ml_feedback_diagnostic(tracker: *mut c_void) -> i32;
    fn ml_feedback_request(tracker: *mut c_void, frame: u64);
    fn ml_feedback_close(tracker: *mut c_void);
}

struct WaylandFeedback(NonNull<c_void>);

impl WaylandFeedback {
    fn enable_logging(window: &Window, tracker: &mut Option<Self>) {
        // Keep any existing timing queue and pacing policy intact. An X11
        // policy still plans submissions even though it cannot report flips.
        if tracker.is_none() {
            let ptr = unsafe { ml_feedback_open(window.raw().cast(), 0) };
            *tracker = NonNull::new(ptr).map(Self);
        }
        if !tracker
            .as_ref()
            .is_some_and(|f| unsafe { ml_feedback_enable_logging(f.0.as_ptr()) != 0 })
        {
            eprintln!("[wayland] presentation feedback unavailable; continuing normal playback");
        }
    }
}

impl Drop for WaylandFeedback {
    fn drop(&mut self) {
        // SAFETY: playback drops its sole tracker before destroying the borrowed SDL window.
        unsafe { ml_feedback_close(self.0.as_ptr()) };
    }
}

pub(crate) use stream_compat::video::Packet as PyroPacket;

pub struct AccessUnit {
    pub data: Vec<u8>,
    pub(crate) pyro_packets: Vec<PyroPacket>,
    pub(crate) critical_packets: u32,
    pub idr: bool,
    pub sequence: u32,
    pub rtp: u32,
    pub source_us: u64,
    pub receive_us: u64,
    pub reassembled_us: u64,
    pub capture_host_us: u64,
    pub modeled_lead_us: u32,
    pub hdr: bool,
    pub full_range: bool,
    #[cfg(linux_pyrowave)]
    pub(crate) mastering: Option<Mastering>,
    pub arrived: Instant,
}

pub struct Queue {
    #[cfg(any(windows, target_os = "linux"))]
    pub(crate) local_picture: Option<Instant>,
    units: VecDeque<AccessUnit>,
    bytes: usize,
    generation: u64,
    needs_idr: bool,
    closed: bool,
    dropped: u64,
}

impl Default for Queue {
    fn default() -> Self {
        Self {
            #[cfg(any(windows, target_os = "linux"))]
            local_picture: None,
            units: VecDeque::with_capacity(QUEUE_ITEMS),
            bytes: 0,
            generation: 0,
            needs_idr: true,
            closed: false,
            dropped: 0,
        }
    }
}

impl Queue {
    pub fn empty(&self) -> bool {
        self.units.is_empty()
    }
    pub fn can_predict(&self) -> bool {
        !self.closed && !self.needs_idr && self.empty()
    }
    pub fn accepts_live(&mut self, len: usize, idr: bool, packet_count: usize) -> bool {
        #[cfg(sdl_presenter)]
        if packet_count != 0 {
            if self.closed {
                return false;
            }
            if len == 0 || len > MAX_PYRO_BYTES || packet_count > 4096 || (self.needs_idr && !idr) {
                self.dropped += 1;
                return false;
            }
            // A timed hold can span three 4K pictures even at 120 Hz.
            // Share the existing worst-case two-picture allocation across
            // all four slots. Playback still expires stale pictures.
            while self.units.len() >= QUEUE_ITEMS || self.bytes + len > 2 * MAX_PYRO_BYTES {
                self.skip_picture("capacity");
            }
            return true;
        }
        #[cfg(not(sdl_presenter))]
        let _ = packet_count;
        self.accepts(len, idr)
    }
    // Reserve before copying native data. Queue and current unit have independent
    // caps. One producer and one consumer share this short critical section.
    pub fn accepts(&mut self, len: usize, idr: bool) -> bool {
        if self.closed {
            return false;
        }
        if len == 0 || len > MAX_UNIT_BYTES {
            self.break_chain();
            self.dropped += 1;
            return false;
        }
        if self.units.len() == QUEUE_ITEMS || len + self.bytes > QUEUE_BYTES {
            self.break_chain();
        }
        if self.needs_idr && !idr {
            self.dropped += 1;
            return false;
        }
        true
    }

    pub fn push(&mut self, unit: AccessUnit) {
        debug_assert!(!self.needs_idr || unit.idr);
        self.needs_idr = false;
        self.bytes += unit.data.len();
        self.units.push_back(unit);
    }

    pub fn break_chain(&mut self) {
        self.dropped += self.units.len() as u64;
        self.units.clear();
        self.bytes = 0;
        self.generation = self.generation.wrapping_add(1);
        self.needs_idr = true;
    }

    // Each PyroWave access unit is independently reconstructed. Never spend
    // an entire GPU decode on a stale picture when a newer one is complete.
    pub fn pop_for_playback(
        &mut self,
        low_latency: bool,
        fps: i32,
        horizon_us: u64,
    ) -> Option<(u64, AccessUnit)> {
        if low_latency && fps > 0 {
            // Only extend admission for contiguous originals. A reset, older
            // provider or stale report keeps the one-period fallback.
            let period = Duration::from_micros(1_000_000 / fps as u64);
            let protected = period.max(Duration::from_micros(horizon_us.min(25_000)));
            while self.units.len() > 1
                && !self.units[0].pyro_packets.is_empty()
                && !self.units[1].pyro_packets.is_empty()
                && self.units[0].arrived.elapsed() >= period
            {
                if self.units[0].sequence.wrapping_add(1) == self.units[1].sequence
                    && self.units[0].arrived.elapsed() < protected
                {
                    break;
                }
                self.skip_picture("stale");
            }
        }
        self.pop()
    }

    fn skip_picture(&mut self, _reason: &'static str) {
        let (_, _unit) = self.pop().expect("nonempty playback queue");
        #[cfg(linux_pyrowave)]
        {
            fsr_trace::record(format!("[fsr-v1] packet={} rtp={} receive={} assembled={} checked={} action={_reason}\n",
                _unit.sequence, _unit.rtp, _unit.receive_us, _unit.reassembled_us,
                unsafe { ml_frame_clock() }).as_bytes());
        }
        self.dropped += 1;
    }

    #[cfg(linux_pyrowave)]
    pub(crate) fn take_successor(
        &mut self,
        sequence: u32,
        horizon: u64,
    ) -> Option<(u64, AccessUnit)> {
        let next = self.units.front()?;
        if self.closed
            || self.needs_idr
            || next.sequence != sequence.wrapping_add(1)
            || next.pyro_packets.is_empty()
            || !next.idr
            || next.arrived.elapsed() >= Duration::from_micros(horizon.min(25_000))
        {
            return None;
        }
        self.pop()
    }

    pub fn pop(&mut self) -> Option<(u64, AccessUnit)> {
        let unit = self.units.pop_front()?;
        self.bytes -= unit.data.len();
        Some((self.generation, unit))
    }

    pub fn observe(&self) {
        crate::session::wire::ingress(self.units.len(), self.dropped);
    }

    pub fn close(&mut self) -> u64 {
        self.closed = true;
        self.break_chain();
        self.dropped
    }
}

#[derive(Default)]
pub enum DecodePreference {
    #[default]
    Software,
    Vaapi(crate::VaapiDevice, Profile),
    Explicit(Profile),
    Fallback(Profile),
}

impl DecodePreference {
    pub fn explicit(name: &str) -> Result<Self> {
        let profile = Profile::parse(name).ok_or("unknown video profile")?;
        // Packages can supply their own decoder and renderer. Check pixel
        // format support after resolving those providers in with_output.
        if !cfg!(streaming_media) {
            return Err("Explicit video profiles are unavailable on this platform".into());
        }
        Ok(Self::Explicit(profile))
    }

    pub(crate) fn vaapi(device: crate::VaapiDevice, profile: Option<&str>) -> Result<Self> {
        if !cfg!(target_os = "linux") {
            return Err("VA-API requires Linux".into());
        }
        if matches!(&device, crate::VaapiDevice::Path(path) if !path.is_absolute()) {
            return Err("VA-API requires an absolute device path".into());
        }
        let profile = Profile::parse(profile.unwrap_or("h264")).ok_or("unknown video profile")?;
        if profile.0 & 0xf0000 != 0 {
            return Err("VA-API cannot be combined with PyroWave".into());
        }
        Ok(Self::Vaapi(device, profile))
    }

    pub(crate) fn vaapi_device(&self) -> Option<&crate::VaapiDevice> {
        match self {
            Self::Vaapi(device, _) => Some(device),
            _ => None,
        }
    }

    pub fn profile(&self) -> Profile {
        match self {
            Self::Vaapi(_, p) | Self::Explicit(p) | Self::Fallback(p) => *p,
            _ => Profile::H264,
        }
    }
}
#[cfg(all(test, streaming_media))]
#[test]
fn explicit_profiles_allow_packaged_media() {
    for codec in ["h264", "h264-444", "hevc", "hevc10-hdr", "av1", "av1-444"] {
        assert_eq!(
            DecodePreference::explicit(codec).unwrap().profile(),
            Profile::parse(codec).unwrap()
        );
    }
    for codec in ["pyrowave-444-hdr", "hevc-hdr", "av1-444-hdr", "unknown"] {
        assert!(DecodePreference::explicit(codec).is_err());
    }
    for codec in [
        "pyrowave",
        "pyrowave-444",
        "pyrowave10",
        "pyrowave10-hdr",
        "pyrowave10-444-hdr",
    ] {
        assert_eq!(
            DecodePreference::explicit(codec).unwrap().profile(),
            Profile::parse(codec).unwrap()
        );
    }
}

#[cfg(target_os = "linux")]
fn vaapi_nodes() -> Vec<PathBuf> {
    use std::os::unix::fs::FileTypeExt;
    let Ok(entries) = std::fs::read_dir("/dev/dri") else {
        return Vec::new();
    };
    let mut nodes = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(index) = name
            .to_str()
            .and_then(|s| s.strip_prefix("renderD"))
            .and_then(|s| s.parse::<u32>().ok())
        else {
            continue;
        };
        if entry.file_type().is_ok_and(|t| t.is_char_device()) {
            nodes.push((index, entry.path()));
        }
    }
    nodes.sort_unstable();
    nodes.into_iter().map(|(_, path)| path).collect()
}

enum DecodeOutput {
    Frame,
    Empty,
    Skipped(String),
}

type DecodeApi = streaming_decode::Api<FrameMeta, PyroPacket>;
const LINKED: DecodeApi = DecodeApi {
    open: ml_decoder_open,
    close: ml_decoder_close,
    reset: ml_decoder_reset,
    counts: ml_decoder_surface_counts,
    #[cfg(linked_decoder)]
    colour: Some(ml_decoder_colour),
    // A package's decoder can be older than this executable.
    #[cfg(not(linked_decoder))]
    colour: None,
    failure: ml_decoder_last_failure,
    send: ml_decoder_send,
    receive: ml_decoder_receive,
};

fn decoder_api(format: i32) -> &'static DecodeApi {
    // PyroWave keeps the linked Vulkan bridge and direct plane path.
    // Updated decoders are native libraries. The isolated worker only
    // authorizes the linked codec bridge and never loads package code.
    if cfg!(target_os = "linux") && format & 0xf0000 == 0 && !crate::plugins::authority::isolated()
    {
        static API: std::sync::OnceLock<DecodeApi> = std::sync::OnceLock::new();
        return API.get_or_init(|| {
            // SAFETY: FrameMeta and PyroPacket match the SDK C headers. The clock
            // lives for the process and the operator pins the native publisher.
            match unsafe { streaming_decode::updated(ml_frame_clock) } {
                Ok(Some(api)) => api,
                Ok(None) => LINKED,
                Err(_) => {
                    eprintln!("client.decode unavailable or incompatible, using bundled decoder");
                    LINKED
                }
            }
        });
    }
    &LINKED
}

enum DecoderHandle {
    #[cfg(linux_pyrowave)]
    Vulkan(std::rc::Rc<vulkan::Display>, Option<FrameMeta>),
    Linked(NonNull<c_void>, &'static DecodeApi),
    Package(Instance<VideoDecoder>),
}

use crate::plugins::sdk_worker::{Builtin, decoder as codec};
const _: () = assert!(codec::MAX_PACKETS == stream_compat::video::MAX_PACKETS);

struct Decoder {
    handle: DecoderHandle,
    // Linked codecs use this worker. Vulkan keeps it with the shared
    // display, and a separately packaged decoder owns its own contract.
    worker: Option<Builtin>,
    plain_tags: [Option<(u32, u32)>; 4],
    software_retry: bool,
    hardware: bool,
    profile: Profile,
    mode: Mode,
    policy: DecoderPolicy,
    #[cfg(target_os = "linux")]
    remaining_vaapi: std::vec::IntoIter<PathBuf>,
    #[cfg(test)]
    inject_failure: bool,
}
crate::plugins::builtin!(Decoder, "video-decoder", "Video decoder", "video-decode/1");

impl Decoder {
    fn selected(
        factory: Option<Factory<VideoDecoder>>,
        preference: &DecodePreference,
        mode: Mode,
        policy: DecoderPolicy,
    ) -> Result<Self> {
        let Some(factory) = factory else {
            return Self::open(preference, mode, policy);
        };
        let profile = preference.profile();
        let hardware = factory.hardware();
        if preference.vaapi_device().is_some()
            || (policy == DecoderPolicy::Hardware && !hardware)
            || (policy == DecoderPolicy::Software && hardware)
        {
            return Err(format!(
                "{} does not satisfy the requested decoder policy",
                factory.id()
            )
            .into());
        }
        Ok(Self {
            handle: DecoderHandle::Package(factory.decoder(mode, profile)?),
            worker: None,
            plain_tags: [None; 4],
            software_retry: false,
            hardware,
            profile,
            mode,
            policy,
            #[cfg(target_os = "linux")]
            remaining_vaapi: Default::default(),
            #[cfg(test)]
            inject_failure: false,
        })
    }

    // The worker chooses the backend order and whether to retry in software.
    // The broker limits it to this build, negotiated profile and caller policy.
    fn plan(available: u8, policy: DecoderPolicy) -> Result<(Builtin, Vec<u8>)> {
        let mut worker = Builtin::new(Self::MODULE.id)?;
        let requested = match policy {
            DecoderPolicy::Automatic => codec::AUTO,
            DecoderPolicy::Hardware => codec::HARDWARE_ONLY,
            DecoderPolicy::Software => codec::SOFTWARE_ONLY,
        };
        let order = worker.request(&[codec::PLAN, available, requested], 4)?;
        if order == [0] {
            return Err(match policy {
                DecoderPolicy::Software => {
                    "PyroWave requires a Vulkan decoder; software was requested"
                }
                DecoderPolicy::Hardware => {
                    "required hardware decoder could not open the selected profile"
                }
                DecoderPolicy::Automatic => "PyroWave Vulkan decoder unavailable",
            }
            .into());
        }
        if order.is_empty() {
            return Err("empty decoder backend plan".into());
        }
        let mut remaining = available;
        for &backend in &order {
            if !backend.is_power_of_two()
                || remaining & backend == 0
                || (policy == DecoderPolicy::Software && backend != codec::SOFTWARE)
                || (policy == DecoderPolicy::Hardware && backend == codec::SOFTWARE)
            {
                return Err("invalid decoder backend plan".into());
            }
            remaining &= !backend;
        }
        Ok((worker, order))
    }

    #[cfg(linux_pyrowave)]
    fn vulkan(
        display: std::rc::Rc<vulkan::Display>,
        mode: Mode,
        profile: Profile,
        policy: DecoderPolicy,
    ) -> Self {
        Self {
            handle: DecoderHandle::Vulkan(display, None),
            worker: None,
            plain_tags: [None; 4],
            software_retry: false,
            remaining_vaapi: Default::default(),
            hardware: true,
            profile,
            mode,
            policy,
            #[cfg(test)]
            inject_failure: false,
        }
    }

    fn open(preference: &DecodePreference, mode: Mode, policy: DecoderPolicy) -> Result<Self> {
        if preference.vaapi_device().is_some() && policy == DecoderPolicy::Software {
            return Err("VA-API cannot be combined with a software-only decoder".into());
        }
        let profile = preference.profile();
        let api = decoder_api(profile.0);
        let pyro = profile.0 & 0xf0000 != 0;
        if policy == DecoderPolicy::Software && pyro {
            return Err("PyroWave requires a Vulkan decoder; software was requested".into());
        }
        let allow_hardware = policy != DecoderPolicy::Software
            && !matches!(preference, DecodePreference::Fallback(_));
        #[cfg(target_os = "android")]
        let media_codec = allow_hardware && crate::android::has_jvm();
        #[cfg(not(target_os = "android"))]
        let media_codec = false;
        let native = if pyro && cfg!(any(windows, linux_pyrowave)) {
            Some("PyroWave Vulkan")
        } else if !pyro && cfg!(windows) {
            Some("D3D11VA")
        } else if !pyro && cfg!(target_os = "macos") {
            Some("VideoToolbox")
        } else if !pyro && media_codec {
            Some("MediaCodec")
        } else {
            None
        };
        #[cfg(target_os = "android")]
        if policy == DecoderPolicy::Hardware && !media_codec {
            return Err(
                "required hardware decoder unavailable. MediaCodec needs an attached Android JVM."
                    .into(),
            );
        }
        let mut available = if pyro { 0 } else { codec::SOFTWARE };
        if allow_hardware && native.is_some() {
            available |= codec::DEVICE;
        }
        #[cfg(target_os = "linux")]
        if !pyro && (preference.vaapi_device().is_some() || policy == DecoderPolicy::Hardware) {
            available |= codec::VAAPI;
        }
        let (worker, order) = Self::plan(available, policy)?;
        for (index, &backend) in order.iter().enumerate() {
            #[cfg(target_os = "linux")]
            let mut remaining_vaapi = Vec::new().into_iter();
            let (name, handle) = match backend {
                #[cfg(target_os = "linux")]
                codec::VAAPI => {
                    // Only an explicit VA-API preference or hardware requirement
                    // should probe DRM. A named device must never fall through.
                    remaining_vaapi = match preference.vaapi_device() {
                        Some(crate::VaapiDevice::Path(path)) => vec![path.clone()],
                        _ => vaapi_nodes(),
                    }
                    .into_iter();
                    (
                        "VA-API",
                        Self::open_vaapi(&mut remaining_vaapi, profile, mode)?,
                    )
                }
                codec::DEVICE | codec::SOFTWARE => {
                    let device = backend == codec::DEVICE;
                    let name = if device {
                        native.ok_or("missing device decoder")?
                    } else {
                        "FFmpeg"
                    };
                    // SAFETY: a null path selects a device or software decoder
                    // owned by this thread. No bitstream or device pointer leaves it.
                    let handle = NonNull::new(unsafe {
                        (api.open)(
                            std::ptr::null(),
                            device.into(),
                            profile.0,
                            mode.width,
                            mode.height,
                        )
                    });
                    (name, handle)
                }
                _ => return Err("unsupported decoder backend".into()),
            };
            if let Some(handle) = handle {
                let hardware = backend != codec::SOFTWARE;
                if hardware && backend != codec::VAAPI {
                    println!("[decode] {name} device opened; waiting for hardware output");
                }
                return Ok(Self {
                    handle: DecoderHandle::Linked(handle, api),
                    worker: Some(worker),
                    plain_tags: [None; 4],
                    software_retry: hardware && order[index + 1..].contains(&codec::SOFTWARE),
                    hardware,
                    profile,
                    mode,
                    policy,
                    #[cfg(target_os = "linux")]
                    remaining_vaapi,
                    #[cfg(test)]
                    inject_failure: false,
                });
            }
            if pyro {
                return Err("PyroWave Vulkan decoder unavailable".into());
            }
            if backend == codec::SOFTWARE {
                return Err("FFmpeg software decoder failed to open the selected profile".into());
            }
            if policy == DecoderPolicy::Hardware {
                return Err(format!("required hardware decoder unavailable. {name} could not open the selected profile.").into());
            }
            crate::incident::warn(
                "video.decoder.open",
                &format!("{name} unavailable"),
                "Native decoder open returned no context for the requested profile",
                "Checking software fallback policy",
            );
        }
        Err("required hardware decoder could not open the selected profile".into())
    }

    #[cfg(target_os = "linux")]
    fn open_vaapi(
        paths: &mut std::vec::IntoIter<PathBuf>,
        profile: Profile,
        mode: Mode,
    ) -> Result<Option<NonNull<c_void>>> {
        let api = decoder_api(profile.0);
        for path in paths {
            let device = CString::new(path.as_os_str().as_encoded_bytes())?;
            // SAFETY: open consumes the terminated path synchronously
            // and returns a fresh decoder owned by this thread.
            if let Some(native) = NonNull::new(unsafe {
                (api.open)(device.as_ptr(), 0, profile.0, mode.width, mode.height)
            }) {
                println!(
                    "[decode] VA-API device opened ({}); waiting for hardware output",
                    path.display()
                );
                return Ok(Some(native));
            }
        }
        Ok(None)
    }

    fn frame(&self) -> Frame {
        #[cfg(linux_pyrowave)]
        if matches!(&self.handle, DecoderHandle::Vulkan(display, _) if display.direct()) {
            return Frame(
                Vec::new(),
                FrameMeta::default(),
                self.profile,
                self.mode,
                0,
                None,
            );
        }
        Frame(
            vec![0; self.profile.size(self.mode)],
            FrameMeta::default(),
            self.profile,
            self.mode,
            0,
            None,
        )
    }

    /// Of the last picture's planes. BT.709 limited range unless it says more.
    fn colour(&self) -> SDL_Colorspace {
        let (mut matrix, mut full) = (0, 0);
        if let DecoderHandle::Linked(native, api) = self.handle {
            #[cfg(not(linked_decoder))]
            // SAFETY: the decoder is loaded with the process. The symbol has
            // this one signature wherever it exists. It reads the process's own
            // decoder, never the handle of a decoder module.
            let linked = unsafe {
                std::ptr::fn_addr_eq(api.receive, LINKED.receive)
                    .then(|| libc::dlsym(libc::RTLD_DEFAULT, c"ml_decoder_colour".as_ptr()))
                    .and_then(|symbol| {
                        std::mem::transmute::<*mut c_void, Option<streaming_decode::Colour>>(symbol)
                    })
            };
            #[cfg(linked_decoder)]
            let linked = None;
            if let Some(colour) = api.colour.or(linked) {
                // SAFETY: this thread owns the valid decoder and both results.
                unsafe { colour(native.as_ptr(), &mut matrix, &mut full) };
            }
        }
        use sdl3::sys::pixels::*;
        // SDL's own BT.2020 constants imply PQ.
        let (primaries, transfer, matrix) = match matrix {
            5 | 6 => (
                SDL_COLOR_PRIMARIES_BT601,
                SDL_TRANSFER_CHARACTERISTICS_BT601,
                SDL_MATRIX_COEFFICIENTS_BT601,
            ),
            9 | 10 => (
                SDL_COLOR_PRIMARIES_BT2020,
                SDL_TRANSFER_CHARACTERISTICS_BT709,
                SDL_MATRIX_COEFFICIENTS_BT2020_NCL,
            ),
            _ => (
                SDL_COLOR_PRIMARIES_BT709,
                SDL_TRANSFER_CHARACTERISTICS_BT709,
                SDL_MATRIX_COEFFICIENTS_BT709,
            ),
        };
        SDL_DEFINE_COLORSPACE(
            SDL_COLOR_TYPE_YCBCR,
            if full != 0 {
                SDL_COLOR_RANGE_FULL
            } else {
                SDL_COLOR_RANGE_LIMITED
            },
            primaries,
            transfer,
            matrix,
            SDL_CHROMA_LOCATION_LEFT,
        )
    }

    fn surface_counts(&self) -> (u64, u64) {
        let DecoderHandle::Linked(native, api) = self.handle else {
            return (0, 0);
        };
        let mut acquired = 0;
        let mut released = 0;
        // SAFETY: this thread owns the valid decoder and both writable counters.
        unsafe { (api.counts)(native.as_ptr(), &mut acquired, &mut released) };
        (acquired, released)
    }

    fn reset(&mut self) {
        // SAFETY: self owns the live decoder and has exclusive access.
        match &mut self.handle {
            DecoderHandle::Linked(native, api) => unsafe { (api.reset)(native.as_ptr()) },
            DecoderHandle::Package(d) => d.reset(),
            #[cfg(linux_pyrowave)]
            DecoderHandle::Vulkan(_, pending) => *pending = None,
        }
    }

    fn frame_tags(&mut self, unit: &AccessUnit) -> Result<(u32, u32, u32)> {
        #[cfg(linux_pyrowave)]
        if let DecoderHandle::Vulkan(display, _) = &self.handle {
            return display.frame_tags(unit);
        }
        let Some(worker) = &mut self.worker else {
            // The package ABI receives original metadata, independent of
            // the built-in decoder's backend and recovery policy.
            return Ok((
                1 | (u32::from(unit.full_range) << 1),
                unit.hdr.into(),
                unit.pyro_packets
                    .iter()
                    .filter(|p| p.flags & 1 != 0)
                    .count() as u32,
            ));
        };
        // Without a packet map, only the two format bits affect the tags.
        // Cache that decision for the lifetime of this decoder instance.
        let plain = unit.pyro_packets.is_empty() && unit.critical_packets == 0;
        let format = (usize::from(unit.full_range) << 1) | usize::from(unit.hdr);
        if plain && let Some((flags, hdr)) = self.plain_tags[format] {
            return Ok((flags, hdr, 0));
        }
        let tags = Self::query_tags(worker, unit)?;
        if plain {
            self.plain_tags[format] = Some((tags.0, tags.1));
        }
        Ok(tags)
    }

    fn query_tags(worker: &mut Builtin, unit: &AccessUnit) -> Result<(u32, u32, u32)> {
        if unit.pyro_packets.len() > codec::MAX_PACKETS {
            return Err("oversized decoder packet map".into());
        }
        let len = if unit.pyro_packets.is_empty() {
            0
        } else {
            u32::try_from(unit.data.len())?
        };
        let reply = worker.request_with(4, |data| {
            data.reserve(9 + 5 * unit.pyro_packets.len());
            data.extend([codec::PACKET, unit.full_range.into(), unit.hdr.into()]);
            data.extend(len.to_le_bytes());
            data.extend(u16::try_from(unit.critical_packets)?.to_le_bytes());
            for packet in &unit.pyro_packets {
                data.extend(packet.size.to_le_bytes());
                data.push(u8::try_from(packet.flags)?);
            }
            Ok(())
        })?;
        let &[flags @ (1 | 3), hdr @ 0..=1, lo, hi] = reply.as_ref() else {
            return Err("invalid decoder frame metadata".into());
        };
        let lost = u16::from_le_bytes([lo, hi]);
        if usize::from(lost) > unit.pyro_packets.len() {
            return Err("invalid decoder packet loss count".into());
        }
        Ok((flags.into(), hdr.into(), lost.into()))
    }

    fn metadata(&mut self, unit: &AccessUnit) -> Result<FrameMeta> {
        let (flags, hdr, lost_packets) = self.frame_tags(unit)?;
        Ok(FrameMeta {
            tags: [unit.sequence, unit.rtp, flags, hdr],
            receive_us: unit.receive_us,
            reassembled_us: unit.reassembled_us,
            capture_host_us: unit.capture_host_us,
            modeled_lead_us: unit.modeled_lead_us,
            lost_packets,
            ..Default::default()
        })
    }

    fn send(&mut self, unit: &AccessUnit, meta: FrameMeta) -> Result<()> {
        let len = i32::try_from(unit.data.len())?;
        let (native, api) = match &mut self.handle {
            DecoderHandle::Linked(native, api) => (native, *api),
            #[cfg(linux_pyrowave)]
            DecoderHandle::Vulkan(_, pending) => {
                *pending = Some(meta);
                return Ok(());
            }
            DecoderHandle::Package(d) => {
                // Use the same monotonic domain as the linked packet adapter.
                let meta = FrameMeta {
                    decode_submit_us: unsafe { ml_frame_clock() },
                    ..meta
                };
                return d.send(unit, &meta);
            }
        };
        // SAFETY: native adapter copies exactly len bytes before returning.
        let result = unsafe { (api.send)(native.as_ptr(), unit.data.as_ptr(), len, &meta) };
        if result < 0 {
            return Err(format!("decoder rejected access unit ({result})").into());
        }
        Ok(())
    }

    fn receive(
        &mut self,
        frame: &mut Frame,
        unit: Option<&AccessUnit>,
        #[cfg(windows)] direct: Option<(&mut dyn Renderer, u64)>,
    ) -> Result<DecodeOutput> {
        #[cfg(test)]
        if std::mem::take(&mut self.inject_failure) {
            return Err("injected decoder-output failure".into());
        }
        let (native, api) = match &mut self.handle {
            DecoderHandle::Linked(native, api) => (native, *api),
            #[cfg(linux_pyrowave)]
            DecoderHandle::Vulkan(display, pending) => {
                let Some(meta) = pending.take() else {
                    return Ok(DecodeOutput::Empty);
                };
                frame.1 = meta;
                frame.1.decode_submit_us = unsafe { ml_frame_clock() };
                return display.decode(
                    unit.ok_or("missing PyroWave access unit")?,
                    &mut frame.0,
                    &mut frame.1.decode_submit_us,
                );
            }
            DecoderHandle::Package(d) => {
                frame.1 = FrameMeta::default();
                return Ok(if d.receive(&mut frame.0, &mut frame.1)? {
                    DecodeOutput::Frame
                } else {
                    DecodeOutput::Empty
                });
            }
        };
        #[cfg(windows)]
        let direct_result = direct.zip(unit).map_or(0, |((renderer, id), unit)| {
            renderer.receive_pyro_planes(*native, id, &mut frame.1, unit)
        });
        #[cfg(not(windows))]
        let direct_result = 0;
        // A delayed MediaCodec frame at EOF has no new packet. Its timestamp
        // and metadata come from the original submission.
        let (packets, critical) = unit.map_or((&[][..], 0), |u| {
            (u.pyro_packets.as_slice(), u.critical_packets)
        });
        // Zero from the optional fast path means the decoder still owns the packet.
        let result = if direct_result != 0 {
            direct_result
        } else {
            // SAFETY: frame is an exclusive fixed-size buffer for one negotiated frame.
            unsafe {
                (api.receive)(
                    native.as_ptr(),
                    frame.0.as_mut_ptr(),
                    frame.0.len() as i32,
                    &mut frame.1,
                    packets.as_ptr(),
                    packets.len(),
                    critical,
                )
            }
        };
        match result {
            0 => Ok(DecodeOutput::Empty),
            n if n == frame.0.len() as i32 => Ok(DecodeOutput::Frame),
            _ => {
                // SAFETY: optional provider-owned NUL-terminated buffer; read before
                // the next decode or destruction, both exclusive to this thread.
                let reason = unsafe {
                    let ptr = (api.failure)(native.as_ptr());
                    (!ptr.is_null())
                        .then(|| std::ffi::CStr::from_ptr(ptr).to_string_lossy().into_owned())
                };
                let reason = reason.filter(|s| !s.is_empty());
                // M7_PYRO_SKIP_FRAME belongs only to this mapped PyroWave ABI;
                // FFmpeg errors (including -2) retain their usual handling.
                if result == -2 && self.profile.0 & 0xf0000 != 0 && !packets.is_empty() {
                    return Ok(DecodeOutput::Skipped(
                        reason.unwrap_or_else(|| "PyroWave rejected the access unit".into()),
                    ));
                }
                Err(format!(
                    "decoder could not output negotiated planar frame ({result}): {}",
                    reason
                        .as_deref()
                        .unwrap_or("native decoder supplied no further detail")
                )
                .into())
            }
        }
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        let DecoderHandle::Linked(native, api) = self.handle else {
            return;
        };
        let hardware = self.hardware;
        let counts = hardware.then(|| self.surface_counts());
        // SAFETY: decoder was allocated by this adapter and has one owner.
        unsafe { (api.close)(native.as_ptr()) };
        if let Some((acquired, released)) = counts {
            println!(
                "[decode] hardware context closed; output frame leases acquired {acquired}, released {released}"
            );
        }
    }
}

pub(crate) use streaming_plugins::native::FrameMeta;
/// Pointer mapping through a lower and then an upper layer.
fn stack(
    below: Option<crate::desktop::provider::Viewport>,
    above: Option<crate::desktop::provider::Viewport>,
) -> Option<crate::desktop::provider::Viewport> {
    match (below, above) {
        (Some(a), Some(b)) => Some(a.then(b)),
        (a, b) => b.or(a),
    }
}
// Decode completion stays with the picture, even if another picture finishes
// before this one is submitted. It is local state, not part of FrameMeta's ABI.
struct Frame(
    Vec<u8>,
    FrameMeta,
    Profile,
    Mode,
    u64,
    Option<crate::desktop::provider::Viewport>,
);

impl Frame {
    fn trace_sample(&self, id: u64) -> crate::diagnostics::Sample {
        crate::diagnostics::Sample {
            decoded_us: self.4,
            receive_us: self.1.receive_us,
            reassembled_us: self.1.reassembled_us,
            decode_submit_us: self.1.decode_submit_us,
            lost_packets: self.1.lost_packets,
            present_id: id,
            ..Default::default()
        }
    }
}

// SDL requires GUI initialization on the main thread and may wait indefinitely
// for an unresponsive display server. Only watch the pre-session interval.
struct DisplayStartup {
    ready: mpsc::Sender<()>,
    watchdog: Option<JoinHandle<()>>,
}

impl DisplayStartup {
    fn watch(signal: &Arc<AtomicBool>) -> Result<Self> {
        let (ready, waiting) = mpsc::channel();
        // Only the standalone backend owns its process. An embedded application
        // handles display timeouts itself and must never be terminated here.
        if !crate::CLI.load(Ordering::Relaxed) {
            return Ok(Self {
                ready,
                watchdog: None,
            });
        }
        let deadline = Instant::now() + DISPLAY_START_BUDGET;
        let signal = Arc::clone(signal);
        let watchdog = thread::Builder::new()
            .name("display-startup".into())
            .spawn(move || loop {
                let remaining = deadline.saturating_duration_since(Instant::now());
                match waiting.recv_timeout(remaining.min(Duration::from_millis(25))) {
                    Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => return,
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                }
                let (status, diagnostic) = if signal.load(Ordering::Acquire) {
                    (130, "interrupted while waiting for the local display. No session launched.")
                } else if Instant::now() >= deadline {
                    (1, "local display initialization timed out after 5 seconds. No session launched.")
                } else {
                    continue;
                };
                let _ = writeln!(std::io::stderr().lock(), "{}: {diagnostic}", crate::application().id);
                std::process::exit(status);
            })?;
        Ok(Self {
            ready,
            watchdog: Some(watchdog),
        })
    }

    fn complete(&mut self) {
        if let Some(watchdog) = self.watchdog.take() {
            let _ = self.ready.send(());
            let _ = watchdog.join();
        }
    }
}

impl Drop for DisplayStartup {
    fn drop(&mut self) {
        self.complete();
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BufferUnit {
    Milliseconds,
    ThousandthsOfFrame,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VrrSettings(pub [i32; 6], BufferUnit);

impl VrrSettings {
    const OFF: Self = Self([0; 6], BufferUnit::ThousandthsOfFrame);

    fn fixed_budget(self) -> bool {
        self.1 == BufferUnit::Milliseconds
    }

    // Resolve at output creation, after the stream rate is known. The pacing
    // ABI still takes thousandths of a source frame, even for old providers.
    fn for_stream(self, fps: i32) -> [i32; 6] {
        let mut fields = self.0;
        if self.fixed_budget() {
            fields[1] *= fps;
        }
        fields
    }

    // Both consumers use the launch profile's fifth field. Fixed playback
    // and automatic CLI launches have no saved profile attached.
    #[cfg(any(windows, sdl_presenter, test))]
    pub(crate) fn interval_tolerance_us(settings: Option<Self>) -> u32 {
        match settings {
            Some(Self([1, _, _, _, tolerance, _], _)) => tolerance as u32,
            _ => 500,
        }
    }

    pub fn parse(text: &str) -> Result<Self> {
        if text == "0" {
            return Ok(Self::OFF);
        }
        let mut unit = BufferUnit::ThousandthsOfFrame;
        let values = text
            .split(',')
            .enumerate()
            .map(|(index, value)| {
                if index == 1
                    && let Some(ms) = value.strip_suffix("ms")
                {
                    unit = BufferUnit::Milliseconds;
                    ms.parse()
                } else {
                    value.parse()
                }
            })
            .collect::<std::result::Result<Vec<i32>, _>>()?;
        // Accept old launch commands but never apply the retired Absorb flag.
        let values: [i32; 6] = match values.as_slice() {
            [.., 0 | 1] if values.len() == 7 => values[..6].try_into()?,
            v => v.try_into().map_err(|_| "expected six VRR settings")?,
        };
        let buffers = match unit {
            BufferUnit::Milliseconds => 1..=50,
            BufferUnit::ThousandthsOfFrame if cfg!(target_os = "linux") => 250..=6000,
            BufferUnit::ThousandthsOfFrame => 250..=4000,
        };
        let ranges = [0..=1, buffers, 9000..=9999, 10..=300, 250..=2000, 0..=1];
        if !values
            .iter()
            .zip(ranges)
            .all(|(value, range)| range.contains(value))
            || values[4] % 250 != 0
        {
            return Err("VRR settings out of range".into());
        }
        Ok(if values[0] == 0 {
            Self::OFF
        } else {
            Self(values, unit)
        })
    }
}

#[cfg(test)]
#[test]
fn parses_vrr_launcher_settings() {
    assert_eq!(VrrSettings::interval_tolerance_us(None), 500);
    assert_eq!(
        VrrSettings::interval_tolerance_us(Some(VrrSettings::parse("0").unwrap())),
        500
    );
    for fps in [30, 60, 116, 120, 157, 240, 360] {
        for ms in [1, 4, 5, 8, 9, 16, 17, 50] {
            let profile = VrrSettings::parse(&format!("1,{ms}ms,9900,120,500,0")).unwrap();
            assert!(profile.fixed_budget());
            assert_eq!(profile.for_stream(fps), [1, ms * fps, 9900, 120, 500, 0]);
        }
        let old = VrrSettings::parse("1,750,9950,90,750,1").unwrap();
        assert!(!old.fixed_budget());
        assert_eq!(old.for_stream(fps), [1, 750, 9950, 90, 750, 1]);
    }
    assert_eq!(
        VrrSettings::parse("0,8ms,9950,120,500,1").unwrap(),
        VrrSettings::OFF
    );
    for tolerance in (250..=2000).step_by(250) {
        for smoothing in [0, 1] {
            let profile =
                VrrSettings::parse(&format!("1,500,9900,60,{tolerance},{smoothing}")).unwrap();
            assert_eq!(VrrSettings::interval_tolerance_us(Some(profile)), tolerance);
        }
    }
    assert_eq!(VrrSettings::parse("0").unwrap().0, [0; 6]);
    assert_eq!(
        VrrSettings::parse("0,4000,9995,300,2000,0").unwrap().0,
        [0; 6]
    );
    assert_eq!(
        VrrSettings::parse("1,6000,9950,120,500,1").is_ok(),
        cfg!(target_os = "linux")
    );
    assert!(VrrSettings::parse("1,6001,9950,120,500,1").is_err());
    assert_eq!(
        VrrSettings::parse("1,500,9900,60,500,1").unwrap().0,
        [1, 500, 9900, 60, 500, 1]
    );
    assert_eq!(
        VrrSettings::parse("1,500,9900,60,500,0,1").unwrap().0,
        [1, 500, 9900, 60, 500, 0]
    );
    for invalid in [
        "1,0ms,9900,120,500,1",
        "1,51ms,9900,120,500,1",
        "1,4,9900,120,500,1",
        "1,4ms,9900ms,120,500,1",
        "1,500,9900",
        "2,500,9900,60,500,1,0",
        "1,500,9900,60,501,1,0",
    ] {
        assert!(VrrSettings::parse(invalid).is_err());
    }
}

pub(crate) use moonlight_launch_sdk::Placement;

#[derive(Default)]
pub struct OutputConfig {
    pub placement: Option<Placement>,
    #[cfg(linux_pyrowave)]
    pub verify_rgb: bool,
    pub providers: Providers,
    #[cfg(sdl_presenter)]
    pub repair_tolerance_us: Option<u32>,
    pub layout: tsuki_sdk::timing_feed::StatsLayout,
    pub timing_feed: bool,
    pub hide_until_connected: bool,
    pub mode: Mode,
    pub vrr: Option<VrrSettings>,
    pub ultra_low_latency: Ullm,
    pub presentation: Option<Presentation>,
    pub decoder: DecoderPolicy,
}
impl OutputConfig {
    // video-render/2 only accepts an overlay toggle. Its ABI provides no
    // layout or timing callbacks. Reject requested exports before opening it.
    fn check_package_stats(&self) -> Result<()> {
        let default_layout = tsuki_sdk::timing_feed::StatsLayout::default();
        if self.timing_feed || self.layout.renderer_bytes() != default_layout.renderer_bytes() {
            return Err("timing feeds and custom stats layouts require a built-in renderer".into());
        }
        Ok(())
    }
}
pub fn with_output<T>(
    fixture: bool,
    signal: &Arc<AtomicBool>,
    preference: &DecodePreference,
    mut config: OutputConfig,
    run: impl FnOnce(&mut Playback<'_>) -> Result<T>,
) -> Result<T> {
    // Android's video driver reaches SDLActivity through JNI during
    // subsystem startup, before current_video_driver() becomes available.
    #[cfg(target_os = "android")]
    check_android_display(
        fixture,
        std::env::var("SDL_VIDEODRIVER").ok().as_deref(),
        crate::android::has_jvm(),
    )?;
    let providers = std::mem::take(&mut config.providers);
    let OutputConfig {
        mode,
        vrr,
        ultra_low_latency,
        presentation,
        decoder: policy,
        ..
    } = config;
    let vrr_requested = vrr.is_some_and(|v| v.0[0] == 1);
    if !cfg!(any(windows, target_os = "linux")) && (vrr_requested || ultra_low_latency != Ullm::Off)
    {
        return Err("VRR and Ultra Low Latency require Windows or Linux".into());
    }
    if !cfg!(streaming_media) && presentation.is_some() {
        return Err("presentation settings are unavailable on this platform".into());
    }
    #[cfg(target_os = "linux")]
    if ultra_low_latency == Ullm::CompositionControl
        || (ultra_low_latency == Ullm::Scheduled && !presentation.unwrap_or_default().vsync)
    {
        return Err("Wayland Ultra Low Latency requires V-Sync".into());
    }
    ultra_low_latency.validate(presentation.unwrap_or_default().vsync, vrr_requested)?;
    if providers.renderer.is_some() {
        if vrr_requested || ultra_low_latency != Ullm::Off {
            return Err("VRR and Ultra Low Latency require a built-in renderer".into());
        }
        config.check_package_stats()?;
    }
    #[cfg(all(sdl_presenter, not(linux_pyrowave)))]
    if preference.profile().0 >= 0x10000 && providers.decoder.is_none() {
        return Err("This build needs a video-decode/1 provider or the Vulkan PyroWave decoder to play this profile.".into());
    }
    #[cfg(sdl_presenter)]
    let profile = preference.profile();
    #[cfg(sdl_presenter)]
    let planar = profile.ten() || profile.full();
    // The SDL texture is IYUV. Keep 10-bit and 4:4:4 samples in their
    // negotiated layout through decode and filtering, then upload to Vulkan.
    #[cfg(sdl_presenter)]
    let vulkan = cfg!(linux_pyrowave)
        && providers.renderer.is_none()
        && (planar || (!fixture && profile.0 >= 0x10000));
    #[cfg(sdl_presenter)]
    if !vulkan && providers.renderer.is_none() && planar {
        return Err(if cfg!(target_os = "linux") {
            "The built-in SDL renderer supports 8-bit YUV 4:2:0. For 10-bit or 4:4:4 use the SDK Vulkan build or a compatible video-render/2 provider."
        } else {
            "The built-in SDL renderer supports 8-bit YUV 4:2:0. For 10-bit or 4:4:4 install a compatible video-render/2 provider."
        }.into());
    }
    let mut startup = DisplayStartup::watch(signal)?;
    let mut post = providers.post;
    #[cfg(target_os = "linux")]
    if let Some((image, config)) = providers.isolated {
        let worker = crate::plugins::sandbox::worker::Filter::open(
            image,
            config,
            mode,
            preference.profile(),
        )?;
        post.push(Box::new(Some(worker)));
    }
    if !providers.filters.is_empty() {
        post.push(Box::new(
            providers.filters.filter(mode, preference.profile())?,
        ));
    }
    #[cfg(linux_pyrowave)]
    if vulkan && config.verify_rgb {
        return Err("The SDL RGB check is unavailable on Vulkan output.".into());
    }
    #[cfg(linux_pyrowave)]
    let upload = fixture || providers.decoder.is_some() || profile.0 < 0x10000;
    #[cfg(linux_pyrowave)]
    if vulkan && !upload && policy == DecoderPolicy::Software {
        return Err("PyroWave requires a Vulkan decoder; software was requested".into());
    }
    #[cfg(linux_pyrowave)]
    let filters = vulkan.then(|| vulkan::Filters::select(upload, &mut post, profile));
    #[cfg(sdl_presenter)]
    let repair_tolerance = config
        .repair_tolerance_us
        .unwrap_or_else(|| VrrSettings::interval_tolerance_us(vrr));
    #[cfg(sdl_presenter)]
    let pacing = wayland_pacing::Request {
        presentation,
        vrr,
        ullm: ultra_low_latency == Ullm::Scheduled,
        plugin: providers.pacing,
        loaded: Default::default(),
    };
    let run = move |playback: &mut Playback<'_>| {
        // Join the watchdog before run can start the authenticated host session.
        startup.complete();
        #[cfg(sdl_presenter)]
        playback
            .renderer
            .configure_stats(config.layout, config.timing_feed)?;
        playback.post = post;
        run(playback)
    };
    #[cfg(linux_pyrowave)]
    if let Some(filters) = filters {
        let decoder = upload
            .then(|| Decoder::selected(providers.decoder, preference, mode, policy))
            .transpose()?;
        let repair = providers
            .repair
            .map(|factory| smoothing::Smoothing::vulkan(factory, mode, profile, repair_tolerance))
            .transpose()?;
        let display = vulkan::Display::open(
            mode,
            profile,
            policy,
            &pacing,
            repair.is_some(),
            &filters,
            config.hide_until_connected,
        )?;
        return display.playback(
            mode,
            profile,
            policy,
            decoder,
            &pacing,
            repair,
            providers.draws,
            providers.sources,
            run,
        );
    }
    if let Some(renderer) = providers.renderer {
        return providers::with_renderer(
            renderer,
            providers.decoder,
            fixture,
            preference,
            &config,
            run,
        );
    }
    if cfg!(windows) {
        #[cfg(not(windows))]
        return Err("DXGI requires Windows".into());
        #[cfg(windows)]
        {
            // A DPI-unaware process has its whole viewer rescaled by DWM on a
            // scaled display, instead of showing the swapchain at physical
            // pixels. Must precede SDL video initialization.
            dxgi::prepare_window();
            let sdl = open_sdl()?;
            let video = sdl.video()?;
            let presentation = presentation.unwrap_or_default();
            let pacing = providers
                .pacing
                .as_ref()
                .map(pacing_plugin::PacingPlugin::load)
                .transpose()
                .map_err(|e| {
                    crate::incident::warn(
                        "pacing.load",
                        "Pacing plugin unavailable",
                        e,
                        "Using standard DXGI without adaptive or fixed frame pacing",
                    )
                })
                .ok()
                .flatten();
            let mut render_policy = layers::RenderPolicy::new(dxgi::Dxgi::MODULE.id)?;
            let [borderless] = render_policy.query(&[
                crate::plugins::sdk_worker::renderer::DXGI_WINDOW,
                (ultra_low_latency == Ullm::CompositionControl).into(),
                pacing.is_some().into(),
                vrr_requested.into(),
                (ultra_low_latency == Ullm::Scheduled).into(),
                presentation.vsync.into(),
            ])?;
            if borderless > 1 {
                return Err("invalid DXGI window policy".into());
            }
            let window_mode = presentation.effective_window(borderless == 1);
            println!(
                "[display] requested {:?}, vsync {}, pacing {}; effective window {:?}",
                presentation.window,
                presentation.vsync,
                pacing.is_some() && presentation.vsync && presentation.pacing,
                window_mode
            );
            let mut builder = video.window(
                &format!("{} · DXGI", crate::application().name),
                mode.width,
                mode.height,
            );
            builder.high_pixel_density();
            if config.hide_until_connected {
                builder.hidden();
            }
            match window_mode {
                WindowMode::Windowed => builder.resizable(),
                WindowMode::Borderless => builder.fullscreen(),
                WindowMode::Fullscreen => &mut builder,
            };
            let mut window = builder.position_centered().build()?;
            if window_mode == WindowMode::Fullscreen {
                enter_exclusive(&mut window, mode)?;
            }
            let renderer = dxgi::Dxgi::open(
                &window,
                render_policy,
                preference.profile(),
                pacing,
                vrr,
                mode,
                presentation,
                config.layout,
                ultra_low_latency,
                providers.repair,
                providers.draws,
                providers.sources,
            )?;
            let mut events = sdl.event_pump()?;
            let mut decoder = Decoder::selected(providers.decoder, preference, mode, policy)?;
            let mut playback = Playback::new(
                window.clone(),
                Box::new(renderer),
                &mut events,
                &mut decoder,
            );
            return run(&mut playback);
        }
    }
    let mut output = Output::open(
        fixture,
        preference,
        mode,
        policy,
        providers.decoder,
        config.hide_until_connected,
        presentation.map_or(WindowMode::Windowed, |p| p.window),
        config.placement,
        #[cfg(sdl_presenter)]
        pacing,
        #[cfg(sdl_presenter)]
        providers.repair.map(|factory| (factory, repair_tolerance)),
        #[cfg(sdl_presenter)]
        providers.draws,
        #[cfg(sdl_presenter)]
        providers.sources,
    )?;
    let driver = output.driver;
    let renderer = output.canvas.renderer_name.clone();
    output.playback(|playback| {
        println!("SDL window initialized ({driver}, {renderer} renderer)");
        run(playback)
    })
}

#[cfg(any(target_os = "android", test))]
fn check_android_display(fixture: bool, driver: Option<&str>, has_jvm: bool) -> Result<()> {
    if has_jvm || (fixture && matches!(driver, Some("dummy" | "offscreen"))) {
        return Ok(());
    }
    Err("Android video requires an SDLActivity with an attached JVM. For headless fixtures set SDL_VIDEODRIVER=dummy.".into())
}

// Both the built-in renderer and video-render/2 must have an interactive
// SDL display for live playback. Offscreen drivers are useful for fixtures.
fn require_display(fixture: bool, driver: &str) -> Result<()> {
    if fixture || matches!(driver, "wayland" | "x11" | "windows" | "cocoa" | "android") {
        Ok(())
    } else {
        Err("live stream requires a native SDL window".into())
    }
}

/// Every viewer window starts here.
fn open_sdl() -> Result<sdl3::Sdl> {
    // SDL 3 tries Wayland first. Keep X11 first unless the user says otherwise.
    #[cfg(target_os = "linux")]
    sdl3::hint::set_with_priority(
        "SDL_VIDEO_DRIVER",
        "x11,wayland",
        &sdl3::hint::Hint::Default,
    );
    // SDL reads its name while it starts. An embedding application sets its own.
    if crate::CLI.load(Ordering::Relaxed) {
        sdl3::hint::set("SDL_APP_NAME", crate::application().name);
    }
    Ok(sdl3::init()?)
}

/// SDL 3 only enters an exclusive mode that the window was given first.
/// Without a matching one the window covers the desktop.
fn enter_exclusive(window: &mut Window, mode: Mode) -> Result<()> {
    let display = window.get_display()?;
    let mut wanted = display.get_current_display_mode()?;
    (wanted.w, wanted.h) = (mode.width as i32, mode.height as i32);
    wanted.refresh_rate = 0.; // the desktop's
    window.set_display_mode(display.get_closest_display_mode(&wanted, true).ok())?;
    window.set_fullscreen(true)?;
    window.sync();
    Ok(())
}

/// Current refresh rate in whole hertz, 0 if unknown.
fn display_hz(window: &Window) -> i32 {
    window
        .get_display()
        .and_then(|display| display.get_current_display_mode())
        .map_or(0, |mode| mode.refresh_rate.round() as i32)
}

fn prepare_opengl(_video: &sdl3::VideoSubsystem, builder: &mut sdl3::video::WindowBuilder) {
    #[cfg(target_os = "android")]
    {
        let attrs = _video.gl_attr();
        attrs.set_context_profile(sdl3::video::GLProfile::GLES);
        attrs.set_context_version(3, 0);
    }
    builder.opengl();
}

struct Output {
    render_policy: layers::RenderPolicy,
    #[cfg(sdl_presenter)]
    pacing: wayland_pacing::Request,
    #[cfg(sdl_presenter)]
    repair: Option<smoothing::Smoothing>,
    // The context borrowed by drawing providers belongs to the canvas.
    #[cfg(sdl_presenter)]
    drawing: Option<drawing::GlDrawing>,
    canvas: Canvas<Window>,
    // Reports after the canvas is gone.
    #[cfg(sdl_surface)]
    surface: surface::Session,
    events: sdl3::EventPump,
    decoder: Decoder,
    driver: &'static str,
    _sdl: sdl3::Sdl,
}

impl Output {
    fn open(
        fixture: bool,
        preference: &DecodePreference,
        mode: Mode,
        policy: DecoderPolicy,
        factory: Option<Factory<VideoDecoder>>,
        initially_hidden: bool,
        window_mode: WindowMode,
        placement: Option<Placement>,
        #[cfg(sdl_presenter)] pacing: wayland_pacing::Request,
        #[cfg(sdl_presenter)] smoothing: Option<(
            Factory<crate::plugins::native::VideoRepair>,
            u32,
        )>,
        #[cfg(sdl_presenter)] draws: Factories<crate::plugins::native::VideoDraw>,
        #[cfg(sdl_presenter)] sources: Factories<crate::plugins::native::VideoSource>,
    ) -> Result<Self> {
        let decoder = Decoder::selected(factory, preference, mode, policy)?;
        let sdl = open_sdl()?;
        let video = sdl.video()?;
        let driver = video.current_video_driver();
        require_display(fixture, driver)?;
        let title = if fixture {
            "Local fixture"
        } else {
            "Live video"
        };
        #[cfg(sdl_presenter)]
        let (repair, scheduled) = (smoothing.is_some(), pacing.requested());
        #[cfg(not(sdl_presenter))]
        let (repair, scheduled) = (false, false);
        let mut render_policy = layers::RenderPolicy::new(SdlRenderer::MODULE.id)?;
        let [gl] = render_policy.query(&[
            crate::plugins::sdk_worker::renderer::SDL,
            repair.into(),
            (driver == "wayland").into(),
            scheduled.into(),
        ])?;
        if gl > 1
            || (gl == 1 && !repair && (!scheduled || driver != "wayland"))
            || (gl == 0 && repair)
        {
            return Err("invalid SDL renderer policy".into());
        }
        #[cfg(sdl_presenter)]
        let require_gl = gl == 1 || (scheduled && driver == "x11" && pacing.plugin.is_some());
        #[cfg(not(sdl_presenter))]
        let require_gl = gl == 1;
        #[cfg(sdl_presenter)]
        let draw = !draws.is_empty();
        #[cfg(not(sdl_presenter))]
        let draw = false;
        #[cfg(sdl_presenter)]
        let prefer_gl = draw || (cfg!(target_os = "linux") && pacing.vsync_requested(driver));
        #[cfg(not(sdl_presenter))]
        let prefer_gl = false;
        let create_canvas = |gl: bool| -> Result<Canvas<Window>> {
            let mut builder = video.window(
                &format!("{} · {title}", crate::application().name),
                mode.width,
                mode.height,
            );
            builder.position_centered();
            if window_mode == WindowMode::Windowed
                && let Some(place) = &placement
                && let Ok(area) = video
                    .get_primary_display()
                    .and_then(|display| display.get_usable_bounds())
            {
                let layout = place((area.width(), area.height()), (mode.width, mode.height));
                builder = video.window(layout.title, layout.width, layout.height);
                builder
                    .resizable()
                    .position(area.x() + layout.x as i32, area.y() + layout.y as i32);
            }
            if initially_hidden {
                builder.hidden();
            }
            if driver == "cocoa" {
                builder.high_pixel_density();
            }
            if driver != "android" {
                builder.resizable();
            }
            // Keep the display refresh rate even if the stream resolution differs.
            if driver == "android" || window_mode != WindowMode::Windowed {
                builder.fullscreen();
            }
            if gl {
                prepare_opengl(&video, &mut builder);
                let name = if cfg!(target_os = "android") {
                    c"opengles2"
                } else {
                    c"opengl"
                };
                Ok(create_renderer(builder.build()?, Some(name))?)
            } else if matches!(driver, "cocoa" | "android") {
                // SDL chooses the native accelerated renderer (Metal or GLES)
                // where possible and can fall back to software.
                Ok(create_renderer(builder.build()?, None)?)
            } else {
                let software =
                    || -> Result<_> { Ok(create_renderer(builder.build()?, Some(c"software"))?) };
                // SDL may still create a GL-backed window surface for a
                // software canvas. On X servers without GLX this can crash
                // inside SDL. Scope the fallback hint to canvas creation.
                #[cfg(target_os = "linux")]
                if driver == "x11" {
                    const HINT: &str = "SDL_FRAMEBUFFER_ACCELERATION";
                    if video.gl_load_library_default().is_ok() {
                        video.gl_unload_library();
                    } else if sdl3::hint::get(HINT).is_none() && sdl3::hint::set(HINT, "0") {
                        let result = software();
                        unsafe {
                            sdl3::sys::hints::SDL_ResetHint(
                                c"SDL_FRAMEBUFFER_ACCELERATION".as_ptr(),
                            );
                        }
                        return result;
                    }
                }
                software()
            }
        };
        // Explicit V-Sync can use GL without a pacing plugin. If GL fails,
        // try SDL's software V-Sync unless repair or pacing requires GL.
        let mut canvas = match create_canvas(require_gl || prefer_gl) {
            Err(error) if prefer_gl && !require_gl => {
                let (operation, reason) = if draw {
                    ("video.draw.load", "Draw plugins unavailable")
                } else {
                    ("video.vsync", "OpenGL V-Sync unavailable")
                };
                crate::incident::warn(
                    operation,
                    reason,
                    error,
                    "Continuing with the plain SDL renderer",
                );
                create_canvas(false)?
            }
            other => other?,
        };
        let refresh = display_hz(canvas.window());
        if let Some(rate) = timing::protected_rate(refresh) {
            println!(
                "[display] {refresh} Hz mode; Qt below-refresh recommendation {rate} fps; requested FPS headroom {}. SDL renderer: checking presentation support.",
                timing::has_headroom(mode.fps, refresh)
            );
        }
        canvas.set_draw_color(Color::BLACK);
        canvas.clear();
        canvas.present();
        let events = sdl.event_pump()?;
        Ok(Self {
            render_policy,
            #[cfg(sdl_presenter)]
            pacing,
            #[cfg(sdl_presenter)]
            repair: smoothing
                .map(|(factory, tolerance)| {
                    smoothing::Smoothing::open(
                        factory,
                        &canvas,
                        mode,
                        preference.profile(),
                        tolerance,
                    )
                })
                .transpose()?,
            #[cfg(sdl_presenter)]
            drawing: drawing::GlDrawing::open(&canvas, draws, sources, mode, preference.profile())
                .unwrap_or_else(|error| {
                    crate::incident::warn(
                        "video.draw.load",
                        "Draw plugins unavailable",
                        error,
                        "Continuing with the plain picture",
                    );
                    None
                }),
            canvas,
            #[cfg(sdl_surface)]
            surface: surface::Session::from_env(),
            events,
            decoder,
            driver,
            _sdl: sdl,
        })
    }

    fn playback<T>(&mut self, run: impl FnOnce(&mut Playback<'_>) -> Result<T>) -> Result<T> {
        let creator = self.canvas.texture_creator();
        let texture = picture_texture(&creator, self.decoder.mode, SDL_COLORSPACE_BT709_LIMITED)?;
        #[cfg(sdl_surface)]
        let direct = self.surface.open(
            &self.canvas,
            &texture,
            self.decoder.mode,
            self.decoder.profile,
        )?;
        let window = self.canvas.window().clone();
        #[cfg(sdl_presenter)]
        let (feedback, scheduled, adaptive) =
            self.pacing.open(&mut self.canvas, self.decoder.mode)?;
        let renderer = Box::new(SdlRenderer {
            #[cfg(target_os = "linux")]
            local: None,
            policy: &mut self.render_policy,
            trace_sample: None,
            #[cfg(sdl_presenter)]
            scheduled,
            #[cfg(sdl_presenter)]
            adaptive,
            #[cfg(sdl_presenter)]
            hud: sdl_hud::Hud::new(self.decoder.mode, self.decoder.profile, self.pacing.vrr),
            #[cfg(sdl_presenter)]
            repair: self.repair.as_mut(),
            #[cfg(sdl_presenter)]
            drawing: self.drawing.take(),
            overlay: Default::default(),
            #[cfg(sdl_surface)]
            direct,
            canvas: &mut self.canvas,
            creator: &creator,
            texture,
            colour: SDL_COLORSPACE_BT709_LIMITED,
            texture_colour: SDL_COLORSPACE_BT709_LIMITED,
            retired: false,
            #[cfg(all(test, target_os = "linux"))]
            readback: None,
            #[cfg(sdl_presenter)]
            feedback,
            #[cfg(not(sdl_presenter))]
            feedback: None,
            #[cfg(sdl_presenter)]
            auto_feedback: false,
        });
        run(&mut Playback::new(
            window,
            renderer,
            &mut self.events,
            &mut self.decoder,
        ))
    }
}
/// SDL's software renderer converts BT.2020 in full range only. Show the other
/// in BT.709, as SDL 2 did, with slightly wrong colours.
fn drawable_colour(
    renderer: *mut sdl3::sys::render::SDL_Renderer,
    colour: SDL_Colorspace,
) -> SDL_Colorspace {
    use sdl3::sys::{pixels::*, render::SDL_GetRendererName};
    // SAFETY: a live renderer. SDL returns NULL or a static name.
    let name = unsafe { SDL_GetRendererName(renderer) };
    let software = !name.is_null() && unsafe { std::ffi::CStr::from_ptr(name) } == c"software";
    if software
        && SDL_COLORSPACEMATRIX(colour) == SDL_MATRIX_COEFFICIENTS_BT2020_NCL
        && SDL_COLORSPACERANGE(colour) == SDL_COLOR_RANGE_LIMITED
    {
        SDL_COLORSPACE_BT709_LIMITED
    } else {
        colour
    }
}
/// A texture keeps its colourspace, which SDL 3 would guess from the size.
fn picture_texture<T>(
    creator: &sdl3::render::TextureCreator<T>,
    mode: Mode,
    colour: SDL_Colorspace,
) -> Result<Texture<'_>> {
    use sdl3::{render::ScaleMode, sys};
    let colour = drawable_colour(creator.raw(), colour);
    // SAFETY: the renderer outlives its creator and the new texture.
    let mut texture = unsafe {
        let props = sys::properties::SDL_CreateProperties();
        for (name, value) in [
            (
                sys::render::SDL_PROP_TEXTURE_CREATE_FORMAT_NUMBER,
                i64::from(sys::pixels::SDL_PIXELFORMAT_IYUV.0),
            ),
            (
                sys::render::SDL_PROP_TEXTURE_CREATE_ACCESS_NUMBER,
                i64::from(sys::render::SDL_TEXTUREACCESS_STREAMING.0),
            ),
            (
                sys::render::SDL_PROP_TEXTURE_CREATE_WIDTH_NUMBER,
                mode.width.into(),
            ),
            (
                sys::render::SDL_PROP_TEXTURE_CREATE_HEIGHT_NUMBER,
                mode.height.into(),
            ),
            (
                sys::render::SDL_PROP_TEXTURE_CREATE_COLORSPACE_NUMBER,
                i64::from(colour.0),
            ),
        ] {
            sys::properties::SDL_SetNumberProperty(props, name, value);
        }
        let raw = sys::render::SDL_CreateTextureWithProperties(creator.raw(), props);
        sys::properties::SDL_DestroyProperties(props);
        if raw.is_null() {
            return Err(sdl3::get_error().into());
        }
        creator.raw_create_texture(raw)
    };
    // SDL 3 filters by default and no longer reads this SDL 2 variable.
    let smooth = std::env::var("SDL_RENDER_SCALE_QUALITY")
        .is_ok_and(|v| ["1", "2", "linear", "best"].contains(&v.to_ascii_lowercase().as_str()));
    texture.set_scale_mode(if smooth {
        ScaleMode::Linear
    } else {
        ScaleMode::Nearest
    });
    Ok(texture)
}
impl<'a> Playback<'a> {
    fn new(
        window: Window,
        renderer: Box<dyn Renderer + 'a>,
        events: &'a mut sdl3::EventPump,
        decoder: &'a mut Decoder,
    ) -> Self {
        let frame = decoder.frame();
        Self {
            renderer,
            window,
            capture: None,
            show_stats: false,
            focused: true,
            post: Vec::new(),
            events,
            decoder,
            trace: None,
            feed: None,
            frames: vec![frame],
            deferred: None,
            spare: None,
            redraw: None,
            additional_ids: 0,
            layer_inputs: VecDeque::new(),
            remapped: false,
            overlap_input: false,
            stats: Stats::default(),
            last_pyro_skip_warning: None,
            created: Instant::now(),
            generation: None,
            oracle: None,
            digest: None,
            processed_digest: None,
            hardware_verified: false,
            recovering: false,
        }
    }
}

#[derive(Default)]
pub struct Stats {
    pub units: u64,
    pub decoded: u64,
    pyro_skipped: u64,
    superseded: u64,
    pub presented: u64,
    pub changes: u64,
    measure_motion: bool,
    last_hash: Option<u64>,
}

// Keep one real picture. A later decode cancels all outstanding proposals.
const MAX_PROPOSALS: usize = 4;
struct Spare {
    start: Instant,
    source: Frame,
    keep_for_redraw: bool,
    id: u64,
    interval: u32,
    offsets: [u32; MAX_PROPOSALS],
    count: usize,
    index: usize,
}
impl Spare {
    fn at(&self, index: usize) -> Instant {
        let us = if index == self.count {
            self.interval
        } else {
            self.offsets[index]
        };
        self.start + Duration::from_micros(us.into())
    }
}

pub struct Playback<'a> {
    window: Window,
    capture: Option<crate::desktop::Capture>,
    pub show_stats: bool,
    pub focused: bool,
    renderer: Box<dyn Renderer + 'a>,
    post: Vec<Box<dyn PostProcess>>,
    events: &'a mut sdl3::EventPump,
    decoder: &'a mut Decoder,
    // The handoff gate can hold one original while the decoder uses another.
    frames: Vec<Frame>,
    deferred: Option<(u64, Frame)>,
    // One spare planar slot, reclaimed immediately if a real frame arrives.
    spare: Option<Spare>,
    // Input of the first layer that can request a repaint, one per picture
    // still waiting to be presented. Everything above it runs again.
    layer_inputs: VecDeque<(u64, Frame)>,
    redraw: Option<(Instant, u64, Frame)>,
    // A layer has moved the picture, so pointer input needs its mapping.
    remapped: bool,
    additional_ids: u64,
    overlap_input: bool,
    trace: Option<crate::diagnostics::Trace>,
    pub feed: Option<crate::diagnostics::feed::Feed>,
    pub stats: Stats,
    last_pyro_skip_warning: Option<Instant>,
    created: Instant,
    generation: Option<u64>,
    pub oracle: Option<Oracle>,
    digest: Option<openssl::sha::Sha256>,
    processed_digest: Option<openssl::sha::Sha256>,
    hardware_verified: bool,
    recovering: bool,
}

struct ObservePresentation<'a> {
    stats: &'a mut Stats,
    created: Instant,
}

impl PresentHook<Frame, Box<dyn std::error::Error + Send + Sync>> for ObservePresentation<'_> {
    fn submit(
        &mut self,
        frame: Frame,
        next: impl FnOnce(Frame) -> Result<Submission>,
    ) -> Result<Submission> {
        let value = self.stats.measure_motion.then(|| {
            let mut hash = DefaultHasher::new();
            frame.0[..frame.3.pixels()].hash(&mut hash);
            hash.finish()
        });
        let outcome = next(frame)?;
        if outcome == Submission::Accepted {
            self.stats.presented += 1;
            if self.stats.presented == 1 {
                println!(
                    "first renderer submit returned at {} ms (no display timestamp)",
                    self.created.elapsed().as_millis()
                );
            }
            if self.stats.last_hash.is_some() && self.stats.last_hash != value {
                self.stats.changes += 1;
                if self.stats.changes == 1 {
                    println!(
                        "first submitted frame with changed luma at {} ms",
                        self.created.elapsed().as_millis()
                    );
                }
            }
            self.stats.last_hash = value;
        }
        Ok(outcome)
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum DecodeProgress {
    Normal,
    NeedIdr,
}

impl Playback<'_> {
    pub fn enable_wayland_feedback(&mut self) {
        self.renderer.enable_feedback();
    }
    pub fn start_trace(&mut self, dir: &Path, description: String) {
        match crate::diagnostics::Trace::start(dir, description) {
            Ok(t) => {
                self.renderer.start_trace(&t);
                self.trace = Some(t);
            }
            Err(e) => crate::incident::warn(
                "trace.open",
                "Timing capture did not start",
                e,
                "Streaming continues without timing capture",
            ),
        }
    }
    pub fn start_overlay(&mut self) {
        self.renderer.toggle_overlay();
        println!("[overlay] frame timing graph enabled (F3 toggles)");
    }
    pub fn hardware_decoder(&self) -> bool {
        self.decoder.hardware
    }
    pub fn composition_active(&self) -> bool {
        self.renderer.composition_active()
    }
    pub fn vrr_active(&self) -> bool {
        self.renderer.vrr_active()
    }
    pub fn queue_horizon_us(&self) -> u64 {
        self.renderer.queue_horizon_us()
    }
    pub fn ullm_rate_limit_hz(&self) -> Option<i32> {
        self.renderer.ullm_rate_limit_hz()
    }
    pub fn reveal(&mut self) {
        self.window.show();
        self.window.raise();
    }

    pub fn capture(
        &mut self,
        link: crate::desktop::Link,
        p: crate::desktop::Intent,
        factories: Factories<Desktop>,
    ) -> Result<()> {
        let mappers = factories.desktop()?;
        self.capture = Some(crate::desktop::Capture::new(
            link,
            self.window.clone(),
            p,
            mappers,
        ));
        Ok(())
    }
    #[cfg(sdl_controllers)]
    pub fn pad_buttons(&self) -> u32 {
        self.capture.as_ref().map_or(0, |c| c.pad_buttons)
    }
    #[cfg(sdl_controllers)]
    pub fn input_focused(&self) -> bool {
        self.capture.as_ref().map_or_else(
            || self.window.has_input_focus(),
            |capture| capture.input_focused(),
        )
    }
    pub fn quit_requested(&mut self, signal: &AtomicBool) -> bool {
        if signal.load(Ordering::Acquire) {
            return true;
        }
        if let Some(c) = &mut self.capture {
            c.sync();
            let actions = c.take_actions();
            if actions & 1 != 0 {
                self.show_stats = !self.show_stats
            }
            if actions & 2 != 0 {
                self.renderer.toggle_overlay()
            }
            if actions & 4 != 0 {
                return true;
            }
        }
        #[cfg(sdl_surface)]
        let (mut exposed, mut lost) = (false, false);
        let quit = self.events.poll_iter().any(|event| {
            #[cfg(sdl_surface)]
            match event {
                Event::RenderDeviceLost { .. } | Event::RenderDeviceReset { .. } => lost = true,
                Event::Window {
                    win_event: WindowEvent::Exposed | WindowEvent::PixelSizeChanged(..),
                    ..
                } => exposed = true,
                _ => (),
            }
            let handled = self.capture.as_mut().is_some_and(|c| c.event(&event));
            match event {
                Event::AppTerminating { .. } => return true,
                Event::AppWillEnterBackground { .. }
                | Event::AppDidEnterBackground { .. }
                | Event::Window {
                    win_event: WindowEvent::FocusLost,
                    ..
                } => self.focused = false,
                Event::AppDidEnterForeground { .. } => self.focused = self.window.has_input_focus(),
                Event::Window {
                    win_event: WindowEvent::FocusGained,
                    ..
                } => self.focused = true,
                _ => (),
            }
            match event {
                Event::AppWillEnterBackground { .. } | Event::AppDidEnterForeground { .. } => {
                    self.renderer.suspend_feedback();
                }
                Event::Window {
                    window_id,
                    win_event,
                    ..
                } if window_id == self.window.id() => match win_event {
                    WindowEvent::Resized(..) | WindowEvent::PixelSizeChanged(..) => {
                        self.renderer.resize_feedback();
                    }
                    WindowEvent::Hidden | WindowEvent::Minimized | WindowEvent::Restored => {
                        #[cfg(all(test, target_os = "linux"))]
                        eprintln!("[test-wayland] SDL event retiring feedback: {win_event:?}");
                        self.renderer.suspend_feedback();
                    }
                    #[cfg(all(test, target_os = "linux"))]
                    WindowEvent::Shown
                        if self.renderer.fixture_feedback().is_some_and(|f| *f.retired) =>
                    {
                        eprintln!("[test-wayland] SDL Shown kept feedback retired");
                    }
                    _ => (),
                },
                _ => (),
            }
            #[cfg(any(windows, target_os = "macos", target_os = "android"))]
            if matches!(
                event,
                Event::AppDidEnterForeground { .. }
                    | Event::Window {
                        win_event: WindowEvent::Restored,
                        ..
                    }
            ) {
                // Safe when disconnected: the bridge guards the common-c session lifetime.
                unsafe { ml_capture_clock_reset() };
            }
            if handled {
                return false;
            }
            if let Event::KeyDown {
                keycode: Some(key),
                keymod,
                repeat: false,
                ..
            } = event
            {
                let chord = keymod.intersects(Mod::LCTRLMOD | Mod::RCTRLMOD)
                    && keymod.intersects(Mod::LALTMOD | Mod::RALTMOD)
                    && keymod.intersects(Mod::LSHIFTMOD | Mod::RSHIFTMOD);
                if chord {
                    match key {
                        Keycode::Q => return true,
                        Keycode::E => {
                            println!("ui-disconnect-and-exit");
                            return true;
                        }
                        Keycode::S => self.show_stats = !self.show_stats,
                        Keycode::F => self.renderer.toggle_overlay(),
                        _ => (),
                    }
                }
            }
            if matches!(
                event,
                Event::KeyDown {
                    keycode: Some(Keycode::F3),
                    repeat: false,
                    ..
                }
            ) {
                self.renderer.toggle_overlay();
            }
            matches!(
                event,
                Event::Quit { .. }
                    | Event::Window {
                        win_event: WindowEvent::CloseRequested,
                        ..
                    }
                    | Event::KeyDown {
                        keycode: Some(Keycode::Escape),
                        ..
                    }
            )
        });
        #[cfg(sdl_surface)]
        if lost {
            self.renderer.device_lost();
        } else if exposed && !quit {
            self.renderer.expose();
        }
        self.renderer.poll_feedback();
        if let Some(trace) = &mut self.trace {
            trace.resolve(|id, sample| self.renderer.resolve_trace(id, sample));
        }
        if let Some(feed) = &mut self.feed {
            feed.poll(|| self.renderer.timing_snapshot());
        }
        quit
    }

    // Only the live loop guarantees service_handoff after event and pad
    // polling and before the next queue pop. Let the GPU decode and draw
    // during that work, keeping presentation behind the feedback gate.
    pub fn enable_input_overlap(&mut self) {
        self.overlap_input = self.renderer.overlap_input_with_decode();
    }

    pub fn process(&mut self, generation: u64, unit: AccessUnit) -> Result<DecodeProgress> {
        self.stats.units += 1;
        if self.stats.units == 1 {
            println!(
                "first video access unit at {} ms (sequence {}, RTP {}, source {} us, local handoff age {} ms)",
                self.created.elapsed().as_millis(),
                unit.sequence,
                unit.rtp,
                unit.source_us,
                unit.arrived.elapsed().as_millis()
            );
        }
        loop {
            let progress = self.decode_unit(generation, &unit)?;
            if progress != DecodeProgress::NeedIdr || !unit.idr || self.hardware_verified {
                return Ok(progress);
            }
            // No picture was accepted. Each retry consumes another device
            // or selects the final software fallback, so a fresh decoder
            // can start immediately from this same complete IDR.
            self.generation = None;
        }
    }

    fn decode_unit(&mut self, generation: u64, unit: &AccessUnit) -> Result<DecodeProgress> {
        if self.overlap_input && self.deferred.is_some() {
            return Err("unserviced Vulkan decode before the next picture".into());
        }
        if self.generation != Some(generation) {
            self.discard_deferred();
            self.discard_spare();
            if let Some(c) = &mut self.capture {
                c.viewport(Default::default());
            }
            self.remapped = false;
            self.redraw = None;
            self.layer_inputs.clear();
            self.renderer.reset_timing();
            self.decoder.reset();
            self.generation = Some(generation);
        }
        if self.renderer.before_decode(unit)? {
            crate::session::wire::skipped();
            self.stats.superseded += 1;
            return Ok(DecodeProgress::Normal);
        }
        // A failed policy exchange is not a hardware decode error. It must
        // stop playback without triggering an automatic backend change.
        let meta = self.decoder.metadata(unit)?;
        if let Err(error) = self.decoder.send(unit, meta) {
            crate::session::wire::decode_error();
            return self.decoder_error(error);
        }
        self.receive_frames(Some(unit))
    }

    // Android's FFmpeg MediaCodec byte-buffer path can finish frames after
    // the last access unit. Only signal EOF for this finite, linked decoder.
    #[cfg(target_os = "android")]
    fn drain_fixture(&mut self) -> Result<()> {
        if self.stats.units == 0 || !self.decoder.hardware {
            return Ok(());
        }
        let DecoderHandle::Linked(native, _) = self.decoder.handle else {
            return Ok(());
        };
        // SAFETY: the linked decoder is owned by this playback thread. No
        // further packets are sent to this instance after fixture EOF.
        let status = unsafe { ml_decoder_drain(native.as_ptr()) };
        if status < 0 {
            return Err(format!("MediaCodec could not finish the fixture ({status})").into());
        }
        if self.receive_frames(None)? != DecodeProgress::Normal {
            return Err("MediaCodec failed while finishing the fixture".into());
        }
        Ok(())
    }

    fn receive_frames(&mut self, unit: Option<&AccessUnit>) -> Result<DecodeProgress> {
        // At EOF allow every outstanding Android surface (MAX_SURFACES in
        // decoder.c) and one terminal empty result. Preserve the live bound.
        let limit = if unit.is_none() { 32 + 1 } else { 16 };
        for _ in 0..limit {
            let mut frame = self.frames.pop().unwrap_or_else(|| self.decoder.frame());
            frame.5 = None; // recycled storage still has the last picture's mapping
            // A deferred frame can still own the D3D input planes. Never map
            // over it or bypass a CPU pixel consumer. Frame IDs are assigned
            // only on successful decode, including across decoder resets.
            #[cfg(windows)]
            let next_id = self.presentation_id(self.stats.decoded + 1);
            #[cfg(windows)]
            let direct = (frame.2.0 & 0xc0000 != 0
                && self.deferred.is_none()
                && self.post.is_empty()
                && self.digest.is_none()
                && self.processed_digest.is_none()
                && self.oracle.is_none()
                && !self.stats.measure_motion)
                .then_some((&mut *self.renderer as &mut dyn Renderer, next_id));
            // Only the renderer may consume a decoded surface. Anything that
            // reads the planes, or shows a picture twice, needs the download.
            #[cfg(sdl_surface)]
            let id = self.presentation_id(self.stats.decoded + 1);
            #[cfg(sdl_surface)]
            let direct = self.renderer.direct();
            #[cfg(sdl_surface)]
            let refused = direct.and_then(|direct| {
                let eligible = self.decoder.hardware
                    && matches!(self.decoder.handle, DecoderHandle::Linked(..))
                    && !self.overlap_input
                    && self.deferred.is_none()
                    && self.post.is_empty()
                    && self.digest.is_none()
                    && self.processed_digest.is_none()
                    && self.oracle.is_none()
                    && !self.stats.measure_motion
                    && self.redraw.is_none()
                    && !self.renderer.can_redraw();
                direct
                    .disabled()
                    .or((!eligible).then_some(surface::Reason::Setup))
            });
            #[cfg(sdl_surface)]
            let received = match (direct, refused) {
                (Some(direct), None) => self.decoder.receive_direct(&mut frame, direct, id),
                (Some(direct), Some(reason)) => {
                    self.decoder.receive(&mut frame, unit).and_then(|output| {
                        if matches!(output, DecodeOutput::Frame) {
                            direct.downloaded(&frame.1);
                            direct.fallback(reason, id)?;
                        }
                        Ok(output)
                    })
                }
                (None, _) => self.decoder.receive(&mut frame, unit),
            };
            #[cfg(not(sdl_surface))]
            let received = self.decoder.receive(
                &mut frame,
                unit,
                #[cfg(windows)]
                direct,
            );
            match received {
                Ok(DecodeOutput::Frame) => {
                    frame.4 = self.renderer.decoder_output(&frame.1);
                    self.renderer.set_colour(self.decoder.colour());
                }
                Ok(DecodeOutput::Empty) => {
                    self.frames.push(frame);
                    return Ok(DecodeProgress::Normal);
                }
                Ok(DecodeOutput::Skipped(reason)) => {
                    self.frames.push(frame);
                    let unit = unit.ok_or("missing skipped PyroWave access unit")?;
                    self.stats.pyro_skipped += 1;
                    if self
                        .last_pyro_skip_warning
                        .is_none_or(|at| at.elapsed() >= Duration::from_secs(5))
                    {
                        self.last_pyro_skip_warning = Some(Instant::now());
                        crate::incident::warn(
                            "video.pyrowave.frame",
                            &format!(
                                "Discarded PyroWave frame {} ({} skipped this stream)",
                                unit.sequence, self.stats.pyro_skipped
                            ),
                            reason,
                            "Continuing with the next independent frame",
                        );
                    }
                    return Ok(DecodeProgress::Normal);
                }
                Err(error) => {
                    self.frames.push(frame);
                    // Not a decoder fault: software decoding cannot help.
                    #[cfg(sdl_surface)]
                    if error.is::<ZeroCopyRequired>() {
                        return Err(error);
                    }
                    crate::session::wire::decode_error();
                    return self.decoder_error(error);
                }
            }
            if self.decoder.hardware && !self.hardware_verified {
                self.hardware_verified = true;
                #[cfg(sdl_surface)]
                let direct = self.renderer.direct().is_some_and(|d| d.holds(&frame.1));
                #[cfg(not(sdl_surface))]
                let direct = false;
                if direct {
                    println!(
                        "[decode] hardware frame verified and passed to SDL without a download"
                    );
                } else if frame.0.is_empty() {
                    println!(
                        "[decode] GPU-resident PyroWave {}x{} {} {} HDR active={}",
                        frame.3.width,
                        frame.3.height,
                        if frame.2.full() { "4:4:4" } else { "4:2:0" },
                        if frame.2.ten() { "R16" } else { "R8" },
                        frame.1.tags[3]
                    );
                } else {
                    println!(
                        "[decode] hardware frame verified and downloaded at negotiated depth/chroma"
                    );
                }
            }
            if let Some(digest) = self.digest.as_mut() {
                digest.update(&frame.0);
            }
            crate::session::wire::decoded(
                frame.1.tags[0],
                frame.1.tags[1],
                frame.1.decode_submit_us,
            );
            self.stats.decoded += 1;
            if self.stats.decoded == 1 {
                println!(
                    "first decoded planar frame at {} ms",
                    self.created.elapsed().as_millis()
                );
            }
            self.filter(self.stats.decoded, &mut frame)?;
            if let Some(digest) = self.processed_digest.as_mut() {
                digest.update(&frame.0);
            }
            self.discard_spare();
            self.offer_decoded(self.stats.decoded, frame)?;
        }
        Err(if unit.is_some() {
            "decoder exceeded the output budget for one access unit"
        } else {
            "decoder exceeded the outstanding frame limit at end of stream"
        }
        .into())
    }

    fn filter(&mut self, id: u64, frame: &mut Frame) -> Result<()> {
        let first = self.post.iter().position(|layer| layer.can_redraw());
        for (i, layer) in self.post.iter_mut().enumerate() {
            if first == Some(i) && !frame.0.is_empty() {
                // A pending handoff can still present the previous picture.
                // Save each repaint's input under its own decode ID.
                self.layer_inputs.push_back((
                    id,
                    Frame(frame.0.clone(), frame.1, frame.2, frame.3, 0, frame.5),
                ));
            }
            layer.apply(frame)?;
        }
        Ok(())
    }

    // Direct uploads and queued draws must match the eventual submission,
    // including every scheduled extra or repaint between decoded pictures.
    fn presentation_id(&self, decoded: u64) -> u64 {
        decoded + self.additional_ids
    }

    fn offer_decoded(&mut self, id: u64, frame: Frame) -> Result<()> {
        if self.overlap_input {
            // Direct Vulkan emits one frame per independent access unit.
            // Never let another decode reuse its slot before presentation.
            debug_assert!(self.deferred.is_none());
            self.renderer
                .prepare_handoff(&frame, self.presentation_id(id), self.show_stats)?;
            self.deferred = Some((id, frame));
            return Ok(());
        }
        let mut ready = self.renderer.handoff_ready()?;
        // A flip can arrive during decode. At refresh-rate input, serving a
        // full frame of backlog first can keep us one picture behind forever.
        // Preserve cadence for closely spaced completions after a short stall.
        if ready
            && let Some((_, held)) = &self.deferred
            && held.4 != 0
            && frame.3.fps > 0
            && frame.4.saturating_sub(held.4) >= 1_000_000 / frame.3.fps as u64
        {
            self.discard_deferred();
        }
        if ready && let Some((held_id, held)) = self.deferred.take() {
            self.present_frame(held_id, held)?;
            // There is already a newer picture. A schedule from the held
            // picture must not outlive it or displace the new input mapping.
            self.discard_spare();
            // Presenting the held picture can close admission again. Never
            // enqueue the newcomer using the same confirmation.
            ready = self.renderer.handoff_ready()?;
        }
        if ready {
            self.present_frame(id, frame)
        } else {
            self.discard_deferred();
            self.deferred = Some((id, frame));
            Ok(())
        }
    }

    fn present_frame(&mut self, frame_id: u64, frame: Frame) -> Result<()> {
        let layer_input = self
            .layer_inputs
            .front()
            .is_some_and(|(id, _)| *id == frame_id)
            .then(|| self.layer_inputs.pop_front().unwrap().1);
        let frame_id = self.presentation_id(frame_id);
        // A skipped real submission still consumes its ID.
        if let Some((_, id, _)) = &mut self.redraw {
            *id = frame_id;
        }
        let viewport = frame.5;
        let (decoded, submitted) = (self.stats.decoded, self.stats.presented);
        self.raise_panel();
        let present = |mut frame: Frame| {
            if !self.renderer.native_stats(self.show_stats) && self.show_stats {
                hud::draw(&mut frame, decoded, submitted, self.created.elapsed());
            }
            let result = self.renderer.submit(&frame, frame_id, self.oracle.as_mut());
            crate::session::wire::submitted(
                frame_id,
                frame.1.tags,
                matches!(result, Ok(Submission::Accepted)),
            );
            if let Some(trace) = self.trace.as_mut()
                && let Some(sample) = self.renderer.observation()
            {
                trace.observe(
                    frame_id,
                    frame.1.tags,
                    match result {
                        Ok(Submission::Accepted) => 0,
                        Ok(Submission::Skipped) => 1,
                        Err(_) => -1,
                    },
                    sample,
                );
                trace.resolve(|id, sample| self.renderer.resolve_trace(id, sample));
            }
            self.frames.push(frame);
            result
        };
        let outcome = with_present_hook(
            present,
            ObservePresentation {
                stats: &mut self.stats,
                created: self.created,
            },
        )(frame)?;
        // Vulkan may lend its tracker to a worker during event polling.
        // The tracker has been returned here and the accepted frame recorded.
        #[cfg(sdl_presenter)]
        if let Some(feed) = &mut self.feed {
            feed.poll(|| self.renderer.timing_snapshot());
        }
        let accepted = outcome == Submission::Accepted;
        let accepted_at = (accepted && !self.post.is_empty()).then(Instant::now);
        for layer in &mut self.post {
            layer.submitted(false, accepted);
        }
        if accepted {
            if let Some(base) = layer_input {
                self.redraw = Some((Instant::now(), frame_id, base));
            }
            self.map_input(viewport);
            let renderer_redraw =
                self.renderer.can_redraw() && !self.post.iter().any(|layer| layer.can_redraw());
            if let Some(start) = accepted_at
                && let Some(layer) = self.post.last_mut()
                && let Some(frame) = self.frames.last()
                && !frame.0.is_empty()
            {
                let interval = 1_000_000 / frame.3.fps.max(1) as u32;
                let mut offsets = [0; MAX_PROPOSALS];
                let count = layer.schedule(&frame.1, interval, &mut offsets)?;
                if count > 0 {
                    self.spare = Some(Spare {
                        start,
                        source: self.frames.pop().unwrap(),
                        id: frame_id,
                        interval,
                        offsets,
                        count,
                        index: 0,
                        keep_for_redraw: renderer_redraw,
                    });
                }
            }
            // Repaint the finished picture without running filters again.
            // Scheduled extras retain it until their last opportunity.
            if renderer_redraw {
                let next = if self.spare.is_none() {
                    self.frames.pop()
                } else {
                    None
                };
                let old = std::mem::replace(
                    &mut self.redraw,
                    next.map(|frame| (Instant::now(), frame_id, frame)),
                );
                self.frames.extend(old.map(|(_, _, frame)| frame));
            }
        }
        if self.recovering && outcome == Submission::Accepted {
            self.recovering = false;
            println!("[decode] software presentation resumed after fresh IDR");
        }
        Ok(())
    }

    fn raise_panel(&mut self) {
        if let Some(panel) = self.capture.as_mut().and_then(|c| c.clicked.take()) {
            self.renderer.raise(panel);
        }
    }

    /// Clicks go by what is on the display now.
    fn map_input(&mut self, filtered: Option<crate::desktop::provider::Viewport>) {
        let viewport = stack(filtered, self.renderer.viewport());
        // Go back to the plain mapping once nothing moves the picture.
        if let Some(c) = &mut self.capture
            && (viewport.is_some() || self.remapped)
        {
            c.viewport(viewport.unwrap_or_default());
        }
        self.remapped = viewport.is_some();
        if let Some(c) = &mut self.capture {
            c.panels(self.renderer.panels());
        }
    }

    fn discard_deferred(&mut self) {
        if let Some((id, frame)) = self.deferred.take() {
            self.layer_inputs.retain(|(saved, _)| *saved != id);
            if let Some(sample) = self.renderer.local_skip(&frame)
                && let Some(trace) = self.trace.as_mut()
            {
                trace.observe(id + self.additional_ids, frame.1.tags, 1, sample);
            }
            self.frames.push(frame);
        }
    }

    pub fn take_predecoded(&self) -> Option<(u64, AccessUnit)> {
        #[cfg(linux_pyrowave)]
        if let DecoderHandle::Vulkan(display, _) = &self.decoder.handle {
            return display.take_predecoded();
        }
        None
    }

    pub fn service_handoff(&mut self) -> Result<()> {
        if self.deferred.is_some() && self.renderer.handoff_ready()? {
            let (id, frame) = self.deferred.take().unwrap();
            self.present_frame(id, frame)?;
        }
        Ok(())
    }

    pub fn packet_header(&self) -> Option<u64> {
        self.renderer.packet_header()
    }
    pub fn idle_timeout(&self, limit: Duration) -> Duration {
        let limit = self.spare.as_ref().map_or(limit, |s| {
            limit.min(s.at(s.index).saturating_duration_since(Instant::now()))
        });
        self.renderer.idle_timeout(limit)
    }
    pub(crate) fn discard_spare(&mut self) {
        if let Some(s) = self.spare.take() {
            if s.keep_for_redraw {
                self.redraw = Some((Instant::now(), s.id, s.source));
            } else {
                self.frames.push(s.source);
            }
        }
    }
    pub fn on_idle(&mut self) -> Result<()> {
        let mut extra_viewport = None;
        if let Some(s) = self.spare.as_mut()
            && Instant::now() >= s.at(s.index)
        {
            let index = s.index;
            s.index += 1;
            let deadline = s.at(s.index);
            if self.deferred.is_none()
                && Instant::now() < deadline
                && self.renderer.handoff_ready()?
                && let Some(layer) = self.post.last_mut()
            {
                // Never feed a synthetic result into a later slot or redraw.
                let base = &mut s.source;
                let mut copy;
                let frame = if s.index == s.count && !s.keep_for_redraw {
                    base
                } else {
                    copy = Frame(base.0.clone(), base.1, base.2, base.3, 0, base.5);
                    &mut copy
                };
                if layer.extra(frame, unsafe { ml_frame_clock() }, index as u32)? {
                    frame.1 = FrameMeta::default();
                    frame.4 = 0;
                    let accepted = if Instant::now() < deadline && self.renderer.handoff_ready()? {
                        self.additional_ids += 1;
                        s.id += 1;
                        if let Some((last, id, _)) = &mut self.redraw {
                            *last = Instant::now();
                            *id = s.id;
                        }
                        self.renderer.submit(frame, s.id, None)? == Submission::Accepted
                    } else {
                        false
                    };
                    layer.submitted(true, accepted);
                    extra_viewport = accepted.then_some(frame.5);
                }
            }
            if s.index == s.count {
                self.discard_spare();
            }
        }
        if let Some(viewport) = extra_viewport {
            self.map_input(viewport);
        }
        self.raise_panel();
        if self.deferred.is_none()
            && self.spare.is_none()
            && let Some((last, id, base)) = self.redraw.as_mut()
            && last.elapsed() >= Duration::from_millis(16)
            && self.renderer.handoff_ready()?
        {
            *last = Instant::now();
            // Ask every layer. Each may be running an animation of its own.
            let now = unsafe { ml_frame_clock() };
            let first = self.post.iter().position(|layer| layer.can_redraw());
            let start = first.unwrap_or(self.post.len());
            let layers = &mut self.post[start..];
            let mut wanted = self.renderer.redraw(now)?;
            for layer in layers.iter_mut() {
                wanted |= layer.redraw(now)?;
            }
            if wanted {
                self.additional_ids += 1;
                *id += 1;
                let (accepted, viewport) = if first.is_some() {
                    let mut frame = Frame(base.0.clone(), base.1, base.2, base.3, 0, base.5);
                    for layer in layers.iter_mut() {
                        layer.apply(&mut frame)?;
                    }
                    frame.1 = FrameMeta::default();
                    let outcome = self.renderer.submit(&frame, *id, None)?;
                    for layer in layers.iter_mut() {
                        layer.submitted(true, outcome == Submission::Accepted);
                    }
                    (outcome == Submission::Accepted, frame.5)
                } else {
                    // Already filtered. Its own metadata no longer applies.
                    (base.1, base.4) = Default::default();
                    (
                        self.renderer.submit(base, *id, None)? == Submission::Accepted,
                        base.5,
                    )
                };
                if accepted {
                    self.map_input(viewport);
                }
            }
        }
        self.renderer.on_idle()
    }
    pub fn awaiting_handoff(&self) -> bool {
        self.deferred.is_some()
    }
    pub fn wait_for_handoff(&self) {
        self.renderer.wait_for_handoff();
    }

    fn decoder_error(
        &mut self,
        error: Box<dyn std::error::Error + Send + Sync>,
    ) -> Result<DecodeProgress> {
        // Opening a VA display does not prove it can decode this profile.
        // Only auto-selection has candidates left, and none may replace a
        // working decoder once it has produced output.
        #[cfg(target_os = "linux")]
        if !self.hardware_verified
            && !self.decoder.remaining_vaapi.as_slice().is_empty()
            && let DecoderHandle::Linked(handle, api) = &mut self.decoder.handle
            && let Some(next) = Decoder::open_vaapi(
                &mut self.decoder.remaining_vaapi,
                self.decoder.profile,
                self.decoder.mode,
            )?
        {
            eprintln!(
                "[decode] initial VA-API output failed ({error}), trying another render node"
            );
            // SAFETY: both handles belong to this thread and use the same
            // profile-specific API. Close only the failed device.
            let previous = std::mem::replace(handle, next);
            unsafe { (api.close)(previous.as_ptr()) };
            return Ok(DecodeProgress::NeedIdr);
        }
        if !self.decoder.software_retry {
            return Err(error);
        }
        crate::incident::warn(
            "video.decoder.recover",
            "Hardware decode failed",
            error,
            "Dropping hardware reference state and attempting software recovery at an IDR",
        );
        *self.decoder = Decoder::open(
            &DecodePreference::Fallback(self.decoder.profile),
            self.decoder.mode,
            self.decoder.policy,
        )?;
        self.recovering = true;
        Ok(DecodeProgress::NeedIdr)
    }

    #[cfg(test)]
    pub fn inject_vaapi_output_failure(&mut self) -> Result<()> {
        let (acquired, released) = self.decoder.surface_counts();
        if matches!(self.decoder.handle, DecoderHandle::Package(_))
            || self.decoder.policy == DecoderPolicy::Hardware
            || !self.decoder.hardware
            || !self.hardware_verified
            || acquired < 5
            || acquired != released
        {
            return Err(
                "test could not confirm five real hardware presentations before injection".into(),
            );
        }
        self.decoder.inject_failure = true;
        Ok(())
    }

    pub fn recovering(&self) -> bool {
        self.recovering
    }

    pub fn report(&self) {
        println!(
            "video totals: access units {}, decoded {}, submitted {}",
            self.stats.units, self.stats.decoded, self.stats.presented
        );
        if self.stats.measure_motion {
            println!("submitted luma changes: {}", self.stats.changes);
        }
        if self.stats.pyro_skipped != 0 {
            println!(
                "[decode] PyroWave frames skipped: {}",
                self.stats.pyro_skipped
            );
        }
        if self.stats.superseded != 0 {
            println!(
                "[judder] Late originals replaced: {}",
                self.stats.superseded
            );
        }
    }
}

// A closed, one-second GOP; SPS/PPS and IDR recur on every loop. Timestamps
// continue across loops exactly as they do on a single live stream.
const DEMO: &[u8] = include_bytes!("../assets/demo-4k60.h264au");
pub fn demo(
    signal: &Arc<AtomicBool>,
    mut config: OutputConfig,
    check_backbuffer: bool,
    stats: bool,
    graph: bool,
    rate_sweep: bool,
    trace_dir: Option<&Path>,
    timing_file: Option<&Path>,
) -> Result<()> {
    config.timing_feed = timing_file.is_some();
    config.providers = Providers::select(&mut crate::plugins::preferences(), None)?;
    if config.providers.renderer.is_some() && (check_backbuffer || rate_sweep) {
        return Err("the presentation test requires the linked DXGI renderer".into());
    }
    config.mode = if rate_sweep {
        Mode {
            width: 1280,
            height: 720,
            fps: 120,
        }
    } else {
        Mode {
            width: 3840,
            height: 2160,
            fps: 60,
        }
    };
    let description = trace_dir.map(|dir| {
        (
            dir,
            format!(
                "Local demo: {:?}, presentation {:?}, VRR {:?}, mode {:?}",
                config.mode, config.presentation, config.vrr, config.ultra_low_latency
            ),
        )
    });
    with_output(
        true,
        signal,
        &DecodePreference::Explicit(Profile::H264),
        config,
        |playback| {
            if let Some((dir, description)) = description {
                playback.start_trace(dir, description);
            }
            let start = Instant::now();
            playback.stats.measure_motion = true;
            playback.show_stats = stats;
            if graph {
                playback.start_overlay();
            }
            playback.feed = timing_file
                .map(crate::diagnostics::feed::Feed::open)
                .transpose()?;
            if rate_sweep {
                return sweep::run(playback, signal);
            }
            let mut input = DEMO;
            let mut sequence = 0;
            while start.elapsed() < Duration::from_secs(10) {
                if playback.quit_requested(signal) {
                    return Ok(());
                }
                playback.service_handoff()?;
                if input.is_empty() {
                    input = DEMO;
                }
                let unit = read_fixture_unit(&mut input, sequence)?.ok_or("empty demo clip")?;
                if check_backbuffer && matches!(sequence, 0 | 29 | 59) {
                    playback.renderer.check_next_upload();
                }
                playback.process(0, unit)?;
                sequence += 1;
                let next = Duration::from_micros(u64::from(sequence) * 1_000_000 / 60);
                thread::sleep(next.saturating_sub(start.elapsed()));
            }
            playback.report();
            if playback.stats.changes < 2 {
                return Err("demo did not present moving video".into());
            }
            Ok(())
        },
    )
}

pub fn fixture(
    mut input: impl Read,
    signal: &Arc<AtomicBool>,
    preference: &DecodePreference,
    mut config: OutputConfig,
    feedback: bool,
    absolute_pacing: bool,
    filter: Option<crate::plugins::Filter>,
    overlay: bool,
) -> Result<()> {
    let mode = config.mode;
    config.providers = Providers::select(&mut crate::plugins::preferences(), filter)?;
    config.providers.check_display(feedback, false)?;
    with_output(true, signal, preference, config, |playback| {
        if overlay {
            playback.start_overlay();
        }
        if feedback {
            playback.enable_wayland_feedback();
        }
        // Digests and motion need downloaded pictures.
        #[cfg(sdl_surface)]
        let measured = !surface::requested();
        #[cfg(not(sdl_surface))]
        let measured = true;
        playback.stats.measure_motion = measured;
        playback.processed_digest = measured.then(openssl::sha::Sha256::new);
        playback.digest = measured.then(openssl::sha::Sha256::new);
        let mut queue = Queue::default();
        // Keep the SDK's mode-aware absolute deadlines. The diagnostic flag
        // reports overruns without changing the requested frame rate.
        let fixture_start = Instant::now();
        let mut elapsed_deadlines = 0;
        for sequence in 0..600 {
            if playback.quit_requested(signal) {
                return Err("fixture stopped before completion".into());
            }
            let Some(mut unit) = read_fixture_unit(&mut input, sequence)? else {
                break;
            };
            unit.rtp = (u64::from(sequence) * 90_000 / mode.fps as u64) as u32;
            unit.source_us = u64::from(sequence) * 1_000_000 / mode.fps as u64;
            unit.hdr = preference.profile().1;
            if sequence == 0 && preference.profile().0 != 1 {
                unit.idr = true;
            }
            if !queue.accepts(unit.data.len(), unit.idr) {
                continue;
            }
            queue.push(unit);
            let (generation, unit) = queue.pop().expect("fixture queued an access unit");
            if playback.process(generation, unit)? == DecodeProgress::NeedIdr {
                queue.break_chain();
            }
            let next = fixture_start
                + Duration::from_micros((u64::from(sequence) + 1) * 1_000_000 / mode.fps as u64);
            match next.checked_duration_since(Instant::now()) {
                Some(wait) => thread::sleep(wait),
                None => elapsed_deadlines += 1,
            }
        }
        if absolute_pacing {
            println!(
                "fixture absolute pacing: deadlines already elapsed before wait {elapsed_deadlines}"
            );
        }
        #[cfg(target_os = "android")]
        playback.drain_fixture()?;
        playback.report();
        if let Some(digest) = playback.digest.take() {
            println!("canonical planar SHA-256: {}", hex::encode(digest.finish()));
        }
        if let Some(digest) = playback.processed_digest.take() {
            println!(
                "renderer input YUV{}P{} SHA-256: {}",
                if preference.profile().full() {
                    "444"
                } else {
                    "420"
                },
                if preference.profile().ten() {
                    "10LE"
                } else {
                    ""
                },
                hex::encode(digest.finish())
            );
        }
        queue.close();
        if playback.recovering() {
            return Err("fixture ended before software IDR recovery".into());
        }
        if measured && playback.stats.changes < 2 {
            return Err(
                "fixture requires at least three successive distinct presented frames".into(),
            );
        }
        Ok(())
    })?;
    println!("offline fixture stopped: decoder and SDL window released");
    Ok(())
}

fn read_fixture_unit(input: &mut impl Read, sequence: u32) -> Result<Option<AccessUnit>> {
    let mut len = [0; 4];
    if input.read(&mut len[..1])? == 0 {
        return Ok(None);
    }
    input.read_exact(&mut len[1..])?;
    let len = u32::from_be_bytes(len) as usize;
    if len == 0 || len > MAX_UNIT_BYTES {
        return Err("invalid fixture access unit length".into());
    }
    let mut data = vec![0; len];
    input.read_exact(&mut data)?;
    let idr = data
        .windows(4)
        .any(|nalu| nalu[..3] == [0, 0, 1] && nalu[3] & 0x1f == 5);
    let assembled = unsafe { ml_frame_clock() };
    #[cfg(streaming_media)]
    unsafe {
        ml_stats_input(assembled, sequence, sequence * 1500, 0, 0, 0, 0, 0, 0, 0)
    };
    Ok(Some(AccessUnit {
        data,
        pyro_packets: Vec::new(),
        critical_packets: 0,
        sequence,
        idr,
        rtp: sequence * 1500,
        hdr: false,
        full_range: false,
        #[cfg(linux_pyrowave)]
        mastering: None,
        receive_us: 0, // fixture, not a network observation
        reassembled_us: assembled,
        capture_host_us: 0,
        modeled_lead_us: 0,
        source_us: u64::from(sequence) * 1_000_000 / 60,
        arrived: Instant::now(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn android_requires_a_jvm_before_opening_the_native_video_driver() {
        for driver in [None, Some("android"), Some("dummy,android")] {
            check_android_display(false, driver, true).unwrap();
            assert!(check_android_display(true, driver, false).is_err());
            assert!(check_android_display(false, driver, false).is_err());
        }
        for driver in [Some("dummy"), Some("offscreen")] {
            check_android_display(true, driver, false).unwrap();
            assert!(check_android_display(false, driver, false).is_err());
        }
    }

    #[test]
    fn live_sdl_drivers_require_an_interactive_display() {
        for driver in ["x11", "wayland", "windows", "cocoa", "android"] {
            require_display(false, driver).unwrap();
        }
        for driver in ["dummy", "offscreen", ""] {
            assert!(require_display(false, driver).is_err());
            require_display(true, driver).unwrap();
        }
    }

    #[cfg(sdl_presenter)]
    #[test]
    fn standard_sdl_profiles_keep_software_recovery_on_the_same_codec() {
        for name in ["h264", "hevc", "av1"] {
            let preference = DecodePreference::explicit(name).unwrap();
            let profile = preference.profile();
            let software =
                Decoder::open(&preference, Mode::default(), DecoderPolicy::Software).unwrap();
            assert!(!software.hardware);
            assert_eq!(software.profile, profile);
            let fallback = Decoder::open(
                &DecodePreference::Fallback(profile),
                Mode::default(),
                DecoderPolicy::Automatic,
            )
            .unwrap();
            assert!(!fallback.hardware);
            assert_eq!(fallback.profile, profile);
        }
    }

    #[test]
    fn embedded_display_startup_never_exits_the_process() {
        let signal = Arc::new(AtomicBool::new(true));
        let startup = DisplayStartup::watch(&signal).unwrap();
        assert!(startup.watchdog.is_none());
    }

    #[test]
    fn package_renderer_rejects_unavailable_presentation_diagnostics() {
        let mut config = OutputConfig::default();
        assert!(config.check_package_stats().is_ok());
        config.timing_feed = true;
        assert!(config.check_package_stats().is_err());
        config.timing_feed = false;
        config.layout = tsuki_sdk::timing_feed::StatsLayout::parse(
            br#"{"contract":"stats-layout/1","scale_percent":105,"rows":["cpu_prepare"]}"#,
        )
        .unwrap();
        assert!(config.check_package_stats().is_err());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn explicit_vaapi_respects_decoder_policy() {
        let unavailable = DecodePreference::vaapi(
            crate::VaapiDevice::Path("/nonexistent/sdk-test-absent-device".into()),
            None,
        )
        .unwrap();
        let open = |policy| Decoder::selected(None, &unavailable, Mode::default(), policy);
        assert!(
            open(DecoderPolicy::Software)
                .err()
                .unwrap()
                .to_string()
                .contains("VA-API")
        );
        assert!(
            open(DecoderPolicy::Hardware)
                .err()
                .unwrap()
                .to_string()
                .contains("required hardware")
        );
        assert!(!open(DecoderPolicy::Automatic).unwrap().hardware);
        let auto = DecodePreference::vaapi(crate::VaapiDevice::Auto, Some("hevc10")).unwrap();
        assert_eq!(auto.profile(), Profile::parse("hevc10").unwrap());
        assert!(Decoder::selected(None, &auto, Mode::default(), DecoderPolicy::Software).is_err());
    }

    fn unit(len: usize, idr: bool) -> AccessUnit {
        AccessUnit {
            data: vec![0; len],
            pyro_packets: Vec::new(),
            critical_packets: 0,
            idr,
            sequence: 0,
            rtp: 0,
            receive_us: 0,
            reassembled_us: 0,
            source_us: 0,
            capture_host_us: 0,
            modeled_lead_us: 0,
            hdr: false,
            full_range: false,
            #[cfg(linux_pyrowave)]
            mastering: None,
            arrived: Instant::now(),
        }
    }

    #[test]
    fn decoder_policy_preserves_tags_and_checks_packet_maps() -> Result<()> {
        let (mut worker, order) =
            Decoder::plan(codec::VAAPI | codec::SOFTWARE, DecoderPolicy::Automatic)?;
        assert_eq!(order, [codec::VAAPI, codec::SOFTWARE]);
        let (_, hardware) = Decoder::plan(codec::VAAPI | codec::SOFTWARE, DecoderPolicy::Hardware)?;
        assert_eq!(hardware, [codec::VAAPI]);
        assert!(Decoder::plan(codec::DIRECT, DecoderPolicy::Software).is_err());

        let mut picture = unit(6, true);
        picture.hdr = true;
        picture.full_range = true;
        assert_eq!(Decoder::query_tags(&mut worker, &picture)?, (3, 1, 0));
        picture.pyro_packets = vec![
            PyroPacket { size: 4, flags: 2 },
            PyroPacket { size: 2, flags: 1 },
        ];
        picture.critical_packets = 1;
        assert_eq!(Decoder::query_tags(&mut worker, &picture)?, (3, 1, 1));
        picture.critical_packets = 2;
        assert!(Decoder::query_tags(&mut worker, &picture).is_err());
        picture.critical_packets = 1;
        picture.data.pop();
        assert!(Decoder::query_tags(&mut worker, &picture).is_err());
        Ok(())
    }

    #[test]
    fn low_latency_sheds_only_expired_independent_units() {
        for (pyro, low_latency, expired) in [
            (true, true, true),
            (false, true, true),
            (true, false, true),
            (true, true, false),
        ] {
            let mut queue = Queue::default();
            for sequence in 1..=2 {
                let mut picture = unit(100, sequence == 1);
                picture.sequence = sequence;
                if pyro {
                    picture.pyro_packets.push(PyroPacket::default());
                }
                if expired {
                    picture.arrived -= Duration::from_millis(25);
                }
                queue.push(picture);
            }
            let skipped = pyro && low_latency && expired;
            assert_eq!(
                queue
                    .pop_for_playback(low_latency, 116, 0)
                    .unwrap()
                    .1
                    .sequence,
                if skipped { 2 } else { 1 }
            );
            assert_eq!(queue.bytes, if skipped { 0 } else { 100 });
            assert_eq!(queue.dropped, u64::from(skipped));
        }
    }

    #[test]
    fn scheduled_recovery_requires_a_contiguous_successor_and_bounded_age() {
        for (next, age, expected) in [(2, 12, 1), (3, 12, 3), (2, 26, 2)] {
            let mut queue = Queue::default();
            for sequence in [1, next] {
                let mut picture = unit(100, sequence == 1);
                picture.sequence = sequence;
                picture.pyro_packets.push(PyroPacket::default());
                picture.arrived -= Duration::from_millis(age);
                queue.push(picture);
            }
            let (_, picture) = queue.pop_for_playback(true, 116, u64::MAX).unwrap();
            assert_eq!(picture.sequence, expected);
        }
    }

    #[test]
    fn ingress_bounds_bytes_and_recovers_only_at_idr() {
        let mut queue = Queue::default();
        assert!(!queue.accepts(1, false));
        for i in 0..QUEUE_BYTES / MAX_UNIT_BYTES {
            assert!(queue.accepts(MAX_UNIT_BYTES, i == 0));
            queue.push(unit(MAX_UNIT_BYTES, i == 0));
        }
        assert!(!queue.accepts(1, false));
        assert!(queue.pop().is_none());
        assert!(queue.accepts(1, true));
        queue.push(unit(1, true));
        let (epoch, next) = queue.pop().unwrap();
        assert_eq!(epoch, 1);
        assert!(next.idr);
        queue.close();
        assert!(!queue.accepts(1, true));
    }

    #[cfg(linux_pyrowave)]
    #[test]
    fn early_decode_only_claims_fresh_independent_successors() {
        let mut q = Queue::default();
        let mut u = unit(100, true);
        u.pyro_packets.push(PyroPacket::default());
        q.push(u);
        assert!(q.take_successor(1, 25000).is_none());
        assert!(q.take_successor(u32::MAX, 0).is_none());
        assert_eq!(q.take_successor(u32::MAX, 25000).unwrap().1.sequence, 0);
        assert!(q.empty() && q.bytes == 0);
        let mut u = unit(100, true);
        u.sequence = 1;
        u.arrived -= Duration::from_millis(26);
        u.pyro_packets.push(PyroPacket::default());
        q.push(u);
        assert!(q.take_successor(0, 40000).is_none());
        assert_eq!(q.units.len(), 1);
    }

    #[cfg(sdl_presenter)]
    #[test]
    fn timed_pyrowave_queue_preserves_four_4k_pictures() {
        let mut q = Queue::default();
        for (i, len) in [728736, 728624, 728736, 704572].into_iter().enumerate() {
            assert!(q.accepts_live(len, true, 720));
            let mut picture = unit(len, true);
            picture.sequence = i as u32 + 1;
            picture.pyro_packets.push(PyroPacket::default());
            q.push(picture);
        }
        assert_eq!(q.dropped, 0);
        assert_eq!(q.units.len(), QUEUE_ITEMS);
        assert!(q.accepts_live(728736, true, 720));
        assert_eq!(q.dropped, 1);
        assert_eq!(q.pop().unwrap().1.sequence, 2);
    }

    #[cfg(sdl_presenter)]
    #[test]
    fn large_pyrowave_pictures_keep_two_slots_without_resetting_the_chain() {
        let mut q = Queue::default();
        assert!(!q.accepts_live(MAX_UNIT_BYTES + 1, true, 0));
        let generation = q.generation;
        for i in 0..3 {
            let len = MAX_PYRO_BYTES - 2 + i;
            assert!(q.accepts_live(len, true, 4096));
            q.push(unit(len, true));
        }
        assert_eq!(q.units.len(), 2);
        assert_eq!(q.bytes, 2 * MAX_PYRO_BYTES - 1);
        assert!(!q.accepts_live(MAX_PYRO_BYTES + 1, true, 4096));
        assert!(!q.accepts_live(MAX_PYRO_BYTES, true, 4097));
        assert_eq!(q.pop().unwrap().0, generation);
        assert_eq!(q.pop().unwrap().1.data.len(), MAX_PYRO_BYTES);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn fixed_ullm_waits_for_matched_feedback_and_keeps_one_local_frame() -> Result<()> {
        use std::cell::{Cell, RefCell};

        #[derive(Default)]
        struct Gate {
            pending: Cell<bool>,
            prepared: Cell<Option<u64>>,
            submitted: RefCell<Vec<(u64, u64)>>,
            skipped: RefCell<Vec<(u32, u64)>>,
            animated: Cell<bool>,
            pixel: Cell<Option<u8>>,
            generated: Cell<bool>,
        }
        struct RendererStub<'a>(&'a Gate);
        impl Renderer for RendererStub<'_> {
            fn overlap_input_with_decode(&self) -> bool {
                true
            }
            fn prepare_handoff(&mut self, _: &Frame, id: u64, _: bool) -> Result<()> {
                assert!(self.0.prepared.replace(Some(id)).is_none());
                Ok(())
            }
            fn handoff_ready(&mut self) -> Result<bool> {
                Ok(!self.0.pending.get())
            }
            fn submit(
                &mut self,
                frame: &Frame,
                id: u64,
                _: Option<&mut Oracle>,
            ) -> Result<Submission> {
                assert!(!self.0.pending.replace(true), "second unconfirmed present");
                if let Some(prepared) = self.0.prepared.take() {
                    assert_eq!(
                        prepared, id,
                        "Vulkan must submit the prepared presentation ID"
                    );
                }
                self.0.submitted.borrow_mut().push((id, frame.4));
                self.0.pixel.set(frame.0.first().copied());
                self.0
                    .generated
                    .set(frame.1.tags == [0; 4] && frame.1.reassembled_us == 0);
                Ok(Submission::Accepted)
            }
            fn can_redraw(&self) -> bool {
                self.0.animated.get()
            }
            fn redraw(&mut self, _: u64) -> Result<bool> {
                Ok(self.0.animated.get())
            }
            fn local_skip(&mut self, frame: &Frame) -> Option<crate::diagnostics::Sample> {
                self.0.skipped.borrow_mut().push((frame.1.tags[0], frame.4));
                None
            }
            fn toggle_overlay(&mut self) {}
            fn enable_feedback(&mut self) {}
            fn suspend_feedback(&mut self) {}
            fn poll_feedback(&mut self) {}
        }

        // SDL's video and controller tests must not initialize or tear down
        // the same global SDL state on different test threads.
        const CHILD: &str = "M7_TEST_HANDOFF_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let output = std::process::Command::new(std::env::current_exe()?)
                .args([
                    "--exact",
                    "video::tests::fixed_ullm_waits_for_matched_feedback_and_keeps_one_local_frame",
                ])
                .env(CHILD, "1")
                .env("SDL_VIDEODRIVER", "dummy")
                .output()?;
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return Ok(());
        }
        let sdl = sdl3::init()?;
        let video = sdl.video()?;
        let window = video.window("handoff test", 64, 64).hidden().build()?;
        let mut events = sdl.event_pump()?;
        let mode = Mode {
            width: 256,
            height: 256,
            fps: 120,
        };
        let mut decoder =
            Decoder::open(&DecodePreference::Software, mode, DecoderPolicy::Software)?;
        let tmp = tempfile::tempdir()?;
        let gate = Gate::default();
        let mut playback = Playback::new(
            window,
            Box::new(RendererStub(&gate)),
            &mut events,
            &mut decoder,
        );

        let frame = |seq: u32| {
            Frame(
                Vec::new(),
                FrameMeta {
                    tags: [seq, 0, 0, 0],
                    ..Default::default()
                },
                Profile::H264,
                mode,
                u64::from(seq) * 8_333,
                None,
            )
        };
        playback.offer_decoded(1, frame(1))?;
        playback.offer_decoded(2, frame(2))?;
        playback.service_handoff()?;
        assert_eq!(*gate.submitted.borrow(), [(1, 8_333)]);
        assert!(playback.awaiting_handoff());

        // The flip arrived during decode. Don't start a permanent one-frame
        // queue by submitting 2 when picture 3 is already a full period newer.
        gate.pending.set(false);
        playback.offer_decoded(3, frame(3))?;
        assert_eq!(*gate.submitted.borrow(), [(1, 8_333), (3, 24_999)]);
        assert_eq!(*gate.skipped.borrow(), [(2, 16_666)]);
        assert!(!playback.awaiting_handoff());

        // Without a new confirmation, keep only the newest held picture.
        playback.offer_decoded(4, frame(4))?;
        playback.offer_decoded(5, frame(5))?;
        assert_eq!(*gate.skipped.borrow(), [(2, 16_666), (4, 33_332)]);

        // A short decode burst can still fill consecutive display slots.
        let mut burst = frame(6);
        burst.4 = 42_000;
        gate.pending.set(false);
        playback.offer_decoded(6, burst)?;
        assert_eq!(
            *gate.submitted.borrow(),
            [(1, 8_333), (3, 24_999), (5, 41_665)]
        );
        assert!(playback.awaiting_handoff());
        gate.pending.set(false);
        playback.service_handoff()?;
        assert_eq!(
            *gate.submitted.borrow(),
            [(1, 8_333), (3, 24_999), (5, 41_665), (6, 42_000)]
        );
        assert!(!playback.awaiting_handoff());

        // With overlap enabled, even an open gate lets the loop service
        // input once between decode and presentation, without a second pop.
        gate.pending.set(false);
        playback.enable_input_overlap();
        playback.offer_decoded(7, frame(7))?;
        assert_eq!(gate.prepared.get(), Some(7));
        assert!(playback.awaiting_handoff());
        assert_eq!(gate.submitted.borrow().last().unwrap().0, 6);
        playback.service_handoff()?;
        assert_eq!(gate.submitted.borrow().last().unwrap().0, 7);
        assert!(!playback.awaiting_handoff());

        // The provider chooses two offsets. Backpressure and a broken
        // decode chain cancel opportunities without consuming IDs.
        let mut layer =
            crate::plugins::native::Plugins::<crate::plugins::native::VideoFilter>::fixture_layer(
                tmp.path(),
            )?;
        let planar = |seq| {
            let mut f = frame(seq);
            f.0 = vec![0; Profile::H264.size(mode)];
            f
        };
        let mut real = planar(8);
        layer.apply(&mut real)?;
        assert!(real.5.unwrap() != Default::default());
        playback.post.push(Box::new(layer));
        gate.pending.set(false);
        playback.present_frame(8, real)?;
        let due = |s: &mut Spare| {
            s.start = Instant::now() - Duration::from_micros(s.offsets[s.index].into());
        };
        let s = playback.spare.as_mut().unwrap();
        assert_eq!(&s.offsets[..s.count], &[s.interval / 4, s.interval * 3 / 4]);
        due(s);
        playback.on_idle()?;
        assert_eq!(playback.spare.as_ref().unwrap().index, 1);
        assert_eq!(gate.submitted.borrow().last().unwrap().0, 8);
        due(playback.spare.as_mut().unwrap());
        let limit = Duration::from_millis(20);
        assert_eq!(playback.idle_timeout(limit), Duration::ZERO);
        playback.discard_spare();
        assert_eq!(playback.idle_timeout(limit), limit);
        let mut real = planar(9);
        playback.post[0].apply(&mut real)?;
        gate.pending.set(false);
        playback.present_frame(9, real)?;
        for id in [10, 11] {
            due(playback.spare.as_mut().unwrap());
            gate.pending.set(false);
            playback.on_idle()?;
            assert_eq!(gate.submitted.borrow().last(), Some(&(id, 0)));
        }
        assert!(playback.spare.is_none());
        gate.pending.set(false);
        let mut real = planar(10);
        playback.post[0].apply(&mut real)?;
        playback.present_frame(10, real)?;
        gate.pending.set(false);
        playback.spare.as_mut().unwrap().start = Instant::now() - Duration::from_secs(1);
        playback.on_idle()?;
        playback.on_idle()?;
        assert!(playback.spare.is_none());
        assert_eq!(gate.submitted.borrow().last().unwrap().0, 12);
        assert_eq!(
            std::fs::read_to_string(tmp.path().join("events"))?,
            "open\nextra\nextra\n"
        );
        playback.post.clear();

        // A pending presentation must block redraw. Retain the original pixels
        // across repeated idle calls and keep IDs unique on resumed delivery.
        struct Idle;
        impl PostProcess for Idle {
            fn apply(&mut self, f: &mut Frame) -> Result<()> {
                assert_eq!(f.0[0], 0);
                f.0[0] += 1;
                Ok(())
            }
            fn can_redraw(&self) -> bool {
                true
            }
            fn redraw(&mut self, _: u64) -> Result<bool> {
                Ok(true)
            }
        }
        playback.post.push(Box::new(Idle));
        playback.layer_inputs.push_back((20, planar(20)));
        gate.pending.set(false);
        playback.present_frame(20, planar(20))?;
        for next in [23, 24] {
            playback.redraw.as_mut().unwrap().0 = Instant::now() - Duration::from_millis(30);
            playback.on_idle()?;
            assert_eq!(gate.submitted.borrow().last().unwrap().0, next - 1);
            gate.pending.set(false);
            playback.on_idle()?;
            assert_eq!(gate.submitted.borrow().last().unwrap().0, next);
        }
        gate.pending.set(false);
        playback.present_frame(21, planar(21))?;
        assert_eq!(gate.submitted.borrow().last().unwrap().0, 25);

        // Only the middle of three filters is animated. Its repaint keeps the
        // lower one's work and runs itself and the upper one again, in order.
        struct Step(u8, bool);
        impl PostProcess for Step {
            fn apply(&mut self, f: &mut Frame) -> Result<()> {
                f.0[0] = f.0[0] * 2 + self.0;
                Ok(())
            }
            fn can_redraw(&self) -> bool {
                self.1
            }
            fn redraw(&mut self, _: u64) -> Result<bool> {
                Ok(self.1)
            }
        }
        let idle = |playback: &mut Playback| {
            gate.pending.set(false);
            playback.redraw.as_mut().unwrap().0 = Instant::now() - Duration::from_millis(30);
            playback.on_idle()
        };
        playback.post = vec![
            Box::new(Step(1, false)),
            Box::new(Step(2, true)),
            Box::new(Step(3, false)),
        ];
        let mut real = planar(30);
        playback.filter(30, &mut real)?;
        assert_eq!((real.0[0], playback.layer_inputs.len()), (11, 1));
        gate.pending.set(false);
        playback.present_frame(30, real)?;
        for _ in 0..2 {
            gate.pixel.take();
            idle(&mut playback)?;
            assert_eq!(gate.pixel.get(), Some(11));
            assert!(gate.generated.get());
        }
        // A second animated filter still leaves one saved input per picture.
        playback.post[2] = Box::new(Step(3, true));
        let mut real = planar(31);
        playback.filter(31, &mut real)?;
        assert_eq!(playback.layer_inputs.len(), 1);
        gate.pending.set(false);
        playback.present_frame(31, real)?;
        idle(&mut playback)?;
        assert_eq!(gate.pixel.get(), Some(11));

        // Nothing but the renderer's own plugins are animated. The filtered
        // picture is kept as it is, without a copy or another filter pass.
        playback.post = vec![Box::new(Step(1, false))];
        gate.animated.set(true);
        let mut real = planar(32);
        playback.filter(32, &mut real)?;
        let pixels = real.0.as_ptr();
        assert!(playback.layer_inputs.is_empty());
        gate.pending.set(false);
        playback.present_frame(32, real)?;
        assert!(!gate.generated.get());
        for _ in 0..2 {
            gate.pixel.take();
            idle(&mut playback)?;
            assert_eq!(gate.pixel.get(), Some(1));
            assert!(gate.generated.get());
            assert_eq!(playback.redraw.as_ref().unwrap().2.0.as_ptr(), pixels);
        }
        gate.animated.set(false);
        gate.pixel.take();
        idle(&mut playback)?;
        assert_eq!(gate.pixel.get(), None);

        // A resumed Vulkan handoff includes all intervening repaint IDs.
        gate.pending.set(false);
        let resumed = 33 + playback.additional_ids;
        playback.offer_decoded(33, frame(33))?;
        playback.service_handoff()?;
        assert_eq!(gate.submitted.borrow().last().unwrap().0, resumed);

        // Scheduled filter output moves input, but must never become the
        // source for a renderer plugin's next idle repaint.
        struct Extra;
        impl PostProcess for Extra {
            fn apply(&mut self, _: &mut Frame) -> Result<()> {
                Ok(())
            }
            fn schedule(
                &mut self,
                _: &FrameMeta,
                interval: u32,
                offsets: &mut [u32],
            ) -> Result<usize> {
                offsets[0] = interval / 4;
                Ok(1)
            }
            fn extra(&mut self, frame: &mut Frame, _: u64, _: u32) -> Result<bool> {
                frame.0[0] = 99;
                frame.5 = Some(Default::default());
                Ok(true)
            }
        }
        gate.animated.set(true);
        gate.pending.set(false);
        playback.post = vec![Box::new(Extra)];
        let mut real = planar(34);
        real.0[0] = 7;
        real.3.fps = 10;
        playback.present_frame(34, real)?;
        assert!(!playback.remapped);
        due(playback.spare.as_mut().unwrap());
        gate.pending.set(false);
        playback.on_idle()?;
        assert_eq!(gate.pixel.get(), Some(99));
        assert!(playback.remapped);
        assert!(playback.spare.is_none());
        idle(&mut playback)?;
        assert_eq!(gate.pixel.get(), Some(7));
        assert!(!playback.remapped);
        assert_eq!(gate.submitted.borrow().last(), Some(&(resumed + 3, 0)));

        // A short burst can drain an older picture on the way to offering
        // a newer one. Only the newer picture may schedule extra frames.
        playback.overlap_input = false;
        gate.pending.set(true);
        playback.offer_decoded(35, planar(35))?;
        let mut burst = planar(36);
        burst.4 = playback.deferred.as_ref().unwrap().1.4 + 1;
        gate.pending.set(false);
        playback.offer_decoded(36, burst)?;
        assert_eq!(gate.submitted.borrow().last().unwrap().0, resumed + 4);
        assert!(playback.spare.is_none());
        assert!(playback.awaiting_handoff());
        gate.pending.set(false);
        playback.service_handoff()?;
        assert_eq!(playback.spare.as_ref().unwrap().id, resumed + 5);
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "requires a VA-API render node and MOONLIGHT_TEST_VAAPI_FIXTURE"]
    fn vaapi_hardware_only_discovers_a_device_and_never_falls_back() -> Result<()> {
        let path = std::env::var_os("MOONLIGHT_TEST_VAAPI_FIXTURE")
            .expect("set MOONLIGHT_TEST_VAAPI_FIXTURE to a 720p H.264 clip");
        let mut input = std::io::BufReader::new(std::fs::File::open(path)?);
        let signal = Arc::new(AtomicBool::new(false));
        with_output(
            true,
            &signal,
            &DecodePreference::Explicit(Profile::H264),
            OutputConfig {
                decoder: DecoderPolicy::Hardware,
                ..Default::default()
            },
            |playback| {
                for seq in 0..5 {
                    let unit = read_fixture_unit(&mut input, seq)?.expect("missing access unit");
                    assert_eq!(playback.process(0, unit)?, DecodeProgress::Normal);
                }
                assert_eq!(playback.decoder.surface_counts(), (5, 5));
                assert_eq!(playback.stats.presented, 5);
                playback.decoder.inject_failure = true;
                let unit = read_fixture_unit(&mut input, 5)?.expect("missing access unit");
                let error = playback.process(0, unit).unwrap_err();
                assert!(
                    error
                        .to_string()
                        .contains("injected decoder-output failure")
                );
                assert!(playback.decoder.hardware);
                assert!(!playback.recovering());
                Ok(())
            },
        )
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "requires VA-API and an independently generated short-GOP fixture"]
    fn vaapi_hardware_recovers_at_next_idr() {
        let path = std::env::var_os("MOONLIGHT_TEST_VAAPI_FIXTURE")
            .expect("set MOONLIGHT_TEST_VAAPI_FIXTURE to the generated short-GOP clip");
        let node = std::env::var_os("MOONLIGHT_TEST_RENDER_NODE")
            .map(PathBuf::from)
            .or_else(|| vaapi_nodes().into_iter().next())
            .expect("no VA-API render node");
        let node = std::fs::canonicalize(node).unwrap();
        let open_nodes = || {
            std::fs::read_dir("/proc/self/fd")
                .unwrap()
                .flatten()
                .filter(|fd| std::fs::canonicalize(fd.path()).is_ok_and(|path| path == node))
                .count()
        };
        let initial_fds = open_nodes();
        let signal = Arc::new(AtomicBool::new(false));
        let mut input = std::io::BufReader::new(std::fs::File::open(path).unwrap());
        let preference =
            DecodePreference::vaapi(crate::VaapiDevice::Path(node.clone()), None).unwrap();
        with_output(
            true,
            &signal,
            &preference,
            OutputConfig::default(),
            |playback| {
                assert!(playback.decoder.hardware);
                assert!(open_nodes() > initial_fds);
                let mut queue = Queue::default();
                let mut skipped = 0;
                let mut recovered = None;
                for seq in 0..60 {
                    let unit =
                        read_fixture_unit(&mut input, seq)?.expect("60 fixture access units");

                    if !queue.accepts(unit.data.len(), unit.idr) {
                        assert!((6..20).contains(&seq));
                        skipped += 1;
                        continue;
                    }
                    if seq == 5 {
                        assert_eq!(playback.decoder.surface_counts(), (5, 5));
                        assert_eq!(playback.stats.presented, 5);
                        playback.decoder.inject_failure = true;
                    }
                    queue.push(unit);
                    let (epoch, unit) = queue.pop().unwrap();
                    let presented_before = playback.stats.presented;
                    match playback.process(epoch, unit)? {
                        DecodeProgress::NeedIdr => {
                            assert_eq!(seq, 5);
                            assert!(!playback.decoder.hardware);
                            assert!(playback.recovering());
                            assert_eq!(playback.stats.presented, presented_before);
                            assert_eq!(
                                open_nodes(),
                                initial_fds,
                                "VA-API device fd survived fallback"
                            );
                            queue.break_chain();
                        }
                        DecodeProgress::Normal if seq >= 20 && recovered.is_none() => {
                            assert_eq!(seq, 20);
                            assert!(!playback.recovering());
                            assert_eq!(playback.stats.presented, presented_before + 1);
                            recovered = Some(seq);
                        }
                        DecodeProgress::Normal => {}
                    }
                }
                assert_eq!(recovered, Some(20));
                assert_eq!(skipped, 14);
                assert_eq!(playback.stats.presented, 45);
                assert_eq!(queue.close(), 14);
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(open_nodes(), initial_fds);
    }
}
