//! Resource redirection. Every capability requires its own local grant.
//! A module update cannot authorize access to a clipboard or a peripheral.
#[cfg(feature = "host")]
pub use vibeshine_desktop_clipboard as clipboard;

#[cfg(feature = "client")]
pub mod client {
    use std::sync::LazyLock;
    use streaming_updates::{Module, Result, selected};

    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Policy {
        clipboard_max_bytes: usize,
    }

    fn parse(bytes: &[u8]) -> Result<Policy> {
        let policy: Policy = serde_json::from_slice(bytes)?;
        if policy.clipboard_max_bytes > 65535 {
            return Err("clipboard exceeds the text channel limit".into());
        }
        Ok(policy)
    }

    pub const MODULE: Module = Module {
        id: "client.redirection",
        target: "any",
        contract: "redirection/1",
        bundled: env!("CARGO_PKG_VERSION"),
        validate: |b| parse(b).map(drop),
        limit: 1024,
    };

    /// The caller handles the local paste gesture and session authorization.
    pub fn allows_paste(text: &str) -> bool {
        static LIMIT: LazyLock<usize> = LazyLock::new(|| {
            match selected(&MODULE).and_then(|v| v.map(|u| parse(&u.bytes)).transpose()) {
                Ok(Some(p)) => p.clipboard_max_bytes,
                Ok(None) => 65535,
                Err(_) => {
                    eprintln!("Invalid redirection update, disabling paste for this process");
                    0
                }
            }
        });
        !text.is_empty() && text.len() <= *LIMIT && !text.contains('\0')
    }

    #[test]
    fn bounded_clipboard_only() {
        assert!(parse(br#"{"clipboard_max_bytes":0}"#).is_ok());
        assert!(parse(br#"{"clipboard_max_bytes":65536}"#).is_err());
        assert!(parse(br#"{"clipboard_max_bytes":2,"usb":true}"#).is_err());
    }
}
