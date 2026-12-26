//! Relative mouse sensitivity for one PLAY. The host owns all device I/O.

/// Scale relative motion only. Absolute coordinates, buttons, keys and
/// scrolling never enter this plan. No movement is generated at rest.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(
    feature = "json",
    derive(serde::Serialize, serde::Deserialize),
    serde(try_from = "Wire")
)]
pub struct InputPlan {
    pointer_percent: u16,
}

impl InputPlan {
    pub const IDENTITY: Self = Self {
        pointer_percent: 100,
    };

    /// Only 1 through 200 percent are valid. A worker cannot disable the mouse.
    pub fn new(pointer_percent: u16) -> Option<Self> {
        (1..=200)
            .contains(&pointer_percent)
            .then_some(Self { pointer_percent })
    }

    pub fn pointer_percent(self) -> u16 {
        self.pointer_percent
    }
}

impl Default for InputPlan {
    fn default() -> Self {
        Self::IDENTITY
    }
}

#[cfg(feature = "json")]
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Wire {
    pointer_percent: u16,
}

#[cfg(feature = "json")]
impl TryFrom<Wire> for InputPlan {
    type Error = &'static str;

    fn try_from(wire: Wire) -> Result<Self, Self::Error> {
        Self::new(wire.pointer_percent).ok_or("Relative mouse sensitivity must be 1 to 200 percent")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sensitivity_cannot_disable_the_pointer_or_exceed_double_speed() {
        assert_eq!(InputPlan::default().pointer_percent(), 100);
        for percent in [0, 201, u16::MAX] {
            assert!(InputPlan::new(percent).is_none());
        }
        for percent in [1, 75, 100, 200] {
            assert_eq!(InputPlan::new(percent).unwrap().pointer_percent(), percent);
        }
    }

    #[cfg(feature = "json")]
    #[test]
    fn strict_input_wire_format() {
        let plan = InputPlan::new(75).unwrap();
        let bytes = serde_json::to_vec(&plan).unwrap();
        assert_eq!(serde_json::from_slice::<InputPlan>(&bytes).unwrap(), plan);
        for wire in [
            r#"{"pointer_percent":100,"key":1}"#,
            r#"{"pointer_percent":0}"#,
            r#"{"pointer_percent":201}"#,
            r#"{"pointer_percent":50,"pointer_percent":150}"#,
            "{}",
        ] {
            assert!(serde_json::from_str::<InputPlan>(wire).is_err(), "{wire}");
        }
    }
}
