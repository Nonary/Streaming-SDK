//! Native video-pacing/1 providers for an application's own presenter.
//! Open one stack per process. Other plugin contracts remain independent.
use crate::{Manager, Result, Slot, packaged::Arranged};
use std::ffi::{c_char, c_int, c_void};

/// M7GetPacingV1 in pacing_provider.h. Returns an opaque M7PacingV1 pointer,
/// just like [`PacingPlugin::table`].
pub type PacingEntry = unsafe extern "C" fn() -> *const c_void;
/// M7ConfigurePacingV1 in provider_settings.h.
pub type ConfigurePacing = unsafe extern "C" fn(*const crate::native::KeyValue) -> c_int;

/// Process-local adapter to a player-owned isolated worker. The plugin
/// manager remains usable without linking the player or its sandbox runtime.
#[repr(C)]
pub struct PacingBroker {
    pub load: unsafe extern "C" fn(*const c_void) -> *mut c_void,
    pub symbol: unsafe extern "C" fn(*mut c_void, *const c_char) -> *mut c_void,
    pub unload: unsafe extern "C" fn(*mut c_void),
}

impl Manager {
    /// Load the selected video-pacing/1 providers and apply their settings.
    ///
    /// # Safety
    /// Native packages must be trusted and implement the pacing ABI. Close
    /// the policy on the creating thread before dropping the stack.
    pub unsafe fn pacing(&self) -> Result<PacingPlugin> {
        unsafe { PacingPlugin::load(&self.preferences().arrange(Slot::Pacing)?) }
    }
}

// Only the native pacing stack uses one pointer-sized word for the ABI header.
#[cfg(not(target_pointer_width = "64"))]
pub enum PacingPlugin {}
#[cfg(not(target_pointer_width = "64"))]
impl PacingPlugin {
    /// # Safety
    /// The selection must consist of trusted native packages.
    pub unsafe fn load(_: &Arranged) -> Result<Self> {
        Err("video-pacing/1 requires a 64-bit process".into())
    }
    /// # Safety
    /// As for [Self::load]. No broker is opened on unsupported targets.
    pub unsafe fn load_with_broker(_: &Arranged, _: Option<&'static PacingBroker>) -> Result<Self> {
        Err("video-pacing/1 requires a 64-bit process".into())
    }
    pub fn stack(&self) -> *mut c_void {
        match *self {}
    }
    pub fn table(&self) -> *const c_void {
        match *self {}
    }
    #[cfg(not(windows))]
    pub fn planner(&self) -> *const c_char {
        match *self {}
    }
    pub fn check(&mut self, _: &str) {
        match *self {}
    }
    pub fn running(&self) -> Vec<&str> {
        match *self {}
    }
    pub fn supports_proposals(&self) -> bool {
        match *self {}
    }
}

#[cfg(target_pointer_width = "64")]
pub use loader::PacingPlugin;

#[cfg(target_pointer_width = "64")]
mod loader {
    use super::*;
    use crate::{native::with_settings, packaged::Linked};
    use std::{
        ffi::CString,
        ptr::{self, NonNull},
        sync::{Mutex, MutexGuard, TryLockError},
    };
    #[repr(C)]
    struct Layer {
        id: *const c_char,
        version: *const c_char,
        path: *const c_void,
        settings: *const c_void,
        next: u32,
        answers: u32,
    }
    #[repr(C)]
    struct Owner {
        index: u32,
        get: PacingEntry,
        configure: Option<ConfigurePacing>,
    }
    unsafe extern "C" {
        fn ml_pacing_load_with_broker(
            layers: *const Layer,
            count: u32,
            error: *mut u8,
            size: usize,
            owner: *const Owner,
            broker: *const PacingBroker,
        ) -> *mut c_void;
        fn ml_pacing_free(stack: *mut c_void);
        fn ml_pacing_table(stack: *const c_void) -> *const c_void;
        fn ml_pacing_off(stack: *const c_void) -> u32;
        #[cfg(not(windows))]
        fn ml_pacing_planner(stack: *const c_void) -> u32;
        fn ml_pacing_supports_proposals(stack: *const c_void) -> i32;
    }

    /// A path as the platform's loader takes it.
    #[cfg(windows)]
    type Text = Vec<u16>;
    #[cfg(not(windows))]
    type Text = CString;

    /// Pins the selected libraries. Keep this on the presenter thread.
    pub struct PacingPlugin {
        // M7PacingV1::open has no context. Reserve the loader even while
        // configuring providers, when native code may re-enter the host.
        #[cfg(any(windows, target_os = "linux"))]
        _bindings: Vec<crate::native::ApiBindings>,
        _lease: MutexGuard<'static, ()>,
        stack: NonNull<c_void>,
        ids: Vec<String>,
        #[cfg(not(windows))]
        paths: Vec<Option<Text>>,
        off: u32,
    }

    impl PacingPlugin {
        /// Load an existing video-pacing/1 selection without re-reading settings.
        ///
        /// # Safety
        /// Use only trusted native packages resolved by Preferences::arrange.
        /// Join any HUD worker and close the policy before dropping this handle.
        pub unsafe fn load(selection: &Arranged) -> Result<Self> {
            unsafe { Self::load_with_broker(selection, None) }
        }

        /// Load all layers through a single broker when one is supplied.
        /// An unavailable worker never triggers a native load.
        ///
        /// # Safety
        /// Follow [Self::load]. Broker handles must remain valid until unload,
        /// and all returned symbols must conform to the provider ABI.
        pub unsafe fn load_with_broker(
            Arranged { plugins, chain }: &Arranged,
            broker: Option<&'static PacingBroker>,
        ) -> Result<Self> {
            // Match LAYERS in pacing_loader.c before building bit masks or
            // nesting calls to with_settings.
            if plugins.is_empty() {
                return Err("missing video-pacing/1 provider".into());
            }
            if plugins.len() > 16 {
                return Err("too many video-pacing/1 providers".into());
            }
            let mut owner = None;
            for (index, selected) in plugins.iter().enumerate() {
                let provider = &selected.provider;
                if provider.descriptor.contract != "video-pacing/1" {
                    return Err("invalid video-pacing/1 selection".into());
                }
                #[cfg(any(windows, target_os = "linux"))]
                if broker.is_some() && provider.requires_native_api() {
                    return Err("isolated pacing workers cannot share native API tables".into());
                }
                match provider.entry {
                    Some(_) if broker.is_some() => {
                        return Err("isolated pacing workers cannot run linked providers".into());
                    }
                    Some(Linked::Pacing { get, configure }) if owner.is_none() => {
                        owner = Some(Owner {
                            index: index as u32,
                            get,
                            configure,
                        });
                    }
                    None if provider.path().is_absolute() => {}
                    _ => return Err("invalid video-pacing/1 source".into()),
                }
            }
            static LOCK: Mutex<()> = Mutex::new(());
            let lease = match LOCK.try_lock() {
                Ok(lease) => lease,
                Err(TryLockError::Poisoned(e)) => e.into_inner(),
                Err(TryLockError::WouldBlock) => {
                    return Err("a pacing stack is already loaded".into());
                }
            };
            let ids: Vec<String> = plugins.iter().map(|s| s.provider.id().into()).collect();
            let paths = plugins
                .iter()
                .map(|s| {
                    if s.provider.entry.is_some() {
                        return Ok(None);
                    }
                    let path = s.provider.path().as_os_str();
                    #[cfg(windows)]
                    {
                        let wide: Vec<_> =
                            std::os::windows::ffi::OsStrExt::encode_wide(path).collect();
                        if wide.contains(&0) {
                            return Err("invalid pacing path".into());
                        }
                        Ok(Some(wide.into_iter().chain([0]).collect()))
                    }
                    #[cfg(not(windows))]
                    Ok(Some(CString::new(path.as_encoded_bytes())?))
                })
                .collect::<Result<Vec<Option<Text>>>>()?;
            let names = plugins
                .iter()
                .map(|s| {
                    Ok((
                        CString::new(s.provider.id())?,
                        s.provider
                            .descriptor
                            .version
                            .as_deref()
                            .map(CString::new)
                            .transpose()?,
                    ))
                })
                .collect::<Result<Vec<_>>>()?;
            let mut layers = Vec::new();
            for (i, s) in plugins.iter().enumerate() {
                layers.push(Layer {
                    id: names[i].0.as_ptr(),
                    version: names[i].1.as_ref().map_or(ptr::null(), |v| v.as_ptr()),
                    path: paths[i]
                        .as_ref()
                        .map_or(ptr::null(), |path| path.as_ptr().cast()),
                    settings: ptr::null(),
                    next: ids
                        .iter()
                        .enumerate()
                        .filter(|(_, id)| s.next.contains(id))
                        .map(|(n, _)| 1 << n)
                        .sum(),
                    answers: chain.values().any(|c| c.contains(&ids[i])).into(),
                });
            }
            // Pin imports for the lifetime of every native provider. Only
            // resolve after the complete selection has passed validation.
            #[cfg(any(windows, target_os = "linux"))]
            let bindings = plugins
                .iter()
                .filter(|s| broker.is_none() && s.provider.entry.is_none())
                .map(|s| unsafe { crate::native::ApiBindings::pacing(&s.provider) })
                .collect::<Result<Vec<_>>>()?;
            let mut error = [0u8; 256];
            let sdl2 = crate::native::Sdl2Check::before_loading();
            // SAFETY: every string and settings array lives through this call. The
            // loader checks each table and keeps the modules until Drop.
            let stack = settled(&mut layers, plugins, &mut |layers| unsafe {
                ml_pacing_load_with_broker(
                    layers.as_ptr(),
                    layers.len() as u32,
                    error.as_mut_ptr(),
                    error.len(),
                    owner.as_ref().map_or(ptr::null(), ptr::from_ref),
                    broker.map_or(ptr::null(), ptr::from_ref),
                )
            })?;
            let problem = String::from_utf8_lossy(
                &error[..error.iter().position(|&b| b == 0).unwrap_or(error.len())],
            );
            let stack = NonNull::new(stack).ok_or_else(|| {
                if problem.is_empty() {
                    "missing video-pacing/1 provider".into()
                } else {
                    problem.to_string()
                }
            })?;
            let mut plugin = Self {
                #[cfg(any(windows, target_os = "linux"))]
                _bindings: bindings,
                _lease: lease,
                stack,
                ids,
                #[cfg(not(windows))]
                paths: if broker.is_some() { Vec::new() } else { paths },
                off: 0,
            };
            let linked = plugins
                .iter()
                .map(|s| &s.provider)
                .find(|p| p.entry.is_none() && crate::native::links_sdl2(p.path()));
            if let Some(provider) = linked {
                return Err(crate::native::built_for_sdl2(provider.id()).into());
            }
            if sdl2.brought_in() {
                return Err(crate::native::built_for_sdl2(&plugin.ids.join(", ")).into());
            }
            plugin.check(&problem);
            Ok(plugin)
        }

        /// Say which plugins dropped out. The ones they supported carry on.
        pub fn check(&mut self, reason: &str) {
            let off = unsafe { ml_pacing_off(self.stack.as_ptr()) };
            let lost: Vec<_> = self
                .ids
                .iter()
                .enumerate()
                .filter(|(i, _)| (off & !self.off) >> i & 1 != 0)
                .map(|(_, id)| id.as_str())
                .collect();
            if !lost.is_empty() {
                let reason = if reason.is_empty() {
                    "refused the session"
                } else {
                    reason
                };
                crate::incident::warn(
                    "pacing.load",
                    "Pacing plugin turned off",
                    format!("{}: {reason}", lost.join(", ")),
                    "The pacing plugin it supports carries on alone",
                );
            }
            self.off = off;
        }

        pub fn running(&self) -> Vec<&str> {
            self.ids
                .iter()
                .enumerate()
                .filter(|(i, _)| self.off >> i & 1 == 0)
                .map(|(_, id)| id.as_str())
                .collect()
        }

        /// Borrow the M7PacingV1 table from pacing_provider.h. Use one live
        /// policy at a time. Recheck optional functions after open, when a
        /// provider may have declined this mode.
        pub fn table(&self) -> *const c_void {
            unsafe { ml_pacing_table(self.stack.as_ptr()) }
        }

        /// Opaque stack borrowed by the Wayland tracker for ml_pacing_lookup.
        /// Stop all tracker callbacks before dropping the plugin.
        pub fn stack(&self) -> *mut c_void {
            self.stack.as_ptr()
        }

        /// The library whose plan runs, for its separate playout exports.
        /// Linked and brokered planners return null.
        #[cfg(not(windows))]
        pub fn planner(&self) -> *const c_char {
            self.paths
                .get(unsafe { ml_pacing_planner(self.stack.as_ptr()) } as usize)
                .and_then(Option::as_ref)
                .map_or(ptr::null(), |p| p.as_ptr())
        }

        pub fn supports_proposals(&self) -> bool {
            unsafe { ml_pacing_supports_proposals(self.stack.as_ptr()) != 0 }
        }
    }

    /// Settings are borrowed for one call each, so take them one inside the other.
    fn settled<T>(
        layers: &mut [Layer],
        plugins: &[crate::packaged::Selection],
        run: &mut dyn FnMut(&[Layer]) -> T,
    ) -> Result<T> {
        let Some(i) = plugins
            .iter()
            .zip(&*layers)
            .position(|(s, l)| !s.config.is_empty() && l.settings.is_null())
        else {
            return Ok(run(layers));
        };
        with_settings(&plugins[i].config, |pairs| {
            layers[i].settings = pairs.cast();
            settled(layers, plugins, run)
        })?
    }

    impl Drop for PacingPlugin {
        fn drop(&mut self) {
            unsafe { ml_pacing_free(self.stack.as_ptr()) }
        }
    }
}
