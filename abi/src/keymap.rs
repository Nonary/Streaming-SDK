//! Keyboard snapshots, SDL mapping and signed playback policy. The application
//! retains device ownership, input focus, grants, timers and packet delivery.
use crate::common::*;
use serde::{Deserialize, Serialize};
use serde_json::json;
#[cfg(feature = "client-modules")]
mod playback;
#[cfg(feature = "host-protocol-values")]
use streaming_host_input as host_input;
use streaming_input::sdl::{SdlGamepad, SdlModel};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Keymap {}

pub fn open(config: &[u8], _peer: Option<Peer>) -> Result<Box<dyn Endpoint>> {
    Ok(Box::new(parse::<Keymap>(config)?))
}

// Share one model vocabulary with the host's gamepad profile input.
#[derive(Deserialize, Serialize)]
#[serde(remote = "SdlModel", rename_all = "snake_case")]
enum ModelName {
    Unknown,
    #[serde(rename = "xbox_360")]
    Xbox360,
    XboxOne,
    XboxSeries,
    #[serde(rename = "dualshock_3")]
    DualShock3,
    #[serde(rename = "dualshock_4")]
    DualShock4,
    #[serde(rename = "dualsense")]
    DualSense,
    SwitchPro,
    JoyCon,
    Steam,
}

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(transparent)]
pub(crate) struct Model(#[serde(with = "ModelName")] SdlModel);

impl From<Model> for SdlModel {
    fn from(model: Model) -> Self {
        model.0
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Identity {
    sdl: u8,
    kind: i32,
    #[serde(default)]
    vid: u16,
    #[serde(default)]
    pid: u16,
}

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Sample {
    buttons: u32,
    axes: [i16; 6],
}

impl From<Sample> for SdlGamepad {
    fn from(sample: Sample) -> Self {
        Self {
            buttons: sample.buttons,
            axes: sample.axes,
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Body {
    sample: Sample,
    pad: u8,
    active_mask: u16,
}

fn empty(input: &[u8]) -> Result<()> {
    if !input.is_empty() {
        return Err(Error::invalid("expected empty input"));
    }
    Ok(())
}

impl Endpoint for Keymap {
    fn share(&self, name: &str) -> Result<Shared> {
        #[cfg(feature = "host-modules")]
        use crate::updates::ModuleGrant;
        match name {
            #[cfg(feature = "host-modules")]
            "host_input" => {
                ModuleGrant::share(host_input::HOST.id, "host", |_| Ok(host_input::HOST))
            }
            #[cfg(feature = "client-modules")]
            _ => playback::share(name),
            #[cfg(not(feature = "client-modules"))]
            _ => Err(Error::unsupported()),
        }
    }

    fn call(&mut self, method: &str, input: &[u8]) -> Result<Vec<u8>> {
        match method {
            #[cfg(feature = "host-protocol-values")]
            "bundled_keys" => {
                empty(input)?;
                json(host_input::BUNDLED_KEYS)
            }
            #[cfg(feature = "host-protocol-values")]
            "keys" => {
                empty(input)?;
                json(&*host_input::keys())
            }
            "sdl.model" => {
                let Identity {
                    sdl,
                    kind,
                    vid,
                    pid,
                } = parse(input)?;
                json(Model(match sdl {
                    2 => SdlModel::from_sdl2(kind, vid, pid),
                    3 => SdlModel::from_sdl3(kind, vid, pid),
                    _ => return Err(Error::invalid("expected SDL version 2 or 3")),
                }))
            }
            "sdl.moonlight" => {
                let pad = SdlGamepad::from(parse::<Sample>(input)?).moonlight();
                json(json!({"buttons":pad.buttons,"triggers":pad.triggers,"sticks":pad.sticks}))
            }
            "sdl.moonlight_body" => {
                let Body {
                    sample,
                    pad,
                    active_mask,
                } = parse(input)?;
                SdlGamepad::from(sample)
                    .moonlight_body(pad, active_mask)
                    .map(Vec::from)
                    .ok_or_else(|| Error::invalid("controller slot must be 0 through 15"))
            }
            #[cfg(feature = "client-modules")]
            _ => playback::call(method, input),
            #[cfg(not(feature = "client-modules"))]
            _ => Err(Error::unsupported()),
        }
    }
}

#[cfg(test)]
mod tests;
