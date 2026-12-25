// Compiled release pin. Never derive a trust anchor from an index at runtime.
const OFFICIAL_KEY: &str = "b5803be4fd5f2d56b3f3d76fe86b37f7c4ae94db1ad671d8d23197d2695dddd9";
const OFFICIAL_INDEX: &[u8] = include_bytes!("index.json");

fn embedded_artifact(sha256: &str) -> Option<(&'static [u8], &'static [u8])> {
    macro_rules! modules {
        ($($sha:literal),+ $(,)?) => {
            match sha256 {
                $($sha => Some((
                    include_bytes!(concat!("artifacts/", $sha, ".m7")),
                    include_bytes!(concat!("artifacts/", $sha, ".sig")),
                )),)+
                _ => None,
            }
        };
    }
    modules!(
        "82cb7005cc48089bdddf111dcde74b88a02a09f9a4e1841434b4fc913a2d4ee8", // Shadow Lift
        "7b465f3e506226c28104df252edbdaf2f0878c837104749239563c9bcc2d4323", // Evening Paper
        "1b7e60b2a3a3fb9f74f5e401cb99bbf647db16169af92ce86e354d221272bea2", // Southpaw Face Layout
    )
}
