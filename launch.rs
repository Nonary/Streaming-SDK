//! Linked launch targets, version 1. Identifiers are local registration data.
//! A remote recommendation never supplies a route, address or executable.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Contract {
    pub provider: &'static str,
    pub feature: &'static str,
    pub client: &'static str,
    pub version: u16,
    pub namespace: &'static str,
}

pub fn identifier(s: &str) -> bool {
    (1..=64).contains(&s.len())
        && !matches!(s, "." | "..")
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b".-_".contains(&b))
}

impl Contract {
    pub fn valid(self) -> bool {
        self.version != 0
            && [self.provider, self.feature, self.client, self.namespace]
                .into_iter()
                .all(identifier)
    }
    pub fn prefix(self) -> String {
        format!("{}-v{}", self.namespace, self.version)
    }
    pub fn path(self, key: &str, resume: bool) -> Option<String> {
        (self.valid() && identifier(key)).then(|| {
            format!(
                "{}/{key}/{}",
                self.prefix(),
                if resume { "resume" } else { "launch" }
            )
        })
    }
}

/// Authenticated discovery data. Only an exact match to a linked contract can
/// produce a local action. Never display the peer-provided key as a label.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Feature {
    pub provider: String,
    pub id: String,
    pub client: String,
    pub version: u16,
    pub capability: String,
}
impl Feature {
    pub fn matches(&self, contract: Contract, key: &str) -> bool {
        contract.valid()
            && identifier(key)
            && self.provider == contract.provider
            && self.id == contract.feature
            && self.client == contract.client
            && self.version == contract.version
            && self.capability == key
    }
}
