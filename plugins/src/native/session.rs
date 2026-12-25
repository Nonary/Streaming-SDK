//! Direct application integration, independent of any playback engine.
use super::*;
use crate::{Filter, LumaLut, stream_supports_face_maps};

/// A selected native provider that passed ABI preflight.
#[derive(Debug, serde::Serialize)]
pub struct CheckedProvider {
    pub id: String,
    pub contract: String,
    pub abi: u32,
}

/// A snapshot for a single contract on the thread that opened it.
/// Drop this before destroying the borrowed device or window.
pub struct Session {
    providers: Plugins,
    filter: Option<FilterFrame>,
}

struct FilterFrame {
    bytes: usize,
    luma_bytes: usize,
    ten_bit: bool,
    lut: Option<Box<LumaLut>>,
}

impl FilterFrame {
    fn layout(info: &Open) -> Option<Self> {
        // media_provider.h. Chroma planes round up independently for odd sizes.
        let (w, h) = (info.width as usize, info.height as usize);
        let ten_bit = info.format & 0xcaa00 != 0;
        let sample = if ten_bit { 2 } else { 1 };
        let luma_bytes = w.checked_mul(h)?.checked_mul(sample)?;
        let chroma = if info.format & 0xacc04 != 0 {
            luma_bytes
        } else {
            w.div_ceil(2)
                .checked_mul(h.div_ceil(2))?
                .checked_mul(sample)?
        };
        let bytes = luma_bytes.checked_add(chroma.checked_mul(2)?)?;
        if bytes == 0 || bytes > isize::MAX as usize {
            return None;
        }
        Some(Self {
            bytes,
            luma_bytes,
            ten_bit,
            lut: None,
        })
    }
}

impl Manager {
    fn media(&self, slot: Slot) -> Result<Arranged> {
        if !Slot::MEDIA.contains(&slot) {
            return Err("expected a native media contract".into());
        }
        let mut selected = self.preferences().arrange(slot)?;
        if slot == Slot::VideoRepair && selected.plugins.first().is_some_and(repair_off) {
            selected.plugins.clear();
            selected.chain.clear();
        }
        Ok(selected)
    }

    /// Distributor preflight for a trusted package. Check the player-compatible
    /// pair of host/session providers, every selected media ABI, support
    /// declaration and setting, then unload without opening a device.
    ///
    /// # Safety
    /// This runs native library initialization and table entry points. Only
    /// invoke it for a trusted package implementing the provider contracts.
    pub unsafe fn check_media(&self) -> Result<Vec<CheckedProvider>> {
        if Slot::Host.beside_backend(self)?.is_some()
            != Slot::Session.beside_backend(self)?.is_some()
        {
            return Err("host-provider and session-provider must be selected together".into());
        }
        let mut prefs = self.preferences();
        let mut checked = Vec::new();
        // Preflight also validates repair when it is switched off for playback.
        for &slot in Slot::MEDIA {
            for selection in prefs.arrange(slot)?.plugins {
                let factory = unsafe { Factory::prepare(slot, selection)? };
                let module = factory.module();
                checked.push(CheckedProvider {
                    id: module.id.clone(),
                    contract: module.contract.clone(),
                    abi: module.api.version,
                });
            }
        }
        Ok(checked)
    }

    /// Count native selections without loading executable code. Data-only
    /// operations are available separately through Manager::managed.
    pub fn selected(&self, slot: Slot) -> Result<usize> {
        if slot == Slot::Pacing {
            return Ok(self.preferences().arrange(slot)?.plugins.len());
        }
        Ok(self.media(slot)?.plugins.len())
    }

    /// Snapshot the settings and open only the providers for one contract.
    /// An empty selection is valid. This never starts a player or creates a window.
    ///
    /// # Safety
    /// Only use trusted packages implementing the SDK ABI. Provide the arguments
    /// required by the chosen contract. The device and window must stay valid
    /// on this thread until the session is dropped.
    pub unsafe fn open(&self, slot: Slot, args: DeviceOpen) -> Result<Session> {
        // SAFETY: the same session contract, without borrowing application state.
        unsafe { self.open_for(slot, args, ptr::null_mut()) }
    }

    /// Like [`Self::open`], passing the application's stream object to the
    /// registered default's open callback through [`OwnerOpen`]. A null
    /// pointer uses the ordinary media request. Package providers, including
    /// wrappers, receive their usual request without the extra pointer.
    ///
    /// # Safety
    /// Follow [`Self::open`]. Keep `owner` valid until the session closes and
    /// respect the registered callback's borrowing and threading contract.
    pub unsafe fn open_for(&self, slot: Slot, args: DeviceOpen, owner: Context) -> Result<Session> {
        let selected = self.media(slot)?;
        let mut info = args.base;
        let filter = if slot == Slot::VideoFilter {
            let mut frame = FilterFrame::layout(&info).ok_or("invalid filter dimensions")?;
            let (ops, _) = self.managed(stream_supports_face_maps())?;
            if let Some(Filter::Signed(_, lut)) = ops.filter {
                frame.lut = Some(lut);
            }
            Some(frame)
        } else {
            None
        };
        if !selected.plugins.is_empty() {
            match slot {
                Slot::VideoDraw | Slot::VideoSource
                    if args.device.is_null() || !(1..=5).contains(&args.detail) =>
                {
                    return Err("expected a draw device and backend".into());
                }
                Slot::Renderer if info.window.is_null() => {
                    return Err("missing renderer window".into());
                }
                Slot::VideoRepair if args.device.is_null() && info.flags & 8 == 0 => {
                    return Err("missing repair device".into());
                }
                _ => {}
            }
        }
        // SAFETY: the caller vouches for the package, device and window.
        let factories = unsafe { Factories::load(slot, selected)? };
        if let Some(first) = factories.list.first() {
            let caps = first.module.api.capabilities;
            if slot == Slot::Renderer {
                // A caller providing only the prefix must not be made to
                // supply a timing tail solely because a provider supports it.
                info.flags &= !RENDER_DECODE_OUTPUT | caps;
            }
            if slot == Slot::VideoRepair && info.flags & 8 != 0 && caps & 8 == 0 {
                return Err("repair provider lacks Vulkan FSR support".into());
            }
        }
        let providers = factories.open_for(OwnerOpen {
            base: DeviceOpen { base: info, ..args },
            owner,
        })?;
        Ok(Session { providers, filter })
    }
}

impl Session {
    /// Number of native slots, including any disabled for this session.
    pub fn len(&self) -> usize {
        self.providers.list.len()
    }
    pub fn is_empty(&self) -> bool {
        self.providers.list.is_empty()
    }

    /// Borrow a provider and its full versioned table for direct callbacks.
    /// Never close, retain or free either pointer. Reacquire after disable.
    pub fn get(&self, index: usize) -> Option<(*const Table, Context)> {
        let entry = self.providers.list.get(index)?;
        (!entry.off).then_some((entry.module.extensions.table, entry.raw().as_ptr()))
    }

    /// Poll one enabled desktop-input or audio-output provider. An absent
    /// callback, idle result or out-of-range pulse yields `None`.
    pub fn poll_local_feedback(
        &mut self,
        index: usize,
        now_us: u64,
    ) -> Result<Option<extra::LocalFeedback>> {
        let entry = self
            .providers
            .list
            .get_mut(index)
            .filter(|p| !p.off)
            .ok_or("invalid or disabled plugin index")?;
        Ok(entry.poll_local_feedback(now_us))
    }

    /// The head of a claim has position zero. A wrapper normally calls its
    /// own supported providers, so do not dispatch a second time.
    pub fn claim(&self, claim: &str, position: usize) -> Option<usize> {
        self.providers.chain(claim).nth(position)
    }

    /// Remove this provider from dispatch, keeping indices and any borrowed
    /// contexts valid. A false result means a claim has no remaining provider.
    pub fn disable(&mut self, index: usize) -> Result<bool> {
        if self.get(index).is_none() {
            return Err("invalid or disabled plugin index".into());
        }
        Ok(self.providers.disable(index, true))
    }

    pub fn reset(&mut self) {
        self.providers.reset()
    }

    /// Validate the exact planar frame length without reading the buffer.
    pub fn validate_frame_len(&self, length: usize) -> Result<()> {
        let layout = self
            .filter
            .as_ref()
            .ok_or("expected a video-filter session")?;
        if length != layout.bytes {
            return Err("incorrect filter frame length".into());
        }
        Ok(())
    }

    /// Apply the signed operation once, then call the selected native filter.
    /// The app owns the tightly packed frame and must discard it on error.
    pub fn filter(&mut self, bytes: &mut [u8], meta: &FrameMeta) -> Result<()> {
        self.validate_frame_len(bytes.len())?;
        let layout = self.filter.as_ref().unwrap();
        if let Some(lut) = &layout.lut {
            lut.map_luma(&mut bytes[..layout.luma_bytes], layout.ten_bit);
        }
        if let Some(i) = self.claim("video-filter", 0) {
            let entry = &self.providers.list[i];
            // SAFETY: the loader validates the filter callback. This session
            // owns the context exclusively and lends a checked frame for one call.
            let result = entry.check(unsafe {
                entry.module.api.filter.unwrap()(
                    entry.raw().as_ptr(),
                    bytes.as_mut_ptr(),
                    bytes.len(),
                    meta,
                )
            });
            if let Err(error) = result {
                // A partial write cannot be undone. Never replay the filter
                // over this frame. Fall back on the next frame if possible.
                if self.claim("video-filter", 1).is_some() {
                    self.disable(i)?;
                }
                return Err(error);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn planar_sizes_preserve_chroma_and_reject_overflow() {
        let layout = |width, height, format| {
            let f = FilterFrame::layout(&Open {
                width,
                height,
                format,
                ..Default::default()
            })?;
            Some((f.luma_bytes, f.bytes))
        };
        assert_eq!(layout(2, 2, 1), Some((4, 6)));
        assert_eq!(layout(3, 5, 1), Some((15, 27)));
        assert_eq!(layout(3, 5, 0x200), Some((30, 54)));
        assert_eq!(layout(3, 5, 4), Some((15, 45)));
        assert_eq!(layout(3, 5, 0x80000), Some((30, 90)));
        assert_eq!(layout(0, 5, 1), None);
        assert_eq!(layout(u32::MAX, u32::MAX, 0x80000), None);
    }
}
