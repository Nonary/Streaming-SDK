//! Source selection for the Virtual Screen capture plugin.
use super::VirtualScreenSource;
use serde::Deserialize;
use vibeshine_sdk::{
    drivers::{DriverDependency, LINUX_VIBESHINE_DRM, Requirement},
    settings::{Error, Field, FieldKind, Schema, Snapshot},
};

pub const MODULE_ID: &str = "vibeshine.virtual-screen";

pub fn driver_dependency() -> DriverDependency {
    DriverDependency::new(LINUX_VIBESHINE_DRM, Requirement::Required)
}

pub fn schema() -> Schema {
    Schema {
        title: "Virtual Screen capture".into(),
        fields: vec![
            Field {
                key: "card".into(),
                label: "DRM card number".into(),
                description: Some("Use −1 to locate the managed Vibeshine card automatically, or enter its card number.".into()),
                kind: FieldKind::Integer {
                    default: -1,
                    min: Some(-1),
                    max: Some((1 << 20) - 1),
                    step: Some(1),
                },
            },
            Field {
                key: "connector".into(),
                label: "Virtual connector number".into(),
                description: Some("For Virtual-1, enter 1. Capture uses this connector on the next session. The display session must already own and present to it.".into()),
                kind: FieldKind::Integer {
                    default: 1,
                    min: Some(1),
                    max: Some(i32::MAX.into()),
                    step: Some(1),
                },
            },
        ],
        components: serde_json::from_str(include_str!("../settings/layout.json"))
            .expect("bundled Virtual Screen layout"),
    }
}

/// Resolve once per session so an edit cannot redirect an in-flight capture.
pub fn selected_source(snapshot: &Snapshot) -> Result<VirtualScreenSource, Error> {
    #[derive(Deserialize)]
    struct Selection {
        card: i32,
        connector: u32,
    }
    let Selection { card, connector } = snapshot.decode()?;
    let card = match card {
        -1 => None,
        0..=1_048_575 => Some(card as u32),
        _ => return Err(Error::InvalidValue),
    };
    if connector == 0 || connector > i32::MAX as u32 {
        return Err(Error::InvalidValue);
    }
    Ok(VirtualScreenSource { card, connector })
}
