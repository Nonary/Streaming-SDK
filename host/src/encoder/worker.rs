//! Isolated Linux encoder provider. Control uses the versioned interface. A
//! private media channel carries owned frames and encoded access units.
pub(crate) mod media;

use self::media::{MAX_ACCESS_UNIT_BYTES, MAX_CPU_BYTES, Media, Packet};
use super::*;
use crate::outcome::{Completion, Decision, Disposition, Violation};
use crate::{
    interfaces::{Descriptor, InterfaceError, worker},
    lifecycle::ProviderScope,
    logging::{FailureAction, Logger, Warning, worker::with_buffered_logger},
    stream::dmabuf::{DmaBufFrame, DmaBufPlane, FrameColor, GammaLut},
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{
    io::{self, Read, Write},
    os::{fd::AsFd, unix::net::UnixStream},
    time::{Duration, Instant},
};

pub const INTERFACE: &str = "vibeshine.encoder";
pub const MAJOR: u16 = 1;
pub const RTX_HDR_CONTROL_MINOR: u16 = 1;
pub const GAMMA_LUT_MINOR: u16 = 2;
pub const OUTPUT_DUE_MINOR: u16 = 3;
pub const CONTROL_OUTCOME_MINOR: u16 = 4;
/// The worker accepts sequential enumeration, a candidate probe and one
/// matching open on a single connection. Earlier workers start separately.
pub const STARTUP_HANDOFF_MINOR: u16 = 5;
const CALLER: &str = "vibeshine-core";
const REQUIRED_OPERATIONS: [&str; 7] = [
    "enumerate",
    "probe",
    "open",
    "submit",
    "poll",
    "control",
    "drain",
];
const HANDOFF: &str = "handoff";
const MEDIA_TIMEOUT: Duration = Duration::from_secs(5);

pub fn validate_descriptor(descriptor: &Descriptor) -> io::Result<()> {
    if descriptor.validate().is_ok()
        && descriptor.id == INTERFACE
        && descriptor.major == MAJOR
        && REQUIRED_OPERATIONS
            .iter()
            .all(|operation| descriptor.operations.iter().any(|name| name == operation))
    {
        Ok(())
    } else {
        Err(io::ErrorKind::InvalidData.into())
    }
}

/// Only opt into process reuse when the worker can acknowledge that the
/// probe scope has retired before the host sends the open request.
pub fn supports_startup_handoff(descriptor: &Descriptor) -> bool {
    descriptor.minor >= STARTUP_HANDOFF_MINOR
        && descriptor.operations.iter().any(|op| op == HANDOFF)
}

fn encoder_descriptor() -> Descriptor {
    Descriptor {
        id: INTERFACE.into(),
        major: MAJOR,
        minor: STARTUP_HANDOFF_MINOR,
        client_crate: Some("vibeshine-sdk".into()),
        operations: REQUIRED_OPERATIONS
            .iter()
            .chain([&HANDOFF])
            .map(|operation| (*operation).into())
            .collect(),
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct OpenRequest {
    candidate: String,
    config: EncoderConfig,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct PollRequestV3 {
    output_due: bool,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ControlRequestV4 {
    control: EncoderControl,
}

fn poll_request_output_due(request: &worker::Invocation) -> Result<bool, InterfaceError> {
    match request.decode::<PollRequestV3>() {
        Ok(request) => Ok(request.output_due),
        Err(_) => {
            request.decode::<()>()?;
            Ok(false)
        }
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
enum FrameHeader {
    Cpu {
        width: u32,
        height: u32,
        format: PixelFormat,
        color: Option<ColorInfo>,
        sequence: u64,
        timestamp_ns: u64,
        planes: Vec<CpuPlane>,
    },
    DmaBuf {
        width: u32,
        height: u32,
        fourcc: u32,
        modifier: u64,
        sequence: u64,
        timestamp_ns: u64,
        color: DmaBufColor,
        planes: Vec<DmaBufPlaneLayout>,
    },
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct DmaBufPlaneLayout {
    pitch: u32,
    offset: u32,
    fence: bool,
}

#[derive(Deserialize, Serialize)]
enum DmaBufColor {
    Unknown,
    Srgb,
    Bt2020Pq([u8; 32]),
}
impl From<FrameColor> for DmaBufColor {
    fn from(value: FrameColor) -> Self {
        match value {
            FrameColor::Unknown => Self::Unknown,
            FrameColor::Srgb => Self::Srgb,
            FrameColor::Bt2020Pq(metadata) => Self::Bt2020Pq(metadata),
        }
    }
}
impl From<DmaBufColor> for FrameColor {
    fn from(value: DmaBufColor) -> Self {
        match value {
            DmaBufColor::Unknown => Self::Unknown,
            DmaBufColor::Srgb => Self::Srgb,
            DmaBufColor::Bt2020Pq(metadata) => Self::Bt2020Pq(metadata),
        }
    }
}

const MAX_PLANES: usize = 4;
const MAX_FRAME_FDS: usize = MAX_PLANES * 2;

fn send_frame(media: &Media, frame: &EncoderFrame, deadline: Instant) -> io::Result<()> {
    match frame {
        EncoderFrame::Cpu(frame) if (1..=MAX_PLANES).contains(&frame.planes.len()) => media.send(
            &FrameHeader::Cpu {
                width: frame.width,
                height: frame.height,
                format: frame.format,
                color: frame.color,
                sequence: frame.sequence,
                timestamp_ns: frame.timestamp_ns,
                planes: frame.planes.clone(),
            },
            &frame.bytes,
            &[],
            MAX_CPU_BYTES,
            deadline,
        ),
        EncoderFrame::DmaBuf(frame) if (1..=MAX_PLANES).contains(&frame.planes.len()) => {
            let fds = frame
                .planes
                .iter()
                .flat_map(|plane| {
                    std::iter::once(plane.dma_buf.as_fd())
                        .chain(plane.acquire_fence.as_ref().map(AsFd::as_fd))
                })
                .collect::<Vec<_>>();
            let planes = frame
                .planes
                .iter()
                .map(|plane| DmaBufPlaneLayout {
                    pitch: plane.pitch,
                    offset: plane.offset,
                    fence: plane.acquire_fence.is_some(),
                })
                .collect();
            let lut = frame
                .gamma_lut
                .as_ref()
                .map(GammaLut::to_le_bytes)
                .unwrap_or_default();
            media.send(
                &FrameHeader::DmaBuf {
                    width: frame.width,
                    height: frame.height,
                    fourcc: frame.fourcc,
                    modifier: frame.modifier,
                    sequence: frame.sequence,
                    timestamp_ns: frame.timestamp_ns,
                    color: frame.color.into(),
                    planes,
                },
                &lut,
                &fds,
                GammaLut::MAX_WIRE_BYTES,
                deadline,
            )
        }
        _ => Err(io::ErrorKind::InvalidInput.into()),
    }
}

fn receive_frame(media: &Media, deadline: Instant) -> io::Result<EncoderFrame> {
    let Packet {
        metadata,
        bytes,
        fds,
    } = media.receive_with_limit(
        MAX_CPU_BYTES,
        MAX_FRAME_FDS,
        deadline,
        |metadata| match metadata {
            FrameHeader::Cpu { .. } => MAX_CPU_BYTES,
            FrameHeader::DmaBuf { .. } => GammaLut::MAX_WIRE_BYTES,
        },
    )?;
    match metadata {
        FrameHeader::Cpu {
            width,
            height,
            format,
            color,
            sequence,
            timestamp_ns,
            planes,
        } if fds.is_empty() && (1..=MAX_PLANES).contains(&planes.len()) => {
            Ok(EncoderFrame::Cpu(CpuFrame {
                width,
                height,
                format,
                color,
                sequence,
                timestamp_ns,
                bytes,
                planes,
            }))
        }
        FrameHeader::DmaBuf {
            width,
            height,
            fourcc,
            modifier,
            sequence,
            timestamp_ns,
            color,
            planes,
        } if (1..=MAX_PLANES).contains(&planes.len())
            && fds.len()
                == planes
                    .iter()
                    .map(|plane| 1 + usize::from(plane.fence))
                    .sum::<usize>() =>
        {
            let gamma_lut = if bytes.is_empty() {
                None
            } else {
                Some(GammaLut::from_le_bytes(&bytes).ok_or(io::ErrorKind::InvalidData)?)
            };
            let mut fds = fds.into_iter();
            let planes = planes
                .into_iter()
                .map(|plane| DmaBufPlane {
                    dma_buf: fds.next().expect("validated descriptor count"),
                    acquire_fence: if plane.fence { fds.next() } else { None },
                    pitch: plane.pitch,
                    offset: plane.offset,
                })
                .collect();
            Ok(EncoderFrame::DmaBuf(DmaBufFrame {
                width,
                height,
                fourcc,
                modifier,
                sequence,
                timestamp_ns,
                color: color.into(),
                gamma_lut,
                planes,
            }))
        }
        _ => Err(io::ErrorKind::InvalidData.into()),
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
enum OutputHeader {
    Pending,
    Complete,
    Output {
        sequence: u64,
        timestamp_ns: u64,
        keyframe: bool,
        after_reference_invalidation: bool,
        pyrowave: Option<PyroWaveFrame>,
    },
}

fn send_output(media: &Media, output: DrainResult, deadline: Instant) -> io::Result<()> {
    let (metadata, bytes) = match output {
        DrainResult::Pending => (OutputHeader::Pending, Vec::new()),
        DrainResult::Complete => (OutputHeader::Complete, Vec::new()),
        DrainResult::Output(unit) => (
            OutputHeader::Output {
                sequence: unit.sequence,
                timestamp_ns: unit.timestamp_ns,
                keyframe: unit.keyframe,
                after_reference_invalidation: unit.after_reference_invalidation,
                pyrowave: unit.pyrowave,
            },
            unit.bytes,
        ),
    };
    media.send(&metadata, &bytes, &[], MAX_ACCESS_UNIT_BYTES, deadline)
}

fn receive_output(media: &Media, deadline: Instant) -> io::Result<DrainResult> {
    let Packet {
        metadata, bytes, ..
    } = media.receive(MAX_ACCESS_UNIT_BYTES, 0, deadline)?;
    match metadata {
        OutputHeader::Pending if bytes.is_empty() => Ok(DrainResult::Pending),
        OutputHeader::Complete if bytes.is_empty() => Ok(DrainResult::Complete),
        OutputHeader::Output {
            sequence,
            timestamp_ns,
            keyframe,
            after_reference_invalidation,
            pyrowave,
        } if !bytes.is_empty() => Ok(DrainResult::Output(AccessUnit {
            sequence,
            timestamp_ns,
            keyframe,
            after_reference_invalidation,
            pyrowave,
            bytes,
        })),
        _ => Err(io::ErrorKind::InvalidData.into()),
    }
}

/// Trusted end of one isolated provider's media channel. After an I/O or
/// framing error, close both channels and retire the worker before trying again.
pub struct Client {
    media: Media,
    logger: Logger,
}
impl Client {
    pub fn new(socket: UnixStream) -> io::Result<Self> {
        Self::with_logger(socket, Logger::stderr(INTERFACE))
    }

    pub fn with_logger(socket: UnixStream, logger: Logger) -> io::Result<Self> {
        Ok(Self {
            media: Media::new(socket)?,
            logger,
        })
    }

    pub fn shutdown(&self) {
        self.media.shutdown();
    }

    pub fn validate_frame(frame: &EncoderFrame) -> EncoderResult<()> {
        match frame {
            EncoderFrame::Native(_) => Err(EncoderError::new(
                EncoderErrorKind::Unsupported,
                "The isolated Linux encoder takes CPU or DMA-BUF input",
            )),
            EncoderFrame::Cpu(frame) if frame.bytes.len() > MAX_CPU_BYTES => {
                Err(EncoderError::new(
                    EncoderErrorKind::InvalidInput,
                    "The CPU frame exceeds the private media byte limit",
                ))
            }
            _ => frame.validate(),
        }
    }

    pub fn enumerate(
        &self,
        stream: &mut (impl Read + Write),
    ) -> io::Result<EncoderResult<Vec<EncoderCandidate>>> {
        begin(stream, "enumerate", &())?;
        self.finish(stream, "encoder.enumerate", false)
            .map(|reply| reply.result)
    }

    pub fn probe(
        &self,
        stream: &mut (impl Read + Write),
        candidate: &str,
        config: &EncoderConfig,
    ) -> io::Result<EncoderResult<()>> {
        begin(
            stream,
            "probe",
            &OpenRequest {
                candidate: candidate.into(),
                config: config.clone(),
            },
        )?;
        self.finish(stream, "encoder.probe", false)
            .map(|reply| reply.result)
    }

    /// After a successful probe, wait for the worker to finish its scope's
    /// cleanup. Hosts should bound this separately from opening a session.
    pub fn handoff(&self, stream: &mut (impl Read + Write)) -> io::Result<EncoderResult<()>> {
        begin(stream, HANDOFF, &())?;
        self.finish(stream, "encoder.handoff", false)
            .map(|reply| reply.result)
    }

    pub fn open(
        &self,
        stream: &mut (impl Read + Write),
        candidate: &str,
        config: &EncoderConfig,
    ) -> io::Result<EncoderResult<()>> {
        begin(
            stream,
            "open",
            &OpenRequest {
                candidate: candidate.into(),
                config: config.clone(),
            },
        )?;
        self.finish(stream, "encoder.open", false)
            .map(|reply| reply.result)
    }

    pub fn submit(
        &self,
        stream: &mut (impl Read + Write),
        frame: EncoderFrame,
        deadline: Instant,
    ) -> io::Result<EncoderResult<SubmitResult>> {
        self.submit_reported(stream, frame, deadline, &mut Decision::default())
    }

    pub fn submit_reported(
        &self,
        stream: &mut (impl Read + Write),
        frame: EncoderFrame,
        deadline: Instant,
        decision: &mut Decision,
    ) -> io::Result<EncoderResult<SubmitResult>> {
        *decision = Decision::default();
        if let Err(error) = Self::validate_frame(&frame) {
            *decision = Decision::explained(
                &self.logger,
                error.warning(
                    "encoder.submit",
                    FailureAction::FailOperation,
                    "Could not submit the input frame",
                    "The isolated encoder did not receive this frame.",
                ),
            );
            return Ok(Err(error));
        }
        begin(stream, "submit", &())?;
        send_frame(&self.media, &frame, deadline)?;
        let reply = self.finish(stream, "encoder.submit", false)?;
        *decision = reply.decision;
        Ok(reply.result.map(|accepted: bool| {
            if accepted {
                SubmitResult::Accepted
            } else {
                SubmitResult::Busy(frame)
            }
        }))
    }

    pub fn poll(
        &self,
        stream: &mut (impl Read + Write),
        deadline: Instant,
    ) -> io::Result<EncoderResult<Option<AccessUnit>>> {
        match self.output(stream, "poll", deadline)? {
            Ok(DrainResult::Output(unit)) => Ok(Ok(Some(unit))),
            Ok(DrainResult::Pending) => Ok(Ok(None)),
            Ok(DrainResult::Complete) => Err(io::ErrorKind::InvalidData.into()),
            Err(error) => Ok(Err(error)),
        }
    }

    /// Poll and query output readiness in the same bounded worker exchange.
    /// Available to isolated encoder protocol version 1.3.
    pub fn poll_with_due(
        &self,
        stream: &mut (impl Read + Write),
        deadline: Instant,
    ) -> io::Result<EncoderResult<(Option<AccessUnit>, bool)>> {
        begin(stream, "poll", &PollRequestV3 { output_due: true })?;
        let output = receive_output(&self.media, deadline)?;
        let supplied = matches!(output, DrainResult::Output(_));
        match self
            .finish::<bool>(stream, "encoder.poll", supplied)?
            .result
        {
            Ok(output_due) => match output {
                DrainResult::Output(unit) => Ok(Ok((Some(unit), false))),
                DrainResult::Pending => Ok(Ok((None, output_due))),
                DrainResult::Complete => Err(io::ErrorKind::InvalidData.into()),
            },
            Err(error) => Ok(Err(error)),
        }
    }

    pub fn control(
        &self,
        stream: &mut (impl Read + Write),
        control: EncoderControl,
    ) -> io::Result<EncoderResult<ControlResult>> {
        self.control_reported(stream, control, OUTPUT_DUE_MINOR, &mut Decision::default())
    }

    /// Capture the decision attached to a control using the worker's advertised
    /// encoder minor. Version 1.4 can report a fallback on an applied control.
    pub fn control_reported(
        &self,
        stream: &mut (impl Read + Write),
        control: EncoderControl,
        minor: u16,
        decision: &mut Decision,
    ) -> io::Result<EncoderResult<ControlResult>> {
        *decision = Decision::default();
        if minor >= CONTROL_OUTCOME_MINOR {
            begin(stream, "control", &ControlRequestV4 { control })?;
        } else {
            begin(stream, "control", &control)?;
        }
        let reply = read_encoder_reply(stream)?;
        *decision = reply.decision;
        Ok(check_control_reply(reply.result, decision, &self.logger))
    }

    pub fn drain(
        &self,
        stream: &mut (impl Read + Write),
        deadline: Instant,
    ) -> io::Result<EncoderResult<DrainResult>> {
        self.output(stream, "drain", deadline)
    }

    fn output(
        &self,
        stream: &mut (impl Read + Write),
        operation: &str,
        deadline: Instant,
    ) -> io::Result<EncoderResult<DrainResult>> {
        begin(stream, operation, &())?;
        let output = receive_output(&self.media, deadline)?;
        let supplied = matches!(output, DrainResult::Output(_));
        let name = if operation == "drain" {
            "encoder.drain"
        } else {
            "encoder.poll"
        };
        let reply = self.finish::<()>(stream, name, supplied)?;
        Ok(reply.result.map(|()| output))
    }

    fn finish<T: DeserializeOwned>(
        &self,
        stream: &mut impl Read,
        operation: &str,
        supplied_output: bool,
    ) -> io::Result<Completion<EncoderResult<T>>> {
        let reply = read_encoder_reply(stream)?;
        if let Err(reason) = reply.decision.check_result(reply.result.is_ok()) {
            let effect = if reply.result.is_err() {
                "The host keeps the original encoder error."
            } else if supplied_output {
                "The supplied access unit proceeds to the host's codec and timing checks."
            } else {
                return Err(Violation(reason).into());
            };
            crate::outcome::report_violation(&self.logger, operation, reason, effect);
        }
        Ok(reply)
    }
}

fn read_encoder_reply<T: DeserializeOwned>(
    stream: &mut impl Read,
) -> io::Result<Completion<EncoderResult<T>>> {
    let reply = worker::read_reply(stream)?;
    let payload = reply.result.map_err(|error| {
        reply
            .decision
            .check(Some(Disposition::Changed(FailureAction::FailOperation)))
            .map_or_else(
                |reason| Violation(reason).into(),
                |()| io::Error::other(error),
            )
    })?;
    let result: EncoderResult<T> = serde_json::from_str(&payload)?;
    Ok(Completion {
        result: result.map_err(EncoderError::validated),
        decision: reply.decision,
    })
}

fn begin(stream: &mut impl Write, operation: &str, payload: &impl Serialize) -> io::Result<()> {
    worker::begin_exchange(
        stream,
        worker::Invocation {
            caller: CALLER.into(),
            operation: operation.into(),
            payload: worker::encode(payload).map_err(io::Error::other)?,
        },
    )
}
fn no_open_session() -> EncoderError {
    EncoderError::new(
        EncoderErrorKind::Unavailable,
        "This worker has no open encoder session",
    )
}

struct Active {
    readiness: OutputReadiness,
    session: Box<dyn EncoderSession>,
    // Release claims only after the session destructor.
    scope: ProviderScope,
}
impl Drop for Active {
    fn drop(&mut self) {
        self.scope.finish_with(|| self.session.cleanup());
    }
}

struct Service<P> {
    provider: P,
    logger: Logger,
    media: Media,
    active: Option<Active>,
    retiring: Option<ProviderScope>,
    handoff_ready: bool,
}
impl<P: EncoderProvider> Service<P> {
    fn settle(&mut self) {
        // Release transient or partially acquired resources only after the
        // original result was sent. The host bounds retirement independently.
        self.handoff_ready = self
            .retiring
            .take()
            .is_some_and(ProviderScope::finish_for_handoff)
            && self.handoff_ready;
    }

    fn handle(
        &mut self,
        request: worker::Invocation,
        decision: &mut Decision,
    ) -> Result<String, InterfaceError> {
        if request.caller != CALLER
            || (request.operation != HANDOFF
                && !REQUIRED_OPERATIONS.contains(&request.operation.as_str()))
        {
            *decision = Decision::explained(
                &self.logger,
                Warning::new(
                    "Skipped an isolated encoder operation",
                    "The private interface did not authorize this operation",
                    "The operation was not performed by this worker.",
                )
                .for_operation("encoder.dispatch", FailureAction::FailOperation),
            );
            return Err(InterfaceError::Denied);
        }
        let answer = self.dispatch(&request, decision);
        if answer.is_err() {
            *decision = Decision::explained(
                &self.logger,
                Warning::new(
                    "Lost the isolated encoder exchange",
                    "An encoder message did not meet the control or media contract",
                    "The host can retire this worker and assess the remaining encoders.",
                )
                .for_operation("encoder.dispatch", FailureAction::FailOperation),
            );
        }
        answer
    }

    fn dispatch(
        &mut self,
        request: &worker::Invocation,
        decision: &mut Decision,
    ) -> Result<String, InterfaceError> {
        match request.operation.as_str() {
            "enumerate" => {
                request.decode::<()>()?;
                self.reply(decision, self.provider.enumerate(), "encoder.enumerate")
            }
            "probe" => {
                let OpenRequest { candidate, config } = request.decode()?;
                let scope = ProviderScope::new(self.logger.clone());
                let context = scope.context();
                let result = context
                    .reserve(self.provider.resource_reuse(&candidate, &config))
                    .map_err(EncoderError::from)
                    .and_then(|()| self.provider.probe(&candidate, &config, &context));
                self.handoff_ready = result.is_ok();
                self.retiring = Some(scope);
                self.reply(decision, result, "encoder.probe")
            }
            HANDOFF => {
                request.decode::<()>()?;
                if self.active.is_some() || self.retiring.is_some() {
                    return Err(InterfaceError::InvalidContract);
                }
                let ready = self.handoff_ready.then_some(()).ok_or_else(|| {
                    EncoderError::new(
                        EncoderErrorKind::Unavailable,
                        "The encoder probe did not confirm release of its resources",
                    )
                });
                self.reply(decision, ready, "encoder.handoff")
            }
            "open" => {
                self.handoff_ready = false;
                let OpenRequest { candidate, config } = request.decode()?;
                if self.active.is_some() {
                    return Err(InterfaceError::InvalidContract);
                }
                let scope = ProviderScope::new(self.logger.clone());
                let context = scope.context();
                let result = match context
                    .reserve(self.provider.resource_reuse(&candidate, &config))
                    .map_err(EncoderError::from)
                    .and_then(|()| self.provider.open(&candidate, &config, &context))
                {
                    Ok(session) => {
                        scope.started();
                        self.active = Some(Active {
                            scope,
                            session,
                            readiness: OutputReadiness::new(self.logger.clone()),
                        });
                        Ok(())
                    }
                    Err(error) => {
                        self.retiring = Some(scope);
                        Err(error)
                    }
                };
                self.reply(decision, result, "encoder.open")
            }
            "submit" => {
                request.decode::<()>()?;
                let frame = receive_frame(&self.media, Instant::now() + MEDIA_TIMEOUT)
                    .map_err(|_| InterfaceError::InvalidPayload)?;
                let session = match frame.validate().and_then(|()| self.session()) {
                    Ok(session) => session,
                    Err(error) => {
                        return self.reply(
                            decision,
                            EncoderResult::<bool>::Err(error),
                            "encoder.submit",
                        );
                    }
                };
                // The provider owns the submission decision, even on error.
                // Leave missing or contradictory decisions visible to the host.
                let result = session
                    .submit_reported(frame, decision)
                    .map(|status| matches!(status, SubmitResult::Accepted));
                worker::encode(&result)
            }
            "poll" => self.poll(request, decision),
            "drain" => {
                request.decode::<()>()?;
                let result = self.session().and_then(|session| session.drain());
                let (output, status) = match result {
                    Ok(output) => (output, Ok(())),
                    Err(error) => (DrainResult::Pending, Err(error)),
                };
                send_output(&self.media, output, Instant::now() + MEDIA_TIMEOUT)
                    .map_err(|_| InterfaceError::InvalidPayload)?;
                self.reply(decision, status, "encoder.drain")
            }
            "control" => self.control(request, decision),
            _ => Err(InterfaceError::UnknownOperation),
        }
    }

    fn session(&mut self) -> EncoderResult<&mut dyn EncoderSession> {
        match self.active.as_mut() {
            Some(active) => Ok(active.session.as_mut()),
            None => Err(no_open_session()),
        }
    }

    fn control(
        &mut self,
        request: &worker::Invocation,
        decision: &mut Decision,
    ) -> Result<String, InterfaceError> {
        let (control, legacy) = match request.decode::<ControlRequestV4>() {
            Ok(request) => (request.control, false),
            Err(_) => (request.decode()?, true),
        };
        let logger = self.logger.clone();
        let validation = match control {
            EncoderControl::SetRtxHdr(settings) => settings.validate(),
            _ => Ok(()),
        };
        let result = match validation.and_then(|()| self.session()) {
            Ok(session) => session.control_reported(control, &logger, decision),
            Err(error) => {
                return self.reply(
                    decision,
                    EncoderResult::<ControlResult>::Err(error),
                    "encoder.control",
                );
            }
        };
        if legacy {
            // A legacy client expects Applied to carry Fulfilled, and only
            // accepts Degrade on an Unsupported or Reopen reply.
            let result = check_control_reply(result, decision, &logger);
            match result {
                Ok(ControlResult::Applied) => *decision = Decision::fulfilled(),
                Ok(ControlResult::Unsupported | ControlResult::Reopen) => {
                    if let Some(warning) = decision.explanation()
                        && warning.action != FailureAction::Degrade
                    {
                        let mut warning = warning.clone();
                        warning.action = FailureAction::Degrade;
                        *decision = Decision::with_explanation(warning);
                    }
                }
                Err(_) => (),
            }
            return worker::encode(&result);
        }
        worker::encode(&result)
    }

    fn poll(
        &mut self,
        request: &worker::Invocation,
        decision: &mut Decision,
    ) -> Result<String, InterfaceError> {
        let query_output_due = poll_request_output_due(request)?;
        let result = self
            .active
            .as_mut()
            .ok_or_else(no_open_session)
            .and_then(|active| {
                let output = active.session.poll()?;
                let due = query_output_due
                    && output.is_none()
                    && active.readiness.query(active.session.as_mut());
                Ok((output, due))
            });
        let (output, status) = match result {
            Ok((output, due)) => (
                output.map_or(DrainResult::Pending, DrainResult::Output),
                Ok(due),
            ),
            Err(error) => (DrainResult::Pending, Err(error)),
        };
        send_output(&self.media, output, Instant::now() + MEDIA_TIMEOUT)
            .map_err(|_| InterfaceError::InvalidPayload)?;
        if query_output_due {
            self.reply(decision, status, "encoder.poll")
        } else {
            self.reply(decision, status.map(|_| ()), "encoder.poll")
        }
    }

    fn reply<T: Serialize>(
        &self,
        decision: &mut Decision,
        value: EncoderResult<T>,
        operation: &'static str,
    ) -> Result<String, InterfaceError> {
        if let Err(error) = &value {
            *decision = Decision::explained(&self.logger, error.warning(operation, FailureAction::FailOperation, "Isolated encoder operation failed",
                "The operation cannot complete on this worker. The host can assess a compatible backend."));
        } else if decision.disposition() == Disposition::Pending {
            *decision = Decision::fulfilled();
        }
        worker::encode(&value)
    }
}

/// Serve one operator-approved isolated worker. EOF closes intake and retires
/// the open provider session on its owner thread.
pub fn publish(provider: impl EncoderProvider) -> io::Result<()> {
    with_buffered_logger(|logger| {
        let media = crate::worker_channels::take(b'E', "VIBESHINE_ENCODER_CHANNEL")
            .and_then(Media::new)
            .inspect_err(|_| {
                let _ = logger.log_warning(
                    "Could not initialize the isolated encoder",
                    "The host did not supply a usable media channel",
                    "This worker cannot accept encoder frames.",
                );
            })?;
        let service = Service {
            provider,
            logger: logger.clone(),
            media,
            active: None,
            retiring: None,
            handoff_ready: false,
        };
        worker::publish_service(
            encoder_descriptor(),
            &logger,
            service,
            Service::handle,
            Service::settle,
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs::File, io::Read, sync::Arc};

    type Submit = dyn Fn(EncoderFrame, &mut Decision) -> EncoderResult<SubmitResult> + Send + Sync;
    struct WorkerFixture(Arc<Submit>);

    impl EncoderProvider for WorkerFixture {
        fn enumerate(&self) -> EncoderResult<Vec<EncoderCandidate>> {
            Ok(vec![])
        }

        fn probe(&self, _: &str, _: &EncoderConfig, _: &ProviderContext) -> EncoderResult<()> {
            Ok(())
        }

        fn open(
            &self,
            _: &str,
            _: &EncoderConfig,
            _: &ProviderContext,
        ) -> EncoderResult<Box<dyn EncoderSession>> {
            Ok(Box::new(Self(self.0.clone())))
        }
    }

    impl EncoderSession for WorkerFixture {
        fn submit_reported(
            &mut self,
            frame: EncoderFrame,
            decision: &mut Decision,
        ) -> EncoderResult<SubmitResult> {
            (self.0)(frame, decision)
        }

        fn poll(&mut self) -> EncoderResult<Option<AccessUnit>> {
            Ok(None)
        }

        fn control_reported(
            &mut self,
            control: EncoderControl,
            logger: &Logger,
            decision: &mut Decision,
        ) -> EncoderResult<ControlResult> {
            let result = match control {
                EncoderControl::InvalidateReferences { .. } => ControlResult::Applied,
                EncoderControl::SetBitrate(4_000_000) => ControlResult::Reopen,
                EncoderControl::SetBitrate(0) => return Ok(ControlResult::Unsupported),
                _ => return Ok(decision.fulfill(ControlResult::Applied)),
            };
            *decision = Decision::explained(
                logger,
                Warning::new(
                    "Encoder control changed",
                    "The fixture requires recovery",
                    "Recovery uses a fresh keyframe.",
                )
                .for_operation("encoder.control", FailureAction::UseFallback)
                .with_audit_id(17),
            );
            Ok(result)
        }

        fn drain(&mut self) -> EncoderResult<DrainResult> {
            Ok(DrainResult::Complete)
        }
    }

    fn fixture(
        logger: Logger,
        submit: impl Fn(EncoderFrame, &mut Decision) -> EncoderResult<SubmitResult>
        + Send
        + Sync
        + 'static,
    ) -> (Client, UnixStream, std::thread::JoinHandle<()>) {
        use crate::worker_frame::{receive, send};

        let (host, worker) = UnixStream::pair().unwrap();
        let client = Client::with_logger(host, logger.clone()).unwrap();
        let (control, mut remote) = UnixStream::pair().unwrap();
        let worker = std::thread::spawn(move || {
            let mut service = Service {
                provider: WorkerFixture(Arc::new(submit)),
                logger,
                media: Media::new(worker).unwrap(),
                active: None,
                retiring: None,
                handoff_ready: false,
            };
            while let Some(request) = receive(&mut remote, 8192).unwrap() {
                let reply = Completion::run(|decision| service.handle(request, decision));
                send(&mut remote, &reply, 8192).unwrap();
                service.settle();
            }
        });

        (client, control, worker)
    }

    fn open_fixture(client: &Client, control: &mut UnixStream) {
        let config = EncoderConfig::new(
            Codec::H264,
            16,
            16,
            FrameRate {
                numerator: 60,
                denominator: 1,
            },
            4_000_000,
            FrameKind::Cpu(PixelFormat::Rgba8),
        );
        client.open(control, "fixture", &config).unwrap().unwrap();
    }

    fn cpu_frame() -> CpuFrame {
        CpuFrame {
            width: 16,
            height: 16,
            format: PixelFormat::Rgba8,
            color: None,
            sequence: 17,
            timestamp_ns: 23,
            bytes: vec![7; 16 * 16 * 4],
            planes: vec![CpuPlane {
                offset: 0,
                stride: 64,
            }],
        }
    }

    #[test]
    fn submission_preflight_explains_local_and_worker_errors_before_recovery() {
        let logger = Logger::new(|_| Err(io::ErrorKind::BrokenPipe.into()));
        let (client, mut control, worker) = fixture(logger, |frame, decision| {
            Ok(decision.fulfill(SubmitResult::Busy(frame)))
        });
        let mut decision = Decision::fulfilled();
        let submit = |control: &mut UnixStream, frame, decision: &mut Decision| {
            client
                .submit_reported(
                    control,
                    EncoderFrame::Cpu(frame),
                    Instant::now() + MEDIA_TIMEOUT,
                    decision,
                )
                .unwrap()
        };
        let mut invalid = cpu_frame();
        invalid.bytes.clear();
        let error = submit(&mut control, invalid, &mut decision).unwrap_err();
        assert_eq!(error.kind(), EncoderErrorKind::InvalidInput);
        decision.check_result(false).unwrap();
        let warning = decision.explanation().unwrap();
        assert_eq!(warning.reason, error.reason());
        assert!(warning.outcome.contains("did not receive this frame"));

        let error = submit(&mut control, cpu_frame(), &mut decision).unwrap_err();
        assert_eq!(error, no_open_session());
        decision.check_result(false).unwrap();
        assert_eq!(decision.explanation().unwrap().reason, error.reason());

        open_fixture(&client, &mut control);
        let Ok(SubmitResult::Busy(EncoderFrame::Cpu(returned))) =
            submit(&mut control, cpu_frame(), &mut decision)
        else {
            panic!("expected the original frame back");
        };
        assert_eq!(returned.bytes, cpu_frame().bytes);
        assert_eq!(decision, Decision::fulfilled());
        drop(control);
        worker.join().unwrap();
    }

    #[cfg(feature = "lifecycle-tests")]
    #[test]
    fn submission_preserves_provider_failures_and_reports_bad_decisions() {
        use crate::outcome::contract::{Effect, Scenario, verify};
        use std::sync::{Mutex, mpsc};

        let scenario = Arc::new(Mutex::new(Scenario::Fulfilled));
        let current = scenario.clone();
        let (send, warnings) = mpsc::channel();
        let logger = Logger::new(move |record| {
            if record.operation == "encoder.submit"
                && record.reason.contains("violated its contract")
            {
                send.send(()).unwrap();
            }
            Err(io::ErrorKind::BrokenPipe.into())
        });
        let (client, mut control, worker) = fixture(logger.clone(), move |frame, decision| {
            let scenario = *current.lock().unwrap();
            match scenario {
                Scenario::Fulfilled | Scenario::Recovery => {
                    return Ok(decision.fulfill(SubmitResult::Accepted));
                }
                Scenario::Idle => return Ok(decision.fulfill(SubmitResult::Busy(frame))),
                Scenario::ExplainedFallback | Scenario::UnexplainedFallback => {
                    let reason = if scenario == Scenario::ExplainedFallback {
                        "Primary offline"
                    } else {
                        ""
                    };
                    *decision = Decision::explained(
                        &logger,
                        Warning::new(
                            "Encoder switched routes",
                            reason,
                            "A secondary encoder accepts this frame.",
                        )
                        .for_operation("fixture.submit", FailureAction::UseFallback),
                    );
                    return Ok(SubmitResult::Accepted);
                }
                Scenario::Failed => {
                    *decision = Decision::explained(
                        &logger,
                        Warning::new(
                            "Submission failed",
                            "Device offline",
                            "This frame was dropped.",
                        )
                        .for_operation("fixture.submit", FailureAction::FailOperation)
                        .with_audit_id(17),
                    );
                }
                Scenario::Unanswered => (),
                Scenario::ContradictoryDisposition => *decision = Decision::fulfilled(),
            }
            Err(EncoderError::new(
                EncoderErrorKind::Failed,
                "Original submission error",
            ))
        });
        open_fixture(&client, &mut control);
        let mut decision = Decision::default();
        verify(|case| {
            *scenario.lock().unwrap() = case;
            let effect = match client.submit_reported(
                &mut control,
                EncoderFrame::Cpu(cpu_frame()),
                Instant::now() + MEDIA_TIMEOUT,
                &mut decision,
            ) {
                Ok(Ok(SubmitResult::Busy(_))) => Effect::Idle,
                Ok(Ok(SubmitResult::Accepted))
                    if decision.disposition()
                        == Disposition::Changed(FailureAction::UseFallback) =>
                {
                    Effect::Fallback
                }
                Ok(Ok(SubmitResult::Accepted)) => Effect::Delivered,
                Ok(Err(error)) => {
                    assert_eq!(error.reason(), "Original submission error");
                    if case == Scenario::Failed {
                        let warning = decision.explanation().unwrap();
                        assert_eq!(warning.operation, "fixture.submit");
                        assert_eq!(warning.reason, "Device offline");
                        assert_eq!(warning.outcome, "This frame was dropped.");
                        assert_eq!(warning.audit_id, Some(17));
                    }
                    Effect::Failed
                }
                Err(error) => {
                    assert_eq!(case, Scenario::UnexplainedFallback);
                    assert!(error.get_ref().unwrap().is::<Violation>());
                    assert_eq!(decision, Decision::default());
                    return (Effect::Failed, true);
                }
            };
            (effect, warnings.try_recv().is_ok())
        });
        drop(control);
        worker.join().unwrap();
    }

    #[test]
    fn control_negotiates_fallback_outcomes_and_keeps_legacy_replies() {
        let logger = Logger::new(|_| Err(io::ErrorKind::BrokenPipe.into()));
        let (client, mut control, worker) = fixture(logger, |_, _| panic!("unexpected submission"));
        open_fixture(&client, &mut control);
        let invalidate = EncoderControl::InvalidateReferences { first: 2, last: 3 };
        for (command, result, expected) in [
            (invalidate, ControlResult::Applied, Disposition::Fulfilled),
            (
                EncoderControl::SetBitrate(4_000_000),
                ControlResult::Reopen,
                Disposition::Changed(FailureAction::Degrade),
            ),
        ] {
            // The legacy host sends an unwrapped control and expects these exact dispositions.
            begin(&mut control, "control", &command).unwrap();
            let reply = read_encoder_reply::<ControlResult>(&mut control).unwrap();
            assert_eq!(reply.result.unwrap(), result);
            reply.decision.check(Some(expected)).unwrap();
            if result == ControlResult::Reopen {
                assert_eq!(reply.decision.explanation().unwrap().audit_id, Some(17));
            }
        }

        let minor = encoder_descriptor().minor;
        let mut decision = Decision::default();
        assert_eq!(
            client
                .control_reported(&mut control, invalidate, minor, &mut decision)
                .unwrap()
                .unwrap(),
            ControlResult::Applied
        );
        assert_eq!(
            decision.disposition(),
            Disposition::Changed(FailureAction::UseFallback)
        );
        assert_eq!(decision.explanation().unwrap().audit_id, Some(17));

        let missing = client
            .control_reported(
                &mut control,
                EncoderControl::SetBitrate(0),
                minor,
                &mut decision,
            )
            .unwrap()
            .unwrap_err();
        assert_eq!(missing.kind(), EncoderErrorKind::Failed);
        assert_eq!(
            missing.reason(),
            "The operation returned without a disposition"
        );
        assert_eq!(
            client
                .control_reported(
                    &mut control,
                    EncoderControl::RequestKeyframe,
                    minor,
                    &mut decision
                )
                .unwrap()
                .unwrap(),
            ControlResult::Applied
        );
        assert_eq!(decision.disposition(), Disposition::Fulfilled);

        drop(control);
        worker.join().unwrap();
        let mut unusable = io::Cursor::new(Vec::new());
        assert!(
            client
                .control_reported(&mut unusable, invalidate, minor, &mut decision)
                .is_err()
        );
        assert_eq!(decision.disposition(), Disposition::Pending);
    }

    #[test]
    fn a_missing_poll_disposition_preserves_received_media_only() {
        use crate::{outcome::Completion, worker_frame::send};
        use std::sync::{Arc, Mutex};
        let diagnostics = Arc::new(Mutex::new(Vec::new()));
        let sink = diagnostics.clone();
        let logger = Logger::new(move |record| {
            sink.lock().unwrap().push(record.clone());
            Ok(())
        });
        let (host, worker) = UnixStream::pair().unwrap();
        let media = Media::new(worker).unwrap();
        let client = Client::with_logger(host, logger).unwrap();
        let (mut control, mut remote) = UnixStream::pair().unwrap();
        let deadline = Instant::now() + MEDIA_TIMEOUT;
        let unit = AccessUnit {
            sequence: 7,
            timestamp_ns: 100,
            bytes: vec![1, 2, 3],
            keyframe: true,
            after_reference_invalidation: false,
            pyrowave: None,
        };
        for output in [DrainResult::Output(unit), DrainResult::Pending] {
            send_output(&media, output, deadline).unwrap();
            let reply: worker::Reply = Completion {
                result: Ok(serde_json::to_string(&EncoderResult::Ok(false)).unwrap()),
                decision: Decision::default(),
            };
            send(&mut remote, &reply, 4096).unwrap();
        }
        let (output, _) = client
            .poll_with_due(&mut control, deadline)
            .unwrap()
            .unwrap();
        assert_eq!(output.unwrap().bytes, [1, 2, 3]);
        assert_eq!(diagnostics.lock().unwrap()[0].operation, "encoder.poll");
        let error = client.poll_with_due(&mut control, deadline).unwrap_err();
        assert!(error.get_ref().unwrap().is::<Violation>());
    }

    #[test]
    fn descriptor_accepts_additive_operations_on_a_new_minor() {
        let mut descriptor = encoder_descriptor();
        descriptor.minor += 1;
        descriptor.operations.push("refresh_hdr".into());

        assert!(validate_descriptor(&descriptor).is_ok());
    }

    #[test]
    fn descriptor_accepts_legacy_minor_with_existing_poll_operations() {
        let mut descriptor = encoder_descriptor();
        descriptor.minor = GAMMA_LUT_MINOR;

        assert!(validate_descriptor(&descriptor).is_ok());
    }

    #[test]
    fn startup_handoff_is_negotiated_and_older_workers_stay_compatible() {
        let mut descriptor = encoder_descriptor();
        assert!(supports_startup_handoff(&descriptor));
        assert!(validate_descriptor(&descriptor).is_ok());
        descriptor.operations.retain(|op| op != HANDOFF);
        assert!(!supports_startup_handoff(&descriptor));
        descriptor.minor = CONTROL_OUTCOME_MINOR;
        assert!(validate_descriptor(&descriptor).is_ok());
        assert!(!supports_startup_handoff(&descriptor));
    }

    #[test]
    fn poll_request_keeps_legacy_unit_and_adds_due_hint_without_new_operation() {
        let legacy = worker::Invocation {
            caller: CALLER.into(),
            operation: "poll".into(),
            payload: worker::encode(&()).unwrap(),
        };
        assert!(!poll_request_output_due(&legacy).unwrap());

        let current = worker::Invocation {
            caller: CALLER.into(),
            operation: "poll".into(),
            payload: worker::encode(&PollRequestV3 { output_due: true }).unwrap(),
        };
        assert!(poll_request_output_due(&current).unwrap());

        let malformed = worker::Invocation {
            caller: CALLER.into(),
            operation: "poll".into(),
            payload: r#"{"unknown":true}"#.into(),
        };
        assert!(matches!(
            poll_request_output_due(&malformed),
            Err(InterfaceError::InvalidPayload)
        ));
    }

    #[test]
    fn descriptor_requires_each_current_encoder_operation() {
        let mut descriptor = encoder_descriptor();
        descriptor
            .operations
            .retain(|operation| operation != "drain");

        assert_eq!(
            validate_descriptor(&descriptor).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[test]
    fn descriptor_rejects_the_wrong_major() {
        let mut descriptor = encoder_descriptor();
        descriptor.major += 1;

        assert_eq!(
            validate_descriptor(&descriptor).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[test]
    fn descriptor_rejects_duplicate_operations() {
        let mut descriptor = encoder_descriptor();
        descriptor.operations.push("enumerate".into());

        assert_eq!(
            validate_descriptor(&descriptor).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[test]
    fn media_rejects_unexpected_descriptors_and_missing_fences() {
        let (src, dst) = UnixStream::pair().unwrap();
        let send = Media::new(src).unwrap();
        let receive = Media::new(dst).unwrap();
        let descriptor = File::open("/dev/null").unwrap();
        let deadline = Instant::now() + Duration::from_secs(1);
        send.send(
            &OutputHeader::Pending,
            &[],
            &[descriptor.as_fd()],
            0,
            deadline,
        )
        .unwrap();
        assert_eq!(
            receive_output(&receive, deadline).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );

        let (src, dst) = UnixStream::pair().unwrap();
        let send = Media::new(src).unwrap();
        let receive = Media::new(dst).unwrap();
        send.send(
            &FrameHeader::DmaBuf {
                width: 16,
                height: 16,
                fourcc: u32::from_le_bytes(*b"XR24"),
                modifier: 0,
                sequence: 4,
                timestamp_ns: 17,
                color: DmaBufColor::Unknown,
                planes: vec![DmaBufPlaneLayout {
                    pitch: 64,
                    offset: 0,
                    fence: true,
                }],
            },
            &[],
            &[descriptor.as_fd()],
            0,
            deadline,
        )
        .unwrap();
        assert_eq!(
            receive_frame(&receive, deadline).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[test]
    fn media_bounds_partial_reads_and_large_payloads() {
        let (mut src, dst) = UnixStream::pair().unwrap();
        let receive = Media::new(dst).unwrap();
        src.write_all(b"M\x00").unwrap();
        let deadline = Instant::now() + Duration::from_millis(15);
        assert_eq!(
            receive_output(&receive, deadline).unwrap_err().kind(),
            io::ErrorKind::TimedOut
        );

        let (mut src, dst) = UnixStream::pair().unwrap();
        let receive = Media::new(dst).unwrap();
        src.write_all(b"M\x00\x00\x00\x01\xff\xff\xff\xff").unwrap();
        assert_eq!(
            receive_output(&receive, Instant::now() + Duration::from_secs(1))
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidData
        );
        let mut unused = [0];
        src.set_nonblocking(true).unwrap();
        assert_eq!(
            src.read(&mut unused).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
    }

    #[test]
    fn dma_buf_payload_bound_applies_before_waiting_for_gamma_bytes() {
        let (mut src, dst) = UnixStream::pair().unwrap();
        let receive = Media::new(dst).unwrap();
        let metadata = FrameHeader::DmaBuf {
            width: 16,
            height: 16,
            fourcc: u32::from_le_bytes(*b"XR24"),
            modifier: 0,
            sequence: 4,
            timestamp_ns: 17,
            color: DmaBufColor::Unknown,
            planes: vec![],
        };
        let header = serde_json::to_vec(&metadata).unwrap();
        src.write_all(b"M").unwrap();
        src.write_all(&(header.len() as u32).to_be_bytes()).unwrap();
        src.write_all(&(GammaLut::MAX_WIRE_BYTES as u32 + 1).to_be_bytes())
            .unwrap();
        src.write_all(&header).unwrap();
        assert_eq!(
            receive_frame(&receive, Instant::now() + Duration::from_secs(1))
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidData
        );
    }
}
