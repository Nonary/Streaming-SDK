#[path = "../../examples/render/client.rs"]
mod review;
use tsuki_sdk::{actions::Describe, launch::Feature};

#[test]
fn review_is_local_versioned_and_unambiguous() {
    let describe: Describe = review::DESCRIBE;
    let mut ad = Feature {
        provider: "studio".into(),
        id: "review".into(),
        client: "core.review".into(),
        capability: "mix".into(),
        version: 2,
    };
    let settings = Default::default();
    assert!(describe(&ad, None).is_none());
    let mut menu = describe(&ad, Some(&settings)).unwrap();
    assert!(menu.valid());
    assert_eq!(
        menu.contract.path(menu.actions[0].target, true).as_deref(),
        Some("review-v2/mix/resume")
    );
    assert!(menu.contract.path("..", false).is_none());
    menu.actions.push(menu.actions[0].clone());
    assert!(!menu.valid());
    ad.version = 1;
    assert!(describe(&ad, Some(&settings)).is_none());
}
