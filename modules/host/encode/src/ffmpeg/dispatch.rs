// One library for all encoder contexts, including DMA and CUDA operations.
// Reject incomplete builds before the first call can allocate an opaque handle.
#[cfg(all(feature = "updates", target_os = "linux"))]
static LIB: std::sync::OnceLock<Option<(String, libloading::Library)>> = std::sync::OnceLock::new();

#[cfg(all(feature = "updates", target_os = "linux"))]
pub(crate) fn pinned_version() -> Option<&'static str> {
    LIB.get().map(|lib| {
        lib.as_ref()
            .map_or(crate::MODULE.bundled, |(version, _)| version.as_str())
    })
}

#[cfg(all(feature = "updates", target_os = "linux"))]
fn library() -> Option<&'static libloading::Library> {
    LIB.get_or_init(|| match load() {
        Ok(lib) => lib,
        Err(_) => {
            eprintln!("host.video.encoder unavailable or incompatible, using bundled encoder");
            None
        }
    })
    .as_ref()
    .map(|(_, lib)| lib)
}

#[cfg(all(feature = "updates", target_os = "linux"))]
fn load() -> streaming_updates::Result<Option<(String, libloading::Library)>> {
    streaming_updates::open_recovering(&crate::MODULE, |update| {
        // SAFETY: only an operator-pinned native publisher can supply this ABI.
        let lib = unsafe { libloading::Library::new(update.path)? };
        for symbol in [
            "vibe_has_codec",
            "vibe_encoder_open",
            "vibe_encoder_free",
            "vibe_encoder_regions",
            "vibe_encoder_submit",
            "vibe_encoder_flush",
            "vibe_encoder_retire_svt",
            "vibe_encoder_poll",
            "vibe_encoder_has_deferred",
            "vibe_encoder_decode_probe",
            "vibe_encoder_probe_render_node",
            #[cfg(streaming_ffmpeg_dma)]
            "vibe_encoder_submit_dma",
            #[cfg(streaming_ffmpeg_dma)]
            "vibe_encoder_stop_dma",
            #[cfg(streaming_ffmpeg_vaapi_dma)]
            "vibe_encoder_prepare_vaapi_lut",
            #[cfg(any(streaming_ffmpeg_vaapi_dma, streaming_ffmpeg_cuda))]
            "vibe_submit_gpu",
            #[cfg(streaming_ffmpeg_cuda)]
            "vibe_encoder_prepare_cuda",
        ] {
            // Only check presence. The declarations below supply the precise type.
            unsafe {
                lib.get::<*const ()>(symbol.as_bytes())?;
            }
        }
        Ok((update.version.to_string(), lib))
    })
}

// Generate the linked declarations and the dynamic calls from the same types.
// Each function pointer is resolved once, outside subsequent frame processing.
macro_rules! encoder_api {
    ($( $(#[$attr:meta])* fn $name:ident($( $(#[$param:meta])* $arg:ident: $ty:ty),* $(,)?) $(-> $ret:ty)?; )*) => {
        #[cfg(not(all(feature="updates",target_os="linux")))]
        unsafe extern "C" {
            $($(#[$attr])* fn $name($($(#[$param])* $arg:$ty),*) $(-> $ret)?;)*
        }
        $(
            #[cfg(all(feature="updates",target_os="linux"))]
            $(#[$attr])*
            #[allow(clippy::too_many_arguments)]
            unsafe fn $name($($(#[$param])* $arg:$ty),*) $(-> $ret)? {
                type Call = unsafe extern "C" fn($($(#[$param])* $arg:$ty),*) $(-> $ret)?;
                static CALL: std::sync::OnceLock<Call> = std::sync::OnceLock::new();
                let call = CALL.get_or_init(|| {
                    unsafe extern "C" {fn $name($($(#[$param])* $arg:$ty),*) $(-> $ret)?;}
                    match crate::ffmpeg::ffi::library() {
                        // SAFETY: load validated the full symbol set. LIB is never unloaded.
                        Some(lib)=>unsafe { *lib.get::<Call>(stringify!($name).as_bytes()).expect("validated encoder export") },
                        None=>$name,
                    }
                });
                // SAFETY: the wrapper forwards the exact C declaration and its caller's invariants.
                unsafe { call($($(#[$param])* $arg),*) }
            }
        )*
    }
}
