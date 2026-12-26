//! SDL gamepad snapshots and SDL scancode → virtual key → HID/evdev mappings.
//! Hold one immutable snapshot so key releases match their presses.
mod client;
mod host;
#[cfg(feature = "updates")]
pub mod package;
pub mod sdl;
pub use host::KEYS as BUNDLED_KEYS;

pub fn bundled_client() -> Vec<(u32, u8)> {
    (0..512)
        .filter_map(|s| client::vk(s).map(|v| (s, v)))
        .collect()
}
#[cfg(not(feature = "updates"))]
pub use client::vk;
#[cfg(not(feature = "updates"))]
pub use host::KEYS;

#[cfg(feature = "updates")]
pub use managed::*;
#[cfg(feature = "updates")]
mod managed {
    use super::*;
    use std::{collections::BTreeMap, sync::LazyLock};
    use streaming_updates::{Module, Result, selected};
    type Host = Vec<(u8, u16, u16)>;
    pub(super) type Client = BTreeMap<u32, u8>;
    fn host_map(bytes: &[u8]) -> Result<Host> {
        let rows: Host = serde_json::from_slice(bytes)?;
        if rows.is_empty()
            || rows.len() > 255
            || rows.iter().any(|&(key, hid, ev)| {
                key == 0 || !(1..=255).contains(&hid) || !(1..=255).contains(&ev)
            })
            || rows
                .iter()
                .map(|r| r.0)
                .collect::<std::collections::BTreeSet<_>>()
                .len()
                != rows.len()
        {
            return Err("invalid host keyboard mapping".into());
        }
        Ok(rows)
    }
    pub(super) fn client_map(bytes: &[u8]) -> Result<Client> {
        let rows: Vec<(u32, u8)> = serde_json::from_slice(bytes)?;
        let map: Client = rows.iter().copied().collect();
        if map.is_empty()
            || map.len() != rows.len()
            || rows.iter().any(|&(s, v)| !(1..512).contains(&s) || v == 0)
        {
            return Err("invalid client keyboard mapping".into());
        }
        Ok(map)
    }
    pub const HOST: Module = Module {
        id: "host.input",
        contract: "vk-hid-evdev/1",
        target: "any",
        bundled: env!("CARGO_PKG_VERSION"),
        limit: 16384,
        validate: |b| host_map(b).map(drop),
    };
    pub const CLIENT: Module = Module {
        id: "client.input",
        contract: "sdl-vk/1",
        target: "any",
        bundled: env!("CARGO_PKG_VERSION"),
        limit: 16384,
        validate: |b| client_map(b).map(drop),
    };
    fn load<T>(m: &Module, parse: fn(&[u8]) -> Result<T>) -> Option<T> {
        match selected(m).and_then(|v| v.map(|i| parse(&i.bytes)).transpose()) {
            Ok(v) => v,
            Err(_) => {
                eprintln!(
                    "{} verification failed, using bundled keyboard mapping",
                    m.id
                );
                None
            }
        }
    }
    pub static KEYS: LazyLock<Host> =
        LazyLock::new(|| load(&HOST, host_map).unwrap_or_else(|| host::KEYS.to_vec()));
    pub fn vk(s: u32) -> Option<u8> {
        static MAP: LazyLock<Option<Client>> = LazyLock::new(|| load(&CLIENT, client_map));
        match super::package::map().or_else(|| MAP.as_ref()) {
            Some(m) => m.get(&s).copied(),
            None => client::vk(s),
        }
    }
    #[test]
    fn defaults_round_trip() {
        assert_eq!(
            host_map(&serde_json::to_vec(host::KEYS).unwrap()).unwrap(),
            host::KEYS
        );
        assert_eq!(
            client_map(&serde_json::to_vec(&bundled_client()).unwrap()).unwrap()[&4],
            65
        );
        assert!(client_map(b"[[4,1],[4,2]]").is_err());
        assert!(host_map(b"[[1,2,999]]").is_err());
    }
}
