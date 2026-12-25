//! draw_provider.h: video-draw/1 and video-source/1. The active presenter
//! builds the frame argument and calls both on its own thread.
use super::*;
use crate::{desktop::provider::Viewport, plugins::packaged::{EFFECT, PLACE, VIEW}};

/// M7LayerV1 is written in place by the plugin and read by draw_stage.h.
pub(crate) type LayerFn = unsafe extern "C" fn(Context, *const c_void, *mut c_void) -> i32;
pub(crate) type EffectFn = unsafe extern "C" fn(Context, *const c_void) -> i32;
pub(crate) type SourceFn = unsafe extern "C" fn(Context, u64, *mut c_void) -> i32;
const PREVIOUS: u32 = 4096; // M7_DRAW_PREVIOUS
#[cfg(any(streaming_media, test))]
const IMAGES: u32 = 2048 | PREVIOUS;

#[repr(C)]
#[derive(Clone, Copy)]
struct Draw {
    layer: Option<LayerFn>,
    effect: Option<EffectFn>,
    viewport: Option<unsafe extern "C" fn(Context, *mut Viewport)>,
    redraw: Option<unsafe extern "C" fn(Context, u64) -> i32>,
}
#[repr(C)]
struct DrawTable {
    base: Table,
    draw: Draw,
}
#[repr(C)]
struct SourceTable {
    base: Table,
    read: Option<SourceFn>,
}

#[derive(Default)]
pub(super) struct Callbacks {
    draw: Option<Draw>,
    source: Option<SourceFn>,
}

/// SAFETY: table is the static, size-checked v1 table of a trusted package.
pub(super) unsafe fn load(table: *const Table, slot: Slot) -> Result<Callbacks> {
    let size = unsafe { (*table).size };
    let mut out = Callbacks::default();
    match slot {
        Slot::VideoDraw => {
            if size < size_of::<DrawTable>() as u32 {
                return Err("short draw table".into());
            }
            let draw = unsafe { (*table.cast::<DrawTable>()).draw };
            if draw.layer.is_none() && draw.effect.is_none() && draw.viewport.is_none() {
                return Err("draws nothing. Set layer, effect or viewport".into());
            }
            if draw.effect.is_none() && unsafe { (*table).capabilities } & PREVIOUS != 0 {
                return Err("M7_DRAW_PREVIOUS is for effects".into());
            }
            out.draw = Some(draw);
        }
        Slot::VideoSource => {
            if size < size_of::<SourceTable>() as u32 {
                return Err("short source table".into());
            }
            out.source = Some(unsafe { (*table.cast::<SourceTable>()).read }.ok_or("missing read callback")?);
        }
        _ => (),
    }
    Ok(out)
}

/// M7_DRAW_* in draw_provider.h.
#[cfg(any(windows, all(test, target_os = "linux")))]
pub(crate) const D3D11: u32 = 1;
#[cfg(target_os = "linux")]
pub(crate) const OPENGL: u32 = 2;
#[cfg(target_os = "android")]
pub(crate) const GLES: u32 = 4;
#[cfg(target_os = "macos")]
pub(crate) const GL21: u32 = 5;

impl Module {
    /// Claims are how the launcher and other authors know what a plugin does,
    /// so they have to match the code.
    pub(super) fn check_claims(&self, supports_others: bool) -> Result<()> {
        let Some(draw) = &self.extensions.draw.draw else { return Ok(()) };
        for (claimed, has, what) in [
            (self.claims.iter().any(|c| c == EFFECT), draw.effect.is_some(), "effect"),
            (self.claims.iter().any(|c| c == VIEW || c == PLACE), draw.viewport.is_some(), "viewport"),
        ] {
            if has && !claimed {
                return Err(format!("{} has {what} but its binding claims no part of the picture for it", self.id).into());
            }
            if claimed && !has && !supports_others {
                return Err(format!("{} claims part of the picture but has no {what}", self.id).into());
            }
        }
        Ok(())
    }
}

/// How long one plugin takes. GPU times are zero on most pictures, because the
/// stage measures one plugin at a time.
#[cfg(any(streaming_media, test))]
#[derive(Default)]
pub(crate) struct Load {
    over: u32,
    gpu: bool,
}
#[cfg(any(streaming_media, test))]
impl Load {
    /// True the moment it has been over budget for 30 measurements in a row.
    pub fn add(&mut self, cpu: u64, gpu: u64, budget: u64) -> bool {
        self.gpu |= gpu != 0;
        if cpu + gpu > budget {
            self.over = self.over.saturating_add(1);
            return self.over == 30;
        }
        // Fast on the CPU says little about a plugin whose GPU time counts too.
        if self.over < 30 && (gpu != 0 || !self.gpu) { self.over = 0; }
        false
    }
}

#[cfg(any(streaming_media, test))]
impl Factories<VideoDraw> {
    pub fn draw(self, mode: Mode, profile: Profile, device: NonNull<c_void>, backend: u32) -> Result<Plugins<VideoDraw>> {
        self.open(Open::video(mode, profile), device.as_ptr(), backend)
    }
}
#[cfg(any(streaming_media, test))]
impl Factories<VideoSource> {
    pub fn source(self, mode: Mode, profile: Profile, device: NonNull<c_void>, backend: u32) -> Result<Plugins<VideoSource>> {
        self.open(Open::video(mode, profile), device.as_ptr(), backend)
    }
}

#[cfg(any(streaming_media, test))]
impl Plugins<VideoDraw> {
    /// Whoever changes the picture, and the images it needs. Those include the
    /// ones for plugins behind it, which it may call.
    pub fn effect(&self) -> Option<(usize, EffectFn, u32)> {
        let i = self.answer(EFFECT, |p| p.table().effect.is_some())?;
        let images = self.list.iter().filter(|p| p.table().effect.is_some())
            .fold(0, |all, p| all | p.module.api.capabilities & IMAGES);
        Some((i, self[i].table().effect.unwrap(), images))
    }
    /// The part that shows and where it goes, each from its own plugin. A
    /// plugin with an unusable answer comes back with the error.
    pub fn viewport(&self) -> std::result::Result<Viewport, (usize, String)> {
        let ask = |claim: &str| {
            let Some(i) = self.answer(claim, |p| p.table().viewport.is_some()) else { return Ok(Viewport::default()) };
            let mut v = Viewport::default();
            // SAFETY: checked table, on the presenter thread.
            unsafe { self[i].table().viewport.unwrap()(self[i].context.as_ptr(), &mut v) }
            if v.valid() { Ok(v) } else { Err((i, "invalid viewport".into())) }
        };
        Ok(ask(VIEW)?.placed(ask(PLACE)?))
    }
    pub fn layers(&self) -> impl Iterator<Item = (usize, LayerFn)> {
        self.running().filter_map(|i| Some((i, self[i].table().layer?)))
    }
}
#[cfg(any(streaming_media, test))]
impl Instance<VideoDraw> {
    fn table(&self) -> &Draw {
        self.module.extensions.draw.draw.as_ref().unwrap()
    }
    pub fn context(&self) -> Context { self.context.as_ptr() }
    pub fn wants_picture(&self) -> u32 { self.module.api.capabilities & IMAGES & !PREVIOUS }
    /// The part of the ID it shares with its input half.
    pub fn name(&self) -> &str {
        self.id().strip_prefix("core.video-draw").unwrap_or(self.id())
    }
    pub fn can_redraw(&self) -> bool { self.table().redraw.is_some() }
    pub fn redraw(&mut self, now: u64) -> Result<bool> {
        let Some(f) = self.table().redraw else { return Ok(false) };
        match unsafe { f(self.context.as_ptr(), now) } {
            0 => Ok(false),
            1 => Ok(true),
            n => Err(format!("redraw returned {n}").into()),
        }
    }
}
#[cfg(any(streaming_media, test))]
impl Instance<VideoSource> {
    pub fn callback(&mut self) -> (Context, SourceFn) {
        (self.context.as_ptr(), self.module.extensions.draw.source.unwrap())
    }
    pub fn name(&self) -> &CStr {
        // SAFETY: Module::load checked this static, NUL-terminated identity.
        unsafe { CStr::from_ptr(self.module.api.id) }
    }
}
impl<Role> Instance<Role> {
    pub fn id(&self) -> &str { &self.module.id }
    /// The plugin's own copy, which lives as long as its library.
    #[cfg(any(streaming_media, test))]
    pub fn native_id(&self) -> *const c_char { self.module.api.id }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    fn a_slow_plugin_is_reported_once() {
        let mut cpu = Load::default();
        assert!(!(0..29).any(|_| cpu.add(9, 0, 5)) && !cpu.add(1, 0, 5));
        assert_eq!((0..99).filter(|_| cpu.add(9, 0, 5)).count(), 1);
        // Its GPU time comes in on every fourth picture.
        let mut gpu = Load::default();
        assert_eq!((0..400).filter(|n| gpu.add(1, if n % 4 == 0 { 9 } else { 0 }, 5)).count(), 1);
        let mut spikes = Load::default();
        assert!(!(0..400).any(|n| spikes.add(if n % 5 == 0 { 9 } else { 1 }, 1, 5)));
    }

    // One library, three contracts, one shared counter.
    #[test]
    fn a_plugin_can_serve_several_contracts_and_share_state() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        let bind = |slot: &str, claims: &[&str]| std::fs::write(root.join(format!("{slot}.json")), serde_json::json!({
            "id":format!("core.{slot}.test"), "name":"Test", "contract":format!("{slot}/1"),
            "library":"core.video-draw.test", "claims":claims
        }).to_string());
        bind("video-draw", &[VIEW])?;
        bind("desktop-input", &[])?;
        std::fs::write(root.join("video-source.json"), r#"{"id":"core.video-source.test","name":"Test",
            "contract":"video-source/1","library":"core.video-draw.test"}"#)?;
        let status = std::process::Command::new("cc")
            .current_dir(env!("CARGO_MANIFEST_DIR"))
            .args(["-std=c11", "-fPIC", "-Wall", "-Wextra", "-Werror", "-shared", "-Inative",
                "native/tests/draw_provider.c", "-o"])
            .arg(root.join("core.video-draw.test.so"))
            .status()?;
        assert!(status.success());
        let device = NonNull::<c_void>::dangling();
        let mode = Mode::default();
        let load = || Factories::<VideoDraw>::load(Slot::VideoDraw, Slot::VideoDraw.arranged(root, &[])?);
        // Loading a valid D3D-only table on Linux is not a license to lend
        // it GL handles. The plugin must see the active backend and decline.
        let gl = load()?.draw(mode, Profile::H264, device, OPENGL)?;
        assert!(gl.running().next().is_none());
        let mut draw = load()?.draw(mode, Profile::H264, device, D3D11)?;
        let mut source = Factories::<VideoSource>::load(Slot::VideoSource, Slot::VideoSource.arranged(root, &[])?)?
            .source(mode, Profile::H264, device, D3D11)?;
        let mut input = Factory::<Desktop>::load(Slot::Desktop.fixture(root)?)?.desktop()?;

        assert_eq!((draw[0].id(), source[0].name()), ("core.video-draw.test", c"core.video-source.test"));
        // Both halves go by the same name.
        assert!(draw[0].name() == ".test" && input.name() == ".test" && input.watches());
        assert!(draw[0].can_redraw() && !draw[0].redraw(1)?);
        // Input moves state the drawing half reads, then passes the event on.
        assert_eq!(input.desktop(&DesktopEvent::default(), &mut [Report::default(); 4]), -2);
        assert!(draw[0].redraw(2)?);
        // It says where the picture goes too, but only claimed what shows.
        assert_eq!(draw.viewport().unwrap(), Viewport::default().placed(Viewport::default()).crop([0., 0., 0.5, 1.]));
        assert!(draw.effect().is_none());
        let (i, run) = draw.layers().next().unwrap();
        assert_eq!(draw[i].wants_picture(), 2048);
        assert_eq!(unsafe { run(draw[i].context(), ptr::null(), ptr::null_mut()) }, 0);
        let (context, read) = source[0].callback();
        assert_eq!(unsafe { read(context, 0, ptr::null_mut()) }, 0);

        // Code and claims have to agree.
        for claims in [&[][..], &[VIEW, EFFECT]] {
            bind("video-draw", claims)?;
            assert!(load()?.is_empty(), "{claims:?}");
        }
        // A module without the shared entry point still loads by its own ID
        // only, so a binding cannot borrow a library that did not agree to it.
        std::fs::write(root.join("video-filter.json"), r#"{"id":"core.video-filter.test","name":"Test",
            "contract":"video-filter/1","library":"core.video-draw.test"}"#)?;
        assert!(Factories::<VideoFilter>::load(Slot::VideoFilter, Slot::VideoFilter.arranged(root, &[])?).is_err());
        Ok(())
    }
}
