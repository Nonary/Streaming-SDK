//! Local test publisher. Both releases use this test executable with a distinct
//! final byte inside the signed worker image, before its package manifest.
use data_encoding::HEXLOWER;
use ed25519_dalek::{Signer, SigningKey, pkcs8::EncodePublicKey};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{
    fs,
    path::{Path, PathBuf},
};
use streaming_host_plugins::{Error, VerifiedModule, observers, package_worker, signing_message};

pub const ID: &str = "example.capture-observer";

fn release(key: &SigningKey, marker: u8) -> Result<(Vec<u8>, [u8; 64]), Error> {
    let mut executable = VerifiedModule::read_artifact(&std::env::current_exe()?)?;
    executable.push(marker);
    let worker = package_worker(executable, br#"{"version":1,"drivers":[]}"#)?;
    let signature = key.sign(&signing_message(ID, &worker)?).to_bytes();
    Ok((worker, signature))
}

pub fn prepare(root: &Path) -> Result<PathBuf, Error> {
    let key = SigningKey::from_bytes(&[91; 32]);
    let (worker, signature) = release(&key, 1)?;
    fs::write(root.join("worker.sig"), signature)?;
    fs::write(root.join("worker"), worker)?;
    fs::write(
        root.join("publisher.pem"),
        key.verifying_key().to_public_key_pem(Default::default())?,
    )?;
    let config = root.join("capture.json");
    let hooks = json!({"hooks":[{
        "id": ID, "pinned_key": "publisher.pem", "signature": "worker.sig", "executable": "worker",
        "updates": {"version":"1.0.0", "directory":"installed", "repository":root.join("repo")}
    }]});
    fs::write(&config, hooks.to_string())?;

    let package = observers::packages(&config)?[0]
        .update_package(root)?
        .unwrap();
    let target = package.target();
    let repo = Path::new(package.repository()).join(&target);
    let (image, signature) = release(&key, 2)?;
    let sha256 = HEXLOWER.encode(&Sha256::digest(&image));
    let worker_signature = HEXLOWER.encode(&signature);
    let message = format!("vibeshine.package.v1\n{target}\n2.0.0\n{sha256}\n{worker_signature}\n");
    let proof = HEXLOWER.encode(&key.sign(message.as_bytes()).to_bytes());
    let metadata = json!({
        "version":"2.0.0", "sha256":sha256, "worker_signature":worker_signature, "proof":proof
    });
    fs::create_dir_all(&repo)?;
    fs::write(repo.join(format!("{sha256}.bin")), image)?;
    fs::write(repo.join("latest.json"), metadata.to_string())?;
    Ok(config)
}
