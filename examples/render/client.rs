use tsuki_sdk::{
    actions::{Action, Describe, Menu},
    launch::Contract,
};

pub const DESCRIBE: Describe = |ad, settings| {
    let contract = Contract {
        provider: "studio",
        feature: "review",
        client: "core.review",
        namespace: "review",
        version: 2,
    };
    settings?;
    if !ad.matches(contract, "mix") {
        return None;
    }
    Some(Menu {
        contract,
        source: "mix",
        configure: false,
        message: String::new(),
        actions: vec![Action {
            id: "listen",
            label: "Review the mix",
            target: "mix",
            port: None,
            primary: false,
            preference: Some(("listen", "Use review mode on this host")),
            focused: false,
        }],
    })
};
