//! Clipboard operations run in the host's desktop session. Text never goes
//! into a command line, diagnostic message or record.
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod pipes;
#[cfg(all(windows, target_arch = "x86_64"))]
mod windows;

pub struct Desktop;

#[cfg(not(any(
    target_os = "linux",
    target_os = "macos",
    all(windows, target_arch = "x86_64")
)))]
impl crate::Clipboard for Desktop {
    fn available(&self) -> bool {
        false
    }
    fn transfer(&self, _: crate::TextAction<'_>) -> vibeshine_sdk::stream::ProviderResult<String> {
        Err("No desktop clipboard on this platform".into())
    }
}

#[test]
#[ignore = "writes the clipboard of a disposable desktop session"]
fn desktop_clipboard_roundtrip() {
    use crate::{
        Clipboard, TEXT_LIMIT,
        TextAction::{Read, Write},
    };
    assert_eq!(
        std::env::var("VIBESHINE_DISPOSABLE_CLIPBOARD").as_deref(),
        Ok("1")
    );
    assert!(Desktop.available());
    let sample = "日本語 🎮\r\nhello <&> + %20";
    assert!(Desktop.transfer(Write(sample)).unwrap().is_empty());
    assert_eq!(Desktop.transfer(Read).unwrap(), sample);
    assert!(Desktop.transfer(Write("invalid\0suffix")).is_err());
    assert!(
        Desktop
            .transfer(Write(&"a".repeat(TEXT_LIMIT + 1)))
            .is_err()
    );
    assert_eq!(Desktop.transfer(Read).unwrap(), sample);
    assert!(Desktop.transfer(Write("")).unwrap().is_empty());
    assert_eq!(Desktop.transfer(Read).unwrap(), "");
}
