//! Private settings capability for signed workers whose main channel serves an
//! interface, layer or observer. Stdio state workers can use `WorkerState`.
use super::{Error, Reader, Schema};
use crate::state::worker::StateConnection;
use std::{os::unix::net::UnixStream, sync::OnceLock};

pub(crate) fn channel() -> Result<&'static StateConnection<UnixStream>, Error> {
    static CHANNEL: OnceLock<Result<StateConnection<UnixStream>, Error>> = OnceLock::new();
    CHANNEL
        .get_or_init(|| {
            let grant = if std::env::var_os(crate::state::worker::PRIVATE_RPC_ENV).as_deref()
                == Some("1".as_ref())
            {
                crate::state::worker::PRIVATE_RPC_ENV
            } else {
                "VIBESHINE_SETTINGS_CHANNEL"
            };
            let stream =
                crate::worker_channels::take(b'S', grant).map_err(|_| Error::Unavailable)?;
            Ok(StateConnection::with_logger(
                stream,
                crate::logging::worker::logger(),
            ))
        })
        .as_ref()
        .map_err(|error| *error)
}

pub fn register(schema: Schema) -> Result<(), Error> {
    channel()?.publish_settings(schema)
}

pub fn reader() -> Reader {
    Reader::new(|| channel()?.settings_snapshot())
}
