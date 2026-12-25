//! Controller extension packets. All IDs are checked before conversion to a wire byte.
pub fn slot(id: i32) -> Option<u8> {
    (0..16).contains(&id).then_some(id as u8)
}
pub fn input(kind: u32, body: &[u8]) -> Vec<u8> {
    let mut p = Vec::with_capacity(8 + body.len());
    p.extend_from_slice(&((4 + body.len()) as u32).to_be_bytes());
    p.extend_from_slice(&kind.to_le_bytes());
    p.extend_from_slice(body);
    p
}
pub fn status(id: i32, flags: u8) -> Option<Vec<u8>> {
    if flags & !7 != 0 {
        return None;
    }
    Some(input(0x5500000a, &[slot(id)?, flags, 0, 0]))
}
pub fn microphone(id: i32, sequence: u32, samples: u16, opus: &[u8]) -> Option<Vec<u8>> {
    if !(1..=2880).contains(&samples) || !(1..=512).contains(&opus.len()) {
        return None;
    }
    let mut p = vec![1, 1, slot(id)?, 0];
    p.extend_from_slice(&sequence.to_le_bytes());
    p.extend_from_slice(&samples.to_le_bytes());
    p.extend_from_slice(&(opus.len() as u16).to_le_bytes());
    p.extend_from_slice(opus);
    Some(p)
}
pub fn binding(id: i32, owner: u64) -> Option<Vec<u8>> {
    if owner == 0 {
        return None;
    }
    let mut b = vec![slot(id)?, 0, 1, 0];
    b.extend_from_slice(&owner.to_le_bytes());
    Some(input(0x55000009, &b))
}
pub fn attributes(id: i32, descriptor: &[u8]) -> Option<Vec<u8>> {
    if descriptor.len() != 76 || descriptor[0] > 2 {
        return None;
    }
    let mut a = vec![slot(id)?, descriptor[0], descriptor[1], 0];
    a.extend_from_slice(&descriptor[4..]);
    Some(input(0x55000008, &a))
}
pub fn feedback(kind: u16, p: &[u8]) -> Option<u16> {
    let word = |n: usize| u16::from_le_bytes([p[n], p[n + 1]]);
    let id = match kind {
        0x010b if p.len() >= 10 => word(4),
        0x5500 if p.len() >= 6 => word(0),
        0x5501 if p.len() >= 5 && matches!(p[4], 1 | 2) => word(0),
        0x5502 if p.len() >= 5 => word(0),
        0x5503 if p.len() >= 25 => word(0),
        0x5504 if p.len() >= 15 && (2..=12).contains(&p[2]) => word(0),
        0x5505 if p.len() >= 31 && matches!((p[2], p[3]), (0x87, 1..=9) | (0x8e, 0)) => word(0),
        0x5506
            if p.len() == 12
                && p[..2] == [1, 0]
                && p[11] == 0
                && (1..=31).contains(&word(4))
                && (p[4] & 2 == 0 || p[7] <= 2)
                && (p[4] & 4 == 0 || p[8] <= 2)
                && (p[4] & 16 == 0 || p[10] <= 127) =>
        {
            word(2)
        }
        0x5601
            if p.len() >= 12
                && p[..2] == [1, 1]
                && word(10) == 0
                && (1..=240).contains(&word(8))
                && p.len() == 12 + 4 * word(8) as usize =>
        {
            word(2)
        }
        0x5602
            if p.len() >= 32
                && p[..2] == [2, 1]
                && p[4..8] != [0; 4]
                && p[24..32] != [0; 8]
                && word(22) <= 1
                && (1..=240).contains(&word(20))
                && p.len() == 32 + 4 * word(20) as usize
                && u64::from_le_bytes(p[12..20].try_into().ok()?)
                    .checked_add(word(20).into())
                    .is_some() =>
        {
            word(2)
        }
        _ => return None,
    };
    (id < 16).then_some(id)
}
