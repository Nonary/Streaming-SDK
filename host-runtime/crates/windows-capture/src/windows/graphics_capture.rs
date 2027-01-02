//! Windows Graphics Capture monitor frames backed by owned D3D11 snapshots.

use super::{
    CaptureError, CaptureFormat, CaptureOutput, CaptureResult, Picture, PresentationClock,
    SDR_COLOR,
    desktop_duplication::{
        Destination, HdrMonitor, IdleDesktop, copy_finished, create_copy_query, locate, luid_string,
    },
    gdi::{self, Monitor},
};
use std::{
    marker::PhantomData,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use streaming_host_sdk::{
    encoder::{FrameKind, NativeFormat, PixelFormat},
    lifecycle::CleanupResult,
    logging::{FailureAction, Logger, Warning},
};
use windows::{
    Foundation::TypedEventHandler,
    Graphics::{
        Capture::{
            Direct3D11CaptureFrame, Direct3D11CaptureFramePool, GraphicsCaptureItem,
            GraphicsCaptureSession, IDirect3D11CaptureFramePoolStatics2,
            IGraphicsCaptureSessionStatics,
        },
        DirectX::{Direct3D11::IDirect3DDevice, DirectXPixelFormat},
        SizeInt32,
    },
    Win32::{
        Foundation::HMODULE,
        Graphics::{
            Direct3D::D3D_DRIVER_TYPE_UNKNOWN,
            Direct3D11::{
                D3D11_BIND_SHADER_RESOURCE, D3D11_CPU_ACCESS_READ,
                D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_RESOURCE_MISC_SHARED,
                D3D11_RESOURCE_MISC_SHARED_NTHANDLE, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC,
                D3D11_USAGE_DEFAULT, D3D11_USAGE_STAGING, D3D11CreateDevice, ID3D11Device,
                ID3D11DeviceContext, ID3D11Multithread, ID3D11Query, ID3D11Texture2D,
            },
            Dxgi::{
                Common::{
                    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R16G16B16A16_FLOAT, DXGI_SAMPLE_DESC,
                },
                IDXGIAdapter1, IDXGIDevice,
            },
        },
        System::WinRT::{
            Direct3D11::{CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess},
            Graphics::Capture::IGraphicsCaptureItemInterop,
            RO_INIT_MULTITHREADED, RoInitialize, RoUninitialize,
        },
    },
    core::{IInspectable, Interface},
};

const COPY_GRACE: Duration = Duration::from_millis(120);
const COPY_REQUEST_WAIT: Duration = Duration::from_millis(2);
const COPY_POLL_INTERVAL: Duration = Duration::from_micros(200);
const FRAME_POOL_BUFFERS: i32 = 2;

pub(super) struct GraphicsCapture {
    session: Option<Session>,
}

impl GraphicsCapture {
    pub(super) fn open(
        monitor: &Monitor,
        pinned: Option<&CaptureOutput>,
        native: bool,
        hdr: bool,
        logger: Logger,
    ) -> CaptureResult<(Self, CaptureFormat)> {
        let (session, format) = Session::open(monitor, pinned, native, hdr, logger)?;
        Ok((
            Self {
                session: Some(session),
            },
            format,
        ))
    }

    pub(super) fn capture(
        &mut self,
        clock: &PresentationClock,
        sequence: u64,
    ) -> CaptureResult<Option<Picture>> {
        self.session
            .as_mut()
            .ok_or(CaptureError::new(
                "The Windows Graphics Capture provider has retired",
            ))?
            .capture(clock, sequence)
    }

    pub(super) fn cleanup(&mut self) -> CleanupResult {
        // WinRT Close runs on the resource-owning layer thread. The layer bounds
        // the caller's wait and permits replacement if Windows stalls in Close.
        drop(self.session.take());
        Ok(())
    }
}

struct Session {
    capture: WinrtCapture,
    pending: Option<Copy>,
    idle: IdleDesktop,
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    query: ID3D11Query,
    layout: D3D11_TEXTURE2D_DESC,
    size: SizeInt32,
    pixel: PixelFormat,
    native: bool,
    hdr: Option<HdrMonitor>,
    // All apartment-affine resources must be released before this guard.
    _apartment: Apartment,
}

struct Copy {
    source: FrameLease,
    // Keep the WinRT-selected texture through GPU completion.
    _texture: ID3D11Texture2D,
    target: Destination,
    timestamp_ns: u64,
    degraded: Option<(&'static str, &'static str)>,
    deadline: Instant,
}

impl Session {
    fn open(
        monitor: &Monitor,
        pinned: Option<&CaptureOutput>,
        native: bool,
        hdr: bool,
        logger: Logger,
    ) -> CaptureResult<(Self, CaptureFormat)> {
        let apartment = Apartment::initialize()?;
        // The generated static methods cache agile factories process-wide.
        // A retiring capture worker can tear down the last WinRT apartment
        // before the next session. Keep both factories local to their calls.
        let statics = checked(
            "Windows could not open the Graphics Capture session factory",
            windows::core::factory::<GraphicsCaptureSession, IGraphicsCaptureSessionStatics>(),
        )?;
        let mut supported = false;
        // SAFETY: the typed factory and output live through this synchronous call.
        checked("Windows could not query Graphics Capture support", unsafe {
            (statics.vtable().IsSupported)(statics.as_raw(), &mut supported).ok()
        })?;
        if !supported {
            return Err(CaptureError::new(
                "Windows Graphics Capture is not supported in this session",
            ));
        }

        let (adapter, output) = locate(&monitor.name)?;
        let adapter_id = luid_string(&adapter)?;
        if pinned
            .and_then(|output| output.adapter.as_deref())
            .is_some_and(|expected| expected != adapter_id)
        {
            return Err(CaptureError::new(
                "The pinned monitor now belongs to a different DXGI adapter",
            ));
        }
        let selected = monitor.output();
        if pinned.is_some_and(|expected| {
            (expected.width, expected.height) != (selected.width, selected.height)
        }) {
            return Err(CaptureError::new(
                "The pinned monitor mode changed before Windows Graphics Capture started",
            ));
        }
        // SAFETY: this DXGI output was located by the exact GDI device name.
        let description = checked("DXGI could not read the Graphics Capture monitor", unsafe {
            output.GetDesc()
        })?;
        if description.Monitor.is_invalid() || description.DesktopCoordinates != monitor.rect {
            return Err(CaptureError::new(
                "The DXGI and GDI monitor coordinates disagree before Windows Graphics Capture",
            ));
        }

        let interop = checked(
            "Windows could not activate GraphicsCaptureItem interop",
            windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>(),
        )?;
        // SAFETY: the DXGI inventory just verified the selected live monitor handle.
        let item: GraphicsCaptureItem = checked(
            "Windows could not create a Graphics Capture item for the selected monitor",
            unsafe { interop.CreateForMonitor(description.Monitor) },
        )?;
        let size = checked(
            "Windows could not read the Graphics Capture item size",
            item.Size(),
        )?;
        if size.Width <= 0
            || size.Height <= 0
            || (size.Width as u32, size.Height as u32) != (selected.width, selected.height)
        {
            return Err(CaptureError::new(
                "The Graphics Capture item size differs from the selected physical monitor",
            ));
        }
        gdi::verify_devices(
            &monitor.name,
            pinned.map_or(&selected.devices, |output| &output.devices),
        )?;

        let (pixel, winrt_pixel, dxgi_pixel) = if hdr {
            (
                PixelFormat::Rgba16Float,
                DirectXPixelFormat::R16G16B16A16Float,
                DXGI_FORMAT_R16G16B16A16_FLOAT,
            )
        } else {
            (
                PixelFormat::Bgra8,
                DirectXPixelFormat::B8G8R8A8UIntNormalized,
                DXGI_FORMAT_B8G8R8A8_UNORM,
            )
        };
        let hdr = hdr
            .then(|| HdrMonitor::new(&monitor.name, &adapter_id, &output))
            .transpose()?;

        let (device, context, graphics_device) = capture_device(&adapter)?;
        let layout = D3D11_TEXTURE2D_DESC {
            Width: selected.width,
            Height: selected.height,
            MipLevels: 1,
            ArraySize: 1,
            Format: dxgi_pixel,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: if native {
                D3D11_USAGE_DEFAULT
            } else {
                D3D11_USAGE_STAGING
            },
            BindFlags: if native {
                D3D11_BIND_SHADER_RESOURCE.0 as u32
            } else {
                0
            },
            CPUAccessFlags: if native {
                0
            } else {
                D3D11_CPU_ACCESS_READ.0 as u32
            },
            MiscFlags: if native {
                (D3D11_RESOURCE_MISC_SHARED | D3D11_RESOURCE_MISC_SHARED_NTHANDLE).0 as u32
            } else {
                0
            },
        };
        let query = create_copy_query(&device)?;
        // Verify snapshot allocation and handle export before advertising this route.
        drop(Destination::new(&device, &layout, native)?);
        let capture = WinrtCapture::start(item, &graphics_device, size, winrt_pixel, logger)?;
        // Release local WinRT references that would otherwise outlive the apartment on error.
        drop(graphics_device);
        drop(interop);

        let format = CaptureFormat {
            width: selected.width,
            height: selected.height,
            input: if native {
                FrameKind::Native(NativeFormat::D3d11Texture(pixel))
            } else {
                FrameKind::Cpu(pixel)
            },
            adapter: native.then_some(adapter_id),
        };
        Ok((
            Self {
                capture,
                pending: None,
                idle: IdleDesktop::default(),
                device,
                context,
                query,
                layout,
                size,
                pixel,
                native,
                hdr,
                _apartment: apartment,
            },
            format,
        ))
    }

    fn capture(
        &mut self,
        clock: &PresentationClock,
        sequence: u64,
    ) -> CaptureResult<Option<Picture>> {
        self.capture.check_open()?;
        if self.pending.is_none() {
            if let Some(hdr) = &mut self.hdr {
                hdr.current()?;
            }
            self.pending = self.acquire(clock)?;
        }
        let Some(copy) = &self.pending else {
            return self
                .idle
                .refresh(&self.device, &self.context, &self.layout, clock, sequence);
        };
        let deadline = copy.deadline.min(Instant::now() + COPY_REQUEST_WAIT);
        while !copy_finished(&self.context, &self.query)? {
            let now = Instant::now();
            if now >= copy.deadline {
                return Err(CaptureError::new(
                    "D3D11 did not complete the Graphics Capture snapshot before its deadline",
                ));
            }
            if now >= deadline {
                return Ok(None);
            }
            std::thread::sleep(COPY_POLL_INTERVAL.min(deadline - now));
        }
        let copy = self.pending.take().expect("copy completed");
        let color = match &mut self.hdr {
            Some(hdr) => hdr.current()?.color(),
            None => SDR_COLOR,
        };
        drop(copy.source);
        self.idle.remember(&copy.target, self.pixel, color);
        let frame = if self.native {
            copy.target.native_frame(
                &self.device,
                &self.layout,
                self.pixel,
                color,
                sequence,
                copy.timestamp_ns,
            )?
        } else {
            copy.target
                .cpu_frame(&self.context, &self.layout, sequence, copy.timestamp_ns)?
        };
        // A queued copy can complete after the selected monitor closes.
        self.capture.check_open()?;
        Ok(Some(Picture {
            replay: false,
            frame,
            degraded: copy
                .degraded
                .map(|(reason, effect)| (reason.into(), effect.into())),
        }))
    }

    fn acquire(&self, clock: &PresentationClock) -> CaptureResult<Option<Copy>> {
        let Some(source) = self.capture.latest_frame()? else {
            return Ok(None);
        };
        if checked(
            "Windows could not read the Graphics Capture frame extent",
            source.frame.ContentSize(),
        )? != self.size
        {
            return Err(CaptureError::new(
                "The selected Graphics Capture monitor size changed",
            ));
        }
        let surface = checked(
            "Windows could not obtain the Graphics Capture frame surface",
            source.frame.Surface(),
        )?;
        let access: IDirect3DDxgiInterfaceAccess = checked(
            "The Graphics Capture surface does not expose DXGI interop",
            surface.cast(),
        )?;
        // SAFETY: official WinRT interop returns an owned D3D11 texture from this live frame.
        let texture: ID3D11Texture2D = checked(
            "Windows could not obtain the Graphics Capture texture",
            unsafe { access.GetInterface() },
        )?;
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: the WinRT frame lease keeps the texture alive and GetDesc initializes desc.
        unsafe { texture.GetDesc(&mut desc) };
        if desc.Width != self.layout.Width
            || desc.Height != self.layout.Height
            || desc.Format != self.layout.Format
            || desc.SampleDesc != self.layout.SampleDesc
            || desc.MipLevels != 1
            || desc.ArraySize != 1
        {
            return Err(CaptureError::new(
                "Windows Graphics Capture produced a texture inconsistent with the selected layout",
            ));
        }
        let source_time = source
            .frame
            .SystemRelativeTime()
            .ok()
            .map(|time| time.Duration);
        let (timestamp_ns, degraded) = capture_time(source_time, clock.now()?);
        let target = Destination::new(&self.device, &self.layout, self.native)?;

        // SAFETY: both textures have the verified layout and belong to this D3D11 device.
        // The frame pool lease and both textures stay owned until the event query completes.
        unsafe {
            self.context.CopyResource(target.texture(), &texture);
            self.context.End(&self.query);
            self.context.Flush();
        }
        Ok(Some(Copy {
            source,
            _texture: texture,
            target,
            timestamp_ns,
            degraded,
            deadline: Instant::now() + COPY_GRACE,
        }))
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        // Stop the WinRT session and retire the pool before returning an
        // outstanding frame to it. The pool cannot reuse it after this point.
        // D3D11 holds its own command references until an already submitted
        // copy completes. No pending (unverified) snapshot is delivered.
        self.capture.retire();
    }
}

struct WinrtCapture {
    item: GraphicsCaptureItem,
    pool: Direct3D11CaptureFramePool,
    session: Option<GraphicsCaptureSession>,
    closed: Arc<AtomicBool>,
    closed_token: Option<i64>,
    logger: Logger,
    retired: bool,
}

impl WinrtCapture {
    fn start(
        item: GraphicsCaptureItem,
        device: &IDirect3DDevice,
        size: SizeInt32,
        pixel: DirectXPixelFormat,
        logger: Logger,
    ) -> CaptureResult<Self> {
        let statics = checked(
            "Windows could not open the Graphics Capture frame pool factory",
            windows::core::factory::<Direct3D11CaptureFramePool, IDirect3D11CaptureFramePoolStatics2>(
            ),
        )?;
        let mut raw = std::ptr::null_mut();
        // SAFETY: the device and factory remain live. On success the ABI
        // returns one owned frame pool reference, consumed exactly once.
        let pool = checked(
            "Windows could not create the Graphics Capture frame pool",
            unsafe {
                (statics.vtable().CreateFreeThreaded)(
                    statics.as_raw(),
                    device.as_raw(),
                    pixel,
                    FRAME_POOL_BUFFERS,
                    size,
                    &mut raw,
                )
                .and_then(|| windows::core::Type::from_abi(raw))
            },
        )?;
        let mut result = Self {
            item,
            pool,
            session: None,
            closed: Arc::new(AtomicBool::new(false)),
            closed_token: None,
            logger,
            retired: false,
        };
        let closed = Arc::clone(&result.closed);
        result.closed_token = Some(checked(
            "Windows could not watch the Graphics Capture item for closure",
            result.item.Closed(
                &TypedEventHandler::<GraphicsCaptureItem, IInspectable>::new(move |_, _| {
                    closed.store(true, Ordering::Release);
                    Ok(())
                }),
            ),
        )?);
        let session = checked(
            "Windows could not create the Graphics Capture session",
            result.pool.CreateCaptureSession(&result.item),
        )?;
        // Suppress the Windows 11 capture border where supported (best-effort on older builds).
        let _ = session.SetIsBorderRequired(false);
        result.session = Some(session);
        checked(
            "Windows could not start the Graphics Capture session",
            result.session.as_ref().expect("new session").StartCapture(),
        )?;
        result.check_open()?;
        Ok(result)
    }

    fn check_open(&self) -> CaptureResult<()> {
        if self.closed.load(Ordering::Acquire) {
            return Err(CaptureError::new(
                "The selected Windows Graphics Capture monitor closed",
            ));
        }
        Ok(())
    }

    fn next_frame(&self) -> CaptureResult<Option<FrameLease>> {
        let mut frame = std::ptr::null_mut();
        // SAFETY: use the generated WinRT vtable with a valid output pointer.
        // An empty pool succeeds with null. A non-null result transfers a reference.
        checked(
            "Windows could not poll the Graphics Capture frame pool",
            unsafe {
                (Interface::vtable(&self.pool).TryGetNextFrame)(
                    Interface::as_raw(&self.pool),
                    &mut frame,
                )
                .ok()
            },
        )?;
        if frame.is_null() {
            return Ok(None);
        }
        Ok(Some(FrameLease {
            frame: unsafe { Direct3D11CaptureFrame::from_raw(frame) },
            logger: self.logger.clone(),
        }))
    }

    fn latest_frame(&self) -> CaptureResult<Option<FrameLease>> {
        let Some(mut latest) = self.next_frame()? else {
            return Ok(None);
        };
        // Drain only a poolful so a busy producer cannot hold a capture request open.
        for _ in 1..FRAME_POOL_BUFFERS {
            let Some(next) = self.next_frame()? else {
                break;
            };
            latest = next;
        }
        Ok(Some(latest))
    }

    fn retire(&mut self) {
        if std::mem::replace(&mut self.retired, true) {
            return;
        }
        if let Some(session) = self.session.take() {
            cleanup_step(
                &self.logger,
                "Windows could not close the Graphics Capture session",
                session.Close(),
            );
        }
        if let Some(token) = self.closed_token.take() {
            cleanup_step(
                &self.logger,
                "Windows could not remove the Graphics Capture monitor closure handler",
                self.item.RemoveClosed(token),
            );
        }
        cleanup_step(
            &self.logger,
            "Windows could not close the Graphics Capture frame pool",
            self.pool.Close(),
        );
    }
}

impl Drop for WinrtCapture {
    fn drop(&mut self) {
        self.retire();
    }
}

struct FrameLease {
    frame: Direct3D11CaptureFrame,
    logger: Logger,
}

impl Drop for FrameLease {
    fn drop(&mut self) {
        cleanup_step(
            &self.logger,
            "Windows could not close a Graphics Capture frame lease",
            self.frame.Close(),
        );
    }
}

fn capture_device(
    adapter: &IDXGIAdapter1,
) -> CaptureResult<(ID3D11Device, ID3D11DeviceContext, IDirect3DDevice)> {
    let (mut device, mut context) = (None, None);
    // SAFETY: this adapter is owned and the COM output arguments are live.
    checked(
        "Could not create D3D11 on the selected Graphics Capture adapter",
        unsafe {
            D3D11CreateDevice(
                adapter,
                D3D_DRIVER_TYPE_UNKNOWN,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
        },
    )?;
    let device = device.ok_or(CaptureError::new(
        "D3D11 did not return a Graphics Capture device",
    ))?;
    let context: ID3D11DeviceContext = context.ok_or(CaptureError::new(
        "D3D11 did not return a Graphics Capture context",
    ))?;
    let multithread: ID3D11Multithread = checked(
        "D3D11 could not protect the free-threaded Graphics Capture context",
        context.cast(),
    )?;
    // SAFETY: D3D11 must serialize this immediate context with the WinRT frame pool thread.
    unsafe {
        let _ = multithread.SetMultithreadProtected(true);
        if !multithread.GetMultithreadProtected().as_bool() {
            return Err(CaptureError::new(
                "D3D11 did not enable protection for the free-threaded Graphics Capture context",
            ));
        }
    }
    let dxgi: IDXGIDevice = checked(
        "D3D11 did not expose the Graphics Capture DXGI device",
        device.cast(),
    )?;
    // SAFETY: the adapter's live D3D11 device implements the required IDXGIDevice.
    let wrapped = checked(
        "Windows could not wrap the D3D11 device for Graphics Capture",
        unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi) },
    )?;
    let graphics_device = checked(
        "The wrapped Graphics Capture device did not expose IDirect3DDevice",
        wrapped.cast(),
    )?;
    Ok((device, context, graphics_device))
}

fn checked<T>(reason: &'static str, result: windows::core::Result<T>) -> CaptureResult<T> {
    result.map_err(|error| CaptureError::windows(reason, error))
}

fn cleanup_step(logger: &Logger, reason: &'static str, result: windows::core::Result<()>) {
    if let Err(error) = checked(reason, result) {
        let _ = logger.record_warning(
            Warning::new(
                "Windows Graphics Capture cleanup did not complete a release",
                &error.to_string(),
                "The original capture result is preserved and retirement continues.",
            )
            .for_operation("capture.cleanup", FailureAction::Degrade),
        );
    }
}

fn capture_time(
    source: Option<i64>,
    observed_ns: u64,
) -> (u64, Option<(&'static str, &'static str)>) {
    // SystemRelativeTime is the presentation QPC time already expressed in
    // 100-ns units. PresentationClock uses the same QPC epoch.
    match source
        .and_then(|time| u64::try_from(time).ok())
        .and_then(|time| time.checked_mul(100))
        .filter(|&time| time != 0 && time <= observed_ns)
    {
        Some(time) => (time, None),
        None => (
            observed_ns,
            Some((
                "Windows Graphics Capture supplied no valid compositor QPC timestamp",
                "The frame uses the host's monotonic capture observation instead.",
            )),
        ),
    }
}

struct Apartment(PhantomData<Rc<()>>);

impl Apartment {
    fn initialize() -> CaptureResult<Self> {
        // SAFETY: initialization and its balancing release occur on the capture layer thread.
        checked(
            "Windows could not initialize the Graphics Capture WinRT apartment",
            unsafe { RoInitialize(RO_INIT_MULTITHREADED) },
        )?;
        Ok(Self(PhantomData))
    }
}

impl Drop for Apartment {
    fn drop(&mut self) {
        // SAFETY: balanced with this guard's successful initialization on the same thread.
        unsafe { RoUninitialize() };
    }
}

#[cfg(test)]
mod tests {
    use super::super::{CaptureRoute, WindowsCapture, monotonic_us};
    use super::*;
    use streaming_host_sdk::{
        encoder::EncoderFrame,
        logging::Diagnostic,
        outcome::Decision,
        stream::{ProviderResult, VideoProvider},
    };
    use streaming_host_services::stream_layers::{CaptureLayer, LayerError, VideoLayer};

    #[test]
    fn wgc_timestamps_preserve_qpc_epoch_and_explain_fallback() {
        assert_eq!(
            capture_time(Some(10_000_001), 1_000_010_000),
            (1_000_000_100, None)
        );
        for missing in [None, Some(0), Some(-1), Some(i64::MAX), Some(10_000_101)] {
            let (timestamp, degradation) = capture_time(missing, 1_000_010_000);
            assert_eq!(timestamp, 1_000_010_000);
            assert!(degradation.is_some());
        }
    }

    struct VerifyFrame;

    impl VideoProvider<EncoderFrame> for VerifyFrame {
        type Output = (u32, u32);

        fn encode(
            &mut self,
            frame: EncoderFrame,
            decision: &mut Decision,
        ) -> ProviderResult<Option<Self::Output>> {
            let EncoderFrame::Cpu(frame) = frame else {
                panic!("the readback routes must supply CPU frames");
            };
            frame.validate()?;
            assert!(frame.timestamp_ns > 0);
            assert!(frame.timestamp_ns / 1_000 <= monotonic_us()?);
            Ok(decision.fulfill(Some((frame.width, frame.height))))
        }
    }

    #[test]
    #[ignore = "requires an interactive Windows desktop"]
    fn wgc_capture_layer_restarts_or_explains_fallback() {
        let (sender, diagnostics) = std::sync::mpsc::channel();
        let logger = Logger::with_diagnostics(move |diagnostic| {
            if let Diagnostic::Warning(warning) = diagnostic {
                let _ = sender.send(warning.clone());
            }
            Ok(())
        });
        let output = CaptureOutput::select(None, &logger).unwrap();
        let size = (output.width, output.height);
        let video = VideoLayer::start(|| Ok(VerifyFrame)).unwrap();
        let read = |route| {
            let output = output.clone();
            let source = CaptureLayer::start_with_context_mapped_bounded(
                logger.clone(),
                Some(Duration::from_secs(2)),
                move |ctx| WindowsCapture::open_pinned(route, &output, &ctx),
                &video,
                |frame| frame,
            )?;
            let deadline = Instant::now() + Duration::from_secs(2);
            loop {
                if let Some(size) = source
                    .request_frame()?
                    .wait_timeout(deadline.saturating_duration_since(Instant::now()))?
                {
                    return Ok(size);
                }
                assert!(Instant::now() < deadline, "capture did not supply a frame");
                std::thread::sleep(Duration::from_millis(8));
            }
        };
        match read(CaptureRoute::WindowsGraphicsCaptureCpu) {
            Ok(first) => {
                assert_eq!(first, size);
                assert_eq!(read(CaptureRoute::WindowsGraphicsCaptureCpu).unwrap(), size);
            }
            Err(error) if std::env::var_os("VIBESHINE_TEST_WGC_ALLOW_FALLBACK").is_some() => {
                let error: LayerError = error;
                eprintln!("WGC did not acquire a frame: {error}");
                assert!(diagnostics.try_iter().any(|warning| {
                    matches!(warning.operation.as_str(), "capture.open" | "capture.frame")
                        && warning.outcome.contains("another")
                }));
                assert_eq!(read(CaptureRoute::Gdi).unwrap(), size);
            }
            Err(error) => panic!("WGC did not acquire a frame: {error}"),
        }
    }
}
