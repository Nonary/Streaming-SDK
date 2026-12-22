//! Shared by two independently packaged workers. The host knows only the
//! operator's interface and operation grants, never the preset vocabulary.
use serde::{Deserialize, Serialize};
use vibeshine_sdk::interfaces::Method;

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Preset {
    Balanced,
    Detail,
    Motion,
}

pub const READ: Method<String, Option<Preset>> = Method::new("example.presets", 1, 0, "read");
pub const WRITE: Method<(String, Preset), Option<Preset>> =
    Method::new("example.presets", 1, 0, "write");
