use super::{DevicePreferences, Entry, Fields, TileAction};
use crate::settings::Values;
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DisplayMode {
    pub width: u32,
    pub height: u32,
    pub refresh_millihz: u32,
}

impl DisplayMode {
    pub fn fps(self) -> u32 {
        self.refresh_millihz.saturating_add(500) / 1000
    }

    pub fn scaled(self, factor: u32) -> Option<Self> {
        if factor == 100 {
            return Some(self);
        }
        let scale = |size: u32| {
            u32::try_from(u64::from(size) * u64::from(factor) / 100)
                .ok()
                .map(|v| v & !1)
        };
        let width = scale(self.width)?;
        let height = scale(self.height)?;
        ((320..=8192).contains(&width) && (240..=8192).contains(&height)).then_some(Self {
            width,
            height,
            ..self
        })
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GamepadMode {
    #[default]
    Inherit,
    Disabled,
    Auto,
    Xbox360,
    XboxOne,
    DualShock4,
    DualSense,
    Switch,
    Unsupported,
}

impl GamepadMode {
    pub fn family(self) -> Option<crate::stream::GamepadFamily> {
        use crate::stream::GamepadFamily;
        match self {
            Self::Xbox360 | Self::XboxOne => Some(GamepadFamily::Xbox),
            Self::DualShock4 | Self::DualSense => Some(GamepadFamily::PlayStation),
            Self::Switch => Some(GamepadFamily::Nintendo),
            _ => None,
        }
    }
}

/// Saved application preferences. These are a public subset of the
/// record and contain no executable, arguments, paths or environment.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppPreferences {
    pub gamepad: GamepadMode,
    pub scale_factor: Option<u32>,
    pub virtual_display: bool,
    pub use_app_identity: bool,
    pub per_client_app_identity: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Launch {
    pub app: Entry,
    pub tile: Option<TileAction>,
    pub preferences: AppPreferences,
    /// Validated values from this provider's application schema only.
    pub attributes: Values,
    pub device: DevicePreferences,
    pub requested: DisplayMode,
    pub virtual_display: Option<bool>,
    pub hdr: bool,
    pub local_audio: bool,
    pub active: bool,
    pub fields: Fields,
    pub context: Values,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Identity {
    #[default]
    Device,
    Application,
    DeviceApplication,
}

/// Preferences for a new standard-video connection. A ceiling can only
/// reduce the negotiated encoder budget. Repair keeps the peer's shard
/// minimum. The host may omit either field and preserves codec-specific
/// policies. Requires an explicit default-off VIDEO_PLAN device rule.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct InitialVideo {
    /// 128 through 100,000 kbit/s.
    pub ceiling_kbps: Option<u32>,
    /// 5 through 50 percent.
    pub repair_percent: Option<u8>,
}

/// One `Agreement::Unsigned` input on a specific launch channel.
/// The host uses the value only when every requirement of that channel matches.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NegotiatedValue {
    pub channel: String,
    pub key: String,
}

/// A proposal can select existing host effects. No environment values,
/// scripts or process identifiers can be supplied by a provider.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Plan {
    pub display: Option<DisplayMode>,
    pub virtual_refresh_millihz: Option<u32>,
    pub virtual_display: Option<bool>,
    pub isolate: bool,
    pub identity: Identity,
    pub unnamed_device: Option<String>,
    pub scale_percent: Option<u32>,
    pub gamepad: GamepadMode,
    pub actions: bool,
    pub variables: Vec<Variable>,
    pub rates: Vec<RateRule>,
    pub video: InitialVideo,
    /// With the VIDEO_PLAN grant, use this negotiated percentage (5 through 50)
    /// for standard video from the first picture. Otherwise retain the static
    /// repair preference or the host's negotiated value.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repair_from: Option<NegotiatedValue>,
    /// Compiled by the host before RTSP. No worker runs in the handshake.
    pub channels: Vec<Channel>,
    /// Opt this specific launch into scoped stream lifecycle callbacks.
    pub observe_stream: bool,
}

/// A variable names a host value in a provider's script namespace.
/// Each binding is constrained to a known application or client property.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Variable {
    pub name: String,
    pub value: Property,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Property {
    AppId,
    AppName,
    AppUuid,
    AppStatus,
    ClientId,
    ClientName,
    Width,
    Height,
    FrameRate,
    RoundedFrameRate,
    Hdr,
    GamepadMap,
    HostAudio,
    Optimize,
    AudioConfiguration,
    Surround,
    ScalePercent,
}

/// Precomputed, ordered alternatives for a decoder's ANNOUNCE rate.
/// The first matching interval wins. No provider call runs under RTSP
/// locks or on the media thread. The host still enforces its limits.
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RateRule {
    pub minimum_millihz: u32,
    pub maximum_millihz: u32,
    pub encoding: EncodingRate,
    pub budget_multiplier: u8,
    pub fractional_only: bool,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EncodingRate {
    Announced,
    Fixed(u32),
    PreferAnnounced { otherwise: u32 },
}

/// A per-launch feature. Both sides can use different SDP attributes.
/// All requirements must match. An empty list needs only an active launch.
/// An offer is never allowed to redefine base transport or codec attributes.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Channel {
    pub name: String,
    pub offer: Option<Attribute>,
    pub require: Vec<Agreement>,
    pub outputs: Vec<Output>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Attribute {
    pub key: String,
    pub value: String,
}

/// Predicates operate on one non-repeated ANNOUNCE attribute. Plugins
/// receive channel names and opted-in unsigned values. The host retains the
/// SDP and encryption keys.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum Agreement {
    Exact(Attribute),
    /// A decimal number within both inclusive bounds. Only values from
    /// fully accepted channels are returned in the negotiated map.
    Unsigned {
        key: String,
        min: u32,
        max: u32,
    },
    /// A nonzero decimal u32 mask. Every selected bit must be set. Other
    /// client flags do not change this channel or grant access.
    AllBits(Attribute),
    /// Match one token in an extensible list separated by commas or
    /// semicolons. For name=value inputs, repeating a name is ambiguous.
    Token(Attribute),
}

impl Agreement {
    pub fn key(&self) -> &str {
        match self {
            Self::Exact(a) | Self::Token(a) | Self::AllBits(a) => &a.key,
            Self::Unsigned { key, .. } => key,
        }
    }

    pub fn matches(&self, wire: &str) -> bool {
        match self {
            Self::Exact(a) => wire == a.value,
            Self::Unsigned { min, max, .. } => {
                wire.len() <= 10
                    && wire.bytes().all(|b| b.is_ascii_digit())
                    && wire
                        .parse::<u32>()
                        .is_ok_and(|v| (*min..=*max).contains(&v))
            }
            Self::AllBits(a) => {
                let decimal = |s: &str| {
                    s.bytes()
                        .all(|b| b.is_ascii_digit())
                        .then(|| s.parse::<u32>().ok())
                        .flatten()
                };
                matches!((decimal(wire),decimal(&a.value)),(Some(value),Some(mask)) if mask!=0 && value & mask == mask)
            }
            Self::Token(a) => {
                fn key(token: &str) -> &str {
                    token.split_once('=').map_or(token, |(key, _)| key)
                }
                let name = key(&a.value);
                let mut candidates = wire
                    .split([',', ';'])
                    .map(str::trim)
                    .filter(|v| key(v) == name);
                !name.is_empty()
                    && candidates.next() == Some(&a.value)
                    && candidates.next().is_none()
            }
        }
    }
}

/// Use a dedicated ENet channel (1..=47) for ordered or reliable output.
/// The peer must negotiate that many channels. Channel 8 is unavailable
/// when the stream uses waveform feedback. A missing optional ACK retires
/// only that output channel. Unsequenced messages stay on channel zero.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ControlDelivery {
    #[default]
    Unsequenced,
    Sequenced(u8),
    Reliable(u8),
}

impl ControlDelivery {
    pub fn lane(self) -> u8 {
        match self {
            Self::Unsequenced => 0,
            Self::Sequenced(n) | Self::Reliable(n) => n,
        }
    }
}

/// An outbound packet requires a specific connected route and direction.
/// The host owns the peer, sequencing, delivery queue and encryption.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Output {
    pub operation: String,
    pub kind: u16,
    pub max_body: usize,
    #[serde(default)]
    pub delivery: ControlDelivery,
}
