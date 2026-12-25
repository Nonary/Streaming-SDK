//! Bootstrap for private, modular application distributions. Runs before the
//! platform loader sees any provider. The launcher itself is statically bound
//! to the updater and can roll back even if a provider cannot be loaded.
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{
    env,
    fs::{self, File},
    io::Write,
    path::Path,
    process::Command,
};
use streaming_updates::{Module, Result, TARGET, command, library_format, selected};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Component {
    id: String,
    file: String,
    contract: String,
    bundled: String,
    digest: String,
}
impl Component {
    fn module(&self) -> Module<'_> {
        Module {
            id: &self.id,
            contract: &self.contract,
            bundled: &self.bundled,
            target: TARGET,
            limit: 256 * 1024 * 1024,
            validate: library_format,
        }
    }
    fn prepare(&self, root: &Path) -> Result<()> {
        let module = self.module();
        let update = match selected(&module) {
            Ok(v) => v,
            Err(_) => {
                eprintln!("{} verification failed, using bundled provider", self.id);
                None
            }
        };
        let active = root.join("active").join(&self.file);
        let bytes = if let Some(u) = update {
            u.bytes
        } else {
            let path = root.join("bundled").join(&self.file);
            let bytes = fs::read(path)?;
            if hex::encode(Sha256::digest(&bytes)) != self.digest {
                return Err(format!("damaged bundled {}", self.id).into());
            }
            bytes
        };
        if fs::symlink_metadata(&active).is_ok_and(|m| m.is_file() && m.len() == bytes.len() as u64)
            && fs::read(&active)? == bytes
        {
            return Ok(());
        }
        // Replace by rename, never overwrite a library mapped by a live process.
        let mut tmp = tempfile::NamedTempFile::new_in(root.join("active"))?;
        tmp.write_all(&bytes)?;
        tmp.as_file().sync_all()?;
        tmp.persist(active)?;
        Ok(())
    }
}

fn main() -> Result<()> {
    let exe = env::current_exe()?;
    let root = exe.parent().ok_or("no package root")?;
    let components: Vec<Component> =
        serde_json::from_slice(&fs::read(root.join("components.json"))?)?;
    let args: Vec<_> = env::args_os().skip(1).collect();
    if let [verb, action, id] = args.as_slice()
        && verb == "modules"
        && let Some(c) = components
            .iter()
            .find(|c| Some(c.id.as_str()) == id.to_str())
    {
        return command(&c.module(), action.to_str().ok_or("invalid module action")?);
    }
    if matches!(args.as_slice(), [verb, action] if verb == "modules" && action == "list") {
        for c in &components {
            streaming_updates::describe(&c.module());
        }
    }
    let lock = File::open(root.join("components.json"))?;
    lock.lock()?;
    for component in &components {
        let file = Path::new(&component.file);
        if file.file_name() != Some(file.as_os_str())
            || file.extension().and_then(|v| v.to_str()) != Some(env::consts::DLL_EXTENSION)
        {
            return Err("invalid component filename".into());
        }
        component.prepare(root)?;
    }
    let mut cmd = Command::new(root.join("streaming-runtime"));
    if components.iter().any(|c| c.id == "host.encode") {
        cmd.env("STREAMING_MODULAR_HOST", "1");
    }
    if components.iter().any(|c| c.id == "client.decode") {
        cmd.env("STREAMING_MODULAR_CLIENT", "1");
    }
    cmd.args(args);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // Keep the client name users invoked in command help. The executable
        // path still points at the private runtime for package discovery.
        if components.iter().any(|c| c.id == "client.decode") {
            cmd.arg0(env::args_os().next().unwrap_or_default());
        }
        Err(cmd.exec().into())
    }
    #[cfg(not(unix))]
    {
        let mut child = cmd.spawn()?;
        drop(lock);
        std::process::exit(child.wait()?.code().unwrap_or(1))
    }
}
