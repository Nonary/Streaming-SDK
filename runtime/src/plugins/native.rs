//! Trusted media_provider.h adapter. Only a resolved package slot can supply
//! the library path. An instance owns its table, module and native context.
//! Handles stay on one thread. The session adapter alone transfers exclusive
//! ownership of a negotiated session to its worker, as required by its ABI.
pub(crate) mod draw;
pub(crate) mod extra;
pub(crate) mod hooks;
pub(crate) mod protocol;
use super::{
    authority,
    packaged::{Arranged, Preferences, Provider, Selection, Slot},
};
use crate::{
    control::Result,
    desktop::provider::{DesktopEvent, Report},
    input::Pad,
    video::{AccessUnit, FrameMeta, Mode, Presentation, Profile},
};
#[cfg(all(test, any(target_os = "linux", all(windows, target_env = "gnu"))))]
use std::path::Path;
use std::{
    ffi::{CStr, CString, c_char, c_void},
    marker::PhantomData,
    ptr::{self, NonNull},
};
#[cfg(streaming_media)]
pub(crate) use streaming_plugins::native::RepairFn;
use streaming_plugins::native::{
    self as abi, Context, Open, RENDER_DECODE_OUTPUT, playback_selection,
};

#[repr(C)]
struct RenderFrame {
    base: FrameMeta,
    decoder_output_us: u64,
}

#[derive(Default, Clone, Copy)]
#[repr(C)]
pub(crate) struct Controller {
    pub state: Pad,
    pub family: u32,
}

#[cfg(any(windows, target_os = "linux"))]
unsafe extern "C" {
    fn m7_repair_broker() -> *const abi::Table;
    fn m7_repair_probe(path: *const c_void) -> i32;
    fn m7_repair_open(path: *const c_void, info: *const Open) -> Context;
}

fn dispatch(slot: Slot, provider: &Provider) -> Result<abi::Dispatch> {
    let grants = authority::callbacks(slot, provider)?;
    // Linked callbacks belong to the application itself. Registration
    // rejects file references, imports and exports on such providers.
    if provider.is_linked() || !authority::isolated() {
        return Ok(abi::Dispatch {
            grants,
            repair: None,
        });
    }
    #[cfg(any(windows, target_os = "linux"))]
    if slot == Slot::VideoRepair
        && provider.id() == "core.video-repair.fsr3"
        && !provider.requires_native_api()
    {
        #[cfg(target_os = "linux")]
        let path = CString::new(provider.path().as_os_str().as_encoded_bytes())?;
        #[cfg(windows)]
        let path: Vec<u16> =
            std::os::windows::ffi::OsStrExt::encode_wide(provider.path().as_os_str())
                .chain([0])
                .collect();
        // Playback starts the worker at open. Preflight never opens a device.
        if matches!(authority::active()?, authority::Command::CheckMedia)
            // SAFETY: path is a live, NUL-terminated, platform-native string.
            && unsafe { m7_repair_probe(path.as_ptr().cast()) } != 0
        {
            return Err("FSR SDK worker failed preflight".into());
        }
        return Ok(abi::Dispatch {
            grants,
            repair: Some(abi::RepairBroker {
                table: m7_repair_broker,
                open: m7_repair_open,
                path,
            }),
        });
    }
    Err(format!(
        "{} has no compatible SDK worker for {}",
        provider.id(),
        slot.interface()
    )
    .into())
}

pub(super) fn install_frame_clock() {
    unsafe extern "C" {
        fn ml_frame_clock() -> u64;
    }
    // SAFETY: linked transport clock, valid on all threads for process lifetime.
    unsafe {
        abi::install_frame_clock(ml_frame_clock);
    }
}

pub(crate) fn preflight(args: &[&str]) -> Result<bool> {
    if args == ["plugins", "check-media"] {
        // SAFETY: check the authority and binding before each load. The
        // broker uses a static repair table and a platform-native path.
        let checked = unsafe { crate::plugins::manager().check_media_with(Some(dispatch))? };
        for m in &checked {
            println!("{}\t{}\tABI {}", m.id, m.contract, m.abi);
        }
        println!("checked {} package media providers", checked.len());
        return Ok(true);
    }
    #[cfg(any(windows, target_os = "linux"))]
    return crate::video::pacing_plugin::preflight(args);
    #[cfg(not(any(windows, target_os = "linux")))]
    // SAFETY: only explicit distributor checks run trusted package code.
    unsafe {
        crate::plugins::manager().run_preflight(args)
    }
}

// The same ABI table is used for every slot. Keep the role in the Rust type
// so only callbacks checked for that slot can be called by a consumer.
pub(crate) struct Factory<Role>(abi::Factory, PhantomData<Role>);
pub(crate) struct Factories<Role>(abi::Factories, PhantomData<Role>);
pub(crate) struct Plugins<Role>(abi::Plugins, PhantomData<Role>);
#[repr(transparent)]
pub(crate) struct Instance<Role>(abi::Instance, PhantomData<Role>);

impl<Role> std::ops::Deref for Instance<Role> {
    type Target = abi::Instance;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}
impl<Role> std::ops::DerefMut for Instance<Role> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}
impl<Role> Factory<Role> {
    fn module(&self) -> &abi::Module {
        self.0.module()
    }
    fn prepare(slot: Slot, selection: Selection) -> Result<Self> {
        // SAFETY: only the application package supplies native libraries.
        Ok(Self(
            unsafe { abi::Factory::prepare_with(slot, selection, Some(dispatch))? },
            PhantomData,
        ))
    }
    fn open(self, args: Open) -> Result<Instance<Role>> {
        self.open_with_device(args, ptr::null_mut(), 0)
    }
    fn open_with_device(self, args: Open, device: Context, detail: u32) -> Result<Instance<Role>> {
        // SAFETY: role-specific adapters below own their window/device for
        // the lifetime of the session on this thread.
        let i = unsafe { self.0.open_with_device(args, device, detail)? };
        Ok(Instance(i, PhantomData))
    }
}
impl<Role> Default for Factories<Role> {
    fn default() -> Self {
        Self(Default::default(), PhantomData)
    }
}
impl<Role> Default for Plugins<Role> {
    fn default() -> Self {
        Self(Default::default(), PhantomData)
    }
}
impl<Role> Factories<Role> {
    pub(crate) fn load(slot: Slot, arranged: Arranged) -> Result<Self> {
        // SAFETY: selection is limited to the trusted application package.
        Ok(Self(
            unsafe { abi::Factories::load_with(slot, arranged, Some(dispatch))? },
            PhantomData,
        ))
    }
    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
    fn open(self, args: Open, device: Context, detail: u32) -> Result<Plugins<Role>> {
        // SAFETY: the same device lifetime rules as Factory::open_with_device.
        let plugins = unsafe { self.0.open(args, device, detail)? };
        Ok(Plugins(plugins, PhantomData))
    }
}
impl<Role> Plugins<Role> {
    pub fn answer(&self, claim: &str, can: impl Fn(&Instance<Role>) -> bool) -> Option<usize> {
        self.chain(claim).find(|i| can(&self[*i]))
    }
    pub fn chain(&self, claim: &str) -> impl Iterator<Item = usize> {
        self.0.chain(claim)
    }
    pub fn running(&self) -> impl Iterator<Item = usize> {
        self.0.running()
    }
    pub fn turn_off(&mut self, index: usize) -> bool {
        self.0.turn_off(index)
    }
    pub fn reset(&mut self) {
        self.0.reset()
    }
    #[cfg(any(streaming_media, test))]
    fn iter(&self) -> impl Iterator<Item = &Instance<Role>> {
        self.0.iter().enumerate().map(|(index, _)| &self[index])
    }
}
impl<Role> std::ops::Index<usize> for Plugins<Role> {
    type Output = Instance<Role>;
    fn index(&self, i: usize) -> &Instance<Role> {
        // SAFETY: transparent role marker over the checked ABI instance.
        unsafe { &*ptr::from_ref(&self.0[i]).cast::<Instance<Role>>() }
    }
}
impl<Role> std::ops::IndexMut<usize> for Plugins<Role> {
    fn index_mut(&mut self, i: usize) -> &mut Instance<Role> {
        // SAFETY: the adapter only dispatches methods through the exclusive
        // reference and leaves each owned instance in its original position.
        unsafe { &mut *ptr::from_mut(self.0.item_mut(i)).cast::<Instance<Role>>() }
    }
}
macro_rules! media_role {
    ($role:ident, $slot:ident) => {
        pub(crate) enum $role {}

        impl Factory<$role> {
            pub fn select(prefs: &mut Preferences) -> Result<Option<Self>> {
                playback_selection(prefs, Slot::$slot)?
                    .map(Self::load)
                    .transpose()
            }
            fn load(selection: Selection) -> Result<Self> {
                Self::prepare(Slot::$slot, selection)
            }
        }
    };
}

macro_rules! shared_role {
    ($role:ident, $slot:ident) => {
        pub(crate) enum $role {}

        impl Factories<$role> {
            #[cfg_attr(not(windows), allow(dead_code))]
            pub fn select(prefs: &mut Preferences) -> Result<Self> {
                Self::load(Slot::$slot, prefs.arrange(Slot::$slot)?)
            }
        }
        #[cfg(all(test, any(target_os = "linux", all(windows, target_env = "gnu"))))]
        impl Factory<$role> {
            #[allow(dead_code)]
            pub fn load(selection: Selection) -> Result<Self> {
                Self::prepare(Slot::$slot, selection)
            }
        }
    };
}

pub(crate) enum Stream {}
pub(crate) enum Host {}
pub(crate) enum Session {}
media_role!(VideoDecoder, Decoder);
media_role!(VideoRenderer, Renderer);
shared_role!(VideoFilter, VideoFilter);
shared_role!(VideoDraw, VideoDraw);
#[cfg(any(streaming_media, test))]
shared_role!(VideoSource, VideoSource);
#[cfg(streaming_media)]
media_role!(VideoRepair, VideoRepair);
#[cfg(sdl_controllers)]
media_role!(Controllers, Controllers);
shared_role!(Desktop, Desktop);
media_role!(Audio, Audio);
media_role!(Data, Data);

fn video_open(mode: Mode, profile: Profile) -> Open {
    Open {
        width: mode.width,
        height: mode.height,
        fps: mode.fps as u32,
        format: profile.0 as u32,
        flags: u32::from(profile.1),
        ..Open::default()
    }
}

impl Factory<VideoDecoder> {
    pub fn id(&self) -> &str {
        &self.module().id
    }
    pub fn hardware(&self) -> bool {
        self.module().api.capabilities & 1 != 0
    }
    pub fn decoder(self, mode: Mode, profile: Profile) -> Result<Instance<VideoDecoder>> {
        self.open(video_open(mode, profile))
    }
}

impl Factory<VideoRenderer> {
    pub fn opengl(&self) -> bool {
        self.module().api.capabilities & 2 != 0
    }
    pub fn vulkan(&self) -> bool {
        self.module().api.capabilities & 4 != 0
    }
    pub fn renderer(
        self,
        mode: Mode,
        profile: Profile,
        window: &sdl3::video::Window,
        presentation: Presentation,
    ) -> Result<Instance<VideoRenderer>> {
        let mut info = video_open(mode, profile);
        info.window = window.raw().cast();
        info.flags |= (u32::from(presentation.vsync) << 1) | (u32::from(presentation.pacing) << 2);
        info.flags |= self.module().api.capabilities & RENDER_DECODE_OUTPUT;
        self.open(info)
    }
}

impl Factories<VideoFilter> {
    pub fn filter(self, mode: Mode, profile: Profile) -> Result<Plugins<VideoFilter>> {
        self.open(video_open(mode, profile), ptr::null_mut(), 0)
    }
}

#[cfg(streaming_media)]
impl Factory<VideoRepair> {
    #[cfg(all(test, linux_pyrowave))]
    pub fn fixture(root: &Path) -> Result<Self> {
        let mut selected = Slot::VideoRepair.fixture(root)?;
        selected.config.insert("enabled".into(), true.into());
        Self::load(selected)
    }

    #[cfg(linux_pyrowave)]
    pub fn vulkan_repair(
        self,
        mode: Mode,
        profile: Profile,
        interval_tolerance_us: u32,
    ) -> Result<Instance<VideoRepair>> {
        // M7_REPAIR_VULKAN_FSR in repair_provider.h. An older GL-only
        // module must never receive a handle to a Vulkan object.
        const VULKAN_FSR: u32 = 8;
        if self.module().api.capabilities & VULKAN_FSR == 0 {
            return Err(format!(
                "{} lacks Vulkan FSR support. Update the repair provider.",
                self.module().id
            )
            .into());
        }
        let mut args = video_open(mode, profile);
        args.flags |= VULKAN_FSR;
        self.open_with_device(args, ptr::null_mut(), interval_tolerance_us)
    }

    pub fn repair(
        self,
        mode: Mode,
        profile: Profile,
        device: NonNull<c_void>,
        interval_tolerance_us: u32,
    ) -> Result<Instance<VideoRepair>> {
        self.open_with_device(
            video_open(mode, profile),
            device.as_ptr(),
            interval_tolerance_us,
        )
    }
}

#[cfg(streaming_media)]
impl Instance<VideoRepair> {
    #[cfg(linux_pyrowave)]
    pub fn deadline_swap(&self) -> bool {
        self.module().api.capabilities & 16 != 0 // M7_REPAIR_DEADLINE_SWAP
    }

    pub fn callback(&mut self) -> (Context, RepairFn) {
        (
            self.raw().as_ptr(),
            self.module().extensions.repair.unwrap(),
        )
    }
}

#[cfg(sdl_controllers)]
impl Factory<Controllers> {
    #[cfg(all(test, any(target_os = "linux", all(windows, target_env = "gnu"))))]
    pub fn fixture(root: &Path) -> Result<Self> {
        Self::load(Slot::Controllers.fixture(root)?)
    }

    pub fn controllers(self) -> Result<Instance<Controllers>> {
        self.open(Open::default())
    }
}

impl Factory<Desktop> {
    #[cfg(all(test, any(target_os = "linux", all(windows, target_env = "gnu"))))]
    pub fn fixture(root: &Path) -> Result<Self> {
        Self::load(Slot::Desktop.fixture(root)?)
    }
    #[cfg(all(test, any(target_os = "linux", all(windows, target_env = "gnu"))))]
    pub fn desktop(self) -> Result<Instance<Desktop>> {
        self.open(Open::default())
    }
}
impl Factories<Desktop> {
    pub fn desktop(self) -> Result<Plugins<Desktop>> {
        self.open(Open::default(), ptr::null_mut(), 0)
    }
}

impl Factory<Audio> {
    pub fn audio(self, format: crate::local_audio::Format) -> Result<Instance<Audio>> {
        self.open(Open {
            channels: format.channels,
            rate: format.rate,
            ..Open::default()
        })
    }
}

impl Instance<VideoDecoder> {
    pub fn send(&mut self, unit: &AccessUnit, meta: &FrameMeta) -> Result<()> {
        self.check(unsafe {
            self.module().api.send.unwrap()(
                self.raw().as_ptr(),
                unit.data.as_ptr(),
                unit.data.len(),
                meta,
                unit.idr.into(),
                unit.pyro_packets.as_ptr().cast(),
                unit.pyro_packets.len(),
                unit.critical_packets,
            )
        })
    }
    pub fn receive(&mut self, bytes: &mut [u8], meta: &mut FrameMeta) -> Result<bool> {
        let code = unsafe {
            self.module().api.receive.unwrap()(
                self.raw().as_ptr(),
                bytes.as_mut_ptr(),
                bytes.len(),
                meta,
            )
        };
        if code == 1 {
            return Ok(true);
        }
        self.check(code)?;
        Ok(false)
    }
}

impl Instance<VideoRenderer> {
    pub fn wants_decoder_output(&self) -> bool {
        self.module().api.capabilities & RENDER_DECODE_OUTPUT != 0
    }

    pub fn submit(
        &mut self,
        bytes: &[u8],
        meta: &FrameMeta,
        decoder_output_us: u64,
        id: u64,
        overlay: bool,
    ) -> Result<tsuki_sdk::Submission> {
        // Derive the pointer from the entire allocation for an opted-in
        // renderer. Keep the decoder, filter and legacy submit ABI unchanged.
        let timed;
        let meta = if self.wants_decoder_output() {
            timed = RenderFrame {
                base: *meta,
                decoder_output_us,
            };
            ptr::addr_of!(timed).cast()
        } else {
            ptr::from_ref(meta)
        };
        let code = unsafe {
            self.module().api.submit.unwrap()(
                self.raw().as_ptr(),
                bytes.as_ptr(),
                bytes.len(),
                meta,
                id,
                overlay.into(),
            )
        };
        if code == 1 {
            return Ok(tsuki_sdk::Submission::Skipped);
        }
        self.check(code)?;
        Ok(tsuki_sdk::Submission::Accepted)
    }
}

impl Instance<VideoFilter> {
    pub fn filter(&mut self, bytes: &mut [u8], meta: &FrameMeta) -> Result<()> {
        self.check(unsafe {
            self.module().api.filter.unwrap()(
                self.raw().as_ptr(),
                bytes.as_mut_ptr(),
                bytes.len(),
                meta,
            )
        })
    }
}

#[cfg(sdl_controllers)]
impl Instance<Controllers> {
    pub fn reports_battery(&self) -> bool {
        self.module().extensions.battery.is_some()
    }

    pub fn battery(&mut self) -> Result<Option<(u8, u8)>> {
        let Some(read) = self.module().extensions.battery else {
            return Ok(None);
        };
        // Invalid sentinels catch a claimed reading with either output missing.
        let (mut state, mut percent) = (255, 254);
        // SAFETY: the session owns the context and both outputs for this call.
        match unsafe { read(self.raw().as_ptr(), &mut state, &mut percent) } {
            0 => Ok(None),
            1 if state <= 5 && (percent <= 100 || percent == 255) => Ok(Some((state, percent))),
            n if n < 0 => Err("controller provider could not read the battery".into()),
            _ => Err("controller provider returned an invalid battery reading".into()),
        }
    }

    pub fn controllers(&mut self, devices: &mut [Controller; 16]) -> Result<usize> {
        let n = unsafe {
            self.module().api.controllers.unwrap()(
                self.raw().as_ptr(),
                devices.as_mut_ptr().cast(),
                devices.len() as u32,
            )
        };
        if !(0..=devices.len() as i32).contains(&n) {
            return Err(
                format!("{} returned invalid controller count {n}", self.module().id).into(),
            );
        }
        Ok(n as usize)
    }
}

impl Instance<Desktop> {
    pub fn desktop(&mut self, event: &DesktopEvent, out: &mut [Report; 4]) -> i32 {
        unsafe {
            self.module().api.desktop.unwrap()(
                self.raw().as_ptr(),
                ptr::from_ref(event).cast(),
                out.as_mut_ptr().cast(),
                out.len() as u32,
            )
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
pub(crate) fn extension_fixture(root: &Path, slot: Slot) -> Result<Selection> {
    let name = match slot {
        Slot::SessionHooks => "session-hooks",
        Slot::Desktop => "desktop-input",
        Slot::Controllers => "controller-source",
        Slot::VideoFilter => "video-filter",
        Slot::Audio => "audio-output",
        _ => panic!("no extension fixture"),
    };
    let id = format!("core.{name}.test");
    std::fs::write(
        root.join(format!("{name}.json")),
        serde_json::to_vec(&serde_json::json!({
            "id":id,"name":"Test","contract":format!("{name}/1")
        }))?,
    )?;
    let status = std::process::Command::new("cc")
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .args([
            "-std=c11", "-fPIC", "-Wall", "-Wextra", "-Werror", "-shared", "-Inative",
        ])
        .arg(format!(r#"-DSLOT="{name}""#))
        .arg(format!(r#"-DRESULT="{}/events""#, root.display()))
        .args(["native/tests/provider_extensions.c", "-o"])
        .arg(root.join(format!("{id}.so")))
        .status()?;
    assert!(status.success());
    slot.fixture(root)
}

#[cfg(all(test, target_os = "linux"))]
impl Plugins<VideoFilter> {
    pub(crate) fn fixture_layer(root: &Path) -> Result<Self> {
        extension_fixture(root, Slot::VideoFilter)?;
        Factories::load(Slot::VideoFilter, Slot::VideoFilter.arranged(root, &[])?)?
            .filter(Mode::default(), Profile::H264)
    }
}
