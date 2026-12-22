use std::io;

use vibeshine_sdk::logging::{FailureAction, Logger, Warning};
use vibeshine_sdk::outcome::Decision;
use vibeshine_sdk::stream::{
    GamepadCapabilities, GamepadEffect, GamepadFamily, InputEvent, MotionSensor,
};

pub(super) use super::snapshot::Snapshot;
use super::{
    dualsense::DualSense,
    snapshot::BUTTONS,
    uinput::{Device, Rumble},
};

const STANDARD: u32 = 0xF7FF;
const SONY_EXTRA: u32 = 0x300000;
const NINTENDO_EXTRA: u32 = 0x200000;
const AXES: &[(u16, i32, i32)] = &[
    (0, -32768, 32767),
    (1, -32768, 32767),
    (3, -32768, 32767),
    (4, -32768, 32767),
    (16, -1, 1),
    (17, -1, 1),
    (2, 0, 255),
    (5, 0, 255),
];

pub(super) struct Gamepad {
    backend: Backend,
    state: Snapshot,
    attachment: Decision,
    unsupported: Option<Decision>,
    pub motion: [Option<MotionSensor>; 2],
}

enum Backend {
    DualSense(Box<DualSense>),
    Evdev(Evdev),
}

struct Evdev {
    device: Device,
    rumble: Option<Box<Rumble>>,
    nintendo: bool,
}

impl Gamepad {
    pub fn open(
        pad: u8,
        family: GamepadFamily,
        caps: Option<GamepadCapabilities>,
        pcm_negotiated: bool,
        logger: &Logger,
    ) -> io::Result<Self> {
        let mut motion = [None; 2];
        let mut attachment = Decision::fulfilled();
        let mut capabilities = caps.unwrap_or(GamepadCapabilities {
            rumble: true,
            ..Default::default()
        });
        let native = family == GamepadFamily::PlayStation
            || family == GamepadFamily::Unknown && capabilities.touchpad;
        if native {
            if capabilities.pcm_haptics && !pcm_negotiated {
                attachment = Decision::explained(
                    logger,
                    Warning::new(
                        "DualSense waveform haptics unavailable",
                        "The stream did not negotiate the PCM feedback extension",
                        "The controller can still use ordinary vibration and adaptive triggers",
                    )
                    .for_operation("moonlight.input", FailureAction::Degrade),
                );
                capabilities.pcm_haptics = false;
            }
            let device = match DualSense::open_gadget(pad, capabilities) {
                Ok(device) => Ok(device),
                Err(gadget) => match DualSense::open_uhid(pad, capabilities) {
                    Ok(device) => {
                        if capabilities.pcm_haptics {
                            attachment = Decision::explained(
                                logger,
                                Warning::new(
                                    "DualSense waveform haptics unavailable",
                                    &format!("The USB audio gadget could not be opened ({})", gadget.kind()),
                                    "The virtual DualSense uses HID input, ordinary vibration and adaptive triggers",
                                )
                                .for_operation("moonlight.input", FailureAction::UseFallback),
                            );
                        }
                        Ok(device)
                    }
                    Err(uhid) => {
                        attachment = Decision::explained(
                            logger,
                            Warning::new(
                                "Native DualSense unavailable",
                                &format!(
                                    "The USB gadget ({}) and UHID ({}) could not create a controller",
                                    gadget.kind(), uhid.kind(),
                                ),
                                "The host tries an Xbox-compatible controller for standard controls and ordinary vibration",
                            )
                            .for_operation("moonlight.input", FailureAction::UseFallback),
                        );
                        Err(uhid)
                    }
                },
            };
            if let Ok(device) = device {
                motion = [
                    capabilities
                        .accelerometer
                        .then_some(MotionSensor::Accelerometer),
                    capabilities.gyroscope.then_some(MotionSensor::Gyroscope),
                ];
                return Ok(Self {
                    backend: Backend::DualSense(Box::new(device)),
                    state: Snapshot::default(),
                    attachment,
                    unsupported: None,
                    motion,
                });
            }
        }
        if family == GamepadFamily::Steam {
            attachment = Decision::explained(
                logger,
                Warning::new(
                    "Native Steam controller unavailable",
                    "The Linux input provider has no Steam controller backend",
                    "The host uses an Xbox-compatible controller for standard controls",
                )
                .for_operation("moonlight.input", FailureAction::UseFallback),
            );
        }
        let device = Evdev::open(
            pad,
            family == GamepadFamily::Nintendo,
            capabilities.rumble,
            logger,
            &mut attachment,
        )?;
        Ok(Self {
            backend: Backend::Evdev(device),
            state: Snapshot::default(),
            attachment,
            unsupported: None,
            motion,
        })
    }

    pub fn apply(
        &mut self,
        event: InputEvent,
        opened: bool,
        logger: &Logger,
    ) -> io::Result<Decision> {
        if matches!(
            event,
            InputEvent::GamepadConnected { .. } | InputEvent::GamepadArrival { .. }
        ) {
            return Ok(self.attachment.clone());
        }
        if !self.write_event(event)? {
            let unsupported = self.unsupported.get_or_insert_with(|| {
                Decision::explained(
                    logger,
                    Warning::new(
                        "Some gamepad input is unavailable",
                        "The active virtual controller does not support all controls in this report",
                        "Unsupported controls are ignored and standard input remains available",
                    )
                    .for_operation("moonlight.input", FailureAction::Degrade),
                )
            });
            return Ok(unsupported.clone());
        }
        // A legacy state packet can also be the call that creates the device.
        // Subsequent button and axis reports stand on their own.
        Ok(if opened {
            self.attachment.clone()
        } else {
            Decision::fulfilled()
        })
    }

    fn write_event(&mut self, event: InputEvent) -> io::Result<bool> {
        if let Some(state) = self.state.updated(event)? {
            self.state = state;
        } else {
            let Backend::DualSense(device) = &mut self.backend else {
                return Ok(false);
            };
            match event {
                InputEvent::GamepadTouch {
                    contact,
                    phase,
                    x,
                    y,
                    ..
                } => device.touch(contact, phase, x, y)?,
                InputEvent::GamepadMotion { sensor, sample, .. } => {
                    device.motion(sensor, sample)?
                }
                InputEvent::GamepadBattery {
                    status, percent, ..
                } => device.battery(status, percent)?,
                _ => return Err(io::ErrorKind::Unsupported.into()),
            }
            return Ok(true);
        }
        let supported = match &mut self.backend {
            Backend::DualSense(pad) => {
                pad.state(self.state)?;
                STANDARD | SONY_EXTRA
            }
            Backend::Evdev(pad) => {
                pad.state(self.state)?;
                STANDARD | if pad.nintendo { NINTENDO_EXTRA } else { 0 }
            }
        };
        Ok(self.state.buttons & !supported == 0)
    }

    pub fn neutralize(&mut self) -> io::Result<()> {
        self.write_event(InputEvent::GamepadState {
            pad: 0,
            active_mask: 1,
            buttons: 0,
            left_trigger: 0,
            right_trigger: 0,
            left_x: 0,
            left_y: 0,
            right_x: 0,
            right_y: 0,
        })
        .map(|_| ())
    }

    pub fn poll(&mut self, effects: &mut Vec<GamepadEffect>) -> io::Result<()> {
        match &mut self.backend {
            Backend::DualSense(device) => device.poll(effects),
            Backend::Evdev(pad) => {
                if let Some(rumble) = &mut pad.rumble {
                    effects.extend(rumble.poll(&pad.device)?);
                }
                Ok(())
            }
        }
    }

    pub fn destroy(&mut self) -> io::Result<()> {
        match &mut self.backend {
            Backend::DualSense(device) => device.destroy(),
            Backend::Evdev(pad) => pad.device.destroy(),
        }
    }

    pub fn retire_feedback(&self) -> impl Iterator<Item = GamepadEffect> {
        [
            Some(GamepadEffect::Rumble { low: 0, high: 0 }),
            matches!(&self.backend, Backend::DualSense(_)).then_some(
                GamepadEffect::AdaptiveTriggers {
                    left: Some([0; 11]),
                    right: Some([0; 11]),
                },
            ),
        ]
        .into_iter()
        .flatten()
    }
}

impl Evdev {
    fn open(
        pad: u8,
        nintendo: bool,
        rumble: bool,
        logger: &Logger,
        attachment: &mut Decision,
    ) -> io::Result<Self> {
        let mut keys = BUTTONS.iter().map(|&(_, code)| code).collect::<Vec<_>>();
        let (name, identity, axes) = if nintendo {
            keys.extend([0x135, 0x138, 0x139]);
            (
                "Nintendo Switch Pro Controller",
                (0x057e, 0x2009, 0x8111),
                &AXES[..6],
            )
        } else {
            (
                "Amaterasu Moonlight Gamepad",
                (0x045e, 0x02ea, 0x0408),
                AXES,
            )
        };
        let name = format!("{name} {pad}");
        if rumble {
            match Device::gamepad(&name, &keys, axes, identity, true) {
                Ok(device) => {
                    return Ok(Self {
                        device,
                        rumble: Some(Box::default()),
                        nintendo,
                    });
                }
                Err(error) => {
                    let mut warning = Warning::new(
                        "Virtual gamepad vibration unavailable",
                        &format!(
                            "Linux force feedback could not be configured ({})",
                            error.kind()
                        ),
                        "The host tries the same controller with buttons and axes but no vibration",
                    )
                    .for_operation("moonlight.input", FailureAction::Degrade);
                    if let Some(fallback) = attachment.explanation() {
                        warning.reason = format!("{}. {}", fallback.reason, warning.reason);
                        warning.outcome = "The host tries an Xbox-compatible controller with buttons and axes but no vibration".into();
                        warning.action = fallback.action;
                    }
                    *attachment = Decision::explained(logger, warning);
                }
            }
        }
        Ok(Self {
            device: Device::gamepad(&name, &keys, axes, identity, false)?,
            rumble: None,
            nintendo,
        })
    }

    fn state(&mut self, state: Snapshot) -> io::Result<()> {
        for (index, &(bit, code)) in BUTTONS.iter().enumerate() {
            let code = if self.nintendo && index < 4 {
                BUTTONS[index ^ 1].1
            } else {
                code
            };
            self.device.key(code, state.buttons & bit != 0)?;
        }
        if self.nintendo {
            self.device
                .key(0x135, state.buttons & NINTENDO_EXTRA != 0)?;
            self.device.key(0x138, state.lt != 0)?;
            self.device.key(0x139, state.rt != 0)?;
        } else {
            self.device.absolute(2, i32::from(state.lt))?;
            self.device.absolute(5, i32::from(state.rt))?;
        }
        let (hat_x, hat_y) = state.hat();
        for (code, value) in [
            (0, i32::from(state.x)),
            (1, (-i32::from(state.y)).min(32767)),
            (3, i32::from(state.rx)),
            (4, (-i32::from(state.ry)).min(32767)),
            (16, hat_x),
            (17, hat_y),
        ] {
            self.device.absolute(code, value)?;
        }
        self.device.sync()
    }
}
