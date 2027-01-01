//! One local OS operator approval for an already pending account recovery.
//! The selector is 256 random bits. The core retains the exact request,
//! origin, role, account, stream state checks and monotonic 90 second limit.
//! The machine store never supplies commands, file paths or permissions.
#[cfg(target_os = "macos")]
mod macos;
#[cfg(windows)]
mod windows;

#[cfg(any(test, windows, target_os = "macos"))]
fn record(selector: &str, account: &str, verifier: &str) -> Option<Vec<u8>> {
    if ![selector, account, verifier].into_iter().all(|v| {
        v.len() == 64
            && v.bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    }) {
        return None;
    }
    Some(format!("recover-owner-v1\n{selector}\n{account}\n{verifier}\n").into_bytes())
}

#[cfg(test)]
thread_local! {
    // No platform store access or environment mutation in the fixture.
    pub(super) static MACHINE_RECORD: std::cell::RefCell<Option<Vec<u8>>> = const {std::cell::RefCell::new(None)};
}
#[cfg(any(test, windows, target_os = "macos"))]
pub(super) fn approved(selector: &str, account: &str, verifier: &str) -> bool {
    #[cfg(test)]
    let read = || MACHINE_RECORD.with_borrow(Clone::clone);
    #[cfg(all(not(test), target_os = "macos"))]
    use macos::read;
    #[cfg(all(not(test), windows))]
    use windows::read;
    record(selector, account, verifier)
        .is_some_and(|expected| read().is_some_and(|bytes| bytes == expected))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn local_operator_grant_is_closed_and_exact() {
        let (id, who, hash) = ("a".repeat(64), "b".repeat(64), "c".repeat(64));
        let bytes = record(&id, &who, &hash).unwrap();
        assert_eq!(bytes.len(), 212);
        for other in [
            record(&who, &id, &hash),
            record(&id, &hash, &who),
            record(&id, &who, &id),
        ] {
            assert_ne!(other.unwrap(), bytes);
        }
        for invalid in [
            "",
            "a",
            &"g".repeat(64),
            &"A".repeat(64),
            &format!("{id}\n"),
        ] {
            assert!(record(invalid, &who, &hash).is_none());
        }
    }
}
