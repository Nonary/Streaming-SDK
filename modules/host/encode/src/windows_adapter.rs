//! Normalize saved Windows adapter preferences at the trusted host boundary.
//! Description matching is exact and requires a complete, unambiguous catalog.
#[path = "windows_adapter_gate.rs"]
mod gate;
#[cfg(windows)]
#[path = "windows_adapter_lookup.rs"]
mod lookup;

use std::fmt;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct AdapterLuid {
    low: u32,
    high: u32,
}

impl AdapterLuid {
    pub(crate) fn new(high: u32, low: u32) -> Self {
        Self { low, high }
    }

    #[cfg(windows)]
    pub(crate) fn bytes(self) -> [u8; 8] {
        let mut bytes = [0u8; 8];
        bytes[..4].copy_from_slice(&self.low.to_le_bytes());
        bytes[4..].copy_from_slice(&self.high.to_le_bytes());
        bytes
    }
}

impl fmt::Display for AdapterLuid {
    fn fmt(&self, target: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(target, "dxgi:{:08x}:{:08x}", self.high, self.low)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AdapterLookupError {
    InvalidIdentity,
    Ambiguous,
    NotFound,
    InventoryIncomplete,
}

impl AdapterLookupError {
    pub fn reason(self) -> &'static str {
        match self {
            Self::InvalidIdentity => "The saved Windows adapter LUID is malformed",
            Self::Ambiguous => "More than one Windows adapter matches the saved identity",
            Self::NotFound => "No Windows adapter matches the saved identity",
            Self::InventoryIncomplete => {
                "Windows adapter inventory could not establish a unique match"
            }
        }
    }

    pub fn evidence_incomplete(self) -> bool {
        self == Self::InventoryIncomplete
    }
}

impl fmt::Display for AdapterLookupError {
    fn fmt(&self, target: &mut fmt::Formatter<'_>) -> fmt::Result {
        target.write_str(self.reason())
    }
}

impl std::error::Error for AdapterLookupError {}

fn hex_word(input: &str) -> Option<u32> {
    let digits = input
        .strip_prefix("0x")
        .or_else(|| input.strip_prefix("0X"))
        .unwrap_or(input);
    if digits.is_empty() || digits.len() > 8 || !digits.bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        return None;
    }
    u32::from_str_radix(digits, 16).ok()
}

pub(crate) fn parse_luid(value: &str) -> Result<Option<AdapterLuid>, AdapterLookupError> {
    let Some((prefix, value)) = value.split_once(':') else {
        return Ok(None);
    };
    if prefix.eq_ignore_ascii_case("dxgi") {
        let (high, low) = value
            .split_once(':')
            .and_then(|(high, low)| Some((hex_word(high)?, hex_word(low)?)))
            .ok_or(AdapterLookupError::InvalidIdentity)?;
        return Ok(Some(AdapterLuid::new(high, low)));
    }
    if prefix.eq_ignore_ascii_case("luid") {
        if value.len() != 16 || !value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(AdapterLookupError::InvalidIdentity);
        }
        let mut bytes = [0u8; 8];
        for (index, byte) in bytes.iter_mut().enumerate() {
            *byte = u8::from_str_radix(&value[index * 2..index * 2 + 2], 16)
                .map_err(|_| AdapterLookupError::InvalidIdentity)?;
        }
        // PyroWave's raw alias is the little-endian Windows LUID structure,
        // whose low 32 bits precede its high 32 bits in memory.
        let (low, high) = bytes.split_at(4);
        return Ok(Some(AdapterLuid::new(
            u32::from_le_bytes(high.try_into().unwrap()),
            u32::from_le_bytes(low.try_into().unwrap()),
        )));
    }
    Ok(None)
}

struct Adapter {
    luid: AdapterLuid,
    description: Option<String>,
    pnp_id: Option<String>,
}

struct Inventory {
    rows: Vec<Adapter>,
    complete: bool,
}

fn select(
    name: &str,
    pnp_id: Option<&str>,
    inventory: Inventory,
) -> Result<Option<String>, AdapterLookupError> {
    // Exact PnP instance IDs identify adapters independently of other catalog
    // rows. A human description requires every candidate to have a known name.
    let mut complete = inventory.complete;
    let mut found = None;
    for row in &inventory.rows {
        let field = if pnp_id.is_some() {
            &row.pnp_id
        } else {
            &row.description
        };
        let Some(field) = field else {
            complete = false;
            continue;
        };
        let matched = pnp_id.map_or_else(
            || field == name,
            |wanted| field.eq_ignore_ascii_case(wanted),
        );
        if matched && found.replace(row.luid).is_some() {
            return Err(AdapterLookupError::Ambiguous);
        }
    }
    match found {
        Some(luid) if complete || pnp_id.is_some() => Ok(Some(luid.to_string())),
        _ if complete => Err(AdapterLookupError::NotFound),
        _ => Err(AdapterLookupError::InventoryIncomplete),
    }
}

fn resolve_with(
    name: Option<&str>,
    pnp_id: Option<&str>,
    read_inventory: impl FnOnce(bool) -> Inventory,
) -> Result<Option<String>, AdapterLookupError> {
    let name = name.unwrap_or_default();
    let pnp_id = pnp_id.filter(|id| !id.is_empty());
    if pnp_id.is_none()
        && let Some(explicit) = parse_luid(name)?
    {
        return Ok(Some(explicit.to_string()));
    }
    if name.is_empty() && pnp_id.is_none() {
        return Ok(None);
    }
    select(name, pnp_id, read_inventory(pnp_id.is_some()))
}

/// Resolve the saved adapter name and PnP identity for a new Windows encoder
/// session. The supplied preference comes from trusted host settings.
#[cfg(windows)]
pub fn resolve(
    name: Option<&str>,
    pnp_id: Option<&str>,
    logger: &vibeshine_sdk::logging::Logger,
) -> Result<Option<String>, AdapterLookupError> {
    resolve_with(name, pnp_id, |read_pnp| lookup::read(read_pnp, logger))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gpu(low: u32, name: Option<&str>, pnp_id: Option<&str>) -> Adapter {
        Adapter {
            luid: AdapterLuid::new(0, low),
            description: name.map(str::to_owned),
            pnp_id: pnp_id.map(str::to_owned),
        }
    }

    #[test]
    fn empty_preference_and_explicit_luids_do_not_enumerate() {
        let no_lookup = |_| panic!("the saved choice requires no lookup");
        assert_eq!(resolve_with(Some(""), None, no_lookup), Ok(None));
        for alias in ["DXGI:0X90abcdef:0x12345678", "LUID:78563412EFCDAB90"] {
            assert_eq!(
                resolve_with(Some(alias), None, no_lookup),
                Ok(Some("dxgi:90abcdef:12345678".to_owned()))
            );
        }
        for invalid in [
            "dxgi:1:",
            "dxgi:100000000:1",
            "luid:0000",
            "luid:000000000000000g",
        ] {
            assert_eq!(
                resolve_with(Some(invalid), None, no_lookup),
                Err(AdapterLookupError::InvalidIdentity)
            );
        }
    }

    #[test]
    fn pnp_identity_wins_over_a_stale_or_duplicated_name() {
        let lookup = |pnp: bool| {
            assert!(pnp);
            Inventory {
                rows: vec![
                    gpu(1, Some("old name"), Some("PCI\\VEN_0001")),
                    gpu(2, Some("renamed adapter"), Some("PCI\\VEN_0002")),
                    gpu(3, Some("old name"), None),
                ],
                complete: false,
            }
        };
        assert_eq!(
            resolve_with(Some("old name"), Some("pci\\ven_0002"), lookup),
            Ok(Some("dxgi:00000000:00000002".to_owned()))
        );
        assert_eq!(
            resolve_with(None, Some("PCI\\VEN_0002"), lookup),
            Ok(Some("dxgi:00000000:00000002".to_owned()))
        );
        assert_eq!(
            resolve_with(Some("dxgi:0:1"), Some("PCI\\VEN_0002"), lookup),
            Ok(Some("dxgi:00000000:00000002".to_owned()))
        );
        assert_eq!(
            resolve_with(Some("old name"), Some("unknown"), lookup),
            Err(AdapterLookupError::InventoryIncomplete)
        );
    }

    #[test]
    fn known_absence_of_pnp_never_falls_back_to_the_description() {
        let inventory = Inventory {
            rows: vec![gpu(1, Some("NVIDIA GPU"), Some("PCI\\VEN_0001"))],
            complete: true,
        };
        assert_eq!(
            select("NVIDIA GPU", Some("stale"), inventory),
            Err(AdapterLookupError::NotFound)
        );
    }

    #[test]
    fn names_are_exact_and_a_complete_catalog_must_prove_uniqueness() {
        let catalog = |complete| Inventory {
            rows: vec![
                gpu(2, Some("Intel Arc"), None),
                gpu(3, Some("Intel Arc B580"), None),
            ],
            complete,
        };
        assert_eq!(
            select("Intel Arc", None, catalog(true)),
            Ok(Some("dxgi:00000000:00000002".into()))
        );
        assert_eq!(
            select("Intel", None, catalog(true)),
            Err(AdapterLookupError::NotFound)
        );
        assert_eq!(
            select("Intel Arc", None, catalog(false)),
            Err(AdapterLookupError::InventoryIncomplete)
        );
    }

    #[test]
    fn duplicated_names_or_pnp_ids_never_choose_an_adapter() {
        for pnp_id in [None, Some("PCI\\VEN_0001")] {
            let inventory = Inventory {
                rows: vec![
                    gpu(1, Some("NVIDIA GPU"), Some("PCI\\VEN_0001")),
                    gpu(2, Some("NVIDIA GPU"), Some("PCI\\VEN_0001")),
                ],
                complete: true,
            };
            assert_eq!(
                select("NVIDIA GPU", pnp_id, inventory),
                Err(AdapterLookupError::Ambiguous)
            );
        }
    }
}
