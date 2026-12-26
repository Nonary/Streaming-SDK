//! USB/IP 1.1.1 over caller-owned streams. Native attachment uses private loopback sockets.
//! Use an authenticated channel for remote use. One exported device per stream,
//! one synchronous request at a time. Supports control, bulk, interrupt and isochronous URBs.
//! Caller sets timeouts and owns cancellation. Discard the stream on a wire error.
use std::io::{self, ErrorKind::InvalidData, Read, Write};

const LIST: u16 = 0x8005;
const IMPORT: u16 = 0x8003;
pub const MAX_TRANSFER: usize = 65536;
const MAX_DEVICES: u32 = 128;
const MAX_PACKETS: usize = 4096;
pub mod forward;
mod iso;
pub use iso::IsoCompletion;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeviceInfo {
    pub path: String,
    pub bus_id: String,
    pub bus: u16,
    pub number: u16,
    /// Linux usb_device_speed (2 = full, 3 = high).
    pub speed: u32,
    pub vendor: u16,
    pub product: u16,
    pub revision: u16,
    pub class: [u8; 3],
    pub configuration: u8,
    pub configurations: u8,
    /// Class, subclass and protocol per interface (only on list responses).
    pub interfaces: Vec<[u8; 3]>,
}

fn field<const N: usize>(s: &str) -> io::Result<[u8; N]> {
    if s.is_empty() || s.len() >= N || !s.bytes().all(|c| c.is_ascii_graphic()) {
        return Err(InvalidData.into());
    }
    let mut b = [0; N];
    b[..s.len()].copy_from_slice(s.as_bytes());
    Ok(b)
}
fn string(b: &[u8]) -> io::Result<String> {
    let n = b.iter().position(|&c| c == 0).ok_or(InvalidData)?;
    if n == 0 || !b[..n].iter().all(u8::is_ascii_graphic) {
        return Err(InvalidData.into());
    }
    Ok(String::from_utf8_lossy(&b[..n]).into_owned())
}
fn read<const N: usize>(r: &mut impl Read) -> io::Result<[u8; N]> {
    let mut b = [0; N];
    r.read_exact(&mut b)?;
    Ok(b)
}
fn word(b: &[u8], i: usize) -> u32 {
    u32::from_be_bytes(b[i..i + 4].try_into().unwrap())
}
fn put(b: &mut [u8], i: usize, v: u32) {
    b[i..i + 4].copy_from_slice(&v.to_be_bytes())
}

impl DeviceInfo {
    fn id(&self) -> u32 {
        u32::from(self.bus) << 16 | u32::from(self.number)
    }
    fn write(&self, w: &mut impl Write, list: bool) -> io::Result<()> {
        w.write_all(&field::<256>(&self.path)?)?;
        w.write_all(&field::<32>(&self.bus_id)?)?;
        for v in [u32::from(self.bus), u32::from(self.number), self.speed] {
            w.write_all(&v.to_be_bytes())?;
        }
        for v in [self.vendor, self.product, self.revision] {
            w.write_all(&v.to_be_bytes())?;
        }
        w.write_all(&self.class)?;
        w.write_all(&[
            self.configuration,
            self.configurations,
            self.interfaces.len().try_into().map_err(|_| InvalidData)?,
        ])?;
        if list {
            for iface in &self.interfaces {
                w.write_all(iface)?;
                w.write_all(&[0])?;
            }
        }
        Ok(())
    }
    fn read(r: &mut impl Read, list: bool) -> io::Result<Self> {
        let b = read::<312>(r)?;
        let short = |i| u16::from_be_bytes([b[i], b[i + 1]]);
        let mut interfaces = Vec::new();
        if list {
            for _ in 0..b[311] {
                let [a, b, c, _] = read(r)?;
                interfaces.push([a, b, c]);
            }
        }
        Ok(Self {
            path: string(&b[..256])?,
            bus_id: string(&b[256..288])?,
            bus: word(&b, 288).try_into().map_err(|_| InvalidData)?,
            number: word(&b, 292).try_into().map_err(|_| InvalidData)?,
            speed: word(&b, 296),
            vendor: short(300),
            product: short(302),
            revision: short(304),
            class: [b[306], b[307], b[308]],
            configuration: b[309],
            configurations: b[310],
            interfaces,
        })
    }
}

fn header(op: u16, status: u32) -> [u8; 8] {
    let mut b = [1, 17, 0, 0, 0, 0, 0, 0];
    b[2..4].copy_from_slice(&op.to_be_bytes());
    put(&mut b, 4, status);
    b
}
fn check(r: &mut impl Read, op: u16) -> io::Result<()> {
    let b = read::<8>(r)?;
    if b[..4] != header(op, 0)[..4] {
        return Err(InvalidData.into());
    }
    if word(&b, 4) != 0 {
        return Err(io::ErrorKind::NotFound.into());
    }
    Ok(())
}

/// Endpoint number excludes the direction bit. OUT requests carry exactly length bytes.
#[derive(Clone, Copy, Debug)]
pub struct Transfer<'a> {
    pub endpoint: u8,
    pub input: bool,
    pub setup: [u8; 8],
    pub length: usize,
    pub data: &'a [u8],
    pub interval: u32,
}
impl Transfer<'_> {
    fn validate(&self) -> io::Result<()> {
        if self.endpoint > 15
            || self.length > MAX_TRANSFER
            || self.data.len() != if self.input { 0 } else { self.length }
        {
            return Err(InvalidData.into());
        }
        Ok(())
    }
}
/// Synchronous device implementation. Fill the IN buffer or consume OUT data.
/// Return a Linux USB status (e.g. -32 for STALL) on a device-level failure.
pub trait Device {
    fn info(&self) -> DeviceInfo;

    /// Called at most once if macOS still has outstanding requests on close.
    /// Return true only after isolating the export from *all* session input
    /// and feedback. This lets a neutral virtual device finish enumeration
    /// while its USB port is being removed. By default all requests fail.
    fn begin_detach(&mut self) -> bool {
        false
    }

    fn transfer(&mut self, request: Transfer<'_>, input: &mut [u8]) -> Result<usize, i32>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Request {
    List,
    Import,
}

/// Serve a single management connection. Set advertise=false for a private
/// local attachment with a per-instance bus id. An import lasts until EOF.
pub fn serve(
    stream: &mut (impl Read + Write),
    device: &mut impl Device,
    advertise: bool,
) -> io::Result<Request> {
    let info = device.info();
    if handshake(stream, &info, advertise)? == Request::List {
        return Ok(Request::List);
    }
    let mut buffer = Vec::new();
    loop {
        let mut h = [0; 48];
        if stream.read(&mut h[..1])? == 0 {
            return Ok(Request::Import);
        }
        stream.read_exact(&mut h[1..])?;
        if word(&h, 8) != info.id() {
            return Err(InvalidData.into());
        }
        let mut reply = [0; 48];
        put(&mut reply, 4, word(&h, 4));
        match word(&h, 0) {
            2 => {
                // No outstanding transfers: completion always wins the unlink race.
                put(&mut reply, 0, 4);
            }
            1 => {
                let len = word(&h, 24) as usize;
                if word(&h, 12) > 1
                    || word(&h, 16) > 15
                    || len > MAX_TRANSFER
                    || (word(&h, 32) != u32::MAX && word(&h, 32) as usize > MAX_PACKETS)
                {
                    return Err(InvalidData.into());
                }
                let input = word(&h, 12) == 1;
                buffer.resize(len, 0);
                let (out, data) = if input {
                    buffer.fill(0);
                    (&[][..], buffer.as_mut_slice())
                } else {
                    stream.read_exact(&mut buffer)?;
                    (buffer.as_slice(), &mut [][..])
                };
                let req = Transfer {
                    endpoint: h[19],
                    input,
                    setup: h[40..].try_into().unwrap(),
                    length: len,
                    data: out,
                    interval: word(&h, 36),
                };
                put(&mut reply, 0, 3);
                if !matches!(word(&h, 32), 0 | u32::MAX) {
                    iso::serve(stream, device, req, data, &h, reply)?;
                    continue;
                }
                let n = match device.transfer(req, data) {
                    Ok(n) if n <= len => n,
                    Err(status) if status < 0 => {
                        put(&mut reply, 20, status as u32);
                        0
                    }
                    _ => return Err(InvalidData.into()),
                };
                put(&mut reply, 24, n as u32);
                stream.write_all(&reply)?;
                if input {
                    stream.write_all(&data[..n])?;
                }
                stream.flush()?;
                continue;
            }
            _ => return Err(InvalidData.into()),
        }
        stream.write_all(&reply)?;
        stream.flush()?;
    }
}

fn handshake(
    stream: &mut (impl Read + Write),
    info: &DeviceInfo,
    advertise: bool,
) -> io::Result<Request> {
    let b = read::<8>(stream)?;
    if b == header(LIST, 0) {
        stream.write_all(&header(5, 0))?;
        stream.write_all(&u32::from(advertise).to_be_bytes())?;
        if advertise {
            info.write(stream, true)?;
        }
        stream.flush()?;
        return Ok(Request::List);
    }
    if b != header(IMPORT, 0) {
        return Err(InvalidData.into());
    }
    if read::<32>(stream)? != field(&info.bus_id)? {
        stream.write_all(&header(3, 4))?;
        stream.flush()?;
        return Err(io::ErrorKind::NotFound.into());
    }
    stream.write_all(&header(3, 0))?;
    info.write(stream, false)?;
    stream.flush()?;
    Ok(Request::Import)
}

/// Query exports on a fresh connection. Open another connection to import.
pub fn list(mut stream: impl Read + Write) -> io::Result<Vec<DeviceInfo>> {
    stream.write_all(&header(LIST, 0))?;
    stream.flush()?;
    check(&mut stream, 5)?;
    let n = u32::from_be_bytes(read(&mut stream)?);
    if n > MAX_DEVICES {
        return Err(InvalidData.into());
    }
    (0..n)
        .map(|_| DeviceInfo::read(&mut stream, true))
        .collect()
}

/// A userspace importer. It does not install devices into the host OS.
pub struct Client<S> {
    stream: S,
    device: DeviceInfo,
    sequence: u32,
}
#[derive(Debug, PartialEq, Eq)]
pub struct Completion {
    pub status: i32,
    pub actual: usize,
    pub data: Vec<u8>,
}
impl<S: Read + Write> Client<S> {
    pub fn import(mut stream: S, bus_id: &str) -> io::Result<Self> {
        let id = field::<32>(bus_id)?;
        stream.write_all(&header(IMPORT, 0))?;
        stream.write_all(&id)?;
        stream.flush()?;
        check(&mut stream, 3)?;
        let device = DeviceInfo::read(&mut stream, false)?;
        if device.bus_id != bus_id {
            return Err(InvalidData.into());
        }
        Ok(Self {
            stream,
            device,
            sequence: 0,
        })
    }
    pub fn device(&self) -> &DeviceInfo {
        &self.device
    }
    pub fn submit(&mut self, t: Transfer<'_>) -> io::Result<Completion> {
        self.transact(t, 0, &[]).map(|(result, _)| result)
    }

    /// Submit one isochronous URB. Lengths describe consecutive packets in
    /// the transfer buffer. IN data is returned packed, without unused space.
    pub fn submit_iso(
        &mut self,
        t: Transfer<'_>,
        start_frame: u32,
        lengths: &[u32],
    ) -> io::Result<IsoCompletion> {
        if lengths.is_empty() || t.endpoint == 0 {
            return Err(InvalidData.into());
        }
        self.transact(t, start_frame, lengths)
    }

    fn transact(
        &mut self,
        t: Transfer<'_>,
        start_frame: u32,
        lengths: &[u32],
    ) -> io::Result<IsoCompletion> {
        t.validate()?;
        let descriptors = iso::descriptors(lengths, t.length)?;
        self.sequence = self.sequence.wrapping_add(1);
        let mut h = [0; 48];
        put(&mut h, 0, 1);
        put(&mut h, 4, self.sequence);
        put(&mut h, 8, self.device.id());
        put(&mut h, 12, u32::from(t.input));
        put(&mut h, 16, u32::from(t.endpoint));
        put(&mut h, 24, t.length as u32);
        put(&mut h, 28, start_frame);
        put(&mut h, 32, lengths.len() as u32);
        put(&mut h, 36, t.interval);
        h[40..].copy_from_slice(&t.setup);
        self.stream.write_all(&h)?;
        self.stream.write_all(t.data)?;
        self.stream.write_all(&descriptors)?;
        self.stream.flush()?;
        let b = read::<48>(&mut self.stream)?;
        let actual = word(&b, 24) as usize;
        if word(&b, 0) != 3
            || word(&b, 4) != self.sequence
            || actual > t.length
            || !(b[8..20] == [0; 12] || b[8..20] == h[8..20])
            || !(word(&b, 32) == lengths.len() as u32
                || (lengths.is_empty() && word(&b, 32) == u32::MAX))
        {
            return Err(InvalidData.into());
        }
        let mut data = vec![0; if t.input { actual } else { 0 }];
        self.stream.read_exact(&mut data)?;
        let packets = iso::completions(&mut self.stream, &descriptors, actual)?;
        Ok((
            Completion {
                status: word(&b, 20) as i32,
                actual,
                data,
            },
            packets,
        ))
    }
}

#[cfg(any(target_os = "macos", all(test, unix)))]
pub mod macos;

#[cfg(test)]
mod tests;
