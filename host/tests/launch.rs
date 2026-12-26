#[path = "../../examples/render/host.rs"]
mod review;
use vibeshine_sdk::session::{LaunchTarget, StreamHooks, Workload};

#[test]
fn optional_contract_preserves_existing_filters() {
    struct Old;
    impl StreamHooks for Old {}
    let _: [&dyn StreamHooks; 2] = [&Old, &review::Review];
    assert!(review::CLAIMS.verified_audio_capture);
    assert_eq!(review::TARGET.current(), Some("mix"));
    for resolve in [|| Some("../escape"), || None, || panic!("withdrawn")] {
        assert_eq!(
            LaunchTarget {
                resolve,
                ..review::TARGET
            }
            .current(),
            None
        );
    }
}

#[test]
fn workload_rechecks_membership_and_connection_generation() {
    use std::sync::{
        Arc,
        atomic::{AtomicU64, Ordering::SeqCst},
    };
    let active = Arc::new(AtomicU64::new(10));
    let current = active.clone();
    let switch = active.clone();
    let workload = Workload::new(
        move || Some(current.load(SeqCst)).filter(|g| *g != 0),
        move |pid, stamp| {
            if stamp == 100 {
                switch.store(11, SeqCst);
            }
            pid == 31 && stamp >= 99
        },
    );
    assert!(!workload.owns(10, 9, 99));
    assert!(!workload.owns(10, 31, 90));
    assert!(workload.owns(10, 31, 99));
    assert!(!workload.owns(10, 31, 100));
    assert!(!workload.owns(10, 31, 99));
    assert!(workload.owns(11, 31, 99));
    active.store(0, SeqCst);
    assert!(!workload.owns(11, 31, 99));
}
