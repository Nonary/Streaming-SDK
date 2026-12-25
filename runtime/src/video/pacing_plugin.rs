//! Owns the loaded video-pacing/1 plugins. pacing_loader.c joins them into the
//! one table a presenter calls. Drop it only after the presenter closed its
//! policy and joined its HUD worker.
use crate::{control::Result, plugins::{native::with_settings, packaged::Arranged}};
use std::{ffi::{CString, c_char, c_void}, ptr::{self, NonNull}};

#[repr(C)]
struct Layer {
    id: *const c_char,
    version: *const c_char,
    path: *const c_void,
    settings: *const c_void,
    next: u32,
    answers: u32,
}
unsafe extern "C" {
    fn ml_pacing_load(layers: *const Layer, count: u32, error: *mut u8, size: usize) -> *mut c_void;
    fn ml_pacing_free(stack: *mut c_void);
    fn ml_pacing_table(stack: *const c_void) -> *const c_void;
    fn ml_pacing_off(stack: *const c_void) -> u32;
    #[cfg(target_os = "linux")]
    fn ml_pacing_planner(stack: *const c_void) -> u32;
    fn ml_pacing_supports_proposals(stack: *const c_void) -> i32;
}

/// A path as the platform's loader takes it.
#[cfg(windows)]
type Text = Vec<u16>;
#[cfg(not(windows))]
type Text = CString;

pub(super) struct PacingPlugin {
    stack: NonNull<c_void>,
    ids: Vec<String>,
    #[cfg(target_os = "linux")]
    paths: Vec<Text>,
    off: u32,
}

impl PacingPlugin {
    pub fn load(Arranged { plugins, chain }: &Arranged) -> Result<Self> {
        let ids: Vec<String> = plugins.iter().map(|s| s.provider.id().into()).collect();
        let paths = plugins.iter().map(|s| {
            let path = s.provider.path().as_os_str();
            #[cfg(windows)]
            return Ok(std::os::windows::ffi::OsStrExt::encode_wide(path).chain([0]).collect());
            #[cfg(not(windows))]
            Ok(CString::new(path.as_encoded_bytes())?)
        }).collect::<Result<Vec<Text>>>()?;
        let names = plugins.iter().map(|s| Ok((
            CString::new(s.provider.id())?,
            s.provider.descriptor.version.as_deref().map(CString::new).transpose()?,
        ))).collect::<Result<Vec<_>>>()?;
        let mut layers = Vec::new();
        for (i, s) in plugins.iter().enumerate() {
            layers.push(Layer {
                id: names[i].0.as_ptr(),
                version: names[i].1.as_ref().map_or(ptr::null(), |v| v.as_ptr()),
                path: paths[i].as_ptr().cast(),
                settings: ptr::null(),
                next: ids.iter().enumerate().filter(|(_, id)| s.next.contains(id)).map(|(n, _)| 1 << n).sum(),
                answers: chain.values().any(|c| c.contains(&ids[i])).into(),
            });
        }
        let mut error = [0u8; 256];
        // SAFETY: every string and settings array lives through this call. The
        // loader checks each table and keeps the modules until Drop.
        let stack = settled(&mut layers, plugins, &mut |layers| unsafe {
            ml_pacing_load(layers.as_ptr(), layers.len() as u32, error.as_mut_ptr(), error.len())
        })?;
        let problem = std::ffi::CStr::from_bytes_until_nul(&error)?.to_string_lossy().into_owned();
        let stack = NonNull::new(stack).ok_or_else(|| {
            if problem.is_empty() { "missing packaged video-pacing/1 provider".into() } else { problem.clone() }
        })?;
        let mut plugin = Self {
            stack, ids,
            #[cfg(target_os = "linux")]
            paths,
            off: 0,
        };
        plugin.check(&problem);
        eprintln!("[pacing] loaded {} (video-pacing/1), timing proposals {}",
            plugin.running().join(" with "), plugin.supports_proposals());
        Ok(plugin)
    }

    /// Say which plugins dropped out. The ones they supported carry on.
    pub fn check(&mut self, reason: &str) {
        let off = unsafe { ml_pacing_off(self.stack.as_ptr()) };
        let lost: Vec<_> = self.ids.iter().enumerate()
            .filter(|(i, _)| (off & !self.off) >> i & 1 != 0).map(|(_, id)| id.as_str()).collect();
        if !lost.is_empty() {
            let reason = if reason.is_empty() { "refused the session" } else { reason };
            crate::incident::warn("pacing.load", "Pacing plugin turned off",
                format!("{}: {reason}", lost.join(", ")), "The pacing plugin it supports carries on alone");
        }
        self.off = off;
    }

    fn running(&self) -> Vec<&str> {
        self.ids.iter().enumerate().filter(|(i, _)| self.off >> i & 1 == 0).map(|(_, id)| id.as_str()).collect()
    }

    pub fn table(&self) -> *const c_void {
        unsafe { ml_pacing_table(self.stack.as_ptr()) }
    }

    /// The library whose plan runs, for its separate playout exports.
    #[cfg(target_os = "linux")]
    pub fn planner(&self) -> *const c_char {
        self.paths[unsafe { ml_pacing_planner(self.stack.as_ptr()) } as usize].as_ptr()
    }

    pub fn supports_proposals(&self) -> bool {
        unsafe { ml_pacing_supports_proposals(self.stack.as_ptr()) != 0 }
    }
}

/// Settings are borrowed for one call each, so take them one inside the other.
fn settled<T>(layers: &mut [Layer], plugins: &[crate::plugins::packaged::Selection],
              run: &mut dyn FnMut(&[Layer]) -> T) -> Result<T> {
    let Some(i) = plugins.iter().zip(&*layers).position(|(s, l)| !s.config.is_empty() && l.settings.is_null()) else {
        return Ok(run(layers));
    };
    with_settings(&plugins[i].config, |pairs| {
        layers[i].settings = pairs.cast();
        settled(layers, plugins, run)
    })?
}

impl Drop for PacingPlugin {
    fn drop(&mut self) { unsafe { ml_pacing_free(self.stack.as_ptr()) } }
}

#[cfg(any(windows, target_os = "linux"))]
pub(super) fn select() -> Result<PacingPlugin> {
    use crate::plugins::packaged::{Preferences, Slot};
    PacingPlugin::load(&Preferences::default().arrange(Slot::Pacing)?)
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use crate::plugins::packaged::Slot;
    use std::{fs, path::Path, process::Command};

    type Open = extern "C" fn(i32, i32, i32, i32, i32, i32, *const i32) -> *mut c_void;
    type Plan = extern "C" fn(*mut c_void, *const c_void, u64, u64, *mut i32) -> u64;
    type Close = extern "C" fn(*mut c_void);

    /// Open a session and plan one picture at 100 µs, as a presenter does.
    fn target(plugin: &mut PacingPlugin) -> u64 {
        let table: *const *const c_void = plugin.table().cast();
        // SAFETY: M7PacingV1 is one header word, then these four in order.
        unsafe {
            let open: Open = std::mem::transmute(*table.add(1));
            let close: Close = std::mem::transmute(*table.add(2));
            let plan: Plan = std::mem::transmute(*table.add(4));
            let policy = open(60, 60, 1, 1, 1, 0, ptr::null());
            assert!(!policy.is_null());
            plugin.check("");
            let target = plan(policy, ptr::null(), 90, 100, &mut 0);
            close(policy);
            target
        }
    }

    #[test]
    fn an_installed_add_on_runs_in_front_of_core_vrr_with_its_settings() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let (root, source) = (tmp.path(), Path::new(env!("CARGO_MANIFEST_DIR")));
        let build = |file: &str, id: &str| {
            assert!(Command::new("cc").current_dir(source)
                .args(["-std=c11", "-fPIC", "-Wall", "-Wextra", "-Werror", "-shared", "-Inative", file, "-o"])
                .arg(root.join(format!("{id}.so"))).status().unwrap().success());
        };
        fs::copy(source.join("../modules/client/core-vrr/video-pacing.json"), root.join("video-pacing.json"))?;
        build("native/tests/pacing_behind.c", "core.vrr");
        let load = || PacingPlugin::load(&Slot::Pacing.arranged(root, &[])?);
        let mut alone = load()?;
        assert_eq!((target(&mut alone), alone.running()), (105, vec!["core.vrr"]));
        drop(alone);

        fs::copy(source.join("../client/examples/pacing/video-pacing.cushion.json"), root.join("video-pacing.cushion.json"))?;
        build("../client/examples/pacing/cushion.c", "core.vrr.cushion");
        let mut both = load()?;
        assert_eq!((target(&mut both), both.running()), (1105, vec!["core.vrr.cushion", "core.vrr"]));
        assert!(both.planner() == both.paths[0].as_ptr() && both.supports_proposals());
        drop(both);

        // A broken add-on leaves core.vrr alone in charge.
        fs::write(root.join("core.vrr.cushion.so"), "not a library")?;
        let mut left = load()?;
        assert_eq!((target(&mut left), left.running()), (105, vec!["core.vrr"]));
        Ok(())
    }
}
