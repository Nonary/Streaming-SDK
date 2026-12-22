use std::{
    io,
    sync::{Arc, Mutex, OnceLock},
};

use vibeshine_sdk::{
    logging::{FailureAction, Logger, Warning},
    outcome::Decision,
    stream::{GamepadEffect, GamepadFamily, InputEvent},
};

use super::Gamepad;

/// The application owns the device while paused. A stream can only access it
/// through its own revocable route; a retiring worker cannot write on resume.
#[derive(Clone, Default)]
pub struct PlayerOne(Arc<Mutex<Option<Gamepad>>>, Option<GamepadFamily>);

impl PlayerOne {
    pub fn for_family(family: Option<GamepadFamily>) -> Self {
        Self(Default::default(), family)
    }
}

#[derive(Clone)]
pub struct PlayerOneRoute(Arc<Route>);

struct Route {
    pad: Mutex<Option<PlayerOne>>,
    family: GamepadFamily,
    retired: OnceLock<Decision>,
    logger: Logger,
}

impl PlayerOneRoute {
    pub fn new(pad: PlayerOne, logger: &Logger) -> Self {
        let route = Self(Arc::new(Route {
            family: pad.1.unwrap_or(GamepadFamily::Xbox),
            pad: Mutex::new(Some(pad)),
            retired: OnceLock::new(),
            // A sink must never hold the gate that revokes this route.
            logger: streaming_layers::plugin_cleanup::worker_logger(logger),
        }));
        if let Err(error) = route.apply(InputEvent::GamepadArrival { pad: 0 }) {
            let _ = route.0.logger.log_warning(
                "Player one could not be connected before launch",
                &format!(
                    "The Linux virtual controller could not be opened ({})",
                    error.kind()
                ),
                "The stream continues; later controller reports can retry the attachment",
            );
        }
        route
    }

    fn with_pad<T>(&self, operation: impl FnOnce(&mut Option<Gamepad>) -> T) -> Option<T> {
        let route = self.0.pad.lock().unwrap_or_else(|e| e.into_inner());
        let pad = route.as_ref()?;
        let mut device = pad.0.lock().unwrap_or_else(|e| e.into_inner());
        Some(operation(&mut device))
    }

    pub(crate) fn apply(&self, event: InputEvent) -> io::Result<Decision> {
        let logger = &self.0.logger;
        self.with_pad(|device| {
            let opened = device.is_none();
            let pad = match device {
                Some(pad) => pad,
                None => device.insert(Gamepad::open(0, self.0.family, None, false, logger)?),
            };
            let result = match event {
                InputEvent::GamepadState { active_mask, .. } if active_mask & 1 == 0 => {
                    pad.neutralize().map(|()| Decision::fulfilled())
                }
                other => pad.apply(other, opened, logger),
            };
            if result.as_ref().is_err_and(|error| {
                !matches!(
                    error.kind(),
                    io::ErrorKind::Unsupported | io::ErrorKind::InvalidInput
                )
            }) {
                *device = None;
            }
            result
        })
        .unwrap_or_else(|| {
            Ok(self
                .0
                .retired
                .get_or_init(|| {
                    Decision::explained(
                        logger,
                        Warning::new(
                            "Player one input skipped",
                            "The input worker's route was retired",
                            "The retired worker cannot send this event to the retained controller",
                        )
                        .for_operation("moonlight.input", FailureAction::Degrade),
                    )
                })
                .clone())
        })
    }

    pub(crate) fn poll(&self, effects: &mut Vec<GamepadEffect>) -> io::Result<()> {
        self.with_pad(|device| {
            let result = device.as_mut().map_or(Ok(()), |pad| pad.poll(effects));
            if result.is_err() {
                *device = None;
            }
            result
        })
        .unwrap_or(Ok(()))
    }

    pub fn park(&self) -> Option<PlayerOne> {
        // The gate covers each operation, including device access. Shut it
        // before neutralizing, so old input can never follow the release.
        let pad = self
            .0
            .pad
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()?;
        {
            let mut device = pad.0.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(current) = device.as_mut()
                && let Err(error) = current.neutralize()
            {
                *device = None;
                let _ = self.0.logger.log_warning(
                    "The persistent controller could not release held input",
                    &format!(
                        "The Linux virtual controller rejected the neutral report ({})",
                        error.kind()
                    ),
                    "The failed device is removed and player one can be created again on resume",
                );
            }
        }
        Some(pad)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        io::Read,
        os::unix::fs::OpenOptionsExt,
        thread,
        time::{Duration, Instant},
    };
    use vibeshine_sdk::{outcome::Disposition, stream::InputProvider};

    fn joystick() -> Option<(std::path::PathBuf, std::path::PathBuf)> {
        fs::read_dir("/sys/class/input")
            .unwrap()
            .flatten()
            .find_map(|entry| {
                let name = entry.file_name();
                if !name.to_str()?.starts_with("js") {
                    return None;
                }
                let sysfs = entry.path().join("device");
                if fs::read_to_string(sysfs.join("name")).ok()?.trim()
                    != "Amaterasu Moonlight Gamepad 0"
                {
                    return None;
                }
                Some((
                    fs::canonicalize(sysfs).ok()?,
                    std::path::Path::new("/dev/input").join(name),
                ))
            })
    }

    fn wait<T>(mut read: impl FnMut() -> Option<T>) -> T {
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            if let Some(value) = read() {
                return value;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for the virtual joystick"
            );
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn button(js: &mut fs::File, pressed: bool) {
        wait(|| {
            let mut bytes = [0; 128];
            match js.read(&mut bytes) {
                Ok(count) => bytes[..count]
                    .as_chunks::<8>()
                    .0
                    .iter()
                    .any(|event| {
                        event[6] == 1
                            && event[7] == 0
                            && i16::from_ne_bytes([event[4], event[5]]) == i16::from(pressed)
                    })
                    .then_some(()),
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => None,
                Err(error) => panic!("could not read joystick: {error}"),
            }
        });
    }

    #[test]
    #[ignore = "requires uinput and an idle host with no virtual player one"]
    fn forced_player_one_keeps_the_same_linux_device_and_releases_input_on_pause() {
        assert!(joystick().is_none(), "run on an idle host");
        let logger = vibeshine_sdk::logging::Logger::stderr("forced-player-one-test");
        let route = PlayerOneRoute::new(PlayerOne::default(), &logger);
        let (identity, path) = wait(joystick); // no client input required
        let mut js = wait(|| {
            fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NONBLOCK)
                .open(&path)
                .ok()
        });
        while js.read(&mut [0; 128]).is_ok() {} // finish joydev initialization before sending input
        let mut provider = super::super::LinuxInput::open(logger.clone(), false)
            .unwrap()
            .with_player_one(Some(route.clone()));
        let event = InputEvent::GamepadButton {
            pad: 0,
            usage: 1,
            pressed: true,
        };
        assert_eq!(provider.inject(event).unwrap(), Decision::fulfilled());
        button(&mut js, true);
        let inactive = InputEvent::GamepadState {
            pad: 0,
            active_mask: 0,
            buttons: 0,
            left_trigger: 0,
            right_trigger: 0,
            left_x: 0,
            left_y: 0,
            right_x: 0,
            right_y: 0,
        };
        assert_eq!(provider.inject(inactive).unwrap(), Decision::fulfilled());
        button(&mut js, false);
        assert_eq!(provider.inject(event).unwrap(), Decision::fulfilled());
        button(&mut js, true);
        let retained = route.park().unwrap();
        button(&mut js, false);
        assert_eq!(
            provider.inject(event).unwrap().disposition(),
            Disposition::Changed(FailureAction::Degrade)
        );
        assert_eq!(
            js.read(&mut [0; 128]).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        provider.cleanup().unwrap();
        assert_eq!(joystick().unwrap().0, identity);
        let resumed = PlayerOneRoute::new(retained, &logger);
        let mut provider = super::super::LinuxInput::open(logger.clone(), false)
            .unwrap()
            .with_player_one(Some(resumed.clone()));
        assert_eq!(
            provider
                .inject(InputEvent::GamepadConnected {
                    pad: 0,
                    family: GamepadFamily::Xbox,
                    capabilities: Default::default()
                })
                .unwrap(),
            Decision::fulfilled()
        );
        assert_eq!(provider.inject(event).unwrap(), Decision::fulfilled());
        button(&mut js, true); // same open joydev fd, after stale-input check
        let retained = resumed.park().unwrap();
        button(&mut js, false);
        provider.cleanup().unwrap();
        assert_eq!(joystick().unwrap().0, identity);
        drop(retained); // final quit of paused app
        wait(|| joystick().is_none().then_some(()));
    }
}
