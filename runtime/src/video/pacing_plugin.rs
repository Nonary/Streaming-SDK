//! Player diagnostics for the same stack used by plugin-only applications.
use crate::{control::Result, plugins::packaged::Arranged};
use std::ffi::c_void;
use streaming_plugins::pacing::PacingPlugin as Stack;

pub(super) struct PacingPlugin(Stack);

impl PacingPlugin {
    pub fn load(selection: &Arranged) -> Result<Self> {
        // SAFETY: Only the trusted package resolver supplies this slot.
        // The presenter closes its policy and joins the HUD worker before drop.
        let stack = unsafe { Stack::load(selection)? };
        eprintln!(
            "[pacing] loaded {} (video-pacing/1), timing proposals {}",
            stack.running().join(" with "),
            stack.supports_proposals()
        );
        Ok(Self(stack))
    }

    pub fn check(&mut self, reason: &str) {
        self.0.check(reason);
    }
    pub fn table(&self) -> *const c_void {
        self.0.table()
    }
    #[cfg(sdl_presenter)]
    pub fn planner(&self) -> *const std::ffi::c_char {
        self.0.planner()
    }
}

#[cfg(all(test, target_os = "linux", target_pointer_width = "64"))]
mod tests {
    use super::*;
    use crate::plugins::packaged::Slot;
    use std::ptr;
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
            assert!(
                Command::new("cc")
                    .current_dir(source)
                    .args([
                        "-std=c11", "-fPIC", "-Wall", "-Wextra", "-Werror", "-shared", "-Inative",
                        file, "-o"
                    ])
                    .arg(root.join(format!("{id}.so")))
                    .status()
                    .unwrap()
                    .success()
            );
        };
        fs::copy(
            source.join("../modules/client/core-vrr/video-pacing.json"),
            root.join("video-pacing.json"),
        )?;
        build("native/tests/pacing_behind.c", "core.vrr");
        let load = || PacingPlugin::load(&Slot::Pacing.arranged(root, &[])?);
        let mut alone = load()?;
        assert_eq!(
            (target(&mut alone), alone.0.running()),
            (105, vec!["core.vrr"])
        );
        assert!(
            load().is_err(),
            "another stack would replace the loaded policy"
        );
        drop(alone);

        fs::copy(
            source.join("../client/examples/pacing/video-pacing.cushion.json"),
            root.join("video-pacing.cushion.json"),
        )?;
        build("../client/examples/pacing/cushion.c", "core.vrr.cushion");
        let mut both = load()?;
        assert_eq!(
            (target(&mut both), both.0.running()),
            (1105, vec!["core.vrr.cushion", "core.vrr"])
        );
        let planner = both.planner();
        assert!(!planner.is_null() && both.0.supports_proposals());
        assert_eq!(
            unsafe { std::ffi::CStr::from_ptr(planner) }.to_bytes(),
            root.join("core.vrr.cushion.so")
                .as_os_str()
                .as_encoded_bytes()
        );
        drop(both);

        // A broken add-on leaves core.vrr alone in charge.
        fs::write(root.join("core.vrr.cushion.so"), "not a library")?;
        let mut left = load()?;
        assert_eq!(
            (target(&mut left), left.0.running()),
            (105, vec!["core.vrr"])
        );
        Ok(())
    }
}
