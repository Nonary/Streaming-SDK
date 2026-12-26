//! Native USB HID report layouts, independent of the session transport.
use crate::dualsense_report::{DESCRIPTOR, DualSenseReport, accepts_sensor_command};
use std::io;
use streaming_input::sdl::SdlModel;
use vibeshine_sdk::stream::{GamepadCapabilities, GamepadEffect, GamepadFamily, InputEvent};

mod ds4;
mod steam;
mod switch;
mod xbox;

/// The virtual device presented to the host, independently for each controller.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum GamepadProfile {
    XboxOne,
    XboxSeries,
    DualShock4,
    #[default]
    DualSense,
    SwitchPro,
    Steam,
}

impl GamepadProfile {
    /// Direct SDL integrations have more information than a Moonlight arrival.
    /// Older Xbox and PlayStation controllers use the closest supported HID layout.
    pub fn from_sdl(model: SdlModel) -> Self {
        match model {
            SdlModel::Xbox360 | SdlModel::XboxOne => Self::XboxOne,
            SdlModel::XboxSeries => Self::XboxSeries,
            SdlModel::DualShock3 | SdlModel::DualShock4 => Self::DualShock4,
            SdlModel::JoyCon | SdlModel::SwitchPro => Self::SwitchPro,
            SdlModel::Steam => Self::Steam,
            SdlModel::Unknown | SdlModel::DualSense => Self::DualSense,
        }
    }

    /// Legacy clients send a family, not the physical model. Preserve the existing
    /// DualSense default for unidentified and PlayStation controllers (including
    /// clients supporting adaptive triggers but without waveform playback).
    pub fn from_family(family: GamepadFamily) -> Self {
        match family {
            GamepadFamily::Xbox => Self::XboxSeries,
            GamepadFamily::Nintendo => Self::SwitchPro,
            GamepadFamily::Steam => Self::Steam,
            GamepadFamily::PlayStation | GamepadFamily::Unknown => Self::DualSense,
        }
    }

    pub(super) fn capabilities(self, mut caps: GamepadCapabilities) -> GamepadCapabilities {
        caps.pcm_haptics &= self == Self::DualSense;
        caps.rgb &= matches!(self, Self::DualShock4 | Self::DualSense);
        caps.touchpad &= matches!(self, Self::DualShock4 | Self::DualSense | Self::Steam);
        if matches!(self, Self::XboxOne | Self::XboxSeries) {
            caps.accelerometer = false;
            caps.gyroscope = false;
        }
        caps
    }

    pub(super) fn create(self, address: [u8; 6], caps: GamepadCapabilities) -> Box<dyn Reports> {
        match self {
            Self::DualSense => Box::new(DualSenseReport::new(address, caps)),
            Self::DualShock4 => ds4::create(address, caps),
            Self::XboxOne | Self::XboxSeries => xbox::create(caps, self == Self::XboxSeries),
            Self::Steam => steam::create(address, caps),
            Self::SwitchPro => switch::create(address, caps),
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct Identity {
    pub vendor: u16,
    pub product: u16,
    pub revision: u16,
    pub maker: &'static str,
    pub name: &'static str,
    pub descriptor: &'static [u8],
    pub input_id: u8,
    pub length: usize,
}

pub(super) trait Reports: Send {
    fn identity(&self) -> Identity;
    fn apply(&mut self, event: InputEvent) -> io::Result<()>;
    fn current(&self) -> [u8; 64];
    fn edge(&self, before: &[u8; 64], after: &[u8; 64]) -> bool;
    fn stamp(&mut self, _report: &mut [u8; 64]) {}
    fn reply(&mut self) -> Option<([u8; 64], usize)> {
        None
    }
    fn feature(&self, _id: u8) -> Option<Vec<u8>> {
        None
    }
    fn set_feature(&mut self, _data: &[u8]) -> bool {
        false
    }
    fn output(&mut self, data: &[u8]) -> Option<Vec<GamepadEffect>>;
}

impl Reports for DualSenseReport {
    fn identity(&self) -> Identity {
        Identity {
            vendor: 0x054c,
            product: 0x0ce6,
            revision: 0x0100,
            maker: "Sony Interactive Entertainment",
            name: "Wireless Controller",
            descriptor: DESCRIPTOR,
            input_id: 1,
            length: 64,
        }
    }
    fn apply(&mut self, event: InputEvent) -> io::Result<()> {
        DualSenseReport::apply(self, event)
    }
    fn current(&self) -> [u8; 64] {
        DualSenseReport::current(self)
    }
    fn edge(&self, before: &[u8; 64], after: &[u8; 64]) -> bool {
        before[8..11] != after[8..11] || before[33] != after[33] || before[37] != after[37]
    }
    fn stamp(&mut self, report: &mut [u8; 64]) {
        let latest = self.input();
        report[7] = latest[7];
        report[28..32].copy_from_slice(&latest[28..32]);
    }
    fn feature(&self, id: u8) -> Option<Vec<u8>> {
        DualSenseReport::feature(self, id)
    }
    fn set_feature(&mut self, data: &[u8]) -> bool {
        accepts_sensor_command(data)
    }
    fn output(&mut self, data: &[u8]) -> Option<Vec<GamepadEffect>> {
        ((48..=64).contains(&data.len()) && data[0] == 2)
            .then(|| DualSenseReport::output(self, data))
    }
}
