use super::*;
use crate::{READ, TextService, WRITE};
use vibeshine_sdk::{
    client::{Invocation, Service, ServiceError},
    logging::Logger,
    outcome::Decision,
};

#[test]
fn pasteboard_selection_is_fixed_and_does_not_run_the_tools() {
    for (write, program, args) in [
        (false, "/usr/bin/pbpaste", vec!["-Prefer", "txt"]),
        (true, "/usr/bin/pbcopy", vec![]),
    ] {
        let command = pasteboard_command(write);
        assert_eq!(command.get_program(), program);
        assert!(command.get_args().eq(args));
        assert!(
            command
                .get_envs()
                .any(|(k, v)| { k == "LC_ALL" && v == Some("en_US.UTF-8".as_ref()) })
        );
    }
}

// Only fixed fixture scripts run here. Never select a desktop clipboard.
struct Fake(&'static str);

impl Clipboard for Fake {
    fn available(&self) -> bool {
        true
    }

    fn transfer(&self, action: TextAction<'_>) -> ProviderResult<String> {
        exchange(action, |_| {
            let mut cmd = Command::new("/bin/sh");
            cmd.env("PATH", "/usr/bin:/bin").args(["-c", self.0]);
            Some(cmd)
        })
    }
}

fn invoke(script: &'static str, operation: &str, body: &[u8]) -> Result<String, ServiceError> {
    let log = Logger::with_diagnostics(|event| {
        assert!(!format!("{event:?}").contains("fixture text"));
        Err(io::Error::other("dropped diagnostic"))
    });
    let mut decision = Decision::default();
    let fields = Default::default();
    let request = Invocation {
        caller: "fixture",
        operation,
        body,
        fields: &fields,
        parameters: &fields,
        device_handle: "fake-device",
    };
    let result = TextService(Fake(script)).invoke(request, &log, &mut decision);
    decision.check_result(result.is_ok()).unwrap();
    result
}

#[test]
fn pipes_deliver_exact_text_and_recover_after_bad_helpers() {
    let sample = "fixture text 🎮\r\n";
    assert_eq!(
        invoke(
            r#"body=$(cat; printf '!'); test "$body" = "$(printf 'fixture text 🎮\r\n!')""#,
            WRITE,
            sample.as_bytes()
        )
        .unwrap(),
        ""
    );
    for script in [
        "printf 'fixture text' >&2; exit 1",
        r"printf 'a\000b'",
        r"printf '\377'",
        "awk 'BEGIN {for (n=0; n<1024*1024+1; ++n) printf \"x\"}'",
    ] {
        assert_eq!(invoke(script, READ, b""), Err(ServiceError::Unavailable));
    }
    assert_eq!(invoke("exit 1", WRITE, b"x\0y"), Err(ServiceError::Invalid));
    assert_eq!(
        invoke("exit 1", WRITE, &vec![b'x'; TEXT_LIMIT + 1]),
        Err(ServiceError::Invalid)
    );
    assert_eq!(
        invoke(r"printf 'fixture text 🎮\r\n'", READ, b"").unwrap(),
        sample
    );
}

#[test]
fn unresponsive_reader_cannot_hold_the_request_open() {
    let start = Instant::now();
    assert_eq!(
        invoke("exec sleep 20", WRITE, &vec![b'x'; TEXT_LIMIT]),
        Err(ServiceError::Unavailable)
    );
    assert!(start.elapsed() < Duration::from_secs(5));
}
