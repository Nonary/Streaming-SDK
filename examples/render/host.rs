use vibeshine_sdk::{
    audio::AudioHooks,
    launch::Contract,
    lifecycle::ProviderContext,
    session::{LaunchTarget, Resources, StreamHooks, StreamInfo},
};

pub const TARGET: LaunchTarget = LaunchTarget {
    contract: Contract {
        provider: "studio",
        feature: "review",
        client: "core.review",
        namespace: "review",
        version: 2,
    },
    resolve: || Some("mix"),
};

pub const CLAIMS: Resources = Resources {
    exclusive_controller: false,
    verified_audio_capture: true,
};

pub struct Review;
impl StreamHooks for Review {
    fn audio(&self, _: &StreamInfo, context: &ProviderContext, hooks: &mut AudioHooks) {
        let stop = context.cancellation();
        let log = context.logger().clone();
        hooks.after(move |packet| {
            if packet.is_ok() && !stop.is_cancelled() {
                let _ = log.debug("Review audio capture polled");
            }
        });
    }
}
