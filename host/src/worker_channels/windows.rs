//! The host passes a pair of synchronous pipes via its explicit handle list.
//! Stdio belongs to the provider protocol and the diagnostic stream.
use crate::state::worker::{PRIVATE_READ_ENV, PRIVATE_WRITE_ENV};
use std::{
    fs::File,
    io::{self, Read, Write},
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
};
use windows_sys::Win32::{
    Foundation::{DUPLICATE_SAME_ACCESS, DuplicateHandle},
    Storage::FileSystem::{FILE_TYPE_PIPE, GetFileType},
    System::Threading::GetCurrentProcess,
};

/// Two private pipe ends held by the shared state connection.
pub struct PrivateChannel {
    read: File,
    write: File,
}

impl Read for PrivateChannel {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.read.read(buf)
    }
}

impl Write for PrivateChannel {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.write.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.write.flush()
    }
}

pub(crate) fn take(tag: u8, grant: &str) -> io::Result<PrivateChannel> {
    if tag != b'S' || std::env::var_os(grant).as_deref() != Some("1".as_ref()) {
        return Err(io::ErrorKind::Unsupported.into());
    }
    let get = |name| std::env::var(name).map_err(|_| io::ErrorKind::NotFound);
    connect(&get(PRIVATE_READ_ENV)?, &get(PRIVATE_WRITE_ENV)?)
}

fn connect(read: &str, write: &str) -> io::Result<PrivateChannel> {
    let parse = |s: &str| {
        if !s.bytes().all(|byte| byte.is_ascii_digit()) {
            return Err(io::ErrorKind::InvalidInput);
        }
        s.parse::<usize>()
            .ok()
            .filter(|n| {
                (1..=isize::MAX as usize).contains(n)
                    && *n != io::stdin().as_raw_handle() as usize
                    && *n != io::stdout().as_raw_handle() as usize
                    && *n != io::stderr().as_raw_handle() as usize
            })
            .ok_or(io::ErrorKind::InvalidInput)
    };
    let (read, write) = (parse(read)?, parse(write)?);
    if read == write {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    Ok(PrivateChannel {
        read: duplicate_pipe(read)?,
        write: duplicate_pipe(write)?,
    })
}

#[allow(unsafe_code)]
fn duplicate_pipe(value: usize) -> io::Result<File> {
    // SAFETY: the integer identifies a candidate handle, never a Rust owner.
    // Let the kernel validate it and take ownership of a *new* non-inheritable
    // handle only after successful duplication, including on a type mismatch.
    let handle = unsafe {
        let process = GetCurrentProcess();
        let mut raw = std::ptr::null_mut();
        if DuplicateHandle(
            process,
            value as _,
            process,
            &mut raw,
            0,
            0,
            DUPLICATE_SAME_ACCESS,
        ) == 0
        {
            return Err(io::Error::last_os_error());
        }
        OwnedHandle::from_raw_handle(raw)
    };
    // SAFETY: the fresh duplicate remains owned throughout this query.
    if unsafe { GetFileType(handle.as_raw_handle()) } != FILE_TYPE_PIPE {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    Ok(handle.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn value(handle: &impl AsRawHandle) -> String {
        (handle.as_raw_handle() as usize).to_string()
    }

    #[test]
    fn channel_uses_its_own_pipe_ends_and_leaves_the_sources_open() -> io::Result<()> {
        let (mut input, mut replies) = io::pipe()?;
        let (mut requests, mut output) = io::pipe()?;
        let mut channel = connect(&value(&input), &value(&output))?;
        let mut data = [0; 3];
        channel.write_all(b"rpc")?;
        requests.read_exact(&mut data)?;
        assert_eq!(&data, b"rpc");
        replies.write_all(b"ack")?;
        channel.read_exact(&mut data)?;
        assert_eq!(&data, b"ack");
        drop(channel);
        output.write_all(b"two")?;
        requests.read_exact(&mut data)?;
        assert_eq!(&data, b"two");
        replies.write_all(b"end")?;
        input.read_exact(&mut data)?;
        assert_eq!(&data, b"end");
        Ok(())
    }

    #[test]
    fn rejects_missing_aliased_stdio_and_non_pipe_handles() -> io::Result<()> {
        let (input, _) = io::pipe()?;
        let read = value(&input);
        let file = File::open(std::env::current_exe()?)?;
        for other in [
            "",
            "0",
            "-1",
            "xyz",
            &read,
            &value(&io::stderr()),
            &value(&file),
        ] {
            assert!(connect(&read, other).is_err());
        }
        assert!(file.metadata()?.is_file());
        Ok(())
    }

    #[test]
    fn private_pipe_keeps_denials_local_and_retires_after_withdrawal() -> io::Result<()> {
        use crate::{
            interfaces::{InterfaceError, Requirement, Services},
            logging::Logger,
            settings::{Error, Schema, Snapshot},
            state::{
                StateError, StateStore,
                worker::{Broker, SettingsRegistration, StateConnection},
            },
        };
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        struct Registration;
        impl SettingsRegistration for Registration {
            fn publish(&self, _: Schema) -> Result<(), Error> {
                unreachable!()
            }
            fn snapshot(&self) -> Result<Snapshot, Error> {
                Ok(Snapshot {
                    revision: 9,
                    values: Default::default(),
                })
            }
        }

        // A fresh channel can serve requests even if retirement diagnostics fail.
        for _ in 0..2 {
            let (input, replies) = io::pipe()?;
            let (requests, output) = io::pipe()?;
            let pipe = connect(&value(&input), &value(&output))?;
            drop((input, output));
            let warnings = std::sync::Arc::new(AtomicUsize::new(0));
            let count = warnings.clone();
            let client = StateConnection::with_logger(
                pipe,
                Logger::with_diagnostics(move |_| {
                    count.fetch_add(1, Ordering::Relaxed);
                    Err(io::ErrorKind::BrokenPipe.into())
                }),
            );
            let active = AtomicBool::new(true);
            std::thread::scope(|scope| {
                let broker = scope.spawn(|| {
                    Broker {
                        settings: Some(&Registration),
                        ..Default::default()
                    }
                    .serve_while(requests, replies, || active.load(Ordering::Acquire))
                });
                assert_eq!(client.get("key"), Err(StateError::Unavailable));
                assert_eq!(
                    client.invoke(&Requirement::new("test", 1, 0), "missing", "null"),
                    Err(InterfaceError::Denied)
                );
                assert_eq!(client.settings_snapshot().unwrap().revision, 9);
                active.store(false, Ordering::Release);
                for _ in 0..2 {
                    assert_eq!(client.settings_snapshot(), Err(Error::Unavailable));
                }
                assert_eq!(warnings.load(Ordering::Relaxed), 1);
                assert_eq!(
                    broker.join().unwrap().unwrap_err().kind(),
                    io::ErrorKind::PermissionDenied
                );
            });
        }
        Ok(())
    }
}
