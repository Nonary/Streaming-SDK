//! Optional command-line bridge for launchers using the SDK's JSON Lines protocol.
use crate::{Manager, Result, packaged, protocol, verify};
use std::path::Path;

impl Manager {
    /// Dispatch a metadata, repository or package command from an application's
    /// own CLI. Pass arguments after the program name. Returns false for other
    /// commands, including the separate native preflight checks. Replies go to
    /// stdout. In-process callers should use the management methods instead.
    pub fn run_command(&self, args: &[&str]) -> Result<bool> {
        match args {
            ["plugins", "manage", args @ ..] => protocol::run(self, args)?,
            ["plugins", "list"] => {
                for m in crate::core(self) {
                    println!(
                        "{}\t{}\tcore\t{}",
                        m.id,
                        m.contract,
                        m.version.as_deref().unwrap_or("unreported")
                    );
                }
            }
            ["plugins", "verify", dir, key] => {
                let module = verify(Path::new(dir), Path::new(key))?;
                println!("{}\t{}\tverified", module.id, module.operation.contract());
            }
            ["modules", "list"] => packaged::module_command(self, "list", "")?,
            ["modules", action, id] => packaged::module_command(self, action, id)?,
            _ => return Ok(false),
        }
        Ok(true)
    }

    /// Dispatch the two native package checks separately from management.
    ///
    /// # Safety
    /// These explicit preflight commands execute trusted package code.
    pub unsafe fn run_preflight(&self, args: &[&str]) -> Result<bool> {
        match args {
            ["plugins", "check-media"] => {
                let checked = unsafe { self.check_media()? };
                for m in &checked {
                    println!("{}\t{}\tABI {}", m.id, m.contract, m.abi);
                }
                println!("checked {} package media providers", checked.len());
            }
            ["plugins", "check-pacing"]
            | ["plugins", "check-pacing", "--require-timing-proposals"] => {
                let pacing = unsafe { self.pacing()? };
                eprintln!(
                    "[pacing] loaded {} (video-pacing/1), timing proposals {}",
                    pacing.running().join(" with "),
                    pacing.supports_proposals()
                );
                if args.len() == 3 && !pacing.supports_proposals() {
                    return Err(
                        "packaged FSR repair requires a pacing provider with timing proposals"
                            .into(),
                    );
                }
            }
            _ => return Ok(false),
        }
        Ok(true)
    }
}
