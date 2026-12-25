//! The player contributes its built-ins and translates its media types to the
//! standalone plugin manager. All discovery and settings use this same manager.
#[allow(unsafe_code)]
pub(crate) mod native;
pub(crate) use crate::application::manager;
pub(crate) use streaming_plugins::{
    ActivePlugin, Descriptor, Filter, LumaLut, Selected, Selection, client_protocol, manifest, packaged,
    stream_supports_face_maps,
};

pub(crate) fn preferences() -> packaged::Preferences {
    manager().preferences()
}

/// Attach the catalog identity to the actual compiled provider type.
macro_rules! builtin {
    ($provider:ty, $id:literal, $name:literal, $contract:literal $(, $fields:path)?) => {
        impl $provider {
            pub(crate) const MODULE: crate::plugins::Descriptor = crate::plugins::Descriptor {
                id: concat!("core.", $id),
                name: $name,
                contract: $contract,
                version: Some(env!("CARGO_PKG_VERSION")),
                packaged: false,
                fields: crate::plugins::builtin!(@fields $($fields)?),
            };
        }
    };
    (@fields) => { None };
    (@fields $fields:path) => { Some($fields) };
}
pub(crate) use builtin;

pub(crate) fn compiled() -> impl Iterator<Item = Descriptor> {
    crate::video::CORE_MODULES.iter().copied().chain([
        crate::desktop::Capture::MODULE,
        crate::local_audio::Worker::MODULE,
        crate::session::TRANSPORT_MODULE,
        crate::session::HOST_MODULE,
        crate::session::SESSION_MODULE,
        #[cfg(legacy_stereo)]
        crate::audio::Worker::MODULE,
        #[cfg(windows)]
        crate::input::XINPUT_MODULE,
        #[cfg(sdl_controllers)]
        crate::input::SDL_MODULE,
    ])
}

#[test]
fn builtins_have_unique_core_ids() {
    let mut ids = std::collections::HashSet::new();
    assert!(compiled().all(|m| m.id.starts_with("core.") && ids.insert(m.id)));
}
