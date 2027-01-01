//! Resolve only the operator-pinned SDK selection. No configuration, missing
//! DLL, incompatible ABI or failed open can disable the built-in provider.
use super::*;
use libloading::os::windows::{LOAD_LIBRARY_SEARCH_SYSTEM32, Library};

struct Image {
    api: Api,
    _library: Library,
}

fn load(selected: streaming_updates::Installed) -> streaming_updates::Result<Image> {
    if !selected.path.is_absolute() {
        return Err("A capture DLL requires an absolute path".into());
    }
    // SAFETY: the SDK checked the platform, contract, version, signature and
    // digest under the operator's native-code pin. Resolve only system imports.
    let library =
        unsafe { Library::load_with_flags(&selected.path, LOAD_LIBRARY_SEARCH_SYSTEM32) }?;
    // SAFETY: v1 publishes a permanent, immutable API table with a two-word
    // header. Validate the header before reading any function pointers.
    let entry = unsafe { library.get::<Entry>(b"amaterasu_windows_capture_v1\0") }?;
    let api = unsafe { Api::read(entry()) }.ok_or("Incompatible Windows capture ABI")?;
    Ok(Image {
        api,
        _library: library,
    })
}

fn selected() -> streaming_updates::Result<Option<&'static Api>> {
    // WinRT may still own a Closed handler and an encoder may still own a
    // frame after close. Never unload a selected DLL underneath either.
    // Cache by the verified content path. A new capture can use a new
    // image while callbacks and frames continue using their original table.
    use std::{collections::BTreeMap, path::PathBuf, sync::Mutex};
    static IMAGES: OnceLock<Mutex<BTreeMap<PathBuf, &'static Image>>> = OnceLock::new();
    streaming_updates::open_recovering(&MODULE, |selected| {
        let mut images = IMAGES
            .get_or_init(Default::default)
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let key = selected.path.clone();
        if let Some(&image) = images.get(&key) {
            return Ok(&image.api);
        }
        let image: &'static Image = Box::leak(Box::new(load(selected)?));
        images.insert(key, image);
        Ok(&image.api)
    })
}

unsafe extern "C" fn diagnostic(context: usize, data: *const u8, len: usize) {
    let _ = catch_unwind(|| {
        if context == 0 || data.is_null() || len > 65536 {
            return;
        }
        // SAFETY: the request owns the boxed logger until close returns. The
        // DLL lends this serialized event only for the duration of the call.
        let logger = unsafe { &*(context as *const Logger) };
        let bytes = unsafe { std::slice::from_raw_parts(data, len) };
        let Ok(event) = serde_json::from_slice::<Diagnostic>(bytes) else {
            return;
        };
        let _ = match event {
            Diagnostic::Warning(w) => logger.record_warning(w),
            Diagnostic::Failure(f) => logger.record(f),
            Diagnostic::Log(e) => logger.record_log(e),
        };
    });
}

pub(crate) struct Session {
    api: &'static Api,
    token: Option<NonZeroUsize>,
    logger: Box<Logger>,
    request: Request,
    fallback: Option<Box<Backend>>,
}

impl Session {
    pub(crate) fn open(
        route: CaptureRoute,
        monitor: &gdi::Monitor,
        pinned: Option<&CaptureOutput>,
        size: Option<(u32, u32)>,
        logger: &Logger,
    ) -> streaming_updates::Result<Option<(Self, CaptureFormat)>> {
        let Some(api) = selected()? else {
            return Ok(None);
        };
        let output = monitor.output();
        let (width, height) = size.unwrap_or((output.width, output.height));
        let (input, adapter) = if route.cpu() {
            (FrameKind::Cpu(PixelFormat::Bgra8), None)
        } else {
            let actual = desktop_duplication::adapter_identity(&monitor.name)?;
            if pinned
                .and_then(|p| p.adapter.as_ref())
                .is_some_and(|expected| *expected != actual)
            {
                return Err("The pinned adapter changed".into());
            }
            let pixel = if route.hdr() {
                PixelFormat::Rgba16Float
            } else {
                PixelFormat::Bgra8
            };
            (
                FrameKind::Native(NativeFormat::D3d11Texture(pixel)),
                Some(actual),
            )
        };
        let format = CaptureFormat {
            width,
            height,
            input,
            adapter,
        };
        let request = Request {
            route,
            name: output.name,
            devices: pinned.map(|p| p.devices.clone()).unwrap_or(output.devices),
            size,
            format: format.clone(),
        };
        let data = serde_json::to_vec(&request)?;
        let logger = Box::new(logger.clone());
        // SAFETY: the API borrows these bytes for open, and the address of
        // the logger remains stable in the Box until close has returned.
        let token = NonZeroUsize::new(unsafe {
            (api.open)(
                data.as_ptr(),
                data.len(),
                diagnostic,
                std::ptr::from_ref(&*logger) as usize,
            )
        })
        .ok_or("The updated DLL declined this route or pinned output")?;
        Ok(Some((
            Self {
                api,
                token: Some(token),
                logger,
                request,
                fallback: None,
            },
            format,
        )))
    }

    pub(crate) fn pull(
        &mut self,
        clock: &PresentationClock,
        sequence: u64,
    ) -> CaptureResult<Option<Picture>> {
        if let Some(source) = &mut self.fallback {
            return source.pull(clock, sequence);
        }
        let token = self
            .token
            .ok_or(CaptureError::new("The updated capture session has retired"))?;
        let mut frame = Frame::default();
        // SAFETY: synchronous call from the session's sole owning thread.
        match unsafe { (self.api.poll)(token.get(), sequence, &mut frame) } {
            0 => return Ok(None),
            1 => {
                if let Some(picture) =
                    frame.import(self.api.release, &self.request.format, sequence)
                {
                    return Ok(Some(picture));
                }
            }
            _ => (),
        }
        let _ = self.logger.record_warning(
            Warning::new(
                "The updated Windows capture module stopped delivering valid frames",
                "The selected provider failed its poll or supplied an incompatible frame",
                "The host will reopen the bundled provider for the same route and monitor.",
            )
            .for_operation("capture.frame", FailureAction::UseFallback),
        );
        // Retire before opening another duplication session on this output.
        if let Err(reason) = self.cleanup() {
            let _ = self.logger.log_warning(
                "Capture cleanup was incomplete",
                reason.reason(),
                "The host will still try the bundled capture provider.",
            );
        }
        let req = &self.request;
        let monitor = gdi::select(Some(&req.name))?;
        gdi::verify_devices(&req.name, &req.devices)?;
        let mut pinned = monitor.output();
        pinned.adapter = req.format.adapter.clone();
        let (mut source, format) =
            Backend::builtin(req.route, monitor, Some(&pinned), req.size, &self.logger)?;
        if format != req.format {
            let _ = source.cleanup();
            return Err(CaptureError::new(
                "The monitor format changed during capture fallback",
            ));
        }
        // Only return a frame confirmed by the new provider. A healthy
        // idle result keeps the replacement alive on the host's normal poll loop.
        self.fallback.insert(Box::new(source)).pull(clock, sequence)
    }

    pub(crate) fn cleanup(&mut self) -> CleanupResult {
        if let Some(mut source) = self.fallback.take() {
            return source.cleanup();
        }
        if let Some(token) = self.token.take() {
            // SAFETY: exactly one close, on the opening thread, before releasing the logger.
            if unsafe { (self.api.close)(token.get()) } != 0 {
                return Err(CleanupFailure::new(
                    "The updated Windows capture provider did not confirm cleanup",
                ));
            }
        }
        Ok(())
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.cleanup();
    }
}
