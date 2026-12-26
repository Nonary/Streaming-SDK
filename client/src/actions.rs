//! Local, declarative library actions. The launcher owns pairing and rechecks
//! both advertisements on execution, including execution of a saved default.
use crate::launch::Contract;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Action {
    /// Stable local choice ID, scoped to the contract's client ID.
    pub id: &'static str,
    pub label: &'static str,
    pub target: &'static str,
    /// A different, independently paired port on the same address only.
    pub port: Option<u16>,
    /// A locally enabled action may handle ordinary Play on this same host.
    /// A remote action always requires selection or a saved preference.
    pub primary: bool,
    /// Optional per-host default preference key and label.
    pub preference: Option<(&'static str, &'static str)>,
    /// Require local audio and focused input. Never substitute host speakers.
    pub focused: bool,
}

pub struct Menu {
    pub contract: Contract,
    pub source: &'static str,
    pub actions: Vec<Action>,
    pub message: String,
    pub configure: bool,
}

impl Menu {
    pub fn valid(&self) -> bool {
        use crate::launch::identifier;
        let mut seen = std::collections::BTreeSet::new();
        self.contract.valid()
            && identifier(self.source)
            && self.message.len() <= 512
            && self.actions.len() <= 16
            && self.actions.iter().filter(|a| a.primary).count() <= 1
            && self.actions.iter().all(|a| {
                identifier(a.id)
                    && seen.insert(a.id)
                    && identifier(a.target)
                    && (!a.primary || a.port.is_none())
                    && a.port != Some(0)
                    && (a.port.is_some() || a.target == self.source)
                    && !a.label.is_empty()
                    && a.label.len() <= 128
                    && a.preference.is_none_or(|(key, label)| {
                        identifier(key) && !label.is_empty() && label.len() <= 128
                    })
            })
    }
}

/// One optional callback per linked provider. Configuration is local and
/// validated by the launcher. None means its settings could not be loaded.
pub type Describe = fn(
    &crate::launch::Feature,
    Option<&std::collections::BTreeMap<String, serde_json::Value>>,
) -> Option<Menu>;
