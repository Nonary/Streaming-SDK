//! A separate application, with its own profile, offering both an embedded
//! player and the SDK's command set (including pairing and discovery).
use std::{env, path::Path, process::ExitCode};
use streaming_client::{Application, Discovery, Mode, Result, Stream};

fn main() -> Result<ExitCode> {
    let mut client = Application::new("Standalone Player", "standalone-client")
        .version(env!("CARGO_PKG_VERSION"))
        .initialize()?;
    if let Some(code) = client.worker() {
        return Ok(code);
    }
    let args = env::args().skip(1).collect::<Vec<_>>();
    let args = args.iter().map(String::as_str).collect::<Vec<_>>();
    match args.as_slice() {
        ["sample"] => {
            let stop = client.interrupt_flag()?;
            client.play_fixture_bytes(
                include_bytes!("../../../runtime/assets/sweep-720p.h264au"),
                Default::default(),
                &stop,
            )?;
        }
        ["play", path] => {
            let stop = client.interrupt_flag()?;
            client.play_fixture(Path::new(path), Mode::default(), &stop)?;
        }
        ["browse", "--resolve"] => {
            for host in client.browse(std::time::Duration::from_secs(5))? {
                println!("{:?}\t{:?}", host.address, host.name);
            }
        }
        ["browse"] => match client.discover()? {
            Discovery::Service(service) => println!("Browse {service} via mDNS"),
            Discovery::Hosts(hosts) => {
                for host in hosts {
                    println!("{:?}\t{:?}", host.address, host.name);
                }
            }
        },
        ["status", address] => println!("{:?}", client.host_status(address)?),
        ["library", address] => {
            let catalog = client.catalog(address)?;
            for app in catalog.apps() {
                println!("{:?}\t{:?}", app.id, app.title);
            }
        }
        ["watch", address, id] => {
            let stop = client.interrupt_flag()?;
            let request = Stream {
                mode: Some(Mode::parse("1280x720x60")?),
                channels: Some(2),
                ..Default::default()
            };
            let catalog = client.catalog(address)?;
            client.stream_app(&catalog, id, request, &stop)?;
        }
        _ => return Ok(client.main()),
    }
    Ok(ExitCode::SUCCESS)
}
