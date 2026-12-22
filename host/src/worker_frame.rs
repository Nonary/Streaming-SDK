use serde::{Serialize, de::DeserializeOwned};
use std::io::{self, Read, Write};

pub(crate) fn receive<T: DeserializeOwned>(
    r: &mut impl Read,
    max_frame: usize,
) -> io::Result<Option<T>> {
    let mut len = [0u8; 4];
    if r.read(&mut len[..1])? == 0 {
        return Ok(None);
    }
    r.read_exact(&mut len[1..])?;
    let size = u32::from_be_bytes(len) as usize;
    if size > max_frame {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut payload = vec![0; size];
    r.read_exact(&mut payload)?;
    serde_json::from_slice(&payload)
        .map(Some)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

pub(crate) fn send(w: &mut impl Write, data: &impl Serialize, max_frame: usize) -> io::Result<()> {
    let payload = serde_json::to_vec(data)?;
    if payload.len() > max_frame {
        return Err(io::ErrorKind::InvalidData.into());
    }
    w.write_all(&(payload.len() as u32).to_be_bytes())?;
    w.write_all(&payload)?;
    w.flush()
}
