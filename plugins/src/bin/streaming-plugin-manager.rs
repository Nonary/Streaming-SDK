//! Optional desktop companion. The app supplies its identity and directories
//! on every call. Only explicit preflight commands load native providers.
use streaming_plugins::{Manager, Paths, Result};

const USAGE: &str = "Usage: streaming-plugin-manager --app-id ID --app-version VERSION
    [--private-data ABSOLUTE-DIRECTORY] [--bundled-plugins ABSOLUTE-DIRECTORY]
    plugins manage COMMAND [ARGS] | plugins list | plugins verify DIR TRUSTED-PUBLIC.pem
    | modules list | modules ACTION ID
    | plugins check-media | plugins check-pacing [--require-timing-proposals]";

fn main() -> Result<()> {
    let raw = std::env::args().skip(1).collect::<Vec<_>>();
    let args = raw.iter().map(String::as_str).collect::<Vec<_>>();
    let mut args = args.as_slice();
    if matches!(args, [] | ["--help" | "-h"]) {
        println!("{USAGE}");
        return Ok(());
    }
    let (mut id, mut version) = (None, None);
    let mut paths = Paths::default();
    while let [flag, value, tail @ ..] = args {
        match *flag {
            "--app-id" if id.is_none() => id = Some(*value),
            "--app-version" if version.is_none() => version = Some(*value),
            "--private-data" if paths.private_data.is_none() => {
                paths.private_data = Some((*value).into())
            }
            "--bundled-plugins" if paths.bundled_plugins.is_none() => {
                paths.bundled_plugins = Some((*value).into())
            }
            "plugins" | "modules" => break,
            _ => return Err(USAGE.into()),
        }
        args = tail;
    }
    let manager = Manager::new(id.ok_or(USAGE)?, version.ok_or(USAGE)?, paths)?;
    // SAFETY: explicit native preflight is for trusted application packages.
    if !manager.run_command(args)? && !unsafe { manager.run_preflight(args)? } {
        return Err(USAGE.into());
    }
    Ok(())
}
