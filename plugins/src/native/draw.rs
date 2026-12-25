//! Draw and source tables, plus agreement between declarations and callbacks.
use super::*;
use crate::packaged::{EFFECT, PLACE, VIEW};

/// M7LayerV1 is written in place by the plugin and read by draw_stage.h.
pub type LayerFn = unsafe extern "C" fn(Context, *const c_void, *mut c_void) -> i32;
pub type EffectFn = unsafe extern "C" fn(Context, *const c_void) -> i32;
pub type SourceFn = unsafe extern "C" fn(Context, u64, *mut c_void) -> i32;
const PREVIOUS: u32 = 4096; // M7_DRAW_PREVIOUS

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Draw {
    pub layer: Option<LayerFn>,
    pub effect: Option<EffectFn>,
    pub viewport: Option<unsafe extern "C" fn(Context, *mut c_void)>,
    pub redraw: Option<unsafe extern "C" fn(Context, u64) -> i32>,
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
pub struct Callbacks {
    pub draw: Option<Draw>,
    pub source: Option<SourceFn>,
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
            out.source = Some(
                unsafe { (*table.cast::<SourceTable>()).read }.ok_or("missing read callback")?,
            );
        }
        _ => (),
    }
    Ok(out)
}

impl Module {
    /// Claims are how the launcher and other authors know what a plugin does,
    /// so they have to match the code.
    pub(super) fn check_claims(&self, supports_others: bool) -> Result<()> {
        let Some(draw) = &self.extensions.draw.draw else {
            return Ok(());
        };
        for (claimed, has, what) in [
            (
                self.claims.iter().any(|c| c == EFFECT),
                draw.effect.is_some(),
                "effect",
            ),
            (
                self.claims.iter().any(|c| c == VIEW || c == PLACE),
                draw.viewport.is_some(),
                "viewport",
            ),
        ] {
            if has && !claimed {
                return Err(format!(
                    "{} has {what} but its binding claims no part of the picture for it",
                    self.id
                )
                .into());
            }
            if claimed && !has && !supports_others {
                return Err(
                    format!("{} claims part of the picture but has no {what}", self.id).into(),
                );
            }
        }
        Ok(())
    }
}
