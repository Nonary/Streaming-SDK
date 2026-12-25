//! Trusted media_provider.h adapter. Only a resolved package slot can supply
//! the library path. An instance owns its table, module and native context.
//! Handles stay on one thread. The session adapter alone transfers exclusive
//! ownership of a negotiated session to its worker, as required by its ABI.
pub(crate) mod draw;
pub(crate) mod extra;
pub(crate) mod hooks;
pub(crate) mod protocol;
use super::{
    manifest::Config,
    packaged::{Arranged, Preferences, Provider, Selection, Sharing, Slot},
};
use crate::{
    control::Result,
    desktop::provider::{DesktopEvent, Report},
    input::Pad,
    video::{AccessUnit, FrameMeta, Mode, Presentation, Profile, PyroPacket},
};
use std::{
    collections::BTreeMap,
    ffi::{CStr, CString, c_char, c_void},
    marker::PhantomData,
    path::Path,
    ptr::{self, NonNull},
};

#[repr(C)]
pub(crate) struct KeyValue {
    key: *const c_char,
    value: *const c_char,
}

/// Keep both the strings and the pointer array alive through the foreign call.
pub(crate) fn with_settings<T>(
    config: &Config,
    call: impl FnOnce(*const KeyValue) -> T,
) -> Result<T> {
    let mut strings = Vec::with_capacity(config.len());
    for (key, value) in config {
        let value = match value.as_str() {
            Some(s) => CString::new(s)?,
            None => CString::new(value.to_string())?,
        };
        strings.push((CString::new(key.as_str())?, value));
    }
    let mut pairs: Vec<_> = strings
        .iter()
        .map(|(k, v)| KeyValue {
            key: k.as_ptr(),
            value: v.as_ptr(),
        })
        .collect();
    pairs.push(KeyValue {
        key: ptr::null(),
        value: ptr::null(),
    });
    Ok(call(pairs.as_ptr()))
}

#[derive(Clone, Copy)]
#[repr(C)]
struct Open {
    size: u32,
    flags: u32,
    settings: *const KeyValue,
    width: u32,
    height: u32,
    fps: u32,
    format: u32,
    window: *mut c_void,
    channels: u32,
    rate: u32,
}

impl Default for Open {
    fn default() -> Self {
        // SAFETY: integers and null pointers.
        unsafe { std::mem::zeroed() }
    }
}

const RENDER_DECODE_OUTPUT: u32 = 16;
#[cfg(any(windows, target_os = "linux"))]
const CONTROLLER_BATTERY: u32 = 32;
const EXTENDED_ROLE: u32 = 64;
const ROLE_V2: u32 = 256;
const LOCAL_FEEDBACK_SOURCE: u32 = 512;
const DATA_VIEW: u32 = 1024;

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

type Context = *mut c_void;

/// M7SupportedV1 in support_provider.h.
#[repr(C)]
struct Supported {
    size: u32,
    id: *const c_char,
    contract: *const c_char,
    version: *const c_char,
    table: *const c_void,
    context: Context,
}
type SupportFn = unsafe extern "C" fn(*const c_char, *const Supported, u32) -> i32;
#[cfg(any(windows, target_os = "linux"))]
type BatteryFn = unsafe extern "C" fn(Context, *mut u8, *mut u8) -> i32;
#[cfg(any(windows, target_os = "linux"))]
#[repr(C)]
struct ControllerTable {
    base: Table,
    battery: Option<BatteryFn>,
}

// repair_provider.h. The active presenter constructs the frame argument.
pub(crate) type RepairFn = unsafe extern "C" fn(Context, *const c_void, *mut u32) -> i32;
#[repr(C)]
struct RepairTable {
    base: Table,
    repair: Option<RepairFn>,
}
/// M7RepairOpenV1 and M7DrawOpenV1 share this layout.
#[repr(C)]
struct DeviceOpen {
    base: Open,
    device: Context,
    detail: u32, // interval tolerance in us, or the draw backend
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Table {
    version: u32,
    size: u32,
    id: *const c_char,
    contract: *const c_char,
    capabilities: u32,
    open: Option<unsafe extern "C" fn(*const Open) -> Context>,
    close: Option<unsafe extern "C" fn(Context)>,
    reset: Option<unsafe extern "C" fn(Context)>,
    send: Option<
        unsafe extern "C" fn(
            Context,
            *const u8,
            usize,
            *const FrameMeta,
            u32,
            *const PyroPacket,
            usize,
            u32,
        ) -> i32,
    >,
    receive: Option<unsafe extern "C" fn(Context, *mut u8, usize, *mut FrameMeta) -> i32>,
    submit:
        Option<unsafe extern "C" fn(Context, *const u8, usize, *const FrameMeta, u64, u32) -> i32>,
    filter: Option<unsafe extern "C" fn(Context, *mut u8, usize, *const FrameMeta) -> i32>,
    controllers: Option<unsafe extern "C" fn(Context, *mut Controller, u32) -> i32>,
    audio: Option<unsafe extern "C" fn(Context, *const i16, u32) -> i32>,
    desktop: Option<unsafe extern "C" fn(Context, *const DesktopEvent, *mut Report, u32) -> i32>,
}

impl Table {
    fn supports(&self, slot: Slot) -> bool {
        self.open.is_some()
            && self.close.is_some()
            && match slot {
                Slot::Host | Slot::Session => self.capabilities == 0,
                Slot::SessionHooks => true,
                Slot::Data => self.capabilities == DATA_VIEW,
                Slot::Decoder => {
                    self.send.is_some() && self.receive.is_some() && self.reset.is_some()
                }
                Slot::Renderer => self.submit.is_some() && self.capabilities & 6 != 6,
                Slot::VideoFilter => self.filter.is_some(),
                Slot::VideoRepair => self.reset.is_some(),
                Slot::VideoDraw | Slot::VideoSource => true, // checked with the tail
                #[cfg(any(windows, target_os = "linux"))]
                Slot::Controllers => self.controllers.is_some(),
                Slot::Desktop => {
                    (self.desktop.is_some() || self.capabilities & EXTENDED_ROLE != 0) && self.reset.is_some()
                }
                Slot::Audio => {
                    (self.audio.is_some() || self.capabilities & DATA_VIEW != 0) && self.reset.is_some()
                }
                _ => false,
            }
    }
}

struct Extensions {
    /// The provider's own static table, lent to a plugin that supports it.
    table: *const Table,
    support: Option<SupportFn>,
    protocol: protocol::Callbacks,
    hooks: Option<hooks::Loaded>,
    extra: extra::Extra,
    local_feedback: Option<extra::FeedbackFn>,
    repair: Option<RepairFn>,
    #[cfg_attr(not(any(windows, target_os = "linux")), allow(dead_code))]
    draw: draw::Callbacks,
    #[cfg(any(windows, target_os = "linux"))]
    battery: Option<BatteryFn>,
}

struct Library(NonNull<c_void>);
impl Library {
    fn load(path: &Path, slot: Slot, contract: &str) -> Result<(Self, Table, Extensions)> {
        if !path.is_absolute() {
            return Err("media provider path must be absolute".into());
        }
        let symbol = c"m7_get_media_v1";
        let shared = c"m7_get_provider_v1";
        let supports = c"m7_support_v1";
        #[cfg(unix)]
        let (lib, get, by_contract, support) = {
            use std::os::unix::ffi::OsStrExt;
            let name = CString::new(path.as_os_str().as_bytes())?;
            // SAFETY: absolute package filename, valid through dlopen.
            let raw = unsafe { libc::dlopen(name.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
            let lib = Self(NonNull::new(raw).ok_or("cannot load media provider")?);
            let get = unsafe { libc::dlsym(lib.0.as_ptr(), symbol.as_ptr()) };
            let by_contract = unsafe { libc::dlsym(lib.0.as_ptr(), shared.as_ptr()) };
            let support = unsafe { libc::dlsym(lib.0.as_ptr(), supports.as_ptr()) };
            (lib, get, by_contract, support)
        };
        #[cfg(windows)]
        let (lib, get, by_contract, support) = {
            use std::os::windows::ffi::OsStrExt;
            use windows_sys::Win32::System::LibraryLoader::*;
            let name: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
            // Do not search CWD or PATH for dependencies.
            let raw = unsafe {
                LoadLibraryExW(
                    name.as_ptr(),
                    ptr::null_mut(),
                    LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR
                        | LOAD_LIBRARY_SEARCH_APPLICATION_DIR
                        | LOAD_LIBRARY_SEARCH_SYSTEM32,
                )
            };
            let lib = Self(NonNull::new(raw).ok_or_else(std::io::Error::last_os_error)?);
            let entry = |name: &CStr| unsafe { GetProcAddress(raw, name.as_ptr().cast()) }
                .map_or(ptr::null_mut(), |f| f as *mut c_void);
            let (get, by_contract, support) = (entry(symbol), entry(shared), entry(supports));
            (lib, get, by_contract, support)
        };
        if get.is_null() && by_contract.is_null() {
            return Err("missing m7_get_media_v1".into());
        }
        // SAFETY: package code is trusted to export this C ABI and provide a
        // static header. Check size before reading any member beyond the prefix.
        let (api, extensions) = unsafe {
            let table = if by_contract.is_null() {
                let get: unsafe extern "C" fn() -> *const Table = std::mem::transmute(get);
                get()
            } else {
                let get: unsafe extern "C" fn(*const c_char) -> *const Table =
                    std::mem::transmute(by_contract);
                let contract = CString::new(contract)?;
                get(contract.as_ptr())
            };
            if table.is_null() || (*table).version != 1 || (*table).size < size_of::<Table>() as u32
            {
                return Err("incompatible media provider ABI".into());
            }
            // Older v1 media roles end at desktop. Each role has its own
            // tail, read only after checking the advertised size.
            let repair = if slot == Slot::VideoRepair {
                if (*table).size < size_of::<RepairTable>() as u32 {
                    return Err("incompatible media provider repair table".into());
                }
                Some(
                    (*table.cast::<RepairTable>())
                        .repair
                        .ok_or("missing repair callback")?,
                )
            } else {
                None
            };
            #[cfg(any(windows, target_os = "linux"))]
            let battery = if slot == Slot::Controllers && (*table).capabilities & CONTROLLER_BATTERY != 0 {
                if (*table).size < size_of::<ControllerTable>() as u32 {
                    return Err("incompatible controller battery table".into());
                }
                Some(
                    (*table.cast::<ControllerTable>())
                        .battery
                        .ok_or("missing controller battery callback")?,
                )
            } else {
                None
            };
            let extensions = Extensions {
                table,
                support: (!support.is_null())
                    .then(|| std::mem::transmute::<*mut c_void, SupportFn>(support)),
                protocol: protocol::load(table, slot)?,
                hooks: if slot == Slot::SessionHooks {
                    Some(hooks::load(table)?)
                } else {
                    None
                },
                extra: extra::Extra::load(table, slot)?,
                local_feedback: if (*table).capabilities & LOCAL_FEEDBACK_SOURCE != 0 {
                    if !matches!(slot, Slot::Desktop | Slot::Audio) {
                        return Err("unsupported local feedback source".into());
                    }
                    let name = c"m7_poll_local_feedback_v1";
                    #[cfg(unix)]
                    let entry = libc::dlsym(lib.0.as_ptr(), name.as_ptr());
                    #[cfg(windows)]
                    let entry = windows_sys::Win32::System::LibraryLoader::GetProcAddress(
                        lib.0.as_ptr(), name.as_ptr().cast(),
                    ).ok_or("missing local feedback callback")? as *mut c_void;
                    if entry.is_null() {
                        return Err("missing local feedback callback".into());
                    }
                    Some(std::mem::transmute::<*mut c_void, extra::FeedbackFn>(entry))
                } else {
                    None
                },
                repair,
                draw: draw::load(table, slot)?,
                #[cfg(any(windows, target_os = "linux"))]
                battery,
            };
            (*table, extensions)
        };
        Ok((lib, api, extensions))
    }
}
impl Drop for Library {
    fn drop(&mut self) {
        // SAFETY: exactly one owner. Instance::drop has already closed its context.
        unsafe {
            #[cfg(unix)]
            libc::dlclose(self.0.as_ptr());
            #[cfg(windows)]
            windows_sys::Win32::Foundation::FreeLibrary(self.0.as_ptr());
        }
    }
}

/// Distributor preflight. Load only explicitly selected native modules, check
/// the ABI and effective settings, then unload without opening any devices.
pub(crate) fn check_media() -> Result<()> {
    let mut preferences = Preferences::default();
    let mut count = 0;
    protocol::check_pair()?;
    for &slot in Slot::MEDIA {
        for selection in preferences.arrange(slot)?.plugins {
            let module = Module::load(slot, selection.provider)?;
            module.check_support(&selection.next)?;
            module.check_claims(!selection.next.is_empty())?;
            println!("{}\t{}\tABI 1", module.id, module.contract);
            count += 1;
        }
    }
    println!("checked {count} package media providers");
    Ok(())
}

struct Module {
    slot: Slot,
    claims: Vec<String>,
    version: Option<CString>,
    _lib: Library,
    api: Table,
    extensions: Extensions,
    id: String,
    contract: String,
}

impl Module {
    fn load(slot: Slot, provider: Provider) -> Result<Box<Self>> {
        let d = &provider.descriptor;
        let (lib, api, extensions) = Library::load(provider.path(), slot, &d.contract)
            .map_err(|e| format!("cannot load {} ({}): {e}", d.id, d.contract))?;
        // SAFETY: provider identity strings must be static NUL-terminated UTF-8.
        if !api.supports(slot)
            || api.id.is_null()
            || api.contract.is_null()
            || unsafe { CStr::from_ptr(api.id) }.to_bytes() != d.id.as_bytes()
            || unsafe { CStr::from_ptr(api.contract) }.to_bytes() != d.contract.as_bytes()
        {
            return Err(
                format!("incompatible media provider for {} ({})", d.id, d.contract).into(),
            );
        }
        Ok(Box::new(Self {
            slot,
            claims: provider.claims(false),
            version: provider.descriptor.version.map(CString::new).transpose()?,
            _lib: lib,
            api,
            extensions,
            id: provider.descriptor.id,
            contract: provider.descriptor.contract,
        }))
    }
}

impl Module {
    /// A desktop mapper can leave it to the host to pass on what it returns as
    /// default. Everywhere else the plugin has to run the ones behind it.
    fn check_support(&self, behind: &[String]) -> Result<()> {
        if !behind.is_empty() && self.extensions.support.is_none() && self.slot != Slot::Desktop {
            return Err(format!("{} supports other plugins but does not export m7_support_v1", self.id).into());
        }
        Ok(())
    }
}

/// Whether the rest can carry on after these. Overlays and sources never hold
/// anything up. A filter needs one behind it that does the same job.
fn go_on_without(slot: Slot, failed: Vec<Box<dyn std::error::Error + Send + Sync>>, chain: &BTreeMap<String, Vec<String>>,
                 left: impl Fn(&String) -> bool) -> Result<()> {
    let covered = slot.sharing() == Sharing::Shared || chain.values().all(|c| c.iter().any(&left));
    for e in failed {
        if !slot.is_extra() || !covered { return Err(e); }
        crate::incident::warn("plugin.load", "Plugin unavailable", e, "Continuing without this plugin");
    }
    Ok(())
}

// The same ABI table is used for every slot. Keep the role in the Rust type
// so only callbacks checked for that slot can be called by a consumer.
pub(crate) struct Factory<Role> {
    module: Box<Module>,
    config: Config,
    next: Vec<String>,
    role: PhantomData<Role>,
}

pub(crate) struct Instance<Role> {
    module: Box<Module>,
    context: NonNull<c_void>,
    behind: Vec<Supported>, // borrowed by the plugin until it closes
    off: bool,
    role: PhantomData<Role>,
}

/// Plugins of one contract that run together, each before the ones it calls.
pub(crate) struct Factories<Role> {
    list: Vec<Factory<Role>>,
    chain: BTreeMap<String, Vec<String>>,
}

/// Dropping the list closes the front first, so nobody holds a closed plugin.
pub(crate) struct Plugins<Role> {
    list: Vec<Instance<Role>>,
    chain: BTreeMap<String, Vec<String>>,
}

// Playback must honor Off before executing even the provider entry point.
// Package preflight deliberately checks the ABI of every shipped module.
fn playback_selection(prefs: &mut Preferences, slot: Slot) -> Result<Option<Selection>> {
    let selection = prefs.select(slot)?;
    if slot == Slot::VideoRepair
        && let Some(repair) = &selection
        && repair.config.get("enabled").and_then(|v| v.as_bool()) != Some(true)
    {
        eprintln!("[judder] off, bypassing repair provider");
        return Ok(None);
    }
    Ok(selection)
}

macro_rules! media_role {
    ($role:ident, $slot:ident) => {
        pub(crate) enum $role {}

        impl Factory<$role> {
            pub fn select(prefs: &mut Preferences) -> Result<Option<Self>> {
                playback_selection(prefs, Slot::$slot)?.map(Self::load).transpose()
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
media_role!(Host, Host);
media_role!(Session, Session);
media_role!(VideoDecoder, Decoder);
media_role!(VideoRenderer, Renderer);
shared_role!(VideoFilter, VideoFilter);
shared_role!(VideoDraw, VideoDraw);
#[cfg(any(windows, target_os = "linux", test))]
shared_role!(VideoSource, VideoSource);
#[cfg(any(windows, target_os = "linux"))]
media_role!(VideoRepair, VideoRepair);
#[cfg(any(windows, target_os = "linux"))]
media_role!(Controllers, Controllers);
shared_role!(Desktop, Desktop);
media_role!(Audio, Audio);
media_role!(Data, Data);

impl<Role> Factory<Role> {
    fn prepare(slot: Slot, Selection { provider, config, next }: Selection) -> Result<Self> {
        let module = Module::load(slot, provider)?;
        module.check_support(&next)?;
        module.check_claims(!next.is_empty())?;
        Ok(Self { module, config, next, role: PhantomData })
    }

    fn open(self, args: Open) -> Result<Instance<Role>> {
        self.open_with_device(args, ptr::null_mut(), 0)
    }

    fn open_with_device(self, args: Open, device: Context, detail: u32) -> Result<Instance<Role>> {
        self.open_before(vec![], args, device, detail)
    }

    fn open_before(self, behind: Vec<Supported>, args: Open, device: Context, detail: u32) -> Result<Instance<Role>> {
        let context = self.module.open(&self.config, &behind, args, device, detail)?;
        Ok(Instance { module: self.module, context, behind, off: false, role: PhantomData })
    }
}

impl<Role> Default for Factories<Role> {
    fn default() -> Self { Self { list: vec![], chain: BTreeMap::new() } }
}
impl<Role> Default for Plugins<Role> {
    fn default() -> Self { Self { list: vec![], chain: BTreeMap::new() } }
}

impl<Role> Factories<Role> {
    pub(crate) fn load(slot: Slot, Arranged { plugins, chain }: Arranged) -> Result<Self> {
        let mut list: Vec<Factory<Role>> = Vec::new();
        let mut failed = Vec::new();
        for selection in plugins {
            match Factory::prepare(slot, selection) {
                Ok(f) => list.push(f),
                Err(e) => failed.push(e),
            }
        }
        go_on_without(slot, failed, &chain, |id| list.iter().any(|f| f.module.id == *id))?;
        Ok(Self { list, chain })
    }

    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn is_empty(&self) -> bool {
        self.list.is_empty()
    }

    fn open(self, args: Open, device: Context, detail: u32) -> Result<Plugins<Role>> {
        let Some(slot) = self.list.first().map(|f| f.module.slot) else { return Ok(Plugins::default()) };
        let mut list: Vec<Instance<Role>> = Vec::new();
        let mut failed = Vec::new();
        // The ones behind first, since the front may call them from its open.
        for f in self.list.into_iter().rev() {
            let behind = f.next.iter()
                .filter_map(|id| list.iter().find(|i| i.module.id == *id)).map(Instance::lend).collect();
            match f.open_before(behind, args, device, detail) {
                Ok(i) => list.push(i),
                Err(e) => failed.push(e),
            }
        }
        list.reverse();
        go_on_without(slot, failed, &self.chain, |id| list.iter().any(|i| i.module.id == *id))?;
        Ok(Plugins { list, chain: self.chain })
    }
}

impl<Role> Plugins<Role> {
    /// The first one that can answer for a claim. What a plugin leaves out
    /// falls through to the one it supports.
    pub fn answer(&self, claim: &str, can: impl Fn(&Instance<Role>) -> bool) -> Option<usize> {
        self.chain(claim).find(|i| can(&self.list[*i]))
    }

    /// Everyone who may answer for a claim, front first.
    pub fn chain(&self, claim: &str) -> impl Iterator<Item = usize> {
        self.chain.get(claim).into_iter().flatten()
            .filter_map(|id| self.list.iter().position(|i| i.module.id == *id))
    }

    pub fn running(&self) -> impl Iterator<Item = usize> {
        (0..self.list.len()).filter(|i| !self.list[*i].off)
    }

    /// Stop calling one. False if nobody else can do what it was there for.
    pub fn turn_off(&mut self, index: usize) -> bool {
        let id = &self.list[index].module.id;
        let mut covered = true;
        for chain in self.chain.values_mut() {
            let had = chain.len();
            chain.retain(|i| i != id);
            covered &= chain.len() == had || !chain.is_empty();
        }
        let context = self.list[index].context.as_ptr();
        // A plugin in front may still call it, so it has to stay open.
        if self.list.iter().any(|i| i.behind.iter().any(|b| b.context == context)) {
            self.list[index].off = true;
        } else {
            self.list.remove(index);
        }
        covered
    }

    pub fn reset(&mut self) {
        self.list.iter_mut().for_each(Instance::reset);
    }
}

impl Module {
    fn open(&self, config: &Config, behind: &[Supported], args: Open, device: Context, detail: u32) -> Result<NonNull<c_void>> {
        if !behind.is_empty() && let Some(support) = self.extensions.support {
            // SAFETY: checked export. The list and what it names outlive the context.
            let code = unsafe { support(self.api.contract, behind.as_ptr(), behind.len() as u32) };
            if code != 0 {
                return Err(format!("{} declined the plugins it supports ({code})", self.id).into());
            }
        }
        let mut info = DeviceOpen { base: args, device, detail };
        let lends = matches!(self.contract.as_str(), "video-repair/1" | "video-draw/1" | "video-source/1");
        info.base.size = if lends { size_of::<DeviceOpen>() } else { size_of::<Open>() } as u32;
        let context = with_settings(config, |pairs| {
            info.base.settings = pairs;
            // SAFETY: validated entry point, settings and info borrowed for this call only.
            // Derive the pointer from the whole allocation. A provider that
            // borrows the device reads it after the common prefix when size permits it.
            NonNull::new(unsafe { self.api.open.unwrap()(ptr::addr_of!(info).cast()) })
        })?
        .ok_or_else(|| format!("{} refused the requested session", self.id))?;
        eprintln!("[provider] opened {} ({})", self.id, self.contract);
        Ok(context)
    }
}

impl Open {
    fn video(mode: Mode, profile: Profile) -> Self {
        Self {
            width: mode.width,
            height: mode.height,
            fps: mode.fps as u32,
            format: profile.0 as u32,
            flags: u32::from(profile.1),
            ..Self::default()
        }
    }
}

impl Factory<VideoDecoder> {
    pub fn id(&self) -> &str {
        &self.module.id
    }
    pub fn hardware(&self) -> bool {
        self.module.api.capabilities & 1 != 0
    }
    pub fn decoder(self, mode: Mode, profile: Profile) -> Result<Instance<VideoDecoder>> {
        self.open(Open::video(mode, profile))
    }
}

impl Factory<VideoRenderer> {
    pub fn opengl(&self) -> bool {
        self.module.api.capabilities & 2 != 0
    }
    pub fn vulkan(&self) -> bool {
        self.module.api.capabilities & 4 != 0
    }
    pub fn renderer(
        self,
        mode: Mode,
        profile: Profile,
        window: &sdl2::video::Window,
        presentation: Presentation,
    ) -> Result<Instance<VideoRenderer>> {
        let mut info = Open::video(mode, profile);
        info.window = window.raw().cast();
        info.flags |= (u32::from(presentation.vsync) << 1) | (u32::from(presentation.pacing) << 2);
        info.flags |= self.module.api.capabilities & RENDER_DECODE_OUTPUT;
        self.open(info)
    }
}

impl Factories<VideoFilter> {
    pub fn filter(self, mode: Mode, profile: Profile) -> Result<Plugins<VideoFilter>> {
        self.open(Open::video(mode, profile), ptr::null_mut(), 0)
    }
}

#[cfg(any(windows, target_os = "linux"))]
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
        if self.module.api.capabilities & VULKAN_FSR == 0 {
            return Err(format!("{} lacks Vulkan FSR support. Update the repair provider.", self.module.id).into());
        }
        let mut args = Open::video(mode, profile);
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
        self.open_with_device(Open::video(mode, profile), device.as_ptr(), interval_tolerance_us)
    }
}

#[cfg(any(windows, target_os = "linux"))]
impl Instance<VideoRepair> {
    #[cfg(linux_pyrowave)]
    pub fn deadline_swap(&self) -> bool {
        self.module.api.capabilities & 16 != 0 // M7_REPAIR_DEADLINE_SWAP
    }

    pub fn callback(&mut self) -> (Context, RepairFn) {
        (self.context.as_ptr(), self.module.extensions.repair.unwrap())
    }
}

#[cfg(any(windows, target_os = "linux"))]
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

impl<Role> std::ops::Index<usize> for Plugins<Role> {
    type Output = Instance<Role>;
    fn index(&self, i: usize) -> &Instance<Role> { &self.list[i] }
}
impl<Role> std::ops::IndexMut<usize> for Plugins<Role> {
    fn index_mut(&mut self, i: usize) -> &mut Instance<Role> { &mut self.list[i] }
}

impl<Role> Drop for Instance<Role> {
    fn drop(&mut self) {
        // SAFETY: the context had one successful open and the module is still loaded.
        unsafe { self.module.api.close.unwrap()(self.context.as_ptr()) }
    }
}

impl<Role> Instance<Role> {
    // SAFETY for callbacks below: the loader checked the slot-specific table,
    // the context is exclusive, and every slice is borrowed only until return.
    pub fn reset(&mut self) {
        if let Some(reset) = self.module.api.reset {
            unsafe { reset(self.context.as_ptr()) }
        }
    }

    fn lend(&self) -> Supported {
        Supported {
            size: size_of::<Supported>() as u32,
            id: self.module.api.id,
            contract: self.module.api.contract,
            version: self.module.version.as_ref().map_or(ptr::null(), |v| v.as_ptr()),
            table: self.module.extensions.table.cast(),
            context: self.context.as_ptr(),
        }
    }

    fn check(&self, code: i32) -> Result<()> {
        if code == 0 {
            Ok(())
        } else {
            Err(format!("{} returned {code}", self.module.id).into())
        }
    }
}

impl Instance<VideoDecoder> {
    pub fn send(&mut self, unit: &AccessUnit, meta: &FrameMeta) -> Result<()> {
        self.check(unsafe {
            self.module.api.send.unwrap()(
                self.context.as_ptr(),
                unit.data.as_ptr(),
                unit.data.len(),
                meta,
                unit.idr.into(),
                unit.pyro_packets.as_ptr(),
                unit.pyro_packets.len(),
                unit.critical_packets,
            )
        })
    }
    pub fn receive(&mut self, bytes: &mut [u8], meta: &mut FrameMeta) -> Result<bool> {
        let code = unsafe {
            self.module.api.receive.unwrap()(
                self.context.as_ptr(),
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
        self.module.api.capabilities & RENDER_DECODE_OUTPUT != 0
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
            timed = RenderFrame { base: *meta, decoder_output_us };
            ptr::addr_of!(timed).cast()
        } else {
            ptr::from_ref(meta)
        };
        let code = unsafe {
            self.module.api.submit.unwrap()(
                self.context.as_ptr(),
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
            self.module.api.filter.unwrap()(
                self.context.as_ptr(),
                bytes.as_mut_ptr(),
                bytes.len(),
                meta,
            )
        })
    }
}

#[cfg(any(windows, target_os = "linux"))]
impl Instance<Controllers> {
    pub fn reports_battery(&self) -> bool {
        self.module.extensions.battery.is_some()
    }

    pub fn battery(&mut self) -> Result<Option<(u8, u8)>> {
        let Some(read) = self.module.extensions.battery else {
            return Ok(None);
        };
        // Invalid sentinels catch a claimed reading with either output missing.
        let (mut state, mut percent) = (255, 254);
        // SAFETY: the session owns the context and both outputs for this call.
        match unsafe { read(self.context.as_ptr(), &mut state, &mut percent) } {
            0 => Ok(None),
            1 if state <= 5 && (percent <= 100 || percent == 255) => Ok(Some((state, percent))),
            n if n < 0 => Err("controller provider could not read the battery".into()),
            _ => Err("controller provider returned an invalid battery reading".into()),
        }
    }

    pub fn controllers(&mut self, devices: &mut [Controller; 16]) -> Result<usize> {
        let n = unsafe {
            self.module.api.controllers.unwrap()(
                self.context.as_ptr(),
                devices.as_mut_ptr(),
                devices.len() as u32,
            )
        };
        if !(0..=devices.len() as i32).contains(&n) {
            return Err(format!("{} returned invalid controller count {n}", self.module.id).into());
        }
        Ok(n as usize)
    }
}

impl Instance<Desktop> {
    pub fn desktop(&mut self, event: &DesktopEvent, out: &mut [Report; 4]) -> i32 {
        unsafe {
            self.module.api.desktop.unwrap()(
                self.context.as_ptr(),
                event,
                out.as_mut_ptr(),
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
