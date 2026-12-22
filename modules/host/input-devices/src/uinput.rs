#![allow(unsafe_code)]

mod rumble;

use std::collections::BTreeSet;
use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileTypeExt, OpenOptionsExt};

pub(super) use rumble::Rumble;
use rustix::ioctl::{self, IntegerSetter, NoArg, Setter, opcode};

const EV_KEY: u16 = 1;
const EV_REL: u16 = 2;
const EV_ABS: u16 = 3;
const UI_DEV_CREATE: ioctl::Opcode = opcode::none(b'U', 1);
const UI_DEV_DESTROY: ioctl::Opcode = opcode::none(b'U', 2);
const UI_ABS_SETUP: ioctl::Opcode = opcode::write::<libc::uinput_abs_setup>(b'U', 4);
const UI_SET_ABSBIT: ioctl::Opcode = opcode::write::<i32>(b'U', 103);
const UI_DEV_SETUP: ioctl::Opcode = opcode::write::<libc::uinput_setup>(b'U', 3);
const UI_SET_EVBIT: ioctl::Opcode = opcode::write::<i32>(b'U', 100);
const UI_SET_KEYBIT: ioctl::Opcode = opcode::write::<i32>(b'U', 101);
const UI_SET_RELBIT: ioctl::Opcode = opcode::write::<i32>(b'U', 102);
const UI_SET_PROPBIT: ioctl::Opcode = opcode::write::<i32>(b'U', 110);

pub struct Device {
    file: File,
}

#[cfg(any(test, feature = "test-devices"))]
thread_local! {
    static DEVICES: std::cell::RefCell<Option<std::vec::IntoIter<io::Result<File>>>> =
        const { std::cell::RefCell::new(None) };
}

impl Device {
    /// Supply descriptors for this test thread only. Event writes use the real ABI.
    #[cfg(any(test, feature = "test-devices"))]
    pub fn fixture(files: Vec<io::Result<File>>) -> impl Drop {
        struct Reset;
        impl Drop for Reset {
            fn drop(&mut self) {
                DEVICES.set(None);
            }
        }
        DEVICES.set(Some(files.into_iter()));
        Reset
    }

    pub fn open(
        name: &str,
        keys: impl IntoIterator<Item = u16>,
        relative: &[u16],
    ) -> io::Result<Self> {
        Self::open_inner(name, keys, relative, &[], (0, 0, 1), false, None)
    }

    pub fn gamepad(
        name: &str,
        keys: &[u16],
        axes: &[(u16, i32, i32)],
        identity: (u16, u16, u16),
        force_feedback: bool,
    ) -> io::Result<Self> {
        Self::open_inner(
            name,
            keys.iter().copied(),
            &[],
            axes,
            identity,
            force_feedback,
            None,
        )
    }

    pub fn digitizer(
        name: &str,
        keys: &[u16],
        axes: &[(u16, i32, i32)],
        direct: bool,
    ) -> io::Result<Self> {
        Self::open_inner(
            name,
            keys.iter().copied(),
            &[],
            axes,
            (0, 0, 1),
            false,
            Some(direct),
        )
    }

    fn open_inner(
        name: &str,
        keys: impl IntoIterator<Item = u16>,
        relative: &[u16],
        axes: &[(u16, i32, i32)],
        (vendor, product, version): (u16, u16, u16),
        force_feedback: bool,
        digitizer: Option<bool>,
    ) -> io::Result<Self> {
        #[cfg(any(test, feature = "test-devices"))]
        if let Some(file) = DEVICES.with_borrow_mut(|devices| {
            devices
                .as_mut()
                .map(|files| files.next().expect("unexpected device open"))
        }) {
            return file.map(|file| Self { file });
        }
        let file = OpenOptions::new()
            .read(force_feedback)
            .write(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
            .open("/dev/uinput")?;
        if !file.metadata()?.file_type().is_char_device() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let mut setup = libc::uinput_setup {
            id: libc::input_id {
                bustype: 0x03,
                vendor,
                product,
                version,
            },
            name: [0; libc::UINPUT_MAX_NAME_SIZE],
            ff_effects_max: if force_feedback {
                rumble::MAX_EFFECTS
            } else {
                0
            },
        };
        for (slot, byte) in setup
            .name
            .iter_mut()
            .take(libc::UINPUT_MAX_NAME_SIZE - 1)
            .zip(name.bytes())
        {
            *slot = byte as libc::c_char;
        }
        // SAFETY: Each request is a Linux uinput ioctl with the argument type
        // from the UAPI. The opened descriptor and setup object live throughout.
        unsafe {
            ioctl::ioctl(
                &file,
                IntegerSetter::<UI_SET_EVBIT>::new_usize(usize::from(EV_KEY)),
            )?;
            for code in keys {
                ioctl::ioctl(
                    &file,
                    IntegerSetter::<UI_SET_KEYBIT>::new_usize(usize::from(code)),
                )?;
            }
            if !relative.is_empty() {
                ioctl::ioctl(&file, IntegerSetter::<UI_SET_PROPBIT>::new_usize(0))?; // INPUT_PROP_POINTER
                ioctl::ioctl(
                    &file,
                    IntegerSetter::<UI_SET_EVBIT>::new_usize(usize::from(EV_REL)),
                )?;
                for &code in relative {
                    ioctl::ioctl(
                        &file,
                        IntegerSetter::<UI_SET_RELBIT>::new_usize(usize::from(code)),
                    )?;
                }
            }
            if let Some(direct) = digitizer {
                // INPUT_PROP_DIRECT for pen and touch, POINTER for the absolute mouse.
                ioctl::ioctl(
                    &file,
                    IntegerSetter::<UI_SET_PROPBIT>::new_usize(usize::from(direct)),
                )?;
            }
            if !axes.is_empty() {
                ioctl::ioctl(
                    &file,
                    IntegerSetter::<UI_SET_EVBIT>::new_usize(usize::from(EV_ABS)),
                )?;
                for &(code, minimum, maximum) in axes {
                    ioctl::ioctl(
                        &file,
                        IntegerSetter::<UI_SET_ABSBIT>::new_usize(usize::from(code)),
                    )?;
                    let mut axis: libc::uinput_abs_setup = std::mem::zeroed();
                    axis.code = code;
                    axis.absinfo.minimum = minimum;
                    axis.absinfo.maximum = maximum;
                    if digitizer == Some(true) && matches!(code, 0 | 1 | 0x35 | 0x36) {
                        axis.absinfo.resolution = if matches!(code, 0 | 0x35) { 200 } else { 320 };
                    }
                    ioctl::ioctl(&file, Setter::<UI_ABS_SETUP, _>::new(axis))?;
                }
            }
            if force_feedback {
                rumble::configure(&file)?;
            }
            ioctl::ioctl(&file, Setter::<UI_DEV_SETUP, _>::new(setup))?;
            ioctl::ioctl(&file, NoArg::<UI_DEV_CREATE>::new())?;
        }
        Ok(Self { file })
    }

    pub fn key(&mut self, code: u16, pressed: bool) -> io::Result<()> {
        self.event(EV_KEY, code, i32::from(pressed))
    }

    pub fn relative(&mut self, code: u16, amount: i32) -> io::Result<()> {
        if amount == 0 {
            return Ok(());
        }
        self.event(EV_REL, code, amount)
    }

    pub fn absolute(&mut self, code: u16, value: i32) -> io::Result<()> {
        self.event(EV_ABS, code, value)
    }

    pub fn sync(&mut self) -> io::Result<()> {
        self.event(0, 0, 0)
    }

    pub fn release(&mut self, held: &BTreeSet<u16>) -> io::Result<()> {
        let mut result = Ok(());
        for &code in held {
            let release = self.key(code, false);
            result = result.and(release);
        }
        result.and(self.sync())
    }

    pub fn destroy(&mut self) -> io::Result<()> {
        // SAFETY: UI_DEV_DESTROY takes no argument and affects this fd only.
        unsafe {
            ioctl::ioctl(&self.file, NoArg::<UI_DEV_DESTROY>::new())?;
        }
        Ok(())
    }

    fn event(&mut self, kind: u16, code: u16, value: i32) -> io::Result<()> {
        // SAFETY: input_event contains only C integer fields. The kernel copies
        // one event of this exact ABI size and does not retain the pointer.
        let mut event: libc::input_event = unsafe { std::mem::zeroed() };
        event.type_ = kind;
        event.code = code;
        event.value = value;
        let size = size_of::<libc::input_event>();
        loop {
            let written =
                unsafe { libc::write(self.file.as_raw_fd(), (&raw const event).cast(), size) };
            if written == size as isize {
                return Ok(());
            }
            if written >= 0 {
                return Err(io::ErrorKind::WriteZero.into());
            }
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                return Err(error);
            }
        }
    }
}
