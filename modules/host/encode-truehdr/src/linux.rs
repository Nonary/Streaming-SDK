//! CUDA-resident NVIDIA TrueHDR effects for Linux encoder providers.
#![allow(unsafe_code)]

mod peak;
mod runtime;

use libloading::Library;
use runtime::{Image, Runtime};
use std::ffi::{c_int, c_void};
use std::path::{Path, PathBuf};
use std::ptr;
use vibeshine_sdk::{encoder::RtxHdrSettings, lifecycle::CleanupFailure, logging::Logger};

type Handle = *mut c_void;
type Synchronize = unsafe extern "C" fn(Handle) -> c_int;
type ContextSynchronize = unsafe extern "C" fn() -> c_int;

fn check(status: c_int, reason: &'static str) -> Result<(), &'static str> {
    if status == 0 { Ok(()) } else { Err(reason) }
}

pub fn runtime_root() -> PathBuf {
    const DIGEST: &str = "0252866a7b798a6f92c8543443d88f716e8c5bbc6a7ddd77a2754728dada9fa8";
    if let Some(root) = std::env::var_os("VIBESHINE_TRUEHDR_RUNTIME") {
        return root.into();
    }
    let config = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|root| PathBuf::from(root).join(".config")));
    if let Some(root) = config.map(|root| root.join("vibeshine/truehdr-runtime").join(DIGEST))
        && root.is_dir()
    {
        return root;
    }
    PathBuf::from("/usr/lib/vibeshine/truehdr")
}

struct Effect {
    runtime: &'static Runtime,
    synchronize: unsafe extern "C" fn(Handle) -> i32,
    handle: Handle,
    stream: Handle,
    images: Box<[Image; 2]>,
    applied: Option<RtxHdrSettings>,
    logger: Logger,
    settled: bool,
}

/// Whether failed effect initialization safely retired all queued CUDA work.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OpenFailure {
    Retired(&'static str),
    Unsettled(&'static str),
}

impl OpenFailure {
    pub fn reason(self) -> &'static str {
        match self {
            Self::Retired(reason) | Self::Unsettled(reason) => reason,
        }
    }
}

impl Effect {
    fn new(
        synchronize: Synchronize,
        context_synchronize: ContextSynchronize,
        runtime: &'static Runtime,
        width: u32,
        height: u32,
        settings: RtxHdrSettings,
        logger: Logger,
    ) -> Result<Self, OpenFailure> {
        if !(16..=8192).contains(&width) || !(16..=8192).contains(&height) {
            return Err(OpenFailure::Retired(
                "The NVIDIA TrueHDR runtime cannot encode this frame geometry",
            ));
        }
        let mut effect = Self {
            runtime,
            synchronize,
            handle: ptr::null_mut(),
            stream: ptr::null_mut(),
            images: Box::default(),
            applied: None,
            logger,
            settled: false,
        };
        let setup = (|| {
            // SAFETY: the caller holds the exact CUDA primary context current.
            unsafe {
                check(
                    (runtime.create_stream)(&mut effect.stream),
                    "The NVIDIA TrueHDR runtime could not create a CUDA stream",
                )?;
                check(
                    (runtime.create)(c"TrueHDR".as_ptr(), &mut effect.handle),
                    "The NVIDIA runtime did not create a TrueHDR effect",
                )?;
                check(
                    (runtime.set_stream)(effect.handle, c"CudaStream".as_ptr(), effect.stream),
                    "The NVIDIA TrueHDR effect did not accept the CUDA stream",
                )?;
                runtime.allocate(&mut effect.images[0], width, height, false)?;
                runtime.allocate(&mut effect.images[1], width, height, true)?;
                check(
                    (runtime.set_image)(
                        effect.handle,
                        c"SrcImage0".as_ptr(),
                        &mut effect.images[0],
                    ),
                    "The NVIDIA TrueHDR effect did not accept the SDR GPU image",
                )?;
                check(
                    (runtime.set_image)(
                        effect.handle,
                        c"DstImage0".as_ptr(),
                        &mut effect.images[1],
                    ),
                    "The NVIDIA TrueHDR effect did not accept the PQ GPU image",
                )?;
            }
            effect.configure(settings)?;
            // SAFETY: the effect and its pinned input/output image descriptors are live.
            unsafe {
                check(
                    (runtime.set_u32)(effect.handle, c"DebandingOff".as_ptr(), 0),
                    "The NVIDIA TrueHDR effect did not accept debanding",
                )?;
                check(
                    (runtime.load)(effect.handle),
                    "The NVIDIA TrueHDR effect could not initialize on the selected GPU",
                )?;
            }
            Ok::<(), &'static str>(())
        })();
        if let Err(reason) = setup {
            let stream_retired = effect.settle();
            let context_retired = !stream_retired && unsafe { context_synchronize() } == 0;
            match startup_failure(reason, stream_retired, context_retired, &effect.logger) {
                failure @ OpenFailure::Retired(_) => {
                    effect.settled = true;
                    drop(effect);
                    return Err(failure);
                }
                failure @ OpenFailure::Unsettled(_) => {
                    // Keep the stream, effect handles and image descriptors
                    // alive; the caller also retains the owning CUDA context.
                    std::mem::forget(effect);
                    return Err(failure);
                }
            }
        }
        Ok(effect)
    }

    fn configure(&mut self, requested: RtxHdrSettings) -> Result<(), &'static str> {
        if self.applied == Some(requested) {
            return Ok(());
        }
        let values = peak::native_settings(requested);
        for (name, value) in [
            (c"Contrast", values.contrast + 100),
            (c"Saturation", values.saturation + 100),
            (c"MiddleGray", values.middle_gray),
            (c"Luminance", values.peak_brightness),
        ] {
            // SAFETY: validated session settings and an idle effect stream.
            check(
                unsafe { (self.runtime.set_u32)(self.handle, name.as_ptr(), value as u32) },
                "The NVIDIA TrueHDR effect did not accept the requested tuning",
            )?;
        }
        self.applied = Some(requested);
        Ok(())
    }

    fn settle(&self) -> bool {
        self.stream.is_null() || unsafe { (self.synchronize)(self.stream) } == 0
    }
}

fn startup_failure(
    reason: &'static str,
    stream_retired: bool,
    context_retired: bool,
    logger: &Logger,
) -> OpenFailure {
    if stream_retired || context_retired {
        return OpenFailure::Retired(reason);
    }
    CleanupFailure::new("CUDA could not confirm retirement of the failed RTX HDR setup").warn(
        logger,
        "NVIDIA TrueHDR startup cleanup could not retire its CUDA resources",
        "The effect, image allocations and owning context remain retained because CUDA retirement is unconfirmed.",
    );
    OpenFailure::Unsettled(reason)
}

impl Drop for Effect {
    fn drop(&mut self) {
        if !self.settled && !self.settle() {
            // Active runtime operations may still hold references into both
            // descriptor allocations. Keep them alongside the driver resources.
            std::mem::forget(std::mem::take(&mut self.images));
            cleanup_warn(
                &self.logger,
                "The NVIDIA TrueHDR CUDA stream did not retire",
            );
            return;
        }
        // SAFETY: caller holds the owning CUDA context current and completed
        // all submitted work before freeing the effect, images, and stream.
        unsafe {
            if !self.handle.is_null() {
                (self.runtime.destroy)(self.handle);
            }
            for image in self.images.iter_mut() {
                if !image.pixels.is_null() {
                    (self.runtime.dealloc)(image);
                }
            }
            if !self.stream.is_null() && (self.runtime.destroy_stream)(self.stream) != 0 {
                cleanup_warn(
                    &self.logger,
                    "The NVIDIA TrueHDR CUDA stream could not be destroyed",
                );
            }
        }
    }
}

/// A GPU image owned by a live effect. Its contents are valid until the next
/// process operation or retirement. Pixel layout is RGBA8 for input and
/// packed RGB10A2 with PQ transfer for output.
#[derive(Clone, Copy)]
pub struct GpuBuffer {
    pub pointer: u64,
    pub pitch: usize,
}

/// Indicates whether the submitted CUDA stream finished accessing the images.
/// When retirement is unconfirmed, retain every resource submitted to CUDA.
#[derive(Debug)]
pub struct ProcessingFailure {
    pub cause: &'static str,
    pub retired: bool,
}

pub struct GpuProcessor {
    effect: Option<Effect>,
    peak: Option<peak::Peak>,
    peak_settings: Option<RtxHdrSettings>,
    dimensions: (u32, u32),
    logger: Logger,
    cuda: Library,
}

impl GpuProcessor {
    /// Acquire the effect, its stream and both GPU allocations on the
    /// current device. The directory must come from trusted host startup.
    ///
    /// # Safety
    ///
    /// An owning CUDA context must be current and remain alive through the
    /// explicit call to retire. Keep all calls on its owner thread.
    pub unsafe fn open_in_current_context(
        path: &Path,
        dimensions: (u32, u32),
        settings: RtxHdrSettings,
        logger: &Logger,
    ) -> Result<Self, OpenFailure> {
        settings
            .validate()
            .map_err(|_| OpenFailure::Retired("RTX HDR tuning is invalid"))?;
        let runtime = Runtime::get(path).map_err(OpenFailure::Retired)?;
        // SAFETY: use the same installed driver that owns the current CUDA context.
        let cuda = unsafe { Library::new("libcuda.so.1") }
            .map_err(|_| OpenFailure::Retired("The NVIDIA CUDA driver could not be loaded"))?;
        let synchronize =
            *unsafe { cuda.get::<Synchronize>(b"cuStreamSynchronize\0") }.map_err(|_| {
                OpenFailure::Retired("CUDA could not resolve the RTX HDR completion operation")
            })?;
        let context_synchronize = *unsafe { cuda.get::<ContextSynchronize>(b"cuCtxSynchronize\0") }
            .map_err(|_| {
                OpenFailure::Retired(
                    "CUDA could not resolve the RTX HDR context completion operation",
                )
            })?;
        let effect = Effect::new(
            synchronize,
            context_synchronize,
            runtime,
            dimensions.0,
            dimensions.1,
            settings,
            logger.clone(),
        )?;
        Ok(Self {
            effect: Some(effect),
            peak: None,
            peak_settings: None,
            dimensions,
            logger: logger.clone(),
            cuda,
        })
    }

    /// Process one complete image and return a settled CUDA output.
    ///
    /// # Safety
    ///
    /// Use the CUDA context that opened the effect. The callback must submit
    /// valid reads and writes on the supplied effect stream. It must preserve
    /// the source until the returned retirement result is known.
    pub unsafe fn process(
        &mut self,
        settings: RtxHdrSettings,
        produce: impl FnOnce(GpuBuffer, *mut c_void) -> Result<(), &'static str>,
    ) -> Result<GpuBuffer, ProcessingFailure> {
        unsafe { self.process_with_output(settings, produce, |_, _| Ok(())) }
    }

    /// Process one image and enqueue additional GPU work reading the output
    /// before the effect stream is settled. This allows an interoperable
    /// target copy without another host wait.
    ///
    /// # Safety
    ///
    /// Follow the same CUDA context and resource lifetime contract as
    /// process. The consumer must retain its destinations through retirement.
    pub unsafe fn process_with_output(
        &mut self,
        settings: RtxHdrSettings,
        produce: impl FnOnce(GpuBuffer, *mut c_void) -> Result<(), &'static str>,
        consume: impl FnOnce(GpuBuffer, *mut c_void) -> Result<(), &'static str>,
    ) -> Result<GpuBuffer, ProcessingFailure> {
        self.submit(settings, produce, consume, false)
    }

    /// Queue CUDA work for a downstream GPU timeline wait.
    ///
    /// # Safety
    ///
    /// Use the context that opened the effect. The consumer must signal a
    /// completion edge after its copies, and the caller must wait for that
    /// edge before processing another frame or releasing any source or target.
    pub unsafe fn enqueue_with_release(
        &mut self,
        settings: RtxHdrSettings,
        produce: impl FnOnce(GpuBuffer, *mut c_void) -> Result<(), &'static str>,
        consume: impl FnOnce(GpuBuffer, *mut c_void) -> Result<(), &'static str>,
    ) -> Result<(), ProcessingFailure> {
        self.submit(settings, produce, consume, true).map(|_| ())
    }

    fn submit(
        &mut self,
        settings: RtxHdrSettings,
        produce: impl FnOnce(GpuBuffer, *mut c_void) -> Result<(), &'static str>,
        consume: impl FnOnce(GpuBuffer, *mut c_void) -> Result<(), &'static str>,
        deferred: bool,
    ) -> Result<GpuBuffer, ProcessingFailure> {
        let effect = self.effect.as_mut().expect("live TrueHDR effect");
        let stream = effect.stream;
        let image = |image: &Image| GpuBuffer {
            pointer: image.pixels as u64,
            pitch: image.pitch as usize,
        };
        let input = image(&effect.images[0]);
        let output = image(&effect.images[1]);
        let result = (|| {
            settings
                .validate()
                .map_err(|_| "RTX HDR tuning is invalid")?;
            effect.configure(settings)?;
            if settings.peak_brightness > 1000 {
                if self.peak.is_none() {
                    self.peak = Some(unsafe { peak::Peak::open(&self.cuda, &self.logger) }?);
                }
                if self.peak_settings != Some(settings) {
                    let peak = self.peak.as_mut().expect("opened peak correction");
                    unsafe { peak.upload(settings, stream) }?;
                    self.peak_settings = Some(settings);
                }
            }
            produce(input, stream)?;
            check(
                unsafe { (effect.runtime.run)(effect.handle, 1) },
                "The NVIDIA TrueHDR GPU effect failed to run",
            )?;
            if settings.peak_brightness > 1000 {
                let peak = self.peak.as_ref().expect("configured peak correction");
                unsafe {
                    peak.apply(
                        output.pointer,
                        output.pitch as u32,
                        self.dimensions.0,
                        self.dimensions.1,
                        stream,
                    )
                }?;
            }
            consume(output, stream)?;
            Ok(output)
        })();
        if deferred && result.is_ok() {
            return result.map_err(|cause| ProcessingFailure {
                cause,
                retired: false,
            });
        }
        // The first copy can have been accepted even if a later operation failed.
        let retired = effect.settle();
        match (result, retired) {
            (Ok(output), true) => Ok(output),
            (Err(cause), true) => Err(ProcessingFailure { cause, retired }),
            (_, false) => Err(ProcessingFailure {
                cause: "CUDA could not prove retirement of the shared RTX HDR buffers",
                retired,
            }),
        }
    }

    /// Confirm completion of the owned CUDA effect stream.
    ///
    /// # Safety
    ///
    /// The original CUDA context must be current.
    pub unsafe fn is_idle(&self) -> bool {
        self.effect.as_ref().is_some_and(Effect::settle)
    }

    /// Settle the stream before releasing the native effect and scratch images.
    ///
    /// # Safety
    ///
    /// The same CUDA context must be current. No external GPU work may retain
    /// the returned output pointer beyond retirement.
    pub unsafe fn retire(mut self) -> Result<(), &'static str> {
        if !self.effect.as_ref().is_some_and(Effect::settle) {
            return Err("The NVIDIA RTX HDR resources could not be verified idle");
        }
        let result = self
            .peak
            .take()
            .map(|peak| unsafe { peak.retire() })
            .transpose();
        drop(self.effect.take());
        result.map(|_| ())
    }
}

impl Drop for GpuProcessor {
    fn drop(&mut self) {
        // Dropping without an explicit retirement occurs on an unresolved
        // GPU/context failure. Driver deallocation would race that work.
        if let Some(effect) = self.effect.take() {
            std::mem::forget(effect);
            // Peak stores raw CUDA allocations and frees them only via retire.
            cleanup_warn(
                &self.logger,
                "The NVIDIA RTX HDR resources could not be verified idle",
            );
        }
    }
}

fn cleanup_warn(logger: &Logger, reason: &str) {
    CleanupFailure::new(reason).warn(
        logger,
        "Could not release the NVIDIA TrueHDR effect",
        "The host continues teardown. Any unretired CUDA work retains its own allocations.",
    );
}

#[cfg(test)]
mod startup_cleanup_tests {
    use super::*;
    use std::sync::mpsc;
    use vibeshine_sdk::logging::{Diagnostic, FailureAction};

    #[test]
    fn unsettled_startup_records_reason_action_outcome_and_setup_cause() {
        let (sender, receiver) = mpsc::channel();
        let logger = Logger::with_diagnostics(move |event| {
            sender.send(event.clone()).unwrap();
            Ok(())
        });

        let failure = startup_failure("the effect could not load", false, false, &logger);
        assert_eq!(failure, OpenFailure::Unsettled("the effect could not load"));
        let Diagnostic::Warning(warning) = receiver.recv().unwrap() else {
            panic!("unsettled startup must record a structured cleanup warning");
        };
        assert_eq!(warning.operation, "provider.cleanup");
        assert_eq!(warning.action, FailureAction::Degrade);
        assert_eq!(
            warning.reason,
            "CUDA could not confirm retirement of the failed RTX HDR setup"
        );
        assert_eq!(
            warning.outcome,
            "The effect, image allocations and owning context remain retained because CUDA retirement is unconfirmed."
        );
    }

    #[test]
    fn successful_context_retirement_preserves_setup_cause_without_cleanup_warning() {
        let (sender, receiver) = mpsc::channel();
        let logger = Logger::with_diagnostics(move |event| {
            sender.send(event.clone()).unwrap();
            Ok(())
        });

        assert_eq!(
            startup_failure("the effect could not load", false, true, &logger),
            OpenFailure::Retired("the effect could not load")
        );
        assert!(receiver.try_recv().is_err());
    }
}
