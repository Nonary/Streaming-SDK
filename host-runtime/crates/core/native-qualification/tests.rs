// The worker validates its own confinement before the Ready message.
// No networking happens. Send a wrong-state message and require retirement.
#[test]
fn packaged_worker() {
    let mut worker = ready().expect("restricted worker startup");
    protocol::write(&mut worker.pipe, Tag::Call, b"{}").unwrap();
    assert_eq!(
        protocol::expect(&mut worker.pipe, Tag::Failure, 0).unwrap(),
        b""
    );
}
#[test]
fn mismatched_image_refused() {
    assert!(verify_installed(&std::env::current_exe().unwrap(), b"invalid").is_err());
}
#[cfg(windows)]
#[test]
fn ordinary_desktop_child() {
    use std::os::windows::{io::AsRawHandle, process::CommandExt};
    profile::verify_desktop_user().expect("interactive non-elevated desktop required");
    assert!(profile::verify_created(std::ptr::null_mut(), None).is_err());
    // Launch only another instance of this test executable, with no tests selected.
    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "unused_fixture"])
        .creation_flags(0x08000004)
        .spawn()
        .unwrap();
    let verified = profile::verify_created(child.as_raw_handle(), None);
    child.kill().unwrap();
    child.wait().unwrap();
    verified.expect("suspended child must have the same standard desktop principal");
    // A separate child actually executes and checks its own WTS desktop token.
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "running_desktop_child", "--ignored"])
        .creation_flags(0x08000000)
        .output()
        .unwrap();
    assert!(output.status.success());
    assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
}
#[cfg(windows)]
#[test]
#[ignore = "invoked only as the desktop child"]
fn running_desktop_child() {
    profile::verify_desktop_user().expect("child must run as the standard interactive user");
}
#[cfg(target_os = "macos")]
#[test]
fn ordinary_desktop_child() {
    let uid = desktop_identity::verify().expect("logged-in console required");
    let mut command = std::process::Command::new("/usr/bin/id");
    command.arg("-u");
    desktop_identity::restrict(&mut command).unwrap();
    let result = command.output().unwrap();
    assert!(result.status.success());
    assert_ne!(uid, 0);
    assert_eq!(
        String::from_utf8(result.stdout).unwrap().trim(),
        uid.to_string()
    );
}
