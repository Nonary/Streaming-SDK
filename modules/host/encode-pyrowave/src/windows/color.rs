//! D3D11 color conversion and optional NVIDIA TrueHDR on the capture adapter.
#![allow(unsafe_code)]

use super::{
    D3dInput, PlaneEncoder, Result, capture,
    conversion::{
        self, Transfer, color_constants, dispatch_groups, luminance_constants, picture_constants,
    },
};
use crate::{
    color_policy::{self, RgbTransfer},
    native::Encoder,
};
use ::windows::{
    Win32::{
        Foundation::HANDLE,
        Graphics::{
            Direct3D11::{
                D3D11_BIND_CONSTANT_BUFFER, D3D11_BUFFER_DESC, D3D11_COMPARISON_NEVER,
                D3D11_FENCE_FLAG_SHARED, D3D11_FILTER_MIN_MAG_LINEAR_MIP_POINT, D3D11_SAMPLER_DESC,
                D3D11_SUBRESOURCE_DATA, D3D11_TEXTURE_ADDRESS_CLAMP, D3D11_TEXTURE2D_DESC,
                D3D11_USAGE_DEFAULT, ID3D11Buffer, ID3D11ComputeShader, ID3D11Device5, ID3D11Fence,
                ID3D11SamplerState, ID3D11ShaderResourceView, ID3D11Texture2D,
                ID3D11UnorderedAccessView,
            },
            Dxgi::Common::{DXGI_FORMAT_R8_UNORM, DXGI_FORMAT_R16_UNORM},
        },
    },
    core::PCWSTR,
};
use std::{
    num::NonZeroUsize,
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    time::{Duration, Instant},
};
use vibeshine_encode_truehdr::{Outcome, WindowsHdr, WindowsTuning};
use vibeshine_sdk::{
    encoder::{
        BitDepth, Chroma, EncoderConfig, EncoderError, EncoderErrorKind, NativeFormat, NativeFrame,
        NativeSync, RtxHdrSettings,
    },
    logging::{FailureAction, Logger},
};

const WAIT: Duration = Duration::from_millis(100);
const TRANSFERS: usize = 5;

pub(super) fn requested(config: &EncoderConfig) -> bool {
    color_policy::negotiated(config)
}

pub(super) fn required(config: &EncoderConfig) -> bool {
    requested(config) || color_policy::needs_plane_converter(config)
}

pub(super) fn verify_tuning(config: &EncoderConfig, logger: &Logger) -> Result<()> {
    RtxHdrSettings::from_tuning(&config.tuning)
        .map_err(|_| "The requested RTX HDR tuning has an invalid type or value")?;
    if color_policy::requested(config) && !requested(config) {
        warn(
            logger,
            "RTX HDR requires negotiated 10-bit BT.2020 PQ output",
            "PyroWave uses the negotiated output without RTX HDR.",
        );
    }
    Ok(())
}

fn warn(logger: &Logger, reason: &str, outcome: &str) {
    EncoderError::new(EncoderErrorKind::Unsupported, reason).warn_action(
        logger,
        "pyrowave.convert",
        FailureAction::Degrade,
        "PyroWave RTX HDR is unavailable",
        outcome,
    );
}

struct Plane {
    texture: ID3D11Texture2D,
    view: ID3D11UnorderedAccessView,
    handle: OwnedHandle,
}

impl Plane {
    fn new(device: &capture::Device, config: &EncoderConfig, luma: bool) -> Result<Self> {
        let divisor = if luma || config.chroma == Chroma::Yuv444 {
            1
        } else {
            2
        };
        let format = if config.bit_depth == BitDepth::Ten {
            DXGI_FORMAT_R16_UNORM
        } else {
            DXGI_FORMAT_R8_UNORM
        };
        let (texture, handle) = device.create_conversion_plane(
            config.width / divisor,
            config.height / divisor,
            format,
        )?;
        let mut view = None;
        // SAFETY: the texture has unordered access and a typed UNORM format.
        unsafe {
            device
                .device
                .CreateUnorderedAccessView(&texture, None, Some(&mut view))
        }
        .map_err(|_| "D3D11 could not create a conversion plane UAV")?;
        let view = view.ok_or("D3D11 did not return the conversion plane UAV")?;
        Ok(Self {
            texture,
            view,
            handle,
        })
    }
}

struct Completion {
    fence: ID3D11Fence,
    handle: OwnedHandle,
    value: u64,
}

impl Completion {
    fn new(device: &ID3D11Device5) -> Result<Self> {
        let mut fence: Option<ID3D11Fence> = None;
        // SAFETY: the output pointer is valid; D3D11 takes no borrowed inputs.
        unsafe { device.CreateFence(0, D3D11_FENCE_FLAG_SHARED, &mut fence) }
            .map_err(|_| "D3D11 could not create a shared color conversion fence")?;
        let fence = fence.ok_or("D3D11 did not return the color conversion fence")?;
        // SAFETY: D3D11 exports a new owned handle for this live fence.
        let handle = unsafe { fence.CreateSharedHandle(None, 0x1000_0000, PCWSTR::null()) }
            .map_err(|_| "D3D11 could not export the color conversion fence")?;
        Ok(Self {
            fence,
            handle: own_handle(handle)?,
            value: 0,
        })
    }

    fn next(&self) -> Result<u64> {
        self.value
            .checked_add(1)
            .ok_or("The D3D11 color conversion fence reached its limit")
    }

    fn signal(&mut self, device: &capture::Device, value: u64) -> Result<()> {
        self.value = value;
        // SAFETY: the context and fence belong to the same adapter and are used on the owner thread.
        let signal = unsafe {
            let signal = device.context.Signal(&self.fence, value);
            device.context.Flush();
            signal
        };
        signal.map_err(|_| "D3D11 could not signal the color conversion fence")
    }

    fn sync(&self) -> NativeSync {
        NativeSync::WindowsFence {
            shared_handle: NonZeroUsize::new(self.handle.as_raw_handle() as usize)
                .expect("D3D11 returned a valid owned fence handle"),
            value: self.value,
        }
    }
}

struct Rtx {
    feature: Option<WindowsHdr>,
    disabled_reason: Option<&'static str>,
    outcome: crate::hdr_outcome::HdrOutcome,
}

impl Rtx {
    fn new(input: &D3dInput, config: &EncoderConfig) -> Option<Self> {
        if !requested(config) {
            return None;
        }
        // SAFETY: capture already resolved this exact DXGI adapter.
        let feature = unsafe { input.capture_device.adapter.GetDesc() }
            .ok()
            .map(|desc| WindowsHdr::for_adapter(desc.VendorId == 0x10de));
        Some(Self {
            feature,
            disabled_reason: None,
            outcome: Default::default(),
        })
    }

    fn active(&self) -> bool {
        self.feature.is_some() && self.disabled_reason.is_none()
    }

    fn disable(
        &mut self,
        reason: &'static str,
        logger: &Logger,
        decision: &mut vibeshine_sdk::outcome::Decision,
    ) {
        // Keep the model owner alive until its queued work has retired.
        self.disabled_reason = Some(reason);
        self.outcome.neutral(decision, logger, Some(reason));
    }

    fn source(
        &mut self,
        device: &ID3D11Device5,
        source: &ID3D11Texture2D,
        tuning: WindowsTuning,
        logger: &Logger,
        decision: &mut vibeshine_sdk::outcome::Decision,
    ) -> (ID3D11Texture2D, Transfer, f32) {
        let outcome = match (&mut self.feature, self.disabled_reason) {
            (_, Some(reason)) => Outcome::Fallback(reason),
            (Some(feature), None) => feature.prepare(device, source, tuning.parameters),
            (None, None) => {
                Outcome::Fallback("The selected capture adapter could not be identified")
            }
        };
        let reason = match outcome {
            Outcome::Ready(hdr) => {
                self.outcome.applied(decision);
                return (hdr, Transfer::TrueHdrPq, tuning.luminance_scale);
            }
            Outcome::Fallback(reason) => reason,
        };
        self.outcome.neutral(decision, logger, Some(reason));
        (source.clone(), Transfer::SdrToPq, tuning.sdr_white_nits)
    }
}

pub(super) struct D3d11Color {
    vulkan: PlaneEncoder,
    planes: [Plane; 3],
    completion: Completion,
    shaders: [Option<ID3D11ComputeShader>; TRANSFERS],
    constants: [Option<ID3D11Buffer>; 3],
    sampler: ID3D11SamplerState,
    rgb_snapshot: Option<([u32; 2], ID3D11Texture2D)>,
    rtx: Option<Rtx>,
    logger: Logger,
}

impl D3d11Color {
    #[cfg(test)]
    pub(super) fn test_rtx_active(&self) -> bool {
        self.rtx
            .as_ref()
            .is_some_and(|rtx| rtx.active() && !rtx.outcome.degraded())
    }

    pub(super) fn new(input: &D3dInput, config: &EncoderConfig, logger: &Logger) -> Result<Self> {
        let device = &input.capture_device.device;
        let planes = [
            Plane::new(&input.capture_device, config, true)?,
            Plane::new(&input.capture_device, config, false)?,
            Plane::new(&input.capture_device, config, false)?,
        ];
        let vulkan = PlaneEncoder::new(
            input,
            config,
            planes
                .each_ref()
                .map(|plane| plane.handle.as_raw_handle() as usize),
        )?;
        let constants = [
            Some(constants(device, &color_constants(config))?),
            Some(constants(device, &luminance_constants(100.0))?),
            Some(constants(
                device,
                &picture_constants([config.width, config.height], None),
            )?),
        ];
        let description = D3D11_SAMPLER_DESC {
            Filter: D3D11_FILTER_MIN_MAG_LINEAR_MIP_POINT,
            AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
            AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
            AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
            ComparisonFunc: D3D11_COMPARISON_NEVER,
            MaxAnisotropy: 1,
            MaxLOD: f32::MAX,
            ..Default::default()
        };
        let mut sampler = None;
        // SAFETY: the descriptor is valid and the result is owned by this provider.
        unsafe { device.CreateSamplerState(&description, Some(&mut sampler)) }
            .map_err(|_| "D3D11 could not create the color conversion sampler")?;

        Ok(Self {
            vulkan,
            planes,
            completion: Completion::new(device)?,
            shaders: Default::default(),
            constants,
            sampler: sampler.ok_or("D3D11 did not return the color conversion sampler")?,
            rgb_snapshot: None,
            rtx: Rtx::new(input, config),
            logger: logger.clone(),
        })
    }

    pub(super) fn encode(
        &mut self,
        input: &mut D3dInput,
        encoder: &mut Encoder,
        frame: NativeFrame,
        budget: usize,
        config: &EncoderConfig,
        decision: &mut vibeshine_sdk::outcome::Decision,
    ) -> Result<Option<NativeFrame>> {
        let NativeFormat::D3d11Texture(pixel) = frame.format else {
            return Err("D3D11 color conversion requires a shared Windows texture");
        };
        if frame.width == 0 || frame.height == 0 || frame.subresource_index != 0 {
            return Err("The D3D11 color input has invalid dimensions or subresource");
        }
        let source_size = [frame.width, frame.height];
        let color = frame
            .color
            .ok_or("The Windows texture has no trusted color description")?;
        let transfer = color_policy::transfer(pixel, color, config.color.space)?;
        let tuning = WindowsTuning::from(
            RtxHdrSettings::from_tuning(&config.tuning)
                .map_err(|_| "The requested RTX HDR tuning has an invalid type or value")?,
        );
        let frame = match input.prepare_source(frame, config)? {
            capture::SnapshotResult::Ready(frame) => frame,
            capture::SnapshotResult::Busy(frame) => return Ok(Some(frame)),
        };
        let device = &input.capture_device;
        if let NativeSync::WindowsFence {
            shared_handle,
            value,
        } = frame.resource.synchronization()
        {
            let mut fence: Option<ID3D11Fence> = None;
            // SAFETY: the producer frame owns the fence handle throughout the open and wait.
            unsafe {
                device
                    .device
                    .OpenSharedFence(HANDLE(shared_handle.get() as _), &mut fence)
            }
            .map_err(|_| "D3D11 could not open the producer's presentation fence")?;
            let fence = fence.ok_or("D3D11 did not return the producer's presentation fence")?;
            if !wait_for_fence(&fence, value)? {
                return Ok(Some(frame));
            }
        }
        let mut capture_config = config.clone();
        capture_config.width = frame.width;
        capture_config.height = frame.height;
        let acquired = device.open(&frame, &capture_config, false)?;
        let requested_effect = transfer == RgbTransfer::SdrToPq && self.rtx.is_some();
        if requested_effect {
            *decision = Default::default();
        }
        let private_target =
            if transfer == RgbTransfer::SdrToPq && self.rtx.as_ref().is_some_and(Rtx::active) {
                match self.rgb_target(&device.device, source_size, &acquired) {
                    Ok(target) => Some(target),
                    Err(reason) => {
                        self.rtx.as_mut().expect("RTX route selected").disable(
                            reason,
                            &self.logger,
                            decision,
                        );
                        None
                    }
                }
            } else {
                None
            };
        let (source, transfer, parameter, lease, completion_value, rtx_may_be_in_flight) =
            if let Some(target) = private_target {
                // The model owns no producer resources. Use a private same-device
                // snapshot, and prove the copy before releasing the source lease.
                let private = self.copy_rgb(input, frame, acquired, target)?;
                // Reserve a fence value before asking the model to queue work. Any
                // later shader/view setup failure must still retire that work.
                let value = self.completion.next()?;
                let (source, transfer, parameter) = self
                    .rtx
                    .as_mut()
                    .expect("RTX route selected")
                    .source(&device.device, &private, tuning, &self.logger, decision);
                (source, transfer, parameter, None, value, true)
            } else {
                let (source, transfer, parameter) = match &mut self.rtx {
                    Some(rtx) if transfer == RgbTransfer::SdrToPq => {
                        rtx.source(&device.device, &acquired, tuning, &self.logger, decision)
                    }
                    _ => (acquired, transfer_for_shader(transfer), 100.0),
                };
                let value = self.completion.next()?;
                (source, transfer, parameter, Some(frame), value, false)
            };
        let yuv444 = config.chroma == Chroma::Yuv444;
        let prepared = self
            .shader_view(&device.device, &source, transfer, yuv444)
            .map(|pair| (pair, parameter, transfer))
            .or_else(|error| {
                if transfer != Transfer::TrueHdrPq {
                    return Err(error);
                }
                let private = self
                    .rgb_snapshot
                    .as_ref()
                    .expect("RTX uses a private snapshot")
                    .1
                    .clone();
                let pair = self
                    .shader_view(&device.device, &private, Transfer::SdrToPq, yuv444)
                    .map_err(|_| error)?;
                self.rtx.as_mut().expect("RTX route selected").disable(
                    error,
                    &self.logger,
                    decision,
                );
                Ok((pair, tuning.sdr_white_nits, Transfer::SdrToPq))
            });
        let ((shader, view), parameter, selected) = match prepared {
            Ok(prepared) => prepared,
            Err(error) => {
                return self.retire_failed_model_setup(
                    input,
                    source,
                    lease,
                    completion_value,
                    rtx_may_be_in_flight,
                    error,
                );
            }
        };
        if requested_effect {
            crate::hdr_outcome::check(
                decision,
                &self.logger,
                Some(selected == Transfer::TrueHdrPq),
            );
        }

        let size = [config.width, config.height];
        let geometry = picture_constants(size, Some((source_size, 0)));
        let luminance = luminance_constants(parameter);
        let groups = dispatch_groups(size, config.chroma == Chroma::Yuv444);
        let views = self.planes.each_ref().map(|plane| Some(plane.view.clone()));
        // SAFETY: all buffers and views match the pinned DXBC registers. They
        // remain owned through the dispatch and completion fence.
        unsafe {
            let ctx = &device.context;
            ctx.UpdateSubresource(
                self.constants[1].as_ref().unwrap(),
                0,
                None,
                luminance.as_ptr().cast(),
                0,
                0,
            );
            ctx.UpdateSubresource(
                self.constants[2].as_ref().unwrap(),
                0,
                None,
                geometry.as_ptr().cast(),
                0,
                0,
            );
            ctx.CSSetShader(&shader, None);
            ctx.CSSetSamplers(0, Some(&[Some(self.sampler.clone())]));
            ctx.CSSetConstantBuffers(0, Some(&self.constants));
            ctx.CSSetShaderResources(0, Some(&[Some(view)]));
            ctx.CSSetUnorderedAccessViews(0, 3, Some(views.as_ptr()), None);
            ctx.Dispatch(groups[0], groups[1], 1);
            ctx.CSSetShaderResources(0, Some(&[None]));
            ctx.CSSetUnorderedAccessViews(0, 3, Some([None, None, None].as_ptr()), None);
            ctx.CSSetShader(None, None);
        }
        let finished = self
            .completion
            .signal(device, completion_value)
            .and_then(|()| wait_for_fence(&self.completion.fence, completion_value));
        if !matches!(finished, Ok(true)) {
            let reason = match finished {
                Ok(false) => input
                    .interrupt("the D3D11 completion fence timed out")
                    .to_owned(),
                Err(reason) => format!("the D3D11 completion fence failed: {reason}"),
                Ok(true) => unreachable!(),
            };
            self.retain_unretired(input, source, lease, &reason);
            return Err(
                "The D3D11 color conversion fence could not prove that the source read completed",
            );
        }
        drop(lease);
        self.vulkan
            .encode(input, encoder, self.completion.sync(), budget)?;
        Ok(None)
    }

    fn retire_failed_model_setup(
        &mut self,
        input: &D3dInput,
        source: ID3D11Texture2D,
        lease: Option<NativeFrame>,
        value: u64,
        model_may_be_in_flight: bool,
        error: &'static str,
    ) -> Result<Option<NativeFrame>> {
        if !model_may_be_in_flight {
            return Err(error);
        }
        let retired = self
            .completion
            .signal(&input.capture_device, value)
            .and_then(|()| wait_for_fence(&self.completion.fence, value));
        if matches!(retired, Ok(true)) {
            return Err(error);
        }
        let retirement_reason = match retired {
            Ok(false) => "the D3D11 completion fence timed out".to_owned(),
            Err(reason) => format!("the D3D11 completion fence failed: {reason}"),
            Ok(true) => unreachable!(),
        };
        self.retain_unretired(input, source, lease, &retirement_reason);
        // Cleanup is warning-only. Preserve the shader or view setup error that
        // caused this path, even when the follow-up retirement check also fails.
        Err(error)
    }

    fn retain_unretired(
        &mut self,
        input: &D3dInput,
        source: ID3D11Texture2D,
        lease: Option<NativeFrame>,
        reason: &str,
    ) {
        // A later failure can leave either TrueHDR's input or output queued on
        // D3D11. Keep both the private snapshot and model owner with the source,
        // device, fence, and destination textures until the process retires.
        // A timeout on the private model snapshot establishes nothing about
        // other sessions on this LUID. Shared producer ownership or an actual
        // device removal still requires the adapter-wide guard.
        // SAFETY: the capture device remains owned while querying its removal status.
        let device_removed =
            unsafe { input.capture_device.device.GetDeviceRemovedReason() }.is_err();
        let shared_or_removed = input
            .adapter
            .guard_unretired_work(lease.is_some(), device_removed);
        std::mem::forget((
            lease,
            source,
            self.rgb_snapshot.take(),
            self.rtx.take(),
            input.capture_device.device.clone(),
            input.capture_device.context.clone(),
            self.completion.fence.clone(),
            self.planes.each_ref().map(|plane| plane.texture.clone()),
        ));
        EncoderError::new(EncoderErrorKind::Failed, reason).warn_action(
            &self.logger,
            "provider.cleanup",
            FailureAction::Degrade,
            "PyroWave could not confirm D3D11 work retirement",
            if shared_or_removed {
                "The affected GPU resources remain retained and conversion on the shared adapter is unavailable."
            } else {
                "The affected instance retains its private GPU resources. Independent encoder instances may qualify normally."
            },
        );
    }

    fn shader_view(
        &mut self,
        device: &ID3D11Device5,
        source: &ID3D11Texture2D,
        transfer: Transfer,
        yuv444: bool,
    ) -> Result<(ID3D11ComputeShader, ID3D11ShaderResourceView)> {
        let shader = self.shader(device, transfer, yuv444)?;
        let mut view = None;
        // SAFETY: the texture owns the sampled subresource throughout view creation.
        unsafe { device.CreateShaderResourceView(source, None, Some(&mut view)) }
            .map_err(|_| "D3D11 could not sample the color conversion source")?;
        Ok((
            shader,
            view.ok_or("D3D11 did not return the color conversion source view")?,
        ))
    }

    fn shader(
        &mut self,
        device: &ID3D11Device5,
        kind: Transfer,
        yuv444: bool,
    ) -> Result<ID3D11ComputeShader> {
        let slot = kind as usize;
        if let Some(shader) = &self.shaders[slot] {
            return Ok(shader.clone());
        }
        let code = conversion::compile(kind, yuv444)?;
        // SAFETY: the compiled blob owns its bytecode until the synchronous shader creation call returns.
        let bytes = unsafe {
            std::slice::from_raw_parts(code.GetBufferPointer().cast::<u8>(), code.GetBufferSize())
        };
        let mut shader = None;
        // SAFETY: the DXBC and result pointer are valid for this call.
        unsafe { device.CreateComputeShader(bytes, None, Some(&mut shader)) }
            .map_err(|_| "D3D11 could not create the PyroWave color conversion shader")?;
        let shader: ID3D11ComputeShader =
            shader.ok_or("D3D11 did not return the color conversion shader")?;
        self.shaders[slot] = Some(shader.clone());
        Ok(shader)
    }

    fn rgb_target(
        &mut self,
        device: &ID3D11Device5,
        size: [u32; 2],
        source: &ID3D11Texture2D,
    ) -> Result<ID3D11Texture2D> {
        if !self
            .rgb_snapshot
            .as_ref()
            .is_some_and(|(shape, _)| *shape == size)
        {
            let mut description = D3D11_TEXTURE2D_DESC::default();
            // SAFETY: the descriptor is writable and the source has been validated for this session.
            unsafe { source.GetDesc(&mut description) };
            description.MiscFlags = 0;
            let mut target = None;
            // SAFETY: the descriptor matches the negotiated source and does not require initial data.
            unsafe { device.CreateTexture2D(&description, None, Some(&mut target)) }
                .map_err(|_| "D3D11 could not allocate a private RTX HDR input snapshot")?;
            self.rgb_snapshot = Some((
                size,
                target.ok_or("D3D11 did not return the private RTX HDR texture")?,
            ));
        }
        Ok(self
            .rgb_snapshot
            .as_ref()
            .expect("private snapshot just initialized")
            .1
            .clone())
    }

    fn copy_rgb(
        &mut self,
        input: &D3dInput,
        frame: NativeFrame,
        source: ID3D11Texture2D,
        target: ID3D11Texture2D,
    ) -> Result<ID3D11Texture2D> {
        let device = &input.capture_device;
        let value = self.completion.next()?;
        // SAFETY: source and target have identical resource descriptors and remain
        // pinned through the verified completion or the failure retention below.
        unsafe { device.context.CopyResource(&target, &source) };
        let finished = self
            .completion
            .signal(device, value)
            .and_then(|()| wait_for_fence(&self.completion.fence, value));
        if !matches!(finished, Ok(true)) {
            let reason = match finished {
                Ok(false) => input
                    .interrupt("the D3D11 private snapshot copy fence timed out")
                    .to_owned(),
                Err(reason) => format!("the D3D11 private snapshot copy fence failed: {reason}"),
                Ok(true) => unreachable!(),
            };
            self.retain_unretired(input, source, Some(frame), &reason);
            drop(target);
            return Err("D3D11 could not prove that the private RTX HDR source copy completed");
        }
        Ok(target)
    }
}

pub(super) fn transfer_for_shader(transfer: RgbTransfer) -> Transfer {
    match transfer {
        RgbTransfer::Unorm => Transfer::Unorm,
        RgbTransfer::Pq => Transfer::Pq,
        RgbTransfer::LinearSdr => Transfer::LinearSdr,
        RgbTransfer::SdrToPq => Transfer::SdrToPq,
    }
}

fn wait_for_fence(fence: &ID3D11Fence, target: u64) -> Result<bool> {
    let deadline = Instant::now() + WAIT;
    loop {
        // SAFETY: the owned fence is valid until the wait returns.
        let completed = unsafe { fence.GetCompletedValue() };
        if completed == u64::MAX {
            return Err("The device was lost while waiting for a D3D11 color fence");
        }
        if completed >= target {
            return Ok(true);
        }
        if Instant::now() >= deadline {
            return Ok(false);
        }
        std::thread::sleep(Duration::from_micros(200));
    }
}

fn constants<const WORDS: usize>(
    device: &ID3D11Device5,
    words: &[u32; WORDS],
) -> Result<ID3D11Buffer> {
    let description = D3D11_BUFFER_DESC {
        ByteWidth: std::mem::size_of_val(words) as u32,
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
        ..Default::default()
    };
    let initial = D3D11_SUBRESOURCE_DATA {
        pSysMem: words.as_ptr().cast(),
        SysMemPitch: 0,
        SysMemSlicePitch: 0,
    };
    let mut output = None;
    // SAFETY: D3D11 copies the entire constant buffer from the matching sized array.
    unsafe { device.CreateBuffer(&description, Some(&initial), Some(&mut output)) }
        .map_err(|_| "D3D11 could not allocate the PyroWave color constants")?;
    output.ok_or("D3D11 did not return the PyroWave color constants")
}

fn own_handle(handle: HANDLE) -> Result<OwnedHandle> {
    if handle.is_invalid() {
        return Err("D3D11 returned an invalid shared color resource handle");
    }
    // SAFETY: the caller transfers a freshly exported and uniquely owned handle.
    Ok(unsafe { OwnedHandle::from_raw_handle(handle.0) })
}
