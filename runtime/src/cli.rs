use crate::control::{App, Endpoint, Paired, Result};
use std::io::{self, Write};

pub fn list_apps(endpoint: Endpoint) -> Result<()> {
    let host = Paired::open(endpoint)?;
    let (_, apps) = host.library(false)?;
    write_apps(io::stdout().lock(), &apps)?;
    Ok(())
}

fn write_apps(mut out: impl Write, apps: &[App]) -> io::Result<()> {
    for app in apps {
        // Escape line breaks and terminal controls in host-provided titles.
        writeln!(out, "{}\t{:?}", app.id, app.title)?;
    }
    Ok(())
}

pub fn assist(args: &[&str]) -> Result<()> {
    #[cfg(windows)]
    {
        let launcher = std::env::current_exe()?
            .parent()
            .ok_or("cannot locate the packaged Windows launcher")?
            .join(crate::application().launcher.ok_or("no GUI launcher configured")?);
        let status = std::process::Command::new(launcher)
            .args(args)
            .status()
            .map_err(|e| format!("cannot open the packaged Windows launcher: {e}"))?;
        if status.success() {
            return Ok(());
        }
        Err(format!("launcher did not complete the requested operation ({status})").into())
    }
    #[cfg(not(windows))]
    {
        let _ = args;
        Err("GUI-assisted commands require the packaged Windows launcher (see --help for terminal commands)".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn list_output_is_one_escaped_record_per_app_with_full_ids() {
        let mut out = Vec::new();
        write_apps(&mut out, &[]).unwrap();
        assert!(out.is_empty());
        write_apps(
            &mut out,
            &[App {
                id: u32::MAX,
                details: None,
                identity: None,
                title: "Game\n\x1b[2J\"é".into(),
            }],
        )
        .unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "4294967295\t\"Game\\n\\u{1b}[2J\\\"é\"\n"
        );
    }
}
