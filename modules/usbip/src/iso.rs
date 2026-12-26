use super::{
    Completion, Device, InvalidData, MAX_PACKETS, Read, Transfer, Write, io, put, read, word,
};

/// Overall transfer and (actual bytes, Linux status) for each requested packet.
pub type IsoCompletion = (Completion, Vec<(usize, i32)>);

pub(super) fn descriptors(lengths: &[u32], len: usize) -> io::Result<Vec<u8>> {
    if lengths.len() > MAX_PACKETS {
        return Err(InvalidData.into());
    }
    let mut bytes = vec![0; lengths.len() * 16];
    let mut offset = 0u32;
    for (desc, &size) in bytes.as_chunks_mut::<16>().0.iter_mut().zip(lengths) {
        if size == 0 || size as usize > len - offset as usize {
            return Err(InvalidData.into());
        }
        put(desc, 0, offset);
        put(desc, 4, size);
        offset += size;
    }
    if !lengths.is_empty() && offset as usize != len {
        return Err(InvalidData.into());
    }
    Ok(bytes)
}

pub(super) fn completions(
    stream: &mut impl Read,
    sent: &[u8],
    actual: usize,
) -> io::Result<Vec<(usize, i32)>> {
    let mut packets = Vec::with_capacity(sent.len() / 16);
    let mut total = 0;
    for descriptor in sent.as_chunks::<16>().0 {
        let received = read::<16>(stream)?;
        let size = word(&received, 8);
        let status = word(&received, 12) as i32;
        if received[..8] != descriptor[..8] || size > word(descriptor, 4) || status > 0 {
            return Err(InvalidData.into());
        }
        packets.push((size as usize, status));
        total += size as usize;
    }
    if !sent.is_empty() && total != actual {
        return Err(InvalidData.into());
    }
    Ok(packets)
}

pub(super) fn serve(
    stream: &mut (impl Read + Write),
    device: &mut impl Device,
    req: Transfer<'_>,
    data: &mut [u8],
    header: &[u8; 48],
    mut reply: [u8; 48],
) -> io::Result<()> {
    if req.endpoint == 0 {
        return Err(InvalidData.into());
    }
    let count = word(header, 32);
    let mut descriptors = vec![0; count as usize * 16];
    stream.read_exact(&mut descriptors)?;
    // Validate the whole schedule before applying even the first packet.
    let mut end = 0;
    for p in descriptors.as_chunks::<16>().0 {
        let offset = word(p, 0) as usize;
        let length = word(p, 4) as usize;
        if offset < end
            || length == 0
            || offset > req.length
            || length > req.length - offset
            || p[8..] != [0; 8]
        {
            return Err(InvalidData.into());
        }
        end = offset + length;
    }
    let mut total = 0;
    let mut errors = 0;
    for p in descriptors.as_chunks_mut::<16>().0 {
        let offset = word(p, 0) as usize;
        let length = word(p, 4) as usize;
        let mut packet = Transfer { length, ..req };
        let input = if req.input {
            // USB/IP returns packed IN bytes even when a packet is short.
            &mut data[total..total + length]
        } else {
            packet.data = &req.data[offset..offset + length];
            &mut [][..]
        };
        input.fill(0);
        match device.transfer(packet, input) {
            Ok(n) if n <= length => {
                put(p, 8, n as u32);
                total += n;
            }
            Err(status) if status < 0 => {
                put(p, 12, status as u32);
                errors += 1;
            }
            _ => return Err(InvalidData.into()),
        }
    }
    put(&mut reply, 24, total as u32);
    put(&mut reply, 28, word(header, 28));
    put(&mut reply, 32, count);
    put(&mut reply, 36, errors);
    stream.write_all(&reply)?;
    if req.input {
        stream.write_all(&data[..total])?;
    }
    stream.write_all(&descriptors)?;
    stream.flush()
}
