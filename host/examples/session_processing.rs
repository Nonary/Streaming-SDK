//! Independently selectable cosmetic settings for authorized endpoints.
//! No raw audio, keystrokes, controller reports or launch strings cross IPC.
use vibeshine_sdk::{
    interfaces::worker::Router,
    session::{processing::*, worker::add_plan},
};

const ID: &str = "example.processing";

fn main() -> std::io::Result<()> {
    let mut router = Router::new(ID, 1, 0);
    add_plan(
        &mut router,
        AUDIO_PLAN.method(ID, 1, 0, "audio"),
        |_, _, d| d.fulfill(Ok(AudioPlan::new(50, 100))),
    )
    .map_err(std::io::Error::other)?;
    add_plan(
        &mut router,
        INPUT_PLAN.method(ID, 1, 0, "input"),
        |_, _, d| d.fulfill(Ok(InputPlan::new(75))),
    )
    .map_err(std::io::Error::other)?;
    add_plan(
        &mut router,
        GAMEPAD_PLAN.method(ID, 1, 0, "gamepad"),
        |_, _, d| d.fulfill(Ok(GamepadPlan::new(1, 2400, 60, 50))),
    )
    .map_err(std::io::Error::other)?;
    add_plan(
        &mut router,
        LAUNCH_PLAN.method(ID, 1, 0, "launch"),
        |stream, _, d| d.fulfill(Ok(LaunchPlan::for_stream(stream, true, true))),
    )
    .map_err(std::io::Error::other)?;
    router.publish()
}
