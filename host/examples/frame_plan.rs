//! A signed User hook contributing a half-strength red tint once per PLAY.
//! No desktop, pixel, GPU, network or storage permission is needed.
use vibeshine_sdk::session::{ColorMatrix, worker::publish_frame_plan};

fn main() -> std::io::Result<()> {
    let tint = ColorMatrix::new([[500, 0, 0, 500], [0, 500, 0, 0], [0, 0, 500, 0]]).unwrap();
    publish_frame_plan("example.color", move |_, _, decision| {
        decision.fulfill(Ok(tint))
    })
}
