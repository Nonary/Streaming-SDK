//! Create the SQLite directory with its restrictive DACL in the creation call.
//! SQLite inherits that protection for its database and temporary journals.
use super::{Error, ProtectedStateStore, vault};
use std::{path::PathBuf, process::Command, sync::Arc};

const DIRECTORY: &str = "Vibeshine.ProtectedState";
const PROVISION: &str = include_str!("directory.ps1");

fn powershell(script: &str) -> Result<std::process::Output, Error> {
    let shell = std::fs::canonicalize(
        r"\\?\GLOBALROOT\SystemRoot\System32\WindowsPowerShell\v1.0\powershell.exe",
    )?;
    Ok(Command::new(shell)
        .args([
            "-NoLogo",
            "-NonInteractive",
            "-NoProfile",
            "-Command",
            script,
        ])
        .output()?)
}

fn directory(script: &str, name: &str) -> Result<PathBuf, Error> {
    let output = powershell(script)?;
    if !output.status.success() {
        return Err("cannot establish SYSTEM/Administrators-only storage for Amaterasu".into());
    }
    let root = PathBuf::from(std::str::from_utf8(&output.stdout)?.trim_end());
    if !root.is_absolute() || root.file_name() != Some(std::ffi::OsStr::new(name)) {
        return Err("invalid protected storage directory".into());
    }
    Ok(root)
}

pub(super) fn open(owner: &str) -> Result<Arc<dyn ProtectedStateStore>, Error> {
    vault(
        &directory(PROVISION, DIRECTORY)?.join("protected.sqlite"),
        owner,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "requires an elevated Windows test account"]
    fn windows_vault_reopens_and_rejects_a_readable_database() -> Result<(), Error> {
        let mut nonce = [0; 16];
        getrandom::fill(&mut nonce)?;
        let name = format!("Vibeshine.Test.{}", data_encoding::HEXLOWER.encode(&nonce));
        let provision = PROVISION.replace(DIRECTORY, &name);
        let dir = directory(&provision, &name)?;
        let file = dir.join("protected.sqlite");
        let key = "test/credential";
        let store = vault(&file, super::super::CORE)?;
        store.compare_exchange_secret(key, None, Some(b"credential"))?;
        drop(store);
        let store = vault(
            &directory(&provision, &name)?.join("protected.sqlite"),
            super::super::CORE,
        )?;
        assert_eq!(
            store.get_secret(key)?.as_deref(),
            Some(b"credential".as_slice())
        );
        drop(store);

        let loosen = format!(
            r#"
            $ErrorActionPreference = 'Stop'
            $f = [IO.FileInfo]::new([IO.Path]::Combine([Environment]::GetFolderPath('CommonApplicationData'), '{name}', 'protected.sqlite'))
            $acl = $f.GetAccessControl()
            $acl.AddAccessRule([Security.AccessControl.FileSystemAccessRule]::new([Security.Principal.SecurityIdentifier]::new('S-1-1-0'), 'Read', 'Allow'))
            $f.SetAccessControl($acl)
        "#
        );
        assert!(powershell(&loosen)?.status.success());
        let rejected = directory(&provision, &name).is_err();
        std::fs::remove_file(file)?;
        std::fs::remove_dir(dir)?;
        assert!(rejected);
        Ok(())
    }
}
