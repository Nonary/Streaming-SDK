//! Interpret one authenticated launch. Wire numbers belong to a dialect, not a codec registry.
use std::fmt::Write;

pub const REVISION: &str = "186f0393";
pub const HERMES: u32 = 0x4000_0000;
pub const PYRO_MASK: u32 = 0x0780_0000;
#[repr(u32)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Framing {
    Records = 1,
    LengthPrefixed,
    Complete,
    Foundation,
    Helios = 6,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Answer {
    pub format: u32,
    pub framing: Framing,
    pub compression: bool,
    pub full_range: bool,
}
#[derive(Clone, Copy, Debug, Default)]
pub struct Request {
    pub codecs: u32,
    pub ten: bool,
    pub full: bool,
    pub hdr: bool,
    /// Explicitly selected legacy host without a distinct SDP marker.
    pub legacy: bool,
    /// The caller verified a matching host compression version and has an LZ4 decoder.
    pub compression: bool,
    pub link: u32,
    pub pace: u32,
}
pub fn attribute<'a>(sdp: &'a str, key: &str) -> Result<Option<&'a str>, &'static str> {
    let mut hits = sdp
        .lines()
        .filter_map(|line| line.strip_prefix("a=")?.split_once(':'))
        .filter(|(name, _)| *name == key)
        .map(|(_, s)| s.trim());
    let value = hits.next();
    if hits.next().is_some() {
        return Err("ambiguous SDP attribute");
    }
    Ok(value)
}
impl Request {
    pub fn scm(self) -> u32 {
        0x0080_0000 << (u32::from(self.full) + 2 * u32::from(self.ten))
    }
    // The same bit can mean different codecs. Use only after checking the
    // current DESCRIBE marker and the host's announced mask layout.
    fn versioned_profile(self) -> bool {
        if self.codecs & 0x0800_0000 != 0 {
            self.codecs & (self.scm() << 4) != 0
        } else if self.codecs & 0x7000_0000 != 0 {
            self.codecs & (0x1000_0000 << u32::from(self.full)) != 0
                && (!self.ten || self.codecs & 0x4000_0000 != 0)
        } else {
            self.codecs & self.scm() != 0
        }
    }
    fn versioned(self, sdp: &str, answer: &mut Answer) -> Result<(), &'static str> {
        let version = attribute(sdp, "x-ss-pyrowave.version")?;
        let dialects = attribute(sdp, "x-ss-pyrowave.dialects")?;
        let profiles = attribute(sdp, "x-ss-pyrowave.profiles")?;
        let format = attribute(sdp, "x-ss-pyrowave.announceFormat")?;
        let supported = |list: &str, key: &str| list.split_ascii_whitespace().any(|s| s == key);
        let profile = match (self.full, self.ten) {
            (false, false) => "420-sdr8",
            (false, true) => "420-hdr10",
            (true, false) => "444-sdr8",
            (true, true) => "444-hdr10",
        };
        if version.is_some_and(|v| v != "1")
            || !self.versioned_profile()
            || profiles.is_some_and(|list| !supported(list, profile))
        {
            return Err("PyroWave profile or protocol version not offered");
        }
        answer.format = match format {
            Some("100") => 100,
            Some("16") => 16,
            Some("3") => 3,
            None if self.codecs & 0x0800_0000 != 0 => 100,
            None if self.codecs & 0x7000_0000 != 0 => 16,
            None => 3,
            _ => return Err("unsupported PyroWave ANNOUNCE format"),
        };
        if dialects.is_some_and(|d| supported(d, "record-framed")) {
            answer.framing = Framing::Records;
        } else if version == Some("1") && dialects.is_none_or(|d| supported(d, "native-wire-v1")) {
            answer.framing = Framing::Complete;
        } else if dialects.is_some() {
            return Err("unsupported PyroWave framing");
        }
        Ok(())
    }
    pub fn select(self, sdp: &str) -> Result<Answer, &'static str> {
        if sdp.len() > 65536
            || sdp.as_bytes().contains(&0)
            || self.hdr && !self.ten
            || self.pace > 400000
            || self.link > 400000
        {
            return Err("invalid offer or video profile");
        }
        let revision = attribute(sdp, "x-ss-pyrowave.bitstream")?;
        if revision.is_some_and(|r| r != REVISION)
            || (revision.is_none() && sdp.lines().any(|l| l.trim() == "s=Amaterasu"))
        {
            return Err("PyroWave bitstream unavailable for this launch");
        }
        let mappings = || {
            sdp.lines().filter_map(|line| {
                let (pt, name) = line.strip_prefix("a=rtpmap:")?.split_once([' ', '\t'])?;
                Some((pt, name.trim()))
            })
        };
        let mut markers = mappings().filter(|(_, name)| *name == "PYROWAVE/90000");
        let pt = markers.next().map(|(pt, _)| pt);
        if markers.next().is_some() {
            return Err("ambiguous PyroWave offer");
        }
        if pt.is_none() && attribute(sdp, "x-ss-pyrowave.protocolVersion")?.is_some() {
            return crate::foundation::select(self, sdp);
        }
        // Hermes and Ares send both rtpmap:98 AV1 and rtpmap:98 PYROWAVE.
        // Their explicit format 64 and capability distinguish that offer.
        let hermes = pt == Some("98") && self.codecs & HERMES != 0 && !self.ten && !self.full;
        if mappings().any(|(p, name)| {
            let payload = pt.unwrap_or("99");
            p.trim_start_matches('0') == payload
                && (p != payload || (name != "PYROWAVE/90000" && !(hermes && name == "AV1/90000")))
        }) {
            return Err("conflicting payload mapping");
        }
        let mut answer = Answer {
            format: 3,
            framing: Framing::Records,
            compression: false,
            full_range: false,
        };
        let versioned = sdp.lines().any(|line| {
            matches!(
                line.strip_prefix("a=x-ss-pyrowave.")
                    .and_then(|l| l.split_once(':'))
                    .map(|(key, _)| key),
                Some("version" | "dialects" | "profiles" | "announceFormat")
            )
        });
        if versioned && pt != Some("99") {
            return Err("missing PyroWave payload mapping");
        }
        match pt {
            Some("98") if hermes => {
                answer.format = 64;
                answer.framing = Framing::Complete;
            }
            Some("100") => {
                // VipleStream numbers bit depth first, then chroma.
                let bit = 0x0100_0000 << (u32::from(self.ten) + 2 * u32::from(self.full));
                if self.codecs & bit == 0 {
                    return Err("missing VipleStream profile");
                }
                answer.framing = Framing::Complete;
            }
            Some("99") if versioned => self.versioned(sdp, &mut answer)?,
            Some("99") => {
                let mut profiles = sdp.lines().filter_map(|l| {
                    l.strip_prefix("a=fmtp:99 ")
                        .or_else(|| l.strip_prefix("a=fmtp:99\t"))
                        .map(str::trim)
                });
                let params = profiles.next();
                if profiles.next().is_some() {
                    return Err("ambiguous PyroWave profile");
                }
                if params == Some("version=1") && !self.ten && self.codecs & self.scm() != 0 {
                    answer.framing = Framing::Helios;
                } else if let Some(list) = params {
                    let profile = if self.hdr {
                        "pyrowave-186f0393-hdr2020pq420-v1"
                    } else {
                        "pyrowave-186f0393-sdr420-v1"
                    };
                    // Polaris uses one transfer-function token for both chroma
                    // modes and separate 4:4:4 and HDR permission bits.
                    let mask = 0x0080_0000
                        | if self.full { 0x0100_0000 } else { 0 }
                        | if self.ten { 0x0200_0000 } else { 0 };
                    if (self.codecs & mask != mask && (self.full || self.codecs & self.scm() == 0))
                        || self.ten != self.hdr
                        || list
                            .split_ascii_whitespace()
                            .filter(|&p| p == profile)
                            .count()
                            != 1
                    {
                        return Err("incompatible PyroWave colour profile");
                    }
                    answer.framing = Framing::Complete;
                    answer.full_range = true;
                } else if self.codecs & self.scm() == 0 {
                    if revision != Some(REVISION) || !self.versioned_profile() {
                        return Err("no matching PyroWave profile");
                    }
                    answer.format = if self.codecs & 0x0800_0000 != 0 {
                        100
                    } else {
                        16
                    };
                } else if self.legacy {
                    answer.framing = Framing::LengthPrefixed;
                } else if self.compression {
                    answer.compression = true;
                }
            }
            None if self.legacy && revision.is_none() && self.codecs & self.scm() != 0 => {
                answer.framing = Framing::LengthPrefixed
            }
            _ => return Err("no matching PyroWave offer"),
        }
        Ok(answer)
    }
    pub fn announce(self, sdp: &str) -> Result<(Answer, String), &'static str> {
        let a = self.select(sdp)?;
        let mut body = format!("a=x-nv-vqos[0].bitStreamFormat:{} \r\n", a.format);
        if a.framing == Framing::Foundation {
            crate::foundation::announce(self, a.full_range, sdp, &mut body)?;
        }
        if a.framing == Framing::Helios {
            // Fits a 992-byte encrypted NV packet including its 16-byte header.
            body.push_str("a=x-ss-pyrowave.packetSize:976 \r\n");
        }
        if a.framing == Framing::Complete && attribute(sdp, "x-ss-pyrowave.version")? == Some("1") {
            body.push_str(
                "a=x-ss-pyrowave.version:1 \r\na=x-ss-pyrowave.dialect:native-wire-v1 \r\n",
            );
        }
        if attribute(sdp, "x-ss-pyrowave.dialects")?.is_some() {
            if a.framing == Framing::Records {
                body.push_str("a=x-ss-pyrowave.dialect:record-framed \r\n");
            }
            writeln!(body, "a=x-ss-pyrowave.bitstream:{REVISION} \r").unwrap();
        }
        if a.framing == Framing::Records {
            let mut field = |key: &str, value: u32| {
                write!(body, "a=x-ss-video[0].pyrowave{key}:{value} \r\n").unwrap()
            };
            // Presence selects records on Vibepollo. Zero keeps adaptation off on Solarflare.
            field("AdaptiveFec", 0);
            field("AdaptiveBitrate", 0);
            field("Features", if a.compression { 9 } else { 1 });
            if a.compression {
                field("Compression", 1);
            }
            if self.link != 0 {
                field("LinkMbps", self.link);
            }
            if self.pace != 0 {
                field("PaceMbps", self.pace);
            }
        }
        Ok((a, body))
    }
}
