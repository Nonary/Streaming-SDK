//! Resolve the package declarations against this connection's actual offer.
use crate::Result;
use serde::Deserialize;
use std::collections::BTreeSet;

#[derive(Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
struct Channel {
    offer: String,
    #[serde(default)]
    mask: Option<u32>,
    #[serde(default)]
    value: Option<u32>,
    #[serde(default)]
    member: bool,
    #[serde(default)]
    unless: Option<Exclusion>,
    #[serde(default)]
    flags: u32,
    #[serde(default)]
    priority: u8,
    #[serde(default)]
    answer: std::collections::BTreeMap<String, i32>,
    #[serde(default)]
    messages: Vec<Message>,
    #[serde(skip)]
    owners: u16,
}

#[derive(Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
struct Exclusion {
    offer: String,
    value: u32,
}

#[derive(Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Message {
    pub id: u16,
    max: u32,
    #[serde(default)]
    exact: bool,
    #[serde(default)]
    pub receive: bool,
    #[serde(default)]
    pub send: bool,
    pub reliable: bool,
    #[serde(default)]
    pub unsequenced: bool,
    #[serde(default)]
    pub group: u8,
    #[serde(default)]
    variant: u16,
    #[serde(skip)]
    pub recheck: Option<(String, Vec<String>)>,
    /// Plugins that declared the winning channel, by their bit. Zero means
    /// the declarations were never merged.
    #[serde(skip)]
    owners: u16,
}
impl Message {
    pub fn key(&self) -> u32 {
        u32::from(self.id) | u32::from(self.variant) << 16
    }
    pub fn belongs(&self, owners: u16) -> bool {
        self.owners == 0 || self.owners & owners != 0
    }
    pub fn accepts(&self, len: usize) -> bool {
        len <= self.max as usize && (!self.exact || len == self.max as usize)
    }
}

#[derive(Default, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Plan {
    channels: Vec<Channel>,
    pub samples: bool,
    pub units: bool,
    poll_ms: u32,
    poll_us: u64,
    pub max_h264_level: Option<u8>,
}
#[derive(Default)]
pub struct Answer {
    pub flags: u32,
    pub fields: Vec<(String, i32)>,
    pub messages: Vec<Message>,
}

fn attribute(name: &str) -> bool {
    name.starts_with("x-")
        && (3..=96).contains(&name.len())
        && name
            .bytes()
            .all(|v| v.is_ascii_alphanumeric() || b"._-[]".contains(&v))
}

fn number(value: &str) -> Option<u32> {
    let value = value.trim();
    if let Some(hex) = value
        .strip_prefix("0x")
        .or_else(|| value.strip_prefix("0X"))
    {
        u32::from_str_radix(hex, 16).ok()
    } else {
        value.parse().ok()
    }
}

// Only declared lists can span multiple attributes. Validate every member.
fn offered(sdp: &str, name: &str, expected: u32, mask: Option<u32>, member: bool) -> Result<bool> {
    let mut matches = sdp
        .lines()
        .filter_map(|line| line.strip_prefix("a=")?.split_once(':'))
        .filter(|(key, _)| *key == name);
    let Some((_, value)) = matches.next() else {
        return Ok(false);
    };
    if member {
        let mut found = false;
        for v in std::iter::once(value)
            .chain(matches.map(|(_, v)| v))
            .flat_map(|v| v.split(','))
        {
            found |= number(v).ok_or("invalid offer list")? == expected;
        }
        Ok(found)
    } else {
        if matches.next().is_some() {
            return Err("ambiguous offer".into());
        }
        Ok(number(value).ok_or("invalid offer")? & mask.unwrap_or(u32::MAX) == expected)
    }
}

impl Plan {
    pub(crate) fn validate<'a>(
        &self,
        static_fields: impl Iterator<Item = &'a str>,
        public: &[String],
        files: usize,
    ) -> Result<()> {
        let mut fields: BTreeSet<_> = static_fields.map(str::to_ascii_lowercase).collect();
        let mut ids = BTreeSet::new();
        let mut owners = std::collections::BTreeMap::new();
        let mut flags = 63u32; // native feature bits, even when inactive
        if self.channels.len() > 16 * files
            || (self.poll_ms != 0 && self.poll_us != 0)
            || self.max_h264_level.is_some_and(
                |l| !matches!(l, 9..=13 | 20..=22 | 30..=32 | 40..=42 | 50..=52 | 60..=62),
            )
        {
            return Err("invalid transport capabilities".into());
        }
        for (index, c) in self.channels.iter().enumerate() {
            let invalid_offer = if let Some(key) = c.offer.strip_prefix("server.") {
                !public.iter().any(|k| k == key)
                    || c.value.is_some()
                    || c.mask.is_some()
                    || c.flags != 0
                    || c.priority != 0
                    || c.member
                    || !c.answer.is_empty()
                    || c.messages.iter().any(|m| m.receive)
            } else {
                !attribute(&c.offer) || c.value.is_none()
            };
            if invalid_offer
                || c.unless.as_ref().is_some_and(|e| !attribute(&e.offer))
                || c.mask
                    .is_some_and(|m| m == 0 || c.member || c.value.is_none_or(|v| m & v != v))
                || c.flags & flags != 0
            {
                return Err("invalid offer or colliding answer bits".into());
            }
            flags |= c.flags;
            for key in c.answer.keys() {
                if !key.starts_with("x-ml-video.")
                    || key.len() > 64
                    || key.len() < 12
                    || !key[11..]
                        .bytes()
                        .all(|v| v.is_ascii_alphanumeric() || b"_-".contains(&v))
                    || matches!(
                        key.to_ascii_lowercase().as_str(),
                        "x-ml-video.capturetiming" | "x-ml-video.configuredbitratekbps"
                    )
                    || !fields.insert(key.to_ascii_lowercase())
                {
                    return Err("invalid negotiated attribute".into());
                }
            }
            for m in &c.messages {
                if !ids.insert((index, m.key()))
                    || owners
                        .insert((c.priority, m.id), index)
                        .is_some_and(|old| old != index)
                    || (m.variant != 0 && m.receive)
                    || !matches!(m.group, 0 | 6..=15)
                    || (m.unsequenced && m.reliable)
                    || (!m.receive && !m.send)
                    || !(1..=65500).contains(&m.max)
                    || matches!(m.id,
                        0..=2 | 0x100 | 0x109 | 0x10b | 0x10e | 0x200 | 0x201 | 0x204 | 0x206 |
                        0x301 | 0x302 | 0x307 | 0x350 | 0x5500..=0x5506 | 0x5601..=0x5603 | 0xffff
                    )
                {
                    return Err("invalid or reserved message".into());
                }
            }
        }
        if fields.len() > 16 * files || ids.len() > 32 * files {
            return Err("too many transport bindings".into());
        }
        Ok(())
    }
    /// The connection gets what any plugin needs. Each hook still gets only
    /// the samples and polling rate of its own declaration.
    pub(crate) fn merge(&mut self, other: &Self, owner: u16) {
        for channel in &other.channels {
            let mut channel = channel.clone();
            let same = self.channels.iter_mut().find(|have| {
                channel.owners = have.owners;
                **have == channel
            });
            if let Some(have) = same {
                have.owners |= owner;
            } else {
                channel.owners = owner;
                self.channels.push(channel);
            }
        }
        self.samples |= other.samples;
        self.units |= other.units;
        let intervals = [self.poll_interval(), other.poll_interval()];
        self.poll_ms = 0;
        self.poll_us = intervals
            .iter()
            .filter(|i| !i.is_zero())
            .min()
            .map_or(0, |i| i.as_micros() as u64);
        self.max_h264_level = match (self.max_h264_level, other.max_h264_level) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
    }
    pub fn poll_interval(&self) -> std::time::Duration {
        std::time::Duration::from_micros(self.poll_us.max(u64::from(self.poll_ms) * 1000))
    }
    pub fn requires_transport(&self) -> bool {
        self.needs_worker() || self.max_h264_level.is_some() || !self.channels.is_empty()
    }
    pub fn needs_worker(&self) -> bool {
        self.channels.iter().any(|c| !c.messages.is_empty())
            || self.units
            || self.samples
            || !self.poll_interval().is_zero()
    }

    /// Match channels against this session's offer. The caller supplies
    /// reserved native message IDs and the peer's public server fields.
    pub fn negotiate(
        &self,
        sdp: &str,
        reserved: &[u16],
        pyro: bool,
        server: &serde_json::Value,
    ) -> Answer {
        let mut out = Answer::default();
        // Claim all IDs together, only after the offer passes. Fixed native
        // IDs never reach arbitration. Optional native bindings win ties at 0.
        let mut claimed = BTreeSet::new();
        let mut candidates: Vec<_> = self.channels.iter().collect();
        candidates.sort_by_key(|c| std::cmp::Reverse(c.priority));
        for c in candidates {
            if let Some(e) = &c.unless
                && !matches!(offered(sdp, &e.offer, e.value, None, true), Ok(false))
            {
                continue;
            }
            if c.messages
                .iter()
                .any(|m| claimed.contains(&m.id) || (c.priority == 0 && reserved.contains(&m.id)))
            {
                continue;
            }
            let mut messages = c.messages.clone();
            for message in &mut messages {
                message.owners = c.owners;
            }
            if let Some(key) = c.offer.strip_prefix("server.") {
                let Ok(values) =
                    serde_json::from_value::<Vec<String>>(server["fields"][key].clone())
                else {
                    continue;
                };
                if values.is_empty() {
                    continue;
                }
                for message in &mut messages {
                    message.recheck = Some((key.to_owned(), values.clone()));
                }
            } else {
                let Some(expected) = c.value else { continue };
                if !offered(sdp, &c.offer, expected, c.mask, c.member).unwrap_or(false)
                    || pyro && !c.answer.is_empty()
                {
                    continue;
                }
            }
            claimed.extend(messages.iter().map(|m| m.id));
            out.flags |= c.flags;
            out.fields
                .extend(c.answer.iter().map(|(k, v)| (k.clone(), *v)));
            out.messages.extend(messages);
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn polling_interval_is_independent_of_payload_or_media_rates() {
        for (value, us) in [
            (json!({"poll_ms":120001}), 120001000),
            (json!({"poll_us":125}), 125),
            (json!({"poll_us":u64::MAX}), u64::MAX),
        ] {
            let plan: Plan = serde_json::from_value(value).unwrap();
            assert!(plan.validate(std::iter::empty(), &[], 1).is_ok());
            assert!(plan.needs_worker());
            assert_eq!(plan.poll_interval().as_micros(), u128::from(us));
        }
        let both: Plan = serde_json::from_value(json!({"poll_ms":1,"poll_us":15})).unwrap();
        assert!(both.validate(std::iter::empty(), &[], 1).is_err());
    }
    #[test]
    fn delivery_grants_and_priority_are_bound_to_the_offer() {
        let mut plan: Plan = serde_json::from_value(json!({"channels":[{
            "offer":"x-test","member":true,"value":1,"priority":1,
            "messages":[{"id":21776,"max":72,"send":true,"unsequenced":true,"reliable":false},
                        {"id":21776,"max":8,"send":true,"reliable":true,"variant":1,"group":8}]
        }]}))
        .unwrap();
        assert!(plan.validate(std::iter::empty(), &[], 1).is_ok());
        let negotiated = plan.negotiate("a=x-test:0X10\na=x-test:1", &[21776], false, &json!(null));
        assert!(negotiated.messages[0].unsequenced);
        assert_ne!(negotiated.messages[0].key(), negotiated.messages[1].key());
        for text in ["a=x-test:2", "a=x-test:1\na=x-test:oops"] {
            let a = plan.negotiate(text, &[21776], false, &json!(null));
            assert!(a.messages.is_empty());
        }
        plan.channels[0].messages[0].group = 2;
        assert!(plan.validate(std::iter::empty(), &[], 1).is_err());
        plan.channels[0].messages[0].group = 0;
        plan.channels[0].messages[0].reliable = true;
        assert!(plan.validate(std::iter::empty(), &[], 1).is_err());
    }
    #[test]
    fn priority_applies_to_whole_channels_and_only_to_matched_offers() {
        let mut plan: Plan = serde_json::from_value(json!({"channels":[
            {"offer":"x-a","value":1,"priority":1,"flags":128,"messages":[
                {"id":6000,"send":true,"max":1,"reliable":true},
                {"id":6001,"send":true,"max":1,"reliable":true}]},
            {"offer":"x-b","value":1,"priority":2,"flags":64,"messages":[
                {"id":6001,"send":true,"max":2,"reliable":false}]}
        ]}))
        .unwrap();
        for _ in 0..2 {
            assert!(plan.validate(std::iter::empty(), &[], 1).is_ok());
            let result = plan.negotiate("a=x-a:1\na=x-b:1", &[], false, &json!(null));
            assert_eq!(result.flags, 64);
            assert_eq!(result.messages.len(), 1);
            assert_eq!(result.messages[0].max, 2);
            assert_eq!(
                plan.negotiate("a=x-a:1", &[], false, &json!(null)).flags,
                128
            );
            plan.channels.reverse();
        }
        plan.channels[1].priority = 1;
        assert!(plan.validate(std::iter::empty(), &[], 1).is_err());
    }
    #[test]
    fn negotiation_is_unambiguous_and_reserves_native_fields_and_ids() {
        let plan: Plan = serde_json::from_value(json!({"channels":[{
            "offer":"x-peer","value":8,"mask":8,"flags":128,
            "answer":{"x-ml-video.threshold":-1},
            "messages":[{"id":21776,"max":4,"exact":true,"reliable":true,"send":true}]
        }]}))
        .unwrap();
        assert!(plan.validate(std::iter::empty(), &[], 1).is_ok());
        assert!(
            plan.validate(["x-ml-video.threshold"].into_iter(), &[], 1)
                .is_err()
        );
        let gate = |s, reserved: bool| {
            plan.negotiate(
                s,
                if reserved { &[21776] } else { &[] },
                false,
                &json!(null),
            )
        };
        assert_eq!(gate("a=x-peer:0x18", false).flags, 128);
        assert!(gate("a=x-peer:8", false).messages[0].accepts(4));
        assert!(!gate("a=x-peer:8", false).messages[0].accepts(3));
        for text in ["", "a=x-peer:16", "a=x-peer:8\na=x-peer:8", "a=x-peer:8x"] {
            assert!(gate(text, false).messages.is_empty());
        }
        assert_eq!(gate("a=x-peer:8", true).flags, 0);
        assert!(offered("a=x-list:0x5530,0x5536", "x-list", 0x5536, None, true).unwrap());
        assert!(offered("a=x-list:1,?", "x-list", 1, None, true).is_err());
        let mut collision = plan.clone();
        collision.channels[0].messages[0].id = 0x5502;
        assert!(collision.validate(std::iter::empty(), &[], 1).is_err());
        let menu: Plan = serde_json::from_value(json!({"channels":[{
            "offer":"server.Entry","messages":[{"id":24577,"max":1,"send":true,"reliable":true}]
        }]}))
        .unwrap();
        assert!(menu.validate(std::iter::empty(), &[], 1).is_err());
        assert!(
            menu.validate(std::iter::empty(), &["Entry".into()], 1)
                .is_ok()
        );
        assert!(
            menu.negotiate("", &[], false, &json!({}))
                .messages
                .is_empty()
        );
        let a = menu.negotiate("", &[], false, &json!({"fields":{"Entry":["B","A"]}}));
        assert_eq!(a.messages[0].recheck.as_ref().unwrap().1, ["B", "A"]);
    }
}
