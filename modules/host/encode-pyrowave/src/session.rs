#![allow(unsafe_code)]

use crate::PyroWaveProvider;
use crate::framing::{Budget, LENGTH_PREFIXED_PACKET_BOUNDARY, write_length_prefixed_frame};
use crate::input::CpuInput;
use crate::native::{Adapter, Encoder};
use std::{ops::ControlFlow, path::Path, time::Instant};
#[cfg(target_os = "windows")]
use vibeshine_sdk::encoder::NativeFormat;
use vibeshine_sdk::{
    encoder::{
        AccessUnit, BitDepth, Chroma, Codec, ColorInfo, ColorRange, ColorSpace, ControlResult,
        DrainResult, EncoderCandidate, EncoderConfig, EncoderControl, EncoderError,
        EncoderErrorKind, EncoderFrame, EncoderResult, EncoderSession, FrameKind, PixelFormat,
        PyroWaveFrame, PyroWaveFraming, RtxHdrSettings, SubmitResult, TuningValue,
    },
    lifecycle::{Cancellation, CleanupResult, ProviderContext},
    logging::{FailureAction, Logger, Warning},
    outcome::{Decision, Disposition},
};

fn incompatible(reason: &'static str) -> EncoderError {
    EncoderError::new(EncoderErrorKind::Unsupported, reason)
        .with_requirement("The negotiated PyroWave format and the selected input route")
}
fn unavailable(reason: &'static str) -> EncoderError {
    EncoderError::new(EncoderErrorKind::Unavailable, reason)
}
fn failed(reason: &'static str) -> EncoderError {
    EncoderError::new(EncoderErrorKind::Failed, reason)
}

fn frame_for_budget(frame: EncoderFrame, limit: usize) -> ControlFlow<SubmitResult, EncoderFrame> {
    if limit < 16 {
        ControlFlow::Break(SubmitResult::Busy(frame))
    } else {
        ControlFlow::Continue(frame)
    }
}

pub(super) fn candidate() -> EncoderCandidate {
    let mut inputs = vec![
        FrameKind::Cpu(PixelFormat::Bgra8),
        FrameKind::Cpu(PixelFormat::Rgba8),
        FrameKind::Cpu(PixelFormat::Rgb10a2),
        FrameKind::Cpu(PixelFormat::Bgr10a2),
        FrameKind::Cpu(PixelFormat::Nv12),
        FrameKind::Cpu(PixelFormat::P010),
        FrameKind::Cpu(PixelFormat::I420),
        FrameKind::Cpu(PixelFormat::I444),
        FrameKind::Cpu(PixelFormat::I420P10),
        FrameKind::Cpu(PixelFormat::I444P10),
    ];
    #[cfg(target_os = "linux")]
    inputs.push(FrameKind::DmaBuf);
    #[cfg(target_os = "windows")]
    inputs.extend(
        [
            PixelFormat::Bgra8,
            PixelFormat::Rgba8,
            PixelFormat::Rgb10a2,
            PixelFormat::Rgba16Float,
        ]
        .into_iter()
        .map(|format| FrameKind::Native(NativeFormat::D3d11Texture(format))),
    );
    EncoderCandidate {
        id: PyroWaveProvider::CANDIDATE.into(),
        name: "PyroWave Vulkan".into(),
        hardware: true,
        codecs: vec![Codec::PyroWave],
        inputs,
    }
}

pub(super) fn check_candidate(candidate: &str) -> EncoderResult<()> {
    if candidate != PyroWaveProvider::CANDIDATE {
        return Err(incompatible(
            "The selected encoder identity is absent from this provider",
        ));
    }
    Ok(())
}

enum Input {
    Cpu(CpuInput),
    #[cfg(target_os = "linux")]
    DmaBuf(Box<crate::linux::DmaBufInput>),
    #[cfg(target_os = "windows")]
    D3d(Box<crate::windows::D3dInput>),
}

pub(super) struct Session {
    input: Input, // GPU import helpers release their resources before the encoder and device.
    encoder: Encoder,
    config: EncoderConfig,
    framing: PyroWaveFraming,
    budget: Budget,
    logger: Logger,
    cancellation: Cancellation,
    output: Option<AccessUnit>,
    draining: bool,
    failed: bool,
    low_budget: Option<Decision>,
    unsupported_metadata: Option<Decision>,
    #[cfg(test)]
    test_now: Option<Instant>,
    #[cfg(target_os = "linux")]
    acquire: crate::linux::AcquireReadiness,
}

impl Session {
    pub fn open(
        path: &Path,
        config: &EncoderConfig,
        context: &ProviderContext,
    ) -> EncoderResult<Self> {
        config.validate()?;
        check_format(config)?;
        let wire = config
            .pyrowave
            .ok_or_else(|| incompatible("The session did not negotiate PyroWave framing"))?;
        let budget = Budget::new(config.frame_rate, &wire).map_err(incompatible)?;
        if budget.bytes_per_frame() < 16 {
            return Err(incompatible(
                "The negotiated wire budget cannot fit a PyroWave frame",
            ));
        }
        if context.cancellation().is_cancelled() {
            return Err(interrupted());
        }
        let adapter = selected_adapter(config)?;
        #[cfg(target_os = "windows")]
        if matches!(
            config.input,
            FrameKind::Native(NativeFormat::D3d11Texture(_))
        ) {
            let (luid, uuid) = match adapter {
                Adapter::Default => (None, None),
                Adapter::Luid(luid) => (Some(luid), None),
                Adapter::Uuid(uuid) => (None, Some(uuid)),
                Adapter::Capture(_) => unreachable!("preflight has not qualified the adapter yet"),
            };
            let adapters = crate::windows::preflight::adapters(config, luid, uuid)?;
            let mut adapters = adapters.into_iter().peekable();
            while let Some(identity) = adapters.next() {
                if context.cancellation().is_cancelled() {
                    return Err(interrupted());
                }
                let budget = Budget::new(config.frame_rate, &wire).map_err(incompatible)?;
                let attempt = Encoder::open(
                    path,
                    Adapter::Capture(identity),
                    config.width as i32,
                    config.height as i32,
                    config.chroma == Chroma::Yuv444,
                    context,
                )
                .map_err(unavailable)
                .and_then(|encoder| Self::with_encoder(config, context, budget, encoder));
                match attempt {
                    Ok(session) => return Ok(session),
                    Err(error) if adapters.peek().is_some() => error.warn_action(
                        context.logger(),
                        "pyrowave.open",
                        FailureAction::Degrade,
                        "Could not open the qualified PyroWave adapter",
                        "The provider can try another compatible Windows Vulkan adapter.",
                    ),
                    Err(error) => return Err(error),
                };
            }
            return Err(unavailable(
                "No suitable Windows Vulkan capture adapter opened",
            ));
        }
        let encoder = Encoder::open(
            path,
            adapter,
            config.width as i32,
            config.height as i32,
            config.chroma == Chroma::Yuv444,
            context,
        )
        .map_err(unavailable)?;
        Self::with_encoder(config, context, budget, encoder)
    }

    fn with_encoder(
        config: &EncoderConfig,
        context: &ProviderContext,
        budget: Budget,
        encoder: Encoder,
    ) -> EncoderResult<Self> {
        let framing = config
            .pyrowave
            .map(|wire| wire.framing)
            .ok_or_else(|| incompatible("The session did not negotiate PyroWave framing"))?;
        let input = match config.input {
            FrameKind::Cpu(_) => RtxHdrSettings::from_tuning(&config.tuning).map(|rtx_hdr| {
                if rtx_hdr.enabled {
                    incompatible("RTX HDR synthesis requires a compatible native GPU input")
                        .warn_action(
                            context.logger(),
                            "pyrowave.open",
                            FailureAction::Degrade,
                            "The PyroWave CPU route cannot synthesize RTX HDR",
                            "Encoding continues with the supplied CPU color space.",
                        );
                }
                Input::Cpu(CpuInput::allocate(config))
            }),
            #[cfg(target_os = "linux")]
            FrameKind::DmaBuf => {
                // SAFETY: Session drops the import helper before the owned device and library.
                unsafe {
                    crate::linux::DmaBufInput::load(
                        &encoder.api.library,
                        encoder.device,
                        config.adapter.as_deref(),
                        context.logger().clone(),
                    )
                }
                .map(|input| Input::DmaBuf(Box::new(input)))
                .map_err(unavailable)
            }
            #[cfg(target_os = "windows")]
            FrameKind::Native(NativeFormat::D3d11Texture(_)) => {
                // SAFETY: Session drops the import helper before the owned device and library.
                crate::windows::D3dInput::load(
                    &encoder.api.library,
                    encoder.device,
                    config,
                    context.logger(),
                )
                .map(|input| Input::D3d(Box::new(input)))
                .map_err(unavailable)
            }
            _ => Err(incompatible(
                "The requested frame route is unavailable on this platform",
            )),
        };
        let input = match input {
            Ok(input) => input,
            Err(error) => {
                encoder.defer_cleanup(context);
                return Err(error);
            }
        };
        warn_sequence_color(context.logger(), config.color.space);
        Ok(Self {
            input,
            encoder,
            config: config.clone(),
            framing,
            budget,
            logger: context.logger().clone(),
            cancellation: context.cancellation(),
            output: None,
            draining: false,
            failed: false,
            low_budget: None,
            unsupported_metadata: None,
            #[cfg(test)]
            test_now: None,
            #[cfg(target_os = "linux")]
            acquire: crate::linux::AcquireReadiness::default(),
        })
    }

    fn submission_time(&self) -> Instant {
        #[cfg(test)]
        if let Some(now) = self.test_now {
            return now;
        }
        Instant::now()
    }

    pub fn verify(&mut self) -> EncoderResult<()> {
        if self.cancellation.is_cancelled() {
            return Err(interrupted());
        }
        let limit = self.budget.bytes_per_frame();
        match &mut self.input {
            Input::Cpu(data) => self.encoder.encode_cpu(data, limit).map_err(unavailable),
            #[cfg(target_os = "linux")]
            // SAFETY: the encoder, device, and library all belong to this session.
            Input::DmaBuf(input) => unsafe {
                input.probe(
                    self.encoder.handle,
                    limit,
                    &self.config.color,
                    self.config.bit_depth,
                )
            }
            .map_err(unavailable),
            #[cfg(target_os = "windows")]
            Input::D3d(input) => input
                .probe(&mut self.encoder, limit, &self.config)
                .map_err(|reason| input.operation_error(EncoderErrorKind::Unavailable, reason)),
        }?;
        let (bytes, _) = self.frame(None)?;
        if bytes.is_empty() {
            return Err(unavailable(
                "The PyroWave probe completed without a coded frame",
            ));
        }
        Ok(())
    }

    fn frame(&self, readback_size: Option<usize>) -> EncoderResult<(Vec<u8>, usize)> {
        let boundary = match self.framing {
            PyroWaveFraming::Records => u32::MAX as usize,
            PyroWaveFraming::LengthPrefixed => LENGTH_PREFIXED_PACKET_BOUNDARY,
        };
        let (mut raw, packets) = self
            .encoder
            .packetize(boundary, readback_size)
            .map_err(failed)?;
        let first = packets[0];
        if first.size < 8 {
            return Err(failed("The first PyroWave packet has no sequence header"));
        }
        set_sequence_color(
            &mut raw[first.offset + 4..first.offset + 8],
            self.config.color,
        );
        let bytes =
            |packet: &crate::native::Packet| &raw[packet.offset..packet.offset + packet.size];
        match self.framing {
            PyroWaveFraming::Records => {
                if packets.len() != 1 {
                    return Err(failed(
                        "Record framing requires one complete native PyroWave frame",
                    ));
                }
                self.budget.frame_records(bytes(&first)).map_err(failed)
            }
            PyroWaveFraming::LengthPrefixed => write_length_prefixed_frame(
                packets.iter().map(bytes),
                self.budget.framed_capacity(),
            )
            .map(|bytes| (bytes, 0))
            .map_err(failed),
        }
    }

    fn encode(
        &mut self,
        frame: EncoderFrame,
        decision: &mut Decision,
    ) -> EncoderResult<SubmitResult> {
        if self.failed || self.draining || self.cancellation.is_cancelled() {
            return Err(interrupted());
        }
        if self.output.is_some() {
            return Ok(SubmitResult::Busy(frame));
        }
        let valid_dimensions = match (&self.input, frame.dimensions()) {
            #[cfg(target_os = "windows")]
            (Input::D3d(_), (width, height)) => {
                (1..=16384).contains(&width)
                    && (1..=16384).contains(&height)
                    && u64::from(width) * u64::from(height) <= 8192 * 4320
            }
            (_, size) => size == (self.config.width, self.config.height),
        };
        if frame.kind() != self.config.input || !valid_dimensions {
            return Err(EncoderError::new(
                EncoderErrorKind::InvalidInput,
                "The submitted frame does not match the negotiated PyroWave input route and geometry",
            ));
        }
        #[cfg(target_os = "linux")]
        if matches!(&frame, EncoderFrame::DmaBuf(_)) {
            frame.validate()?;
        }
        #[cfg(target_os = "linux")]
        let mut prepared = None;
        #[cfg(target_os = "linux")]
        if let (Input::DmaBuf(input), EncoderFrame::DmaBuf(source)) = (&mut self.input, &frame)
            && let Err(blocked) = self.acquire.check(source, &self.logger, || {
                // Optional setup only. A failed speculative import retries
                // normally once the producer has finished writing.
                prepared = input.prepare_import(&self.encoder, source).ok();
            })
        {
            *decision = blocked;
            return Ok(SubmitResult::Busy(frame));
        }
        let presentation_ns = match &frame {
            #[cfg(target_os = "linux")]
            EncoderFrame::DmaBuf(frame) => Some(frame.timestamp_ns),
            _ => None,
        };
        let when = self.submission_time();
        let prior_budget = self.budget.frame_budget();
        let limit = self.budget.on_frame(when, presentation_ns);
        let frame = match frame_for_budget(frame, limit) {
            ControlFlow::Continue(frame) => frame,
            ControlFlow::Break(result) => {
                #[cfg(target_os = "linux")]
                drop(prepared);
                self.report_low_budget(decision);
                self.budget.restore_frame_budget(prior_budget);
                return Ok(result);
            }
        };
        let sequence = frame.sequence();
        let timestamp_ns = frame.timestamp_ns();
        let result: EncoderResult<Option<usize>> = match (&mut self.input, frame) {
            (Input::Cpu(input), EncoderFrame::Cpu(frame)) => {
                #[cfg(target_os = "linux")]
                drop(prepared);
                match frame
                    .validate()
                    .and_then(|()| input.fill(&frame, &self.config))
                {
                    Ok(()) => self
                        .encoder
                        .encode_cpu(input, limit)
                        .map(|()| None)
                        .map_err(failed),
                    Err(error) => Err(error),
                }
            }
            #[cfg(target_os = "linux")]
            (Input::DmaBuf(input), EncoderFrame::DmaBuf(frame)) => {
                // SAFETY: preparation is local to this exact frame and device.
                // All planes are ready and the helper retires any GPU reads.
                let result = unsafe {
                    input.encode(
                        &self.encoder,
                        frame,
                        prepared,
                        limit,
                        &self.config,
                        decision,
                    )
                };
                if input.is_lost() {
                    self.encoder.abandon();
                }
                result.map(Some).map_err(failed)
            }
            #[cfg(target_os = "windows")]
            (Input::D3d(input), EncoderFrame::Native(frame)) => {
                match input.encode(&mut self.encoder, frame, limit, &self.config, decision) {
                    Ok(Some(frame)) => {
                        self.budget.restore_frame_budget(prior_budget);
                        return Ok(SubmitResult::Busy(EncoderFrame::Native(frame)));
                    }
                    Ok(None) => Ok(None),
                    Err(reason) => Err(input.operation_error(EncoderErrorKind::Failed, reason)),
                }
            }
            _ => unreachable!("the submitted frame kind was validated above"),
        };
        let readback_size =
            result.inspect_err(|_| self.budget.restore_frame_budget(prior_budget))?;
        let (bytes, critical_bytes) = self.frame(readback_size)?;
        if bytes.len() > self.budget.frame_capacity() {
            return Err(failed(
                "The encoded PyroWave frame exceeds the negotiated transport capacity",
            ));
        }
        let (detail_fec_percentage, frame_wire_budget) = self.budget.detail_fec(&bytes, when);
        self.output = Some(AccessUnit {
            bytes,
            sequence,
            timestamp_ns,
            keyframe: true,
            after_reference_invalidation: false,
            pyrowave: Some(PyroWaveFrame {
                critical_bytes,
                detail_fec_percentage,
                frame_wire_budget: frame_wire_budget.min(usize::MAX as u64) as usize,
            }),
        });
        self.budget.accept_frame(presentation_ns);
        self.low_budget = None;
        Ok(SubmitResult::Accepted)
    }

    fn report_low_budget(&mut self, decision: &mut Decision) {
        *decision = self
            .low_budget
            .get_or_insert_with(|| {
                Decision::explained(
                    &self.logger,
                    Warning::new(
                        "PyroWave frame output is temporarily unavailable",
                        "The current frame allowance cannot carry the PyroWave header and a block",
                        "Frame output resumes when the video wire allowance can carry an encoded frame.",
                    )
                    .for_operation("pyrowave.submit", FailureAction::Degrade),
                )
            })
            .clone();
    }

    #[cfg(all(test, target_os = "linux"))]
    pub(super) fn uses_truehdr_timeline_for_test(&self) -> bool {
        matches!(&self.input, Input::DmaBuf(input) if input.uses_truehdr_timeline_for_test())
    }

    #[cfg(test)]
    pub(super) fn decode_luma_for_test(&self, unit: &AccessUnit) -> Vec<u8> {
        let read_u32 = |bytes: &mut &[u8]| {
            let (prefix, rest) = bytes.split_first_chunk().unwrap();
            *bytes = rest;
            u32::from_le_bytes(*prefix) as usize
        };
        assert_eq!(self.framing, PyroWaveFraming::LengthPrefixed);
        let mut bytes = unit.bytes.as_slice();
        let count = read_u32(&mut bytes);
        let packets: Vec<_> = (0..count)
            .map(|_| {
                let length = read_u32(&mut bytes);
                let packet;
                (packet, bytes) = bytes.split_at(length);
                packet
            })
            .collect();
        assert!(bytes.is_empty());
        let mut image = CpuInput::allocate(&self.config);
        self.encoder.decode_for_test(&packets, &mut image).unwrap();
        image.luma_for_test().to_vec()
    }
}

impl EncoderSession for Session {
    fn submit_reported(
        &mut self,
        frame: EncoderFrame,
        decision: &mut Decision,
    ) -> EncoderResult<SubmitResult> {
        let requested = crate::hdr_outcome::requested(&self.config, &frame);
        *decision = Decision::default();
        self.encode(frame, decision)
            .inspect(|status| {
                if requested && matches!(status, SubmitResult::Accepted) {
                    crate::hdr_outcome::check(decision, &self.logger, None);
                } else if decision.disposition() == Disposition::Pending {
                    *decision = Decision::fulfilled();
                }
            })
            .inspect_err(|error| {
                if error.kind() == EncoderErrorKind::Failed {
                    self.failed = true;
                }
                *decision = Decision::explained(
                    &self.logger,
                    error.warning(
                        "pyrowave.submit",
                        FailureAction::FailOperation,
                        "Could not encode a PyroWave frame",
                        "There is no output for this submission. The host can assess encoder recovery.",
                    ),
                );
            })
    }

    fn poll(&mut self) -> EncoderResult<Option<AccessUnit>> {
        Ok(self.output.take())
    }

    fn output_due(&mut self) -> EncoderResult<bool> {
        Ok(true)
    }

    fn control(&mut self, control: EncoderControl) -> EncoderResult<ControlResult> {
        let logger = self.logger.clone();
        self.control_reported(control, &logger, &mut Decision::default())
    }

    fn control_reported(
        &mut self,
        control: EncoderControl,
        _logger: &Logger,
        decision: &mut Decision,
    ) -> EncoderResult<ControlResult> {
        if self.failed || self.draining || self.cancellation.is_cancelled() {
            let error = interrupted();
            *decision = Decision::explained(
                &self.logger,
                error.warning(
                    "pyrowave.control",
                    FailureAction::FailOperation,
                    "Could not update the PyroWave encoder",
                    "This encoder instance cannot apply the requested update.",
                ),
            );
            return Err(error);
        }
        match control {
            // Each frame is already intra-coded and references no earlier frames.
            EncoderControl::RequestKeyframe | EncoderControl::InvalidateReferences { .. } => {}
            EncoderControl::SetBitrate(bps) => {
                // The host supplies the video-only wire allowance after applying
                // transport limits and reserving audio and control traffic.
                self.budget.set_bitrate(bps);
            }
            EncoderControl::SetHdrMetadata(_) => {
                *decision = self.unsupported_metadata.get_or_insert_with(|| {
                    Decision::explained(
                        &self.logger,
                        Warning::new(
                            "The PyroWave encoder cannot publish an HDR metadata update",
                            "PyroWave static HDR mastering metadata travels with the session, outside the bitstream",
                            "The session must forward updated mastering metadata through its transport.",
                        )
                        .for_operation("pyrowave.control", FailureAction::Degrade),
                    )
                }).clone();
                return Ok(ControlResult::Unsupported);
            }
            EncoderControl::SetRtxHdr(settings) => {
                return update_rtx_hdr(
                    &mut self.config,
                    matches!(self.input, Input::Cpu(_)),
                    settings,
                    &self.logger,
                    decision,
                );
            }
        }
        Ok(decision.fulfill(ControlResult::Applied))
    }

    fn drain(&mut self) -> EncoderResult<DrainResult> {
        self.draining = true;
        Ok(self
            .output
            .take()
            .map_or(DrainResult::Complete, DrainResult::Output))
    }

    fn cleanup(&mut self) -> CleanupResult {
        self.draining = true;
        self.output.take();
        // Thread-affine RAII releases native handles after this hook.
        Ok(())
    }
}

fn warn_sequence_color(logger: &Logger, space: ColorSpace) {
    let reason = match space {
        ColorSpace::Srgb => "The PyroWave sequence header cannot represent the sRGB transfer curve",
        ColorSpace::Bt601 => {
            "The PyroWave sequence header cannot represent BT.601 primaries or matrix"
        }
        _ => return,
    };
    let _ = logger.record_warning(
        Warning::new(
            "The PyroWave header cannot identify the negotiated color exactly",
            reason,
            "The encoder retains the negotiated color; receivers relying on the header alone may render different colors.",
        )
        .for_operation("pyrowave.open", FailureAction::Degrade),
    );
}

fn update_rtx_hdr(
    config: &mut EncoderConfig,
    cpu_input: bool,
    settings: RtxHdrSettings,
    logger: &Logger,
    decision: &mut Decision,
) -> EncoderResult<ControlResult> {
    let previous = (|| {
        settings.validate()?;
        RtxHdrSettings::from_tuning(&config.tuning)
    })()
    .inspect_err(|error| {
        *decision = Decision::explained(
            logger,
            error.warning(
                "pyrowave.control",
                FailureAction::FailOperation,
                "Could not update RTX HDR",
                "The current RTX HDR settings are retained.",
            ),
        );
    })?;
    if settings.enabled
        && (cpu_input
            || config.color.space != ColorSpace::Bt2020Pq
            || config.bit_depth != BitDepth::Ten)
    {
        *decision = Decision::explained(logger,
            Warning::new(
                "The requested RTX HDR mode is unavailable",
                "RTX HDR synthesis requires compatible native GPU input and negotiated 10-bit BT.2020 PQ",
                "The encoder retains its current color conversion.",
            ).for_operation("pyrowave.control", FailureAction::Degrade)
        );
        return Ok(ControlResult::Unsupported);
    }
    // The Linux DMA-BUF path selects neutral or TrueHDR per submission.
    // Both consume the same SDR input and produce the same ten-bit PQ format.
    #[cfg(not(target_os = "linux"))]
    let switch_in_place = false;
    #[cfg(target_os = "linux")]
    let switch_in_place = !cpu_input
        && config.input == FrameKind::DmaBuf
        && config.color.space == ColorSpace::Bt2020Pq
        && config.bit_depth == BitDepth::Ten;
    if previous.enabled != settings.enabled && !switch_in_place {
        *decision = Decision::explained(
            logger,
            Warning::new(
                "The RTX HDR mode cannot change in place",
                "The RTX HDR activation state is fixed when the PyroWave input is opened",
                "The host can reopen the encoder; the current conversion remains until a replacement succeeds.",
            )
            .for_operation("pyrowave.control", FailureAction::UseFallback),
        );
        return Ok(ControlResult::Reopen);
    }
    settings.write_tuning(&mut config.tuning)?;
    Ok(decision.fulfill(ControlResult::Applied))
}

fn interrupted() -> EncoderError {
    EncoderError::new(
        EncoderErrorKind::Interrupted,
        "This PyroWave encoder instance is no longer accepting operations",
    )
}

fn check_format(config: &EncoderConfig) -> EncoderResult<()> {
    RtxHdrSettings::from_tuning(&config.tuning)?;
    if config.tuning.get("pyrowave") == Some(&TuningValue::Bool(false)) {
        return Err(incompatible("The saved host settings disable PyroWave"));
    }
    if config.codec != Codec::PyroWave || !candidate().inputs.contains(&config.input) {
        return Err(incompatible(
            "The requested codec or input route cannot be used with PyroWave",
        ));
    }
    if config.width > 16384
        || config.height > 16384
        || u64::from(config.width) * u64::from(config.height) > 8192 * 4320
        || (config.chroma == Chroma::Yuv420
            && (!config.width.is_multiple_of(2) || !config.height.is_multiple_of(2)))
    {
        return Err(incompatible(
            "The output geometry exceeds the supported PyroWave frame layout",
        ));
    }
    if config.color.space == ColorSpace::Bt2020Pq && config.bit_depth != BitDepth::Ten {
        return Err(incompatible("PyroWave PQ requires ten-bit output"));
    }
    if config.intra_refresh || config.max_reference_frames > 1 || config.slices_per_frame != 1 {
        return Err(incompatible(
            "PyroWave is intra-only and has no configurable slices or reference frames",
        ));
    }
    if let FrameKind::Cpu(format) = config.input {
        let planar = match format {
            PixelFormat::Nv12 | PixelFormat::I420 => Some((BitDepth::Eight, Chroma::Yuv420)),
            PixelFormat::I444 => Some((BitDepth::Eight, Chroma::Yuv444)),
            PixelFormat::P010 | PixelFormat::I420P10 => Some((BitDepth::Ten, Chroma::Yuv420)),
            PixelFormat::I444P10 => Some((BitDepth::Ten, Chroma::Yuv444)),
            _ => None,
        };
        if planar.is_some_and(|layout| layout != (config.bit_depth, config.chroma))
            || (config.color.space == ColorSpace::Bt2020Pq
                && matches!(format, PixelFormat::Rgba8 | PixelFormat::Bgra8))
        {
            return Err(incompatible(
                "The CPU format cannot produce the negotiated PyroWave bit depth and chroma",
            ));
        }
    }
    Ok(())
}

fn selected_adapter(config: &EncoderConfig) -> EncoderResult<Adapter> {
    let Some(adapter) = config.adapter.as_deref() else {
        return Ok(Adapter::Default);
    };
    if let Some(uuid) = adapter.strip_prefix("uuid:").and_then(hex_adapter) {
        return Ok(Adapter::Uuid(uuid));
    }
    #[cfg(target_os = "linux")]
    if adapter.starts_with("/dev/dri/renderD") {
        // The Linux import helper re-verifies the exact DRM identity before accepting frames.
        return crate::linux::render_node_identity(adapter)
            .map(Adapter::DrmRenderNode)
            .map_err(unavailable);
    }
    #[cfg(target_os = "windows")]
    if let Some(luid) = dxgi_adapter(adapter) {
        return Ok(Adapter::Luid(luid));
    }
    Err(incompatible(
        "The selected adapter must identify a supported Vulkan UUID, DRM render node, or DXGI LUID",
    ))
}

#[cfg(any(target_os = "windows", test))]
fn dxgi_adapter(adapter: &str) -> Option<[u8; 8]> {
    if let Some(value) = adapter.strip_prefix("luid:") {
        return hex_adapter(value);
    }
    let (high, low) = adapter.strip_prefix("dxgi:")?.split_once(':')?;
    let high = u32::from_be_bytes(hex_adapter(high)?);
    let low = u32::from_be_bytes(hex_adapter(low)?);
    // VkPhysicalDeviceIDProperties::deviceLUID stores the native DXGI LUID,
    // whose LowPart precedes HighPart in memory. The SDK name is high:low.
    let mut luid = [0; 8];
    luid[..4].copy_from_slice(&low.to_le_bytes());
    luid[4..].copy_from_slice(&high.to_le_bytes());
    Some(luid)
}

fn hex_adapter<const N: usize>(value: &str) -> Option<[u8; N]> {
    if !value.is_ascii() || value.len() != N * 2 {
        return None;
    }
    let mut bytes = [0; N];
    for (index, byte) in bytes.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&value[index * 2..index * 2 + 2], 16).ok()?;
    }
    Some(bytes)
}

fn set_sequence_color(header: &mut [u8], color: ColorInfo) {
    let mut word = u32::from_le_bytes(header.try_into().expect("32-bit PyroWave color word"));
    let bt2020 = matches!(color.space, ColorSpace::Bt2020 | ColorSpace::Bt2020Pq);
    let pq = color.space == ColorSpace::Bt2020Pq;
    let limited = color.range == ColorRange::Limited;
    word &= !(15 << 27);
    word |= (u32::from(bt2020) * 5 + u32::from(pq) * 2 + u32::from(limited) * 8) << 27;
    header.copy_from_slice(&word.to_le_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;
    use vibeshine_sdk::{
        encoder::{CpuFrame, CpuPlane, FrameRate, PyroWaveConfig},
        lifecycle::ProviderScope,
        logging::Diagnostic,
    };

    #[test]
    fn canonical_dxgi_identity_matches_vulkan_luid_byte_order() {
        let bytes = [0x67, 0x45, 0x23, 0x01, 0xef, 0xcd, 0xab, 0x89];
        assert_eq!(dxgi_adapter("dxgi:89abcdef:01234567"), Some(bytes));
        assert_eq!(dxgi_adapter("luid:67452301efcdab89"), Some(bytes));
        assert_eq!(dxgi_adapter("dxgi:89abcdef:1234567"), None);
        assert_eq!(dxgi_adapter("dxgi:89abcdef:01234567:00"), None);
    }

    #[cfg(target_os = "windows")]
    #[test]
    #[ignore = "requires a working system Vulkan 1.1 loader"]
    fn windows_probe_checks_capture_adapter_before_loading_encoder() {
        use vibeshine_sdk::encoder::EncoderProvider;

        let mut config = cpu_config();
        config.input = FrameKind::Native(NativeFormat::D3d11Texture(PixelFormat::Bgra8));
        config.adapter = Some("dxgi:ffffffff:ffffffff".into());
        let (warnings, recorded) = std::sync::mpsc::channel();
        let logger = Logger::with_diagnostics(move |event| {
            if let Diagnostic::Warning(warning) = event {
                warnings.send(warning.clone()).unwrap();
            }
            Ok(())
        });
        let scope = ProviderScope::new(logger);
        let provider = PyroWaveProvider::new("unused-relative-pyrowave.dll".into());
        let error = provider
            .probe(PyroWaveProvider::CANDIDATE, &config, &scope.context())
            .expect_err("a nonexistent capture adapter cannot create an encoder device");
        assert_eq!(error.kind(), EncoderErrorKind::Unsupported);
        assert_eq!(
            error.reason(),
            "No Vulkan device matches the Windows capture adapter"
        );
        let warning = recorded
            .try_recv()
            .expect("the provider explained the failed probe");
        assert_eq!(warning.operation, "pyrowave.probe");
        assert!(
            warning
                .outcome
                .contains("The host can evaluate other routes")
        );
    }

    fn cpu_config() -> EncoderConfig {
        let mut config = EncoderConfig::new(
            Codec::PyroWave,
            128,
            128,
            FrameRate {
                numerator: 60,
                denominator: 1,
            },
            40_000_000,
            FrameKind::Cpu(PixelFormat::Bgra8),
        );
        config.pyrowave = Some(PyroWaveConfig {
            wire_bitrate_bps: 50_000_000,
            packet_size: 1392,
            frame_header_bytes: 8,
            min_parity_shards: 2,
            critical_fec_percentage: 0,
            framing: PyroWaveFraming::LengthPrefixed,
            peer_link_bps: 0,
            peer_pace_bps: 0,
        });
        config
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn cpu_session_lifecycle_with_controlled_native_device() {
        use vibeshine::stream_layers::VideoLayer;
        use vibeshine_sdk::{
            lifecycle::contract::{self, Fixture},
            stream::{ProviderResult, VideoProvider},
        };

        struct Backend(Session, Fixture);
        impl VideoProvider<EncoderFrame> for Backend {
            type Output = AccessUnit;
            fn encode(
                &mut self,
                frame: EncoderFrame,
                decision: &mut Decision,
            ) -> ProviderResult<Option<AccessUnit>> {
                if let Err(error) = self.1.operate() {
                    *decision = Decision::explained(
                        &self.1.logger(),
                        Warning::new(
                            "Could not submit the test frame",
                            &error.to_string(),
                            "The encoder did not accept a frame.",
                        )
                        .for_operation("pyrowave.submit", FailureAction::FailOperation),
                    );
                    return Err(error.into());
                }
                assert!(matches!(
                    self.0.submit_reported(frame, decision)?,
                    SubmitResult::Accepted
                ));
                Ok(self.0.poll()?)
            }
            fn cleanup(&mut self) -> CleanupResult {
                self.0.cleanup()?;
                self.1.cleanup()
            }
        }
        let _guard = Encoder::fake_test_lock();
        contract::verify(std::time::Duration::from_secs(1), |fixture| {
            let layer = VideoLayer::start_with_context(fixture.logger(), move |ctx| {
                fixture.prepare_with_cleanup_hook(&ctx)?;
                let config = cpu_config();
                let budget = Budget::new(config.frame_rate, config.pyrowave.as_ref().unwrap())?;
                let encoder = Encoder::fake_for_test(&ctx);
                let session = Session::with_encoder(&config, &ctx, budget, encoder)?;
                fixture.start()?;
                Ok(Backend(session, fixture))
            })
            .map_err(|e| e.to_string())?;
            let unit = layer
                .encode(test_cpu_frame(41))
                .and_then(|pending| pending.wait())
                .map_err(|e| e.to_string())?
                .expect("accepted frame has output");
            assert_eq!((unit.sequence, unit.timestamp_ns), (41, 41_000));
            assert!(unit.keyframe && unit.pyrowave.is_some() && !unit.bytes.is_empty());
            Ok(())
        });
    }

    fn test_cpu_frame(sequence: u64) -> EncoderFrame {
        EncoderFrame::Cpu(CpuFrame {
            width: 128,
            height: 128,
            format: PixelFormat::Bgra8,
            sequence,
            timestamp_ns: sequence * 1000,
            color: Some(ColorInfo {
                space: ColorSpace::Srgb,
                range: ColorRange::Full,
                hdr: None,
            }),
            bytes: vec![0; 128 * 128 * 4],
            planes: vec![CpuPlane {
                offset: 0,
                stride: 128 * 4,
            }],
        })
    }

    #[test]
    fn a_frame_below_the_minimum_budget_is_returned_unaccepted() {
        let frame = test_cpu_frame(19);
        let SubmitResult::Busy(EncoderFrame::Cpu(returned)) =
            frame_for_budget(frame, 15).break_value().unwrap()
        else {
            panic!("a frame that cannot fit the wire allowance must stay with the host");
        };
        assert_eq!((returned.sequence, returned.timestamp_ns), (19, 19000));
        let returned = frame_for_budget(EncoderFrame::Cpu(returned), 16)
            .continue_value()
            .unwrap();
        assert_eq!(returned.sequence(), 19);
    }

    #[test]
    fn first_frame_busy_admission_recovers_from_a_low_bitrate_update() {
        let config = cpu_config();
        config.validate().unwrap();
        let mut budget = Budget::new(config.frame_rate, config.pyrowave.as_ref().unwrap()).unwrap();
        assert!(budget.bytes_per_frame() >= 16);

        // Simulate SetBitrate before the first submission of a valid session.
        // The host lowers both configured rates and preserves their ordering.
        let mut updated = config.clone();
        updated.bitrate_bps = 80_000;
        updated.pyrowave.as_mut().unwrap().wire_bitrate_bps = 80_000;
        updated.validate().unwrap();
        budget.set_bitrate(80_000);
        let start = Instant::now();
        let prior = budget.frame_budget();
        let frame = test_cpu_frame(23);
        let frame = match frame_for_budget(frame, budget.on_frame(start, None)) {
            ControlFlow::Break(SubmitResult::Busy(frame)) => frame,
            _ => panic!("a sub-minimum frame must remain unaccepted"),
        };
        budget.restore_frame_budget(prior);

        let retry = start + std::time::Duration::from_millis(170);
        let frame = frame_for_budget(frame, budget.on_frame(retry, None))
            .continue_value()
            .expect("elapsed low-budget time should admit the same frame");
        assert_eq!(frame.sequence(), 23);
        budget.accept_frame(None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn session_submit_keeps_startup_budget_until_a_frame_is_accepted() {
        let _fake_encoder_guard = Encoder::fake_test_lock();
        let scope = ProviderScope::new(Logger::new(|_| Ok(())));
        let context = scope.context();
        let config = cpu_config();
        config.validate().unwrap();
        check_format(&config).unwrap();
        let budget = Budget::new(config.frame_rate, config.pyrowave.as_ref().unwrap()).unwrap();
        let encoder = Encoder::fake_for_test(&context);
        let mut session = Session::with_encoder(&config, &context, budget, encoder).unwrap();
        assert_eq!(
            session.control(EncoderControl::SetBitrate(80_000)).unwrap(),
            ControlResult::Applied
        );

        let start = Instant::now();
        session.test_now = Some(start);
        let frame = match session.submit(test_cpu_frame(31)).unwrap() {
            SubmitResult::Busy(frame) => frame,
            SubmitResult::Accepted => panic!("a sub-minimum frame must stay with the host"),
        };
        assert_eq!(frame.sequence(), 31);
        assert_eq!(Encoder::fake_encode_calls(), 0);

        // Model separate frame attempts after Busy deadlines. Only a retained
        // first-wait anchor accumulates allowance across these submissions.
        session.test_now = Some(start + std::time::Duration::from_millis(50));
        let frame = match session.submit(test_cpu_frame(32)).unwrap() {
            SubmitResult::Busy(frame) => frame,
            SubmitResult::Accepted => panic!("the first retry still has a sub-minimum budget"),
        };
        assert_eq!(frame.sequence(), 32);
        assert_eq!(Encoder::fake_encode_calls(), 0);

        session.test_now = Some(start + std::time::Duration::from_millis(100));
        let frame = match session.submit(test_cpu_frame(33)).unwrap() {
            SubmitResult::Busy(frame) => frame,
            SubmitResult::Accepted => panic!("the second retry still has a sub-minimum budget"),
        };
        assert_eq!(frame.sequence(), 33);
        assert_eq!(Encoder::fake_encode_calls(), 0);

        session.test_now = Some(start + std::time::Duration::from_millis(170));
        let EncoderFrame::Cpu(mut malformed) = test_cpu_frame(34) else {
            unreachable!();
        };
        malformed.bytes.clear();
        let mut decision = Decision::fulfilled();
        let error = match session.submit_reported(EncoderFrame::Cpu(malformed), &mut decision) {
            Err(error) => error,
            Ok(_) => panic!("an invalid CPU frame must not be accepted"),
        };
        assert_eq!(error.kind(), EncoderErrorKind::InvalidInput);
        assert_eq!(
            decision.disposition(),
            Disposition::Changed(FailureAction::FailOperation)
        );
        assert_eq!(decision.explanation().unwrap().reason, error.reason());
        assert!(session.poll().unwrap().is_none());
        assert_eq!(Encoder::fake_encode_calls(), 0);

        // The invalid submission was not accepted, so it must not replace the
        // startup anchor with a more recent `last_frame` timestamp.
        session.test_now = Some(start + std::time::Duration::from_millis(171));
        assert!(matches!(
            session
                .submit_reported(test_cpu_frame(35), &mut decision)
                .unwrap(),
            SubmitResult::Accepted
        ));
        assert_eq!(decision, Decision::fulfilled());
        assert_eq!(Encoder::fake_encode_calls(), 1);
        let output = session.poll().unwrap().expect("accepted frame has output");
        assert_eq!((output.sequence, output.timestamp_ns), (35, 35_000));
        assert!(output.keyframe);
        assert_eq!(u32::from_le_bytes(output.bytes[..4].try_into().unwrap()), 1);
        assert_eq!(
            u32::from_le_bytes(output.bytes[4..8].try_into().unwrap()),
            16
        );
        let sequence_metadata = u32::from_le_bytes(output.bytes[12..16].try_into().unwrap());
        assert_eq!(sequence_metadata & 0x00ff_ffff, 1);
        assert_eq!(sequence_metadata & 0x0700_0000, 0);
        assert_eq!(output.bytes.len(), 24);
        let pyrowave = output
            .pyrowave
            .expect("PyroWave metadata accompanies output");
        assert_eq!(pyrowave.critical_bytes, 0);
        assert_eq!(pyrowave.detail_fec_percentage, 0);
        assert_eq!(pyrowave.frame_wire_budget, 0);
        assert!(session.poll().unwrap().is_none());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn low_budget_outcome_survives_dropped_warning_and_recovers_after_bitrate_control() {
        use vibeshine_sdk::outcome::Completion;

        let _fake_encoder_guard = Encoder::fake_test_lock();
        fn assert_low_budget_warning(warning: &Warning) {
            assert_eq!(
                warning.warning,
                "PyroWave frame output is temporarily unavailable"
            );
            assert_eq!(
                warning.reason,
                "The current frame allowance cannot carry the PyroWave header and a block"
            );
            assert_eq!(
                warning.outcome,
                "Frame output resumes when the video wire allowance can carry an encoded frame."
            );
            assert_eq!(warning.operation, "pyrowave.submit");
            assert_eq!(warning.action, FailureAction::Degrade);
        }

        let (send, receive) = std::sync::mpsc::channel();
        let scope = ProviderScope::new(Logger::with_diagnostics(move |event| {
            if let Diagnostic::Warning(warning) = event {
                send.send(warning.clone()).unwrap();
            }
            Err(std::io::ErrorKind::BrokenPipe.into())
        }));
        let context = scope.context();
        let config = cpu_config();
        config.validate().unwrap();
        let budget = Budget::new(config.frame_rate, config.pyrowave.as_ref().unwrap()).unwrap();
        let encoder = Encoder::fake_for_test(&context);
        let mut session = Session::with_encoder(&config, &context, budget, encoder).unwrap();
        assert_eq!(
            session
                .control(EncoderControl::SetBitrate(800_000))
                .unwrap(),
            ControlResult::Applied
        );

        let start = Instant::now();
        let submit = |session: &mut Session, sequence| {
            Completion::run(|decision| session.submit_reported(test_cpu_frame(sequence), decision))
        };
        session.test_now = Some(start);
        let accepted = submit(&mut session, 41);
        assert!(matches!(accepted.result.unwrap(), SubmitResult::Accepted));
        assert_eq!(accepted.decision, Decision::fulfilled());
        assert_eq!(session.poll().unwrap().unwrap().sequence, 41);
        assert_eq!(receive.try_iter().count(), 0);

        session.test_now = Some(start + std::time::Duration::from_millis(1));
        let busy = submit(&mut session, 42);
        assert!(
            matches!(busy.result.unwrap(), SubmitResult::Busy(frame) if frame.sequence() == 42)
        );
        assert!(session.poll().unwrap().is_none());
        let warning = receive.try_recv().unwrap();
        assert_low_budget_warning(&warning);
        assert_eq!(busy.decision.explanation(), Some(&warning));
        busy.decision.validate().unwrap();
        assert!(receive.try_recv().is_err());

        // The control observes the restored nominal budget, but the next
        // actual attempt still falls below 16 bytes and must not re-log.
        assert_eq!(
            session
                .control(EncoderControl::SetBitrate(800_000))
                .unwrap(),
            ControlResult::Applied
        );
        assert_eq!(receive.try_iter().count(), 0);
        session.test_now = Some(start + std::time::Duration::from_millis(2));
        let retry = submit(&mut session, 43);
        assert!(
            matches!(retry.result.unwrap(), SubmitResult::Busy(frame) if frame.sequence() == 43)
        );
        assert_eq!(retry.decision, busy.decision);
        assert_eq!(receive.try_iter().count(), 0);

        session.test_now = Some(start + std::time::Duration::from_millis(170));
        let recovered = submit(&mut session, 44);
        assert!(matches!(recovered.result.unwrap(), SubmitResult::Accepted));
        assert_eq!(recovered.decision, Decision::fulfilled());
        let frame = session.poll().unwrap().expect("recovered frame has output");
        assert_eq!((frame.sequence, frame.timestamp_ns), (44, 44_000));
        assert!(!frame.bytes.is_empty());
        assert_eq!(receive.try_iter().count(), 0);

        session.test_now = Some(start + std::time::Duration::from_millis(171));
        let busy_again = submit(&mut session, 45);
        assert!(matches!(busy_again.result.unwrap(), SubmitResult::Busy(_)));
        assert_eq!(busy_again.decision, busy.decision);
        let warning = receive.try_recv().unwrap();
        assert_low_budget_warning(&warning);
        assert!(receive.try_recv().is_err());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn unsupported_control_explanation_survives_a_dropped_log_and_allows_the_next_control() {
        let _fake_encoder_guard = Encoder::fake_test_lock();
        let (send, warnings) = std::sync::mpsc::channel();
        let logger = Logger::with_diagnostics(move |event| {
            if let Diagnostic::Warning(warning) = event {
                send.send(warning.clone()).unwrap();
            }
            Err(std::io::ErrorKind::BrokenPipe.into())
        });
        let scope = ProviderScope::new(logger.clone());
        let context = scope.context();
        let config = cpu_config();
        let budget = Budget::new(config.frame_rate, config.pyrowave.as_ref().unwrap()).unwrap();
        let encoder = Encoder::fake_for_test(&context);
        let mut session = Session::with_encoder(&config, &context, budget, encoder).unwrap();
        let metadata =
            EncoderControl::SetHdrMetadata(RtxHdrSettings::default().mastering_metadata());
        let mut decision = Decision::default();
        for _ in 0..2 {
            assert_eq!(
                session
                    .control_reported(metadata, &logger, &mut decision)
                    .unwrap(),
                ControlResult::Unsupported
            );
            decision.validate().unwrap();
        }
        let warning = warnings.try_recv().unwrap();
        assert_eq!(decision.explanation(), Some(&warning));
        assert!(warning.reason.contains("outside the bitstream"));
        assert!(warnings.try_recv().is_err());
        assert_eq!(
            session
                .control_reported(EncoderControl::RequestKeyframe, &logger, &mut decision)
                .unwrap(),
            ControlResult::Applied
        );
        assert_eq!(decision, Decision::fulfilled());
        assert!(warnings.try_recv().is_err());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn bitrate_control_does_not_warn_from_a_stale_frame_interval() {
        let _fake_encoder_guard = Encoder::fake_test_lock();
        let (send, receive) = std::sync::mpsc::channel();
        let scope = ProviderScope::new(Logger::with_diagnostics(move |event| {
            if let Diagnostic::Warning(warning) = event {
                send.send(warning.clone()).unwrap();
            }
            Ok(())
        }));
        let context = scope.context();
        let config = cpu_config();
        config.validate().unwrap();
        let budget = Budget::new(config.frame_rate, config.pyrowave.as_ref().unwrap()).unwrap();
        let encoder = Encoder::fake_for_test(&context);
        let mut session = Session::with_encoder(&config, &context, budget, encoder).unwrap();

        let start = Instant::now();
        session.test_now = Some(start);
        assert!(matches!(
            session.submit(test_cpu_frame(51)).unwrap(),
            SubmitResult::Accepted
        ));
        session.poll().unwrap().expect("initial frame has output");

        // The stored frame interval is still nominal, but ten seconds have
        // elapsed and the next actual submit will have enough allowance.
        session.test_now = Some(start + std::time::Duration::from_secs(10));
        assert_eq!(
            session.control(EncoderControl::SetBitrate(8_000)).unwrap(),
            ControlResult::Applied
        );
        assert_eq!(receive.try_iter().count(), 0);
        assert!(matches!(
            session.submit(test_cpu_frame(52)).unwrap(),
            SubmitResult::Accepted
        ));
        session
            .poll()
            .unwrap()
            .expect("elapsed allowance admits output");
        assert_eq!(receive.try_iter().count(), 0);
    }

    #[test]
    fn disabled_encoder_reports_local_warning_before_returning() {
        use std::sync::mpsc;
        use vibeshine_sdk::encoder::EncoderProvider;

        let (send, receive) = mpsc::channel();
        let scope = ProviderScope::new(Logger::with_diagnostics(move |event| {
            if let Diagnostic::Warning(warning) = event {
                send.send(warning.clone()).unwrap();
            }
            Err(std::io::Error::other("test logger unavailable"))
        }));
        let mut config = cpu_config();
        config
            .tuning
            .insert("pyrowave".into(), TuningValue::Bool(false));
        let provider = PyroWaveProvider::new("relative/library".into());
        let error = provider
            .probe(PyroWaveProvider::CANDIDATE, &config, &scope.context())
            .unwrap_err();
        assert_eq!(error.kind(), EncoderErrorKind::Unsupported);
        let warning = receive.try_recv().unwrap();
        assert_eq!(warning.operation, "pyrowave.probe");
        assert!(warning.reason.contains("settings disable PyroWave"));
        assert!(warning.outcome.contains("host can evaluate other routes"));
    }

    #[test]
    fn header_color_limits_are_explained_without_changing_negotiation() {
        use std::sync::{Arc, Mutex};

        let warnings = Arc::new(Mutex::new(Vec::new()));
        let logger = Logger::with_diagnostics({
            let warnings = Arc::clone(&warnings);
            move |event| {
                if let Diagnostic::Warning(warning) = event {
                    warnings.lock().unwrap().push(warning.clone());
                }
                Err(std::io::Error::other("test logger unavailable"))
            }
        });
        for (space, expected_bits) in [
            (ColorSpace::Srgb, 0_u32),
            (ColorSpace::Bt601, 0),
            (ColorSpace::Bt709, 0),
            (ColorSpace::Bt2020, 5),
            (ColorSpace::Bt2020Pq, 7),
        ] {
            warn_sequence_color(&logger, space);
            let mut header = 0_u32.to_le_bytes();
            set_sequence_color(
                &mut header,
                ColorInfo {
                    space,
                    range: ColorRange::Limited,
                    hdr: None,
                },
            );
            assert_eq!((u32::from_le_bytes(header) >> 27) & 15, expected_bits | 8);
        }
        let warnings = warnings.lock().unwrap();
        assert_eq!(warnings.len(), 2);
        assert!(warnings[0].reason.contains("sRGB transfer"));
        assert!(warnings[1].reason.contains("BT.601"));
        for warning in warnings.iter() {
            assert_eq!(warning.operation, "pyrowave.open");
            assert_eq!(warning.action, FailureAction::Degrade);
            assert!(warning.outcome.contains("retains the negotiated color"));
            assert!(warning.outcome.contains("header alone"));
        }
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn dma_buf_pq_switches_desktop_and_game_without_reopening() {
        let mut config = cpu_config();
        config.input = FrameKind::DmaBuf;
        config.color.space = ColorSpace::Bt2020Pq;
        config.bit_depth = BitDepth::Ten;
        let logger = Logger::stderr("focus");
        for enabled in [false, true, false, true] {
            let settings = RtxHdrSettings { enabled, sdr_brightness: 80, ..Default::default() };
            let mut decision = Decision::default();
            assert_eq!(
                update_rtx_hdr(&mut config, false, settings, &logger, &mut decision).unwrap(),
                ControlResult::Applied
            );
            assert_eq!(RtxHdrSettings::from_tuning(&config.tuning).unwrap(), settings);
            assert_eq!(decision, Decision::fulfilled());
        }
    }

    #[test]
    fn rtx_activation_changes_warn_before_requesting_reopen() {
        use std::sync::{Arc, Mutex};

        let warnings = Arc::new(Mutex::new(Vec::new()));
        let logger = Logger::with_diagnostics({
            let warnings = Arc::clone(&warnings);
            move |event| {
                if let Diagnostic::Warning(warning) = event {
                    warnings.lock().unwrap().push(warning.clone());
                }
                // A diagnostic delivery failure must not change the control outcome.
                Err(std::io::Error::other("test logger unavailable"))
            }
        });
        let mut config = cpu_config();
        config.color.space = ColorSpace::Bt2020Pq;
        config.bit_depth = BitDepth::Ten;
        let enabled = RtxHdrSettings {
            enabled: true,
            ..Default::default()
        };
        let disabled = RtxHdrSettings::default();

        for (previous, requested) in [(disabled, enabled), (enabled, disabled)] {
            previous.write_tuning(&mut config.tuning).unwrap();
            let saved = config.tuning.clone();
            let mut decision = Decision::default();
            assert_eq!(
                update_rtx_hdr(&mut config, false, requested, &logger, &mut decision).unwrap(),
                ControlResult::Reopen
            );
            decision.validate().unwrap();
            assert_eq!(decision.explanation(), warnings.lock().unwrap().last());
            assert_eq!(
                config.tuning, saved,
                "the old encoder stays configured until replacement"
            );
        }

        let warnings = warnings.lock().unwrap();
        assert_eq!(warnings.len(), 2);
        for warning in warnings.iter() {
            assert_eq!(warning.operation, "pyrowave.control");
            assert_eq!(warning.action, FailureAction::UseFallback);
            assert!(warning.reason.contains("activation state"));
            assert!(warning.outcome.contains("reopen the encoder"));
            assert!(warning.outcome.contains("replacement succeeds"));
        }
    }

    #[test]
    fn rtx_parameter_update_applies_without_reopen_or_warning() {
        use std::sync::{Arc, Mutex};

        let warnings = Arc::new(Mutex::new(Vec::new()));
        let logger = Logger::with_diagnostics({
            let warnings = Arc::clone(&warnings);
            move |event| {
                if let Diagnostic::Warning(warning) = event {
                    warnings.lock().unwrap().push(warning.clone());
                }
                Ok(())
            }
        });
        let mut config = cpu_config();
        config.color.space = ColorSpace::Bt2020Pq;
        config.bit_depth = BitDepth::Ten;
        let initial = RtxHdrSettings {
            enabled: true,
            ..Default::default()
        };
        initial.write_tuning(&mut config.tuning).unwrap();
        let updated = RtxHdrSettings {
            peak_brightness: 1500,
            ..initial
        };
        let mut decision = Decision::default();
        assert_eq!(
            update_rtx_hdr(&mut config, false, updated, &logger, &mut decision).unwrap(),
            ControlResult::Applied
        );
        assert_eq!(decision, Decision::fulfilled());
        assert_eq!(
            RtxHdrSettings::from_tuning(&config.tuning).unwrap(),
            updated
        );
        assert!(warnings.lock().unwrap().is_empty());
    }

    #[cfg(target_os = "windows")]
    #[test]
    #[ignore = "requires Windows GPU access, exact DXGI adapter, and the pinned PyroWave library"]
    fn actual_high_priority_d3d12_decodes_known_image() {
        let path = std::env::var_os("VIBESHINE_PYROWAVE_LIBRARY")
            .expect("provide the pinned native PyroWave library");
        let scope = ProviderScope::new(Logger::stderr("pyrowave-d3d12-test"));
        let mut config = cpu_config();
        config.input = FrameKind::Native(NativeFormat::D3d11Texture(PixelFormat::Bgra8));
        config.adapter = Some(
            std::env::var("VIBESHINE_TEST_PYROWAVE_ADAPTER")
                .expect("provide the DXGI adapter as dxgi:<high>:<low>"),
        );
        let mut session = Session::open(Path::new(&path), &config, &scope.context()).unwrap();
        session.verify().unwrap();
        let Input::D3d(input) = &session.input else {
            panic!("expected D3D12 input")
        };
        assert!(
            input.selected_high_priority_d3d12(),
            "the test must use the high-priority queue"
        );
        let mut frame = EncoderFrame::Native(input.test_source(&config).unwrap());
        let deadline = Instant::now() + std::time::Duration::from_secs(1);
        while let SubmitResult::Busy(pending) = session.submit(frame).unwrap() {
            assert!(Instant::now() < deadline, "the D3D12 input remained busy");
            frame = pending;
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        let unit = session.poll().unwrap().expect("real D3D12 output");
        assert!(unit.keyframe);
        let Input::D3d(input) = &session.input else {
            unreachable!()
        };
        assert!(
            input.selected_high_priority_d3d12(),
            "encoding switched to another route"
        );
        for sample in session.decode_luma_for_test(&unit) {
            assert!(
                sample.abs_diff(127) <= 5,
                "unexpected decoded luma {sample}"
            );
        }
    }

    #[cfg(target_os = "windows")]
    #[test]
    #[ignore = "requires Windows GPU access, exact DXGI adapter, and the pinned PyroWave library"]
    fn actual_d3d11_scrgb_sdr_decodes_letterboxed_luma() {
        let path = std::env::var_os("VIBESHINE_PYROWAVE_LIBRARY")
            .expect("provide the pinned native PyroWave library");
        let scope = ProviderScope::new(Logger::stderr("pyrowave-d3d11-scrgb-test"));
        let mut config = cpu_config();
        config.input = FrameKind::Native(NativeFormat::D3d11Texture(PixelFormat::Rgba16Float));
        config.adapter = Some(
            std::env::var("VIBESHINE_TEST_PYROWAVE_ADAPTER")
                .expect("provide the DXGI adapter as dxgi:<high>:<low>"),
        );
        let mut session = Session::open(Path::new(&path), &config, &scope.context()).unwrap();
        let Input::D3d(input) = &mut session.input else {
            unreachable!()
        };
        input.force_d3d11_for_test(&config).unwrap();
        let mut smaller = config.clone();
        smaller.width /= 2;
        let frame = EncoderFrame::Native(input.test_source(&smaller).unwrap());
        assert!(matches!(
            session.submit(frame).unwrap(),
            SubmitResult::Accepted
        ));
        let unit = session
            .poll()
            .unwrap()
            .expect("real D3D11 color conversion output");
        let luma = session.decode_luma_for_test(&unit);
        let midpoint = (config.width * config.height / 2) as usize;
        // Black bars use narrow-range Y'=16. Linear 0.25 through the sRGB curve
        // is approximately 0.5371, or narrow-range Y'=134 in eight bits.
        assert!(
            luma[midpoint + 8].abs_diff(16) <= 6,
            "unexpected bar luma {}",
            luma[midpoint + 8]
        );
        assert!(
            luma[midpoint + 64].abs_diff(134) <= 6,
            "unexpected picture luma {}",
            luma[midpoint + 64]
        );
    }

    #[cfg(target_os = "windows")]
    #[test]
    #[ignore = "requires Windows NVIDIA GPU, Canary TrueHDR shim/runtime, and the pinned PyroWave library"]
    fn actual_d3d11_truehdr_decodes_synthesized_pq() {
        use std::time::Duration;

        let path = std::env::var_os("VIBESHINE_PYROWAVE_LIBRARY")
            .expect("provide the pinned native PyroWave library");
        let scope = ProviderScope::new(Logger::stderr("pyrowave-d3d11-truehdr-test"));
        let mut config = cpu_config();
        config.input = FrameKind::Native(NativeFormat::D3d11Texture(PixelFormat::Bgra8));
        config.adapter = Some(
            std::env::var("VIBESHINE_TEST_PYROWAVE_ADAPTER")
                .expect("provide the NVIDIA adapter as dxgi:<high>:<low>"),
        );
        config.color.space = ColorSpace::Bt2020Pq;
        config.bit_depth = BitDepth::Ten;
        RtxHdrSettings {
            enabled: true,
            peak_brightness: 1500,
            ..Default::default()
        }
        .write_tuning(&mut config.tuning)
        .unwrap();
        let mut session = Session::open(Path::new(&path), &config, &scope.context()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(12);
        let mut decision = Decision::default();
        let decoded = loop {
            let Input::D3d(input) = &session.input else {
                unreachable!()
            };
            let frame = EncoderFrame::Native(input.test_source(&config).unwrap());
            assert!(matches!(
                session.submit_reported(frame, &mut decision).unwrap(),
                SubmitResult::Accepted
            ));
            let unit = session.poll().unwrap().expect("encoded HDR frame");
            let Input::D3d(input) = &session.input else {
                unreachable!()
            };
            if input.test_rtx_active() {
                assert_eq!(decision, Decision::fulfilled());
                break session.decode_luma_for_test(&unit);
            }
            decision.validate().unwrap();
            let warning = decision.explanation().unwrap();
            assert_eq!(warning.action, FailureAction::Degrade);
            assert!(warning.outcome.contains("neutral SDR-to-PQ conversion"));
            assert!(
                Instant::now() < deadline,
                "RTX HDR stayed on neutral SDR-to-PQ"
            );
            std::thread::sleep(Duration::from_millis(25));
        };
        assert_eq!(decoded.len(), (config.width * config.height * 2) as usize);
        let samples = decoded
            .chunks_exact(2)
            .map(|bytes| u16::from_le_bytes([bytes[0], bytes[1]]));
        assert!(samples.clone().all(|sample| sample <= 1023));
        assert!(samples.into_iter().any(|sample| sample > 64));
    }

    #[test]
    #[ignore = "requires the core encode-check PyroWave output and a usable Vulkan device"]
    fn actual_core_encode_check_output_decodes() {
        let path = std::env::var_os("VIBESHINE_PYROWAVE_LIBRARY")
            .expect("provide the pinned native PyroWave library");
        let frame_path = std::env::var_os("VIBESHINE_TEST_ENCODER_OUTPUT")
            .expect("provide the output from the synthetic PyroWave encode-check");
        let scope = ProviderScope::new(Logger::stderr("pyrowave-cli-decode-test"));
        let mut config = cpu_config();
        config.width = 320;
        config.height = 180;
        config.adapter = std::env::var("VIBESHINE_TEST_PYROWAVE_ADAPTER").ok();
        let session = Session::open(Path::new(&path), &config, &scope.context()).unwrap();
        let luma = session.decode_luma_for_test(&AccessUnit {
            bytes: std::fs::read(frame_path).unwrap(),
            sequence: 1,
            timestamp_ns: 16_666_667,
            keyframe: true,
            after_reference_invalidation: false,
            pyrowave: None,
        });
        assert_eq!(luma.len(), 320 * 180);
        // The CLI fixture increases red to the right and green down the frame.
        assert!(luma[150 * 320 + 290] > luma[20 * 320 + 25] + 120);
    }

    #[test]
    #[ignore = "requires Canary's native PyroWave 1.0 library and a usable Vulkan device"]
    fn actual_cpu_session_decodes_known_image() {
        let path = std::env::var_os("VIBESHINE_PYROWAVE_LIBRARY")
            .expect("provide a native PyroWave 1.0 library");
        let scope = ProviderScope::new(Logger::stderr("pyrowave-test"));
        let mut config = cpu_config();
        config.adapter = std::env::var("VIBESHINE_TEST_PYROWAVE_ADAPTER").ok();
        let mut session = Session::open(Path::new(&path), &config, &scope.context()).unwrap();
        session.verify().unwrap();
        let frame = CpuFrame {
            width: config.width,
            height: config.height,
            format: PixelFormat::Bgra8,
            color: Some(ColorInfo {
                space: ColorSpace::Srgb,
                range: ColorRange::Full,
                hdr: None,
            }),
            sequence: 19,
            timestamp_ns: 12345,
            bytes: [130, 130, 130, 255].repeat(128 * 128),
            planes: vec![CpuPlane {
                offset: 0,
                stride: 128 * 4,
            }],
        };
        assert!(matches!(
            session.submit(EncoderFrame::Cpu(frame)).unwrap(),
            SubmitResult::Accepted
        ));
        let unit = session.poll().unwrap().unwrap();
        assert_eq!((unit.sequence, unit.timestamp_ns), (19, 12345));
        assert!(unit.keyframe);

        // sRGB 130 becomes approximately BT.709 luma code 117 after the
        // transfer conversion and limited-range Y' scaling.
        for sample in session.decode_luma_for_test(&unit) {
            assert!(
                sample.abs_diff(117) <= 3,
                "unexpected decoded luma {sample}"
            );
        }
    }
}
