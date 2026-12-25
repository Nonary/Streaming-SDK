//! A separate application, with its own profile, offering both an embedded
//! player and the SDK's command set (including pairing and discovery).
use std::{
    env,
    path::Path,
    process::ExitCode,
    sync::{Arc, atomic::AtomicBool},
};
use streaming_client::{Application, Mode, Result, Stream};

fn main() -> Result<ExitCode> {
    let mut client = Application::new("Standalone Player", "standalone-client")
        .version(env!("CARGO_PKG_VERSION"))
        .initialize()?;
    if let Some(code) = client.worker() {
        return Ok(code);
    }
    let stop = Arc::new(AtomicBool::new(false));
    let args = env::args().skip(1).collect::<Vec<_>>();
    let args = args.iter().map(String::as_str).collect::<Vec<_>>();
    match args.as_slice() {
        ["play", path] => client.play_fixture(Path::new(path), Mode::default(), &stop)?,
        ["library", address] => {
            for app in client.library(address)?.1 {
                println!("{}\t{:?}", app.id, app.title);
            }
        }
        ["watch", address, id] => {
            let request = Stream {
                mode: Some(Mode::parse("1280x720x60")?),
                channels: Some(2),
                ..Default::default()
            };
            client.stream(address, id, request, &stop)?;
        }
        _ => return Ok(client.main()),
    }
    Ok(ExitCode::SUCCESS)
}
