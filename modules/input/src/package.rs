//! One signed selection shared by the keyboard, desktop and gamepad factories.
use super::managed::{Client, client_map};
use std::sync::LazyLock;
use streaming_updates::{Installed, Module, Result, TARGET, library_format};

pub const PACKAGE: Module = Module {
    id: "client.input",
    target: TARGET,
    contract: "client-input/1",
    bundled: env!("CARGO_PKG_VERSION"),
    limit: 128 << 20,
    validate: |b| unpack(b).map(drop),
};

struct Parts<'a> {
    map: Option<Client>,
    desktop: &'a [u8],
    controller: &'a [u8],
    xinput: &'a [u8],
}

fn unpack(mut data: &[u8]) -> Result<Parts<'_>> {
    data = data
        .strip_prefix(b"INPUT01\n")
        .ok_or("invalid input package")?;
    let mut take = || -> Result<&[u8]> {
        let len = u32::from_le_bytes(
            data.split_off(..4)
                .ok_or("short input header")?
                .try_into()?,
        ) as usize;
        data.split_off(..len)
            .ok_or_else(|| "short input member".into())
    };
    let keys = take()?;
    let desktop = take()?;
    let controller = take()?;
    let xinput = take()?;
    if keys.len() > 16384
        || !data.is_empty()
        || (!cfg!(windows) && !xinput.is_empty())
        || [keys, desktop, controller, xinput]
            .iter()
            .all(|b| b.is_empty())
    {
        return Err("invalid input package members".into());
    }
    for lib in [desktop, controller, xinput] {
        if !lib.is_empty() {
            library_format(lib)?;
        }
    }
    Ok(Parts {
        map: (!keys.is_empty()).then(|| client_map(keys)).transpose()?,
        desktop,
        controller,
        xinput,
    })
}

struct Selection {
    map: Option<Client>,
    providers: Vec<(&'static str, Installed)>,
}

fn load() -> Result<Option<Selection>> {
    let Some(update) = streaming_updates::selected(&PACKAGE)? else {
        return Ok(None);
    };
    let parts = unpack(&update.bytes)?;
    let mut providers = Vec::new();
    for (name, data) in [
        ("core.sdl-desktop", parts.desktop),
        ("core.sdl-gamepad", parts.controller),
        ("core.xinput", parts.xinput),
    ] {
        if !data.is_empty() {
            providers.push((name, update.member(data)?));
        }
    }
    Ok(Some(Selection {
        map: parts.map,
        providers,
    }))
}

static SELECTION: LazyLock<Option<Selection>> = LazyLock::new(|| {
    load().unwrap_or_else(|_| {
        eprintln!("Input package unavailable, using bundled input");
        None
    })
});

pub(crate) fn map() -> Option<&'static Client> {
    SELECTION.as_ref()?.map.as_ref()
}

pub fn provider(id: &str) -> Option<&'static Installed> {
    SELECTION
        .as_ref()?
        .providers
        .iter()
        .find(|(name, _)| *name == id)
        .map(|(_, u)| u)
}

#[test]
fn complete_bounded_input() {
    let mut data = b"INPUT01\n".to_vec();
    for field in [b"[[4,66]]".as_slice(), b"", b"", b""] {
        data.extend_from_slice(&(field.len() as u32).to_le_bytes());
        data.extend_from_slice(field);
    }
    assert_eq!(unpack(&data).unwrap().map.unwrap()[&4], 66);
    for i in 0..data.len() {
        assert!(unpack(&data[..i]).is_err());
    }
    data.push(0);
    assert!(unpack(&data).is_err());
}
