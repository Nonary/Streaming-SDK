use super::*;
use openssl::{pkey::Private, sign::Signer};
use serde_json::{Value, json};
use std::cell::Cell;
const BASE: &str = "https://plugins.example/test/";

fn key() -> PKey<Private> {
    PKey::generate_ed25519().unwrap()
}
fn pubhex(key: &PKey<Private>) -> String {
    hex::encode(key.raw_public_key().unwrap())
}
fn sign(key: &PKey<Private>, data: &[u8]) -> String {
    hex::encode(
        Signer::new_without_digest(key)
            .unwrap()
            .sign_oneshot_to_vec(data)
            .unwrap(),
    )
}
fn catalog(serial: u64) -> Value {
    json!({"schema":1,"serial":serial,"name":"Example","description":"Test collection", "plugins":[]})
}
fn envelope(key: &PKey<Private>, data: &str, rotate: Option<&PKey<Private>>) -> Vec<u8> {
    let mut obj = json!({"key":pubhex(key), "signature":sign(key,data.as_bytes()),"catalog":data});
    if let Some(old) = rotate {
        obj["rotation"] = json!(sign(
            old,
            &[ROTATION_DOMAIN, &key.raw_public_key().unwrap()].concat()
        ));
    }
    serde_json::to_vec(&obj).unwrap()
}
fn loaded(bytes: &[u8]) -> Result<Source> {
    Ok(load(BASE, &|url, cap| {
        assert_eq!(url, format!("{BASE}index.json"));
        assert_eq!(cap, INDEX_LIMIT);
        Ok(bytes.to_vec())
    })?
    .0)
}
fn refresh_bytes(old: &Source, bytes: &[u8]) -> Result<Source> {
    refresh_with(old, &|_, _| Ok(bytes.to_vec()))
}
fn rejects<T: std::fmt::Debug>(r: Result<T>, problem: Problem) {
    assert_eq!(r.unwrap_err().downcast_ref::<Problem>(), Some(&problem));
}
fn no_network(_: &str, _: usize) -> Result<Vec<u8>> {
    panic!("unexpected network request")
}

#[test]
fn canonical_addresses_never_have_secrets_escapes_or_dot_segments() {
    for (input, output) in [
        ("https://EXAMPLE.COM:443", "https://example.com/"),
        ("HTTPS://[::1]:8443/x", "https://[::1]:8443/x/"),
        (
            "https://127.0.0.1/a.b/~c-d_e/",
            "https://127.0.0.1/a.b/~c-d_e/",
        ),
    ] {
        assert_eq!(canonical(input).unwrap(), output);
    }
    for bad in [
        "",
        "https:/example.org",
        "https:///a",
        "http://repo/",
        "file:///tmp",
        "../r",
        "//example.org/",
        "https://u@a",
        "https://u:p@a",
        "https://@a",
        "https://a/%40password",
        "https://a?",
        "https://a/path?q=s3cr3t",
        "https://a#test",
        "https://a/./foo",
        "https://a/foo/..",
        "https://a/%2e%2e/secret",
        "https://a/a//b",
        "https://a/../",
        "https://a\\other",
        "https://a /x",
        "https://ex\nample.com",
        "https://a:0",
        "https://a:",
        "https://a:65536",
        "https://a:+5/",
        "https://-a",
        "https://a..b/",
        "https://127.1/",
        "https://0x7f000001/",
    ] {
        let error = load(bad, &no_network).unwrap_err();
        assert_eq!(
            error.downcast_ref::<Problem>(),
            Some(&Problem::BadAddress),
            "{bad:?}"
        );
    }
}

#[test]
fn preview_and_trust_verify_the_exact_bytes_and_refetch_the_pin() {
    let key1 = key();
    let data = catalog(1).to_string();
    let bytes = envelope(&key1, &data, None);
    let preview = loaded(&bytes).unwrap();
    assert_eq!(
        preview.fingerprint,
        hex::encode(sha256(&key1.raw_public_key().unwrap()))
    );
    let calls = Cell::new(0);
    trust_with(BASE, &preview.fingerprint, &|_, _| {
        calls.set(calls.get() + 1);
        Ok(bytes.clone())
    })
    .unwrap();
    assert_eq!(calls.get(), 1);
    rejects(
        trust_with(BASE, &preview.fingerprint, &|_, _| {
            Ok(envelope(&key(), &data, None))
        }),
        Problem::KeyChanged,
    );
    rejects(
        trust_with(BASE, &preview.fingerprint, &|_, _| {
            Err(Problem::Offline.into())
        }),
        Problem::Offline,
    );
    let mut edited: Value = serde_json::from_slice(&bytes).unwrap();
    edited["catalog"] = json!(format!("{data}\n"));
    rejects(
        loaded(&serde_json::to_vec(&edited).unwrap()),
        Problem::BadSignature,
    );
    rejects(
        loaded(&envelope(&key1, "not json", None)),
        Problem::BadCatalog,
    );
    let mut unknown = catalog(1);
    unknown["schema"] = json!(42);
    rejects(
        loaded(&envelope(&key1, &unknown.to_string(), None)),
        Problem::BadCatalog,
    );
    rejects(loaded(&vec![b' '; INDEX_LIMIT + 1]), Problem::Limit);
    rejects(
        loaded(&envelope(&key1, &"x".repeat(CATALOG_LIMIT + 1), None)),
        Problem::Limit,
    );
    let mut cache: Source = serde_json::from_slice(&serde_json::to_vec(&preview).unwrap()).unwrap();
    cache.validate().unwrap();
    cache.catalog.name.push_str(" (unverified)");
    rejects(cache.validate(), Problem::BadCatalog);
    let mut impersonating = preview;
    impersonating.address = OFFICIAL.into();
    rejects(impersonating.validate(), Problem::KeyChanged);
}

#[test]
fn refresh_requires_monotonic_catalogs_and_rotation_signed_by_the_current_key() {
    let (first, second, untrusted) = (key(), key(), key());
    let bytes1 = envelope(&first, &catalog(2).to_string(), None);
    let old = loaded(&bytes1).unwrap();
    refresh_bytes(&old, &bytes1).unwrap().validate().unwrap();
    rejects(
        refresh_bytes(&old, &envelope(&first, &catalog(1).to_string(), None)),
        Problem::StaleCatalog,
    );
    rejects(
        refresh_bytes(&old, &envelope(&first, &format!("{} ", catalog(2)), None)),
        Problem::StaleCatalog,
    );
    rejects(
        refresh_bytes(
            &old,
            &envelope(&second, &catalog(2).to_string(), Some(&first)),
        ),
        Problem::StaleCatalog,
    );
    let new_data = catalog(3).to_string();
    rejects(
        refresh_bytes(&old, &envelope(&second, &new_data, None)),
        Problem::KeyChanged,
    );
    rejects(
        refresh_bytes(&old, &envelope(&second, &new_data, Some(&untrusted))),
        Problem::KeyChanged,
    );
    // Not a cross-protocol "sign these key bytes" endorsement.
    let mut bare_key: Value = serde_json::from_slice(&envelope(&second, &new_data, None)).unwrap();
    bare_key["rotation"] = json!(sign(&first, &second.raw_public_key().unwrap()));
    rejects(
        refresh_bytes(&old, &serde_json::to_vec(&bare_key).unwrap()),
        Problem::KeyChanged,
    );
    let rotated = refresh_bytes(&old, &envelope(&second, &new_data, Some(&first))).unwrap();
    rotated.validate().unwrap();
    assert!(rotated.admits_receipt(&old));
    assert!(!old.admits_receipt(&rotated));
    assert!(!rotated.trusts_key(&pubhex(&untrusted)));
    let mut other = old.clone();
    other.address = "https://other.example/".into();
    assert!(!rotated.admits_receipt(&other));
    rejects(
        refresh_bytes(
            &rotated,
            &envelope(&first, &catalog(4).to_string(), Some(&second)),
        ),
        Problem::KeyChanged,
    );
    let later = refresh_bytes(&rotated, &envelope(&second, &catalog(4).to_string(), None)).unwrap();
    assert!(later.admits_receipt(&old) && later.admits_receipt(&rotated));
    let mut corrupt = rotated;
    corrupt.rotations[0].signature.replace_range(..2, "--");
    rejects(corrupt.validate(), Problem::KeyChanged);
}

#[test]
fn artifacts_and_updates_are_bound_to_the_verified_index() {
    let k = key();
    let mut c = catalog(3);
    let mut m = official().unwrap().catalog.plugins.remove(0);
    let body = b"opaque until manager verifies and admits it";
    m.sha256 = hex::encode(sha256(body));
    m.version = "1.1.0".into();
    c["plugins"] = json!([m]);
    let src = loaded(&envelope(&k, &c.to_string(), None)).unwrap();
    let sig = hex::decode(sign(&k, body)).unwrap();
    let (b, s) = artifact_with(&src, &m, &|url, cap| {
        if url == format!("{BASE}artifacts/{}.m7", m.sha256) {
            assert_eq!(cap, MODULE_LIMIT);
            Ok(body.to_vec())
        } else {
            assert_eq!(url, format!("{BASE}artifacts/{}.sig", m.sha256));
            assert_eq!(cap, 64);
            Ok(sig.clone())
        }
    })
    .unwrap();
    check_signature(&src.key, &b, &hex::encode(s)).unwrap();
    rejects(
        artifact_with(&src, &m, &|_, _| Ok(vec![1; MODULE_LIMIT + 1])),
        Problem::Limit,
    );
    rejects(
        artifact_with(&src, &m, &|url, _| {
            if url.ends_with(".sig") {
                Ok(sig.clone())
            } else {
                Ok(vec![])
            }
        }),
        Problem::InvalidPackage,
    );
    rejects(
        artifact_with(&src, &m, &|url, _| {
            if url.ends_with(".sig") {
                Ok(vec![])
            } else {
                Ok(body.to_vec())
            }
        }),
        Problem::InvalidPackage,
    );
    let mut unsigned = m.clone();
    unsigned.sha256 = "../other".into();
    rejects(
        artifact_with(&src, &unsigned, &no_network),
        Problem::NotAvailable,
    );
    c["serial"] = json!(4);
    c["plugins"][0]["version"] = json!("1.0.9");
    rejects(
        refresh_bytes(&src, &envelope(&k, &c.to_string(), None)),
        Problem::StaleCatalog,
    );
    c["plugins"][0]["version"] = json!("1.1.0+other");
    c["plugins"][0]["sha256"] = json!("ab".repeat(32));
    rejects(
        refresh_bytes(&src, &envelope(&k, &c.to_string(), None)),
        Problem::StaleCatalog,
    );
    c["plugins"][0]["version"] = json!("1.2.0");
    refresh_bytes(&src, &envelope(&k, &c.to_string(), None)).unwrap();
}

#[test]
fn official_material_is_local_and_verifies_against_the_compiled_pin() {
    let (s, _) = load(OFFICIAL, &no_network).unwrap();
    assert_eq!(s.key, OFFICIAL_KEY);
    s.validate().unwrap();
    refresh_with(&s, &no_network).unwrap();
    for m in &s.catalog.plugins {
        let (b, sig) = artifact_with(&s, m, &no_network).unwrap();
        check_signature(&s.key, &b, &hex::encode(sig)).unwrap();
    }
}

#[test]
fn an_official_upgrade_retains_only_exact_released_receipts() {
    let old = official().unwrap(); // real bundled, signed serial 1
    let next_key = key();
    let mut next_catalog = old.catalog.clone();
    next_catalog.serial = old.catalog.serial + 1;
    next_catalog.name.push_str(" v2");
    let make_official = |k: &PKey<Private>, text: &str| {
        let mut s = loaded(&envelope(k, text, None)).unwrap();
        s.address = OFFICIAL.into();
        s
    };
    let next = make_official(&next_key, &serde_json::to_string(&next_catalog).unwrap());
    let digest = hex::encode(sha256(next.signed_catalog.as_bytes()));
    let mut future_build = LEDGER.to_vec();
    assert!(
        future_build
            .windows(2)
            .all(|rs| rs[0].serial < rs[1].serial)
    );
    future_build.push(Release {
        serial: next_catalog.serial,
        signer: &next.key,
        catalog_sha256: &digest,
    });
    next.validate_for(&future_build, Use::CurrentSource)
        .unwrap();
    old.validate_for(&future_build, Use::InstalledReceipt)
        .unwrap();
    assert!(next.admits_from(&future_build, &old));
    assert!(!old.admits_from(&future_build, &next));
    // Newer apps cannot install from an old receipt; rollback cannot run a
    // package installed against a future official release.
    assert!(old.validate_for(&future_build, Use::CurrentSource).is_err());
    assert!(next.validate_receipt().is_err());
    let mut tampered = old.clone();
    tampered.signature = "00".repeat(64);
    rejects(
        tampered.validate_for(&future_build, Use::InstalledReceipt),
        Problem::BadSignature,
    );
    let mut third_catalog = next.catalog.clone();
    third_catalog.serial += 1;
    let third = make_official(&key(), &serde_json::to_string(&third_catalog).unwrap());
    let third_digest = hex::encode(sha256(third.signed_catalog.as_bytes()));
    future_build.push(Release {
        serial: third.catalog.serial,
        signer: &third.key,
        catalog_sha256: &third_digest,
    });
    third
        .validate_for(&future_build, Use::CurrentSource)
        .unwrap();
    assert!(third.admits_from(&future_build, &next));
    // Even a valid signature by the retired key cannot authorize different
    // bytes at its serial, nor can any other key claim the exact released text.
    for impostor in [
        make_official(&next_key, &format!("{}\n", next.signed_catalog)),
        make_official(&key(), &next.signed_catalog),
        make_official(&next_key, &third.signed_catalog),
    ] {
        assert!(
            impostor
                .validate_for(&future_build, Use::InstalledReceipt)
                .is_err()
        );
        assert!(!third.admits_from(&future_build, &impostor));
    }
}
