//! One verified static web console per listener lifetime. The host retains
//! authentication, API routing, content types, and the trusted fallback tree.
use std::{collections::BTreeMap, ops::Range};
use streaming_updates::{Module, Result};

pub const MODULE: Module = Module {
    id: "host.management.console",
    contract: "web-console/1",
    target: "any",
    bundled: env!("CARGO_PKG_VERSION"),
    limit: 32 << 20,
    validate: |bytes| index(bytes).map(drop),
};

/// Never extract into the installation or serve a mutable copy of selected code.
pub struct Console {
    bytes: Vec<u8>,
    files: BTreeMap<String, Range<usize>>,
}

impl Console {
    /// Index a complete authenticated package supplied by the trusted host.
    /// Keep the validated bytes in memory for the entire listener lifetime.
    pub fn from_verified(bytes: Vec<u8>) -> Result<Self> {
        Ok(Self {
            files: index(&bytes)?,
            bytes,
        })
    }

    /// On verification failure the host should log a warning and use its
    /// bundled console. Never mix missing resources across different releases.
    pub fn selected() -> Result<Option<Self>> {
        let Some(update) = streaming_updates::selected(&MODULE)? else {
            return Ok(None);
        };
        Self::from_verified(update.bytes).map(Some)
    }

    /// Iterate only the authenticated, bounded files of this generation.
    pub fn files(&self) -> impl ExactSizeIterator<Item = (&str, &[u8])> {
        self.files
            .iter()
            .map(|(name, range)| (name.as_str(), &self.bytes[range.clone()]))
    }

    pub fn get(&self, name: &str) -> Option<&[u8]> {
        self.bytes.get(self.files.get(name)?.clone())
    }
}

fn index(bytes: &[u8]) -> Result<BTreeMap<String, Range<usize>>> {
    if bytes.len() > MODULE.limit {
        return Err("oversized web console".into());
    }
    let mut rest = bytes
        .strip_prefix(b"WEB01\n")
        .ok_or("expected web-console/1")?;
    let mut files = BTreeMap::new();
    while !rest.is_empty() {
        let header = rest.split_off(..6).ok_or("short web header")?;
        let name_size = u16::from_le_bytes([header[0], header[1]]) as usize;
        let size = u32::from_le_bytes(header[2..].try_into()?) as usize;
        if files.len() >= 4096 || !(1..=512).contains(&name_size) || size == 0 {
            return Err("invalid web asset size or count".into());
        }
        let name = std::str::from_utf8(rest.split_off(..name_size).ok_or("short web name")?)?;
        let start = bytes.len() - rest.len();
        rest = rest.get(size..).ok_or("short web asset")?;
        if !name.split('/').all(|part| {
            !part.is_empty()
                && !part.starts_with('.')
                && part
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
        }) || files
            .insert(name.to_owned(), start..bytes.len() - rest.len())
            .is_some()
        {
            return Err("unsafe or duplicate web asset".into());
        }
    }
    let entry = files.get("index.html").ok_or("missing web entry point")?;
    let html = std::str::from_utf8(&bytes[entry.clone()])?;
    // The console build emits root-relative, quoted entry points. Catch
    // incomplete copies before committing a signed update to the selection.
    let mut script = false;
    for attr in ["src=\"/", "href=\"/"] {
        for tail in html.split(attr).skip(1) {
            let (file, _) = tail
                .split_once('"')
                .ok_or("malformed web asset reference")?;
            if !files.contains_key(file) {
                return Err("missing web entry asset".into());
            }
            script |= attr == "src=\"/" && file.ends_with(".js");
        }
    }
    if !script {
        return Err("missing web entry script".into());
    }
    Ok(files)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn append(blob: &mut Vec<u8>, name: &str, data: &[u8]) {
        blob.extend((name.len() as u16).to_le_bytes());
        blob.extend((data.len() as u32).to_le_bytes());
        blob.extend(name.as_bytes());
        blob.extend(data);
    }

    fn package() -> Vec<u8> {
        let mut bytes = b"WEB01\n".to_vec();
        append(
            &mut bytes,
            "index.html",
            br#"<script src="/assets/ui.js"></script>"#,
        );
        append(&mut bytes, "assets/ui.js", b"start()");
        bytes
    }

    #[test]
    fn one_complete_release_with_no_file_system_lookup() {
        let bytes = package();
        let ui = Console {
            files: index(&bytes).unwrap(),
            bytes,
        };
        assert_eq!(ui.get("assets/ui.js"), Some(&b"start()"[..]));
        assert!(ui.get("missing.js").is_none());
        for end in 0..ui.bytes.len() {
            assert!(index(&ui.bytes[..end]).is_err());
        }
    }

    #[test]
    fn invalid_members_fail_before_selection() {
        for name in [
            "index.html",
            "assets/ui.js",
            "../app.js",
            "/index.html",
            ".env",
            "assets//ui.js",
            "C:/bad",
            r"assets\bad",
            "",
        ] {
            let mut bytes = package();
            append(&mut bytes, name, b"x");
            assert!((MODULE.validate)(&bytes).is_err(), "{name}");
        }
        let mut bytes = package();
        append(&mut bytes, "empty.js", &[]);
        assert!((MODULE.validate)(&bytes).is_err());
        let mut bytes = b"WEB01\n".to_vec();
        append(&mut bytes, "index.html", b"missing entry script");
        assert!((MODULE.validate)(&bytes).is_err());
    }
}
