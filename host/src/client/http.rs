//! Declarative paired HTTP operations. No executable matchers or raw headers.
use super::{Fields, Source};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Content {
    Text,
    Json,
    Png,
    Jpeg,
    Webp,
    Binary,
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Success {
    #[default]
    Ok,
    Created,
    Accepted,
    NoContent,
    /// The body starts at the requested offset and may be a bounded
    /// prefix of the requested bytes. The host derives Content-Range.
    Partial {
        length: u64,
    },
}

/// A provider may explain an unsuccessful application-level lookup or
/// update on its own paired HTTP route. Authentication, authorization,
/// transport failures and all stream decisions remain host-owned.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ProblemStatus {
    BadRequest,
    NotFound,
    Conflict,
    PreconditionFailed,
    /// Use only when the requested range misses the entire object.
    RangeNotSatisfiable {
        length: u64,
    },
    UnprocessableContent,
    TooManyRequests,
    Unavailable,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Response {
    /// Unsigned response values for names declared by this Object route.
    /// All HTTP framing, digests and security headers remain host-owned.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub numbers: std::collections::BTreeMap<String, u64>,
    pub content: Content,
    pub body: Vec<u8>,
    #[serde(default)]
    pub status: Success,
    /// Unquoted identifier. The host handles If-None-Match for GET.
    #[serde(default)]
    pub etag: Option<String>,
}

impl Response {
    pub fn new(content: Content, body: impl Into<Vec<u8>>) -> Self {
        Self {
            numbers: Default::default(),
            content,
            body: body.into(),
            status: Success::Ok,
            etag: None,
        }
    }
    pub fn text(body: impl Into<String>) -> Self {
        Self::new(Content::Text, body.into())
    }
    pub fn json(value: &serde_json::Value) -> Self {
        Self::new(Content::Json, value.to_string())
    }
}

/// Public metadata for a single paired object route. Use distinct
/// `X-<namespace>-<name>` fields, up to eight names per direction plus a digest.
/// A declared numeric input is required exactly once. The host verifies SHA-256
/// before invoking the provider and can return the digest of the final
/// body. A digest is hexadecimal and is never used as authentication.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ObjectHeaders {
    pub request_numbers: Vec<String>,
    /// Optional fields on writes. Only an exact match from the declared
    /// list reaches ActionRequest::choices. Duplicate or unknown values
    /// fail before dispatch. Omitted fields have no entry.
    #[serde(skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub request_choices: std::collections::BTreeMap<String, Vec<String>>,
    pub response_numbers: Vec<String>,
    /// GET only. Return one required public query identifier in a response
    /// field. The host copies the value from this request, never the worker.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub echo_query: Option<QueryEcho>,
    pub verify_sha256: Option<String>,
    pub send_sha256: Option<String>,
    /// GET only. Deliver one typed byte range to an Object handler.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub byte_ranges: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QueryEcho {
    /// A name in Manifest::query. Values are 1..=64 ASCII letters,
    /// digits, dots, underscores or hyphens.
    pub field: String,
    /// A public application header reserved for this echo.
    pub header: String,
}

/// A single HTTP byte range. The upper bound on the wire is inclusive.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum ByteRange {
    From { first: u64, last: Option<u64> },
    Suffix(u64),
}

impl ByteRange {
    /// Resolve against the current representation to a half-open interval.
    /// Return None for an unsatisfiable range, including an empty object.
    /// Limit the read to the route's max_reply before allocating.
    pub fn resolve(self, length: u64) -> Option<std::ops::Range<u64>> {
        let range = match self {
            Self::From { first, last } => {
                first..last.map_or(length, |n| n.saturating_add(1).min(length))
            }
            Self::Suffix(n) => length.saturating_sub(n)..length,
        };
        (!range.is_empty()).then_some(range)
    }
}

struct Capture<'a> {
    name: &'a str,
    allowed: Option<&'a str>,
    digits: bool,
}

impl<'a> Capture<'a> {
    fn parse(segment: &'a str) -> Option<Self> {
        let inside = segment.strip_prefix('{')?.strip_suffix('}')?;
        let (name, allowed) = inside
            .split_once('=')
            .map_or((inside, None), |(name, values)| (name, Some(values)));
        let digits = name.ends_with(":digits");
        Some(Self {
            name: name.strip_suffix(":digits").unwrap_or(name),
            allowed,
            digits,
        })
    }

    fn valid(&self) -> bool {
        !(self.digits && self.allowed.is_some())
            && !self.name.is_empty()
            && self.name.len() <= 32
            && self
                .name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_')
            && self.allowed.is_none_or(|s| {
                let mut choices = std::collections::BTreeSet::new();
                s.split('|')
                    .all(|part| component(part) && choices.insert(part) && choices.len() <= 16)
            })
    }

    fn accepts(&self, v: &str) -> bool {
        (!self.digits || (!v.is_empty() && v.bytes().all(|b| b.is_ascii_digit())))
            && self
                .allowed
                .is_none_or(|s| s.split('|').any(|value| value == v))
    }
}

fn intersect(a: &str, b: &str) -> bool {
    match (Capture::parse(a), Capture::parse(b)) {
        (None, None) => a == b,
        (Some(c), None) => c.accepts(b),
        (None, Some(c)) => c.accepts(a),
        (Some(x), Some(y)) => match (x.allowed, y.allowed) {
            (Some(s), _) => s.split('|').any(|v| y.accepts(v)),
            (_, Some(s)) => s.split('|').any(|v| x.accepts(v)),
            (None, None) => true,
        },
    }
}

fn component(s: &str) -> bool {
    !matches!(s, "" | "." | "..")
        && s.len() <= 256
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._~-:@".contains(&b))
}

// Accept escaped identifier bytes only. There is no second decoding step,
// path traversal, arbitrary trailing suffix or encoded separator.
fn decode(s: &str) -> Option<String> {
    let mut out = String::new();
    let mut bytes = s.bytes();
    while let Some(b) = bytes.next() {
        let b = if b == b'%' {
            let mut digit = || char::from(bytes.next()?).to_digit(16);
            (digit()? * 16 + digit()?) as u8
        } else {
            b
        };
        out.push(char::from(b));
    }
    component(&out).then_some(out)
}

impl Source {
    pub fn path(&self) -> Option<&str> {
        match self {
            Self::Get(s) | Self::Post(s) | Self::Put(s) | Self::Delete(s) | Self::Patch(s) => {
                Some(s)
            }
            Self::Control(_)
            | Self::Negotiated { .. }
            | Self::Interval { .. }
            | Self::FrameSent => None,
        }
    }

    pub fn valid_template(path: &str) -> bool {
        let mut names = std::collections::BTreeSet::new();
        path.starts_with('/')
            && path.len() <= 256
            && path[1..]
                .split('/')
                .enumerate()
                .all(|(i, s)| match Capture::parse(s) {
                    None => component(s),
                    Some(n) => i > 0 && n.valid() && names.insert(n.name) && names.len() <= 8,
                })
    }

    /// Whether two declarations could match the same request.
    pub fn overlaps(&self, other: &Self) -> bool {
        // An exclusive legacy claim may never receive a mis-sized or
        // unnegotiated packet from a protocol reusing its number.
        if let (Self::Control(a), Self::Negotiated { kind: b, .. })
        | (Self::Negotiated { kind: b, .. }, Self::Control(a)) = (self, other)
        {
            return a == b;
        }
        if std::mem::discriminant(self) != std::mem::discriminant(other) {
            return false;
        }
        if let (
            Self::Negotiated {
                kind: a,
                exact_size: x,
                ..
            },
            Self::Negotiated {
                kind: b,
                exact_size: y,
                ..
            },
        ) = (self, other)
        {
            return a == b && (x.is_none() || y.is_none() || x == y);
        }
        let (Some(left), Some(right)) = (self.path(), other.path()) else {
            return self == other;
        };
        let mut right = right.split('/');
        left.split('/')
            .all(|a| right.next().is_some_and(|b| intersect(a, b)))
            && right.next().is_none()
    }

    /// Match one concrete request. Fixed segments are byte-exact.
    pub fn parameters(&self, actual: &Self) -> Option<Fields> {
        if std::mem::discriminant(self) != std::mem::discriminant(actual) {
            return None;
        }
        let (Some(template), Some(path)) = (self.path(), actual.path()) else {
            return (self == actual).then(Fields::new);
        };
        if path.len() > 2048 {
            return None;
        }
        let mut parts = path.split('/');
        let mut values = Fields::new();
        for part in template.split('/') {
            let value = parts.next()?;
            if let Some(capture) = Capture::parse(part) {
                let value = decode(value)?;
                if !capture.accepts(&value) {
                    return None;
                }
                values.insert(capture.name.into(), value);
            } else if value != part {
                return None;
            }
        }
        parts.next().is_none().then_some(values)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn path_parameters_are_unambiguous_and_bounded() {
        let get = |s: &str| Source::Get(s.into());
        let catalog = get("/v1/games/{game}/artwork/{kind}");
        assert!(Source::valid_template(catalog.path().unwrap()));
        let request = get("/v1/games/steam%3A10/artwork/cover");
        let parts = catalog.parameters(&request).unwrap();
        assert_eq!(parts["game"], "steam:10");
        assert_eq!(parts["kind"], "cover");
        assert!(catalog.overlaps(&get("/v1/games/{id}/artwork/logo")));
        assert!(!catalog.overlaps(&Source::Delete(catalog.path().unwrap().into())));
        assert!(!catalog.overlaps(&get("/v1/games/{id}")));
        let art = get("/v1/{id}/{kind=poster|hero|logo|icon}");
        assert!(Source::valid_template(art.path().unwrap()));
        assert!(!art.overlaps(&get("/v1/{game}/candidates")));
        assert!(!art.overlaps(&get("/v1/{game}/{size=big|small}")));
        assert!(art.overlaps(&get("/v1/{game}/{style=hero|icon}")));
        assert!(art.overlaps(&get("/v1/123/{size}")));
        assert_eq!(
            art.parameters(&get("/v1/123/%68ero")).unwrap()["kind"],
            "hero"
        );
        assert!(art.parameters(&get("/v1/123/other")).is_none());
        let chunk = get("/v1/{id}/{index:digits}");
        assert!(Source::valid_template(chunk.path().unwrap()));
        assert_eq!(
            chunk.parameters(&get("/v1/file/%3002")).unwrap()["index"],
            "002"
        );
        for other in ["manifest", "-1", "+1", "1a", "{kind=part|tail}"] {
            let path = get(&format!("/v1/file/{other}"));
            assert!(!chunk.overlaps(&path));
            assert!(!path.overlaps(&chunk));
            assert!(chunk.parameters(&path).is_none());
        }
        for other in ["0", "12", "{any}", "{n:digits}", "{page=first|0}"] {
            let path = get(&format!("/v1/file/{other}"));
            assert!(chunk.overlaps(&path));
            assert!(path.overlaps(&chunk));
        }
        for s in [
            "/v1/{i:digits=1|2}",
            "/v1/{i:number}",
            "/v1/{i}/{i:digits}",
            "/v1/{kind=}",
            "/v1/{kind=one|one}",
            "/v1/{kind=a|..}",
            "/v1/{kind|a}",
            "/v1/{id}/{id=one}",
            "/{p}",
            "/v1/{p}/{p}",
            "/v1/{}",
            "/v1/..",
            "//v1",
            "/v1/{tail*}",
        ] {
            assert!(!Source::valid_template(s));
        }
        for value in [
            "", ".", "..", "%2E.", "%2f", "%5C", "%252e", "foo/bar", "%", "%0a", "?x", "%00",
        ] {
            assert!(
                catalog
                    .parameters(&get(&format!("/v1/games/{value}/artwork/logo")))
                    .is_none()
            );
        }
    }
}
