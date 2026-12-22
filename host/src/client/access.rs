//! Device authorization is expressed in terms of operations. Plugins own
//! their field names, values, permission format, labels and checks. Core
//! evaluates the installed rules against the operator's committed records.
use crate::settings::{Schema, Values};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Device rules apply directly to these operations and to registered routes.
/// RESUME, INPUT and CANCEL use the resolved action, including alternate
/// client tiles. Rules on public operations such as DISCOVER or PAIR require
/// an already paired caller. Use a guard for a different check or scope.
pub mod operations {
    pub const PAIR: &str = "device.pair";
    pub const FORGET: &str = "device.forget";
    pub const DISCOVER: &str = "server.discover";
    pub const PROBE: &str = "network.probe";
    pub const ASSET: &str = "library.asset";
    pub const RESUME: &str = "application.resume";
    pub const INPUT: &str = "application.input";
    pub const CANCEL: &str = "application.cancel";
    pub const CATALOG: &str = "library.list";
    /// Explicit, default-off device permission for standard-video preferences
    /// at launch. Live adjustments use their own route grants.
    pub const VIDEO_PLAN: &str = "stream.video_plan";
    pub const VIEW: &str = "stream.view";
    pub const LAUNCH: &str = "application.launch";
    pub const KEYBOARD: &str = "input.keyboard";
    pub const MOUSE: &str = "input.mouse";
    pub const CONTROLLER: &str = "input.controller";
    pub const PEN: &str = "input.pen";
    pub const TOUCH: &str = "input.touch";
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DevicePolicy {
    pub schema: Option<Schema>,
    /// By default the host stores each field in this provider's namespace.
    /// Only a primary protocol can expose a field at the top level of the
    /// management API to support an existing client format.
    pub exports: Vec<String>,
    pub rules: Vec<Rule>,
    /// Opt-in defaults for new pairings only. Existing policies always win.
    pub enrollment: Option<Enrollment>,
    /// Optional bit editors for integer fields in the device console.
    pub flags: Vec<Flags>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Enrollment {
    pub when_enabled: String,
    pub first: Values,
    pub subsequent: Values,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Flags {
    pub field: String,
    pub items: Vec<(u32, String)>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Rule {
    pub operation: String,
    pub field: String,
    pub require: Check,
}

/// Host-verifiable evidence of operator intent. A missing or invalid
/// setting never satisfies a required check. A provider's own action
/// handler may impose additional checks before handling or forwarding.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Check {
    AnyBits(u32),
    AllBits(u32),
    Equals(Value),
    OneOf(Vec<Value>),
}

impl DevicePolicy {
    pub fn permits(&self, operation: &str, values: &Values) -> bool {
        self.rules
            .iter()
            .filter(|rule| rule.operation == operation)
            .all(|rule| {
                values
                    .get(&rule.field)
                    .is_some_and(|value| match &rule.require {
                        Check::Equals(expected) => value == expected,
                        Check::OneOf(options) => options.contains(value),
                        Check::AnyBits(mask) => integer(value).is_some_and(|n| n & mask != 0),
                        Check::AllBits(mask) => integer(value).is_some_and(|n| n & mask == *mask),
                    })
            })
    }
}

fn integer(value: &Value) -> Option<u32> {
    value.as_u64().and_then(|n| n.try_into().ok())
}

/// Preferences contain no pairing identifier, command text or authority.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DevicePreferences {
    pub prefer_virtual: bool,
    pub display_mode: String,
}
