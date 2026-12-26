//! Route a host-owned four-channel playback device to one session's USB/IP
//! audio interface. Both sockets are local and have no filesystem address.
use super::PcmInput;
use std::{
    io,
    os::unix::net::UnixStream,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use streaming_usbip::{Client, Device, Transfer};

const PACKET: usize = 48 * 8; // 1 ms of quad S16LE at 48 kHz
const CAPACITY: usize = 16_384;
const TIMEOUT: Duration = Duration::from_millis(500);

pub(super) struct Worker {
    stop: Arc<AtomicBool>,
    task: Option<JoinHandle<io::Result<()>>>,
}

impl Worker {
    #[cfg(target_os = "macos")]
    pub(super) fn start(pad: u8, device: PcmInput) -> io::Result<Self> {
        if !crate::coreaudio::available() {
            return Err(io::ErrorKind::NotFound.into());
        }
        // Create, poll and close the HAL handle on the same thread.
        Self::spawn(device, move || {
            let mut output = crate::coreaudio::Output::open(pad)?;
            Ok(move |buf: &mut [u8]| output.read(buf))
        })
    }

    fn spawn<F>(
        device: PcmInput,
        open: impl FnOnce() -> io::Result<F> + Send + 'static,
    ) -> io::Result<Self>
    where
        F: FnMut(&mut [u8]) -> io::Result<usize>,
    {
        let stop = Arc::new(AtomicBool::new(false));
        let cancelled = stop.clone();
        let task = thread::Builder::new()
            .name("gamepad-pcm".into())
            .spawn(move || {
                if cancelled.load(Ordering::Acquire) {
                    return Ok(());
                }
                let read = open()?;
                bridge(device, &cancelled, read)
            })?;
        Ok(Self {
            stop,
            task: Some(task),
        })
    }

    pub(super) fn finished(&self) -> bool {
        self.task.as_ref().is_none_or(JoinHandle::is_finished)
    }
}
impl Drop for Worker {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(task) = self.task.take() {
            task.thread().unpark();
            let _ = task.join();
        }
    }
}

fn bridge(
    mut device: PcmInput,
    stop: &AtomicBool,
    read: impl FnMut(&mut [u8]) -> io::Result<usize>,
) -> io::Result<()> {
    let bus_id = device.info().bus_id;
    let (mut server, client) = UnixStream::pair()?;
    client.set_read_timeout(Some(TIMEOUT))?;
    client.set_write_timeout(Some(TIMEOUT))?;
    server.set_write_timeout(Some(TIMEOUT))?;
    // The server must tolerate a silent game indefinitely. The client lives
    // inside pump and closes on every exit path before the server is joined.
    thread::scope(|scope| {
        let task = thread::Builder::new()
            .name("gamepad-iso".into())
            .spawn_scoped(scope, move || {
                streaming_usbip::serve(&mut server, &mut device, false)
            })?;
        let result = pump(client, &bus_id, stop, read);
        task.join()
            .map_err(|_| io::Error::other("USB/IP playback worker stopped"))??;
        result
    })
}

fn pump(
    client: UnixStream,
    bus_id: &str,
    stop: &AtomicBool,
    mut read: impl FnMut(&mut [u8]) -> io::Result<usize>,
) -> io::Result<()> {
    let mut client = Client::import(client, bus_id)?;
    let activate = client.submit(Transfer {
        endpoint: 0,
        input: false,
        setup: [1, 11, 1, 0, 1, 0, 0, 0], // SET_INTERFACE streaming alt 1
        length: 0,
        data: &[],
        interval: 0,
    })?;
    if activate.status != 0 {
        return Err(io::Error::other("USB/IP playback could not start"));
    }
    let mut frame = 0;
    let mut pending = 0;
    let mut last = Instant::now();
    let mut buf = [0; CAPACITY + PACKET];
    let lengths = [PACKET as u32; CAPACITY.div_ceil(PACKET)];
    while !stop.load(Ordering::Acquire) {
        // The shared PCM codec independently expires partial 5 ms effects.
        // Discard any sub-millisecond fragment here on the same discontinuity.
        if last.elapsed() > Duration::from_millis(20) {
            pending = 0;
        }
        let n = read(&mut buf[pending..pending + CAPACITY])?;
        if n > CAPACITY || !n.is_multiple_of(8) {
            return Err(io::ErrorKind::InvalidData.into());
        }
        if n != 0 {
            last = Instant::now();
            pending += n;
        }
        let count = pending / PACKET;
        if count > 0 {
            let length = count * PACKET;
            let (result, packets) = client.submit_iso(
                Transfer {
                    endpoint: 3,
                    input: false,
                    setup: [0; 8],
                    length,
                    data: &buf[..length],
                    interval: 1,
                },
                frame,
                &lengths[..count],
            )?;
            if result.status != 0
                || result.actual != length
                || packets.iter().any(|&packet| packet != (PACKET, 0))
            {
                return Err(io::Error::other("Incomplete USB/IP playback transfer"));
            }
            frame = frame.wrapping_add(count as u32);
            buf.copy_within(length..pending, 0);
            pending -= length;
        }
        thread::park_timeout(Duration::from_millis(2));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::usbip::{DualSenseDevice, PadHandle, pcm_input::Routes};
    use std::sync::mpsc;
    use vibeshine_sdk::stream::{GamepadCapabilities, GamepadEffect};

    fn route() -> (Routes, PadHandle, PcmInput) {
        let (d, h) =
            DualSenseDevice::new(0, "1-local", [1; 6], GamepadCapabilities::default()).unwrap();
        let routes = Routes::default();
        routes.register(0, h.state.clone(), d.info());
        let writer = routes.handle().open(0).unwrap();
        (routes, h, writer)
    }

    #[test]
    fn arbitrary_hal_blocks_round_trip_and_idle_shutdown_releases_route() {
        let (routes, h, writer) = route();
        let (tx, rx) = mpsc::channel();
        let worker = Worker::spawn(writer, move || {
            let mut reads = 0;
            Ok(move |buf: &mut [u8]| {
                assert!(buf.len() >= CAPACITY);
                let frames = match reads {
                    0 => 128,
                    1 => 112,
                    2 => {
                        tx.send(()).unwrap();
                        0
                    }
                    _ => 0,
                };
                reads += 1;
                let block = [9, 9, 9, 9, 1, 2, 3, 4].repeat(frames);
                buf[..block.len()].copy_from_slice(&block);
                Ok(block.len())
            })
        })
        .unwrap();
        rx.recv_timeout(Duration::from_secs(3)).unwrap();
        let effects = h.feedback();
        let [GamepadEffect::HapticsPcm(pcm)] = effects.as_slice() else {
            panic!("expected one complete 5 ms effect")
        };
        assert_eq!(pcm.as_slice(), [1, 2, 3, 4].repeat(240));
        assert!(!worker.finished());
        drop(worker);
        assert!(routes.handle().open(0).is_ok());
    }

    #[test]
    fn a_gap_discards_both_incomplete_iso_packets_and_incomplete_effects() {
        let (_routes, h, writer) = route();
        let (tx, rx) = mpsc::channel();
        let worker = Worker::spawn(writer, move || {
            let mut reads = 0;
            Ok(move |buf: &mut [u8]| {
                reads += 1;
                match reads {
                    1 => {
                        // Four full ISO packets, then a 47-frame fragment.
                        buf[..239 * 8].fill(1);
                        Ok(239 * 8)
                    }
                    2 => {
                        thread::sleep(Duration::from_millis(25));
                        Ok(0)
                    }
                    3 => {
                        buf[..240 * 8].fill(2);
                        Ok(240 * 8)
                    }
                    4 => {
                        tx.send(()).unwrap();
                        Ok(0)
                    }
                    _ => Ok(0),
                }
            })
        })
        .unwrap();
        rx.recv_timeout(Duration::from_secs(3)).unwrap();
        drop(worker);
        let effects = h.feedback();
        let [GamepadEffect::HapticsPcm(pcm)] = effects.as_slice() else {
            panic!("expected exactly the effect following the silence")
        };
        assert!(pcm.iter().all(|&v| v == 2));
    }

    #[test]
    fn malformed_source_stops_only_playback() {
        let (routes, h, writer) = route();
        let worker = Worker::spawn(writer, || Ok(|_: &mut [u8]| Ok(7))).unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        while !worker.finished() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(2));
        }
        assert!(worker.finished());
        drop(worker);
        assert!(h.feedback().is_empty());
        assert!(routes.handle().open(0).is_ok());
    }
}
