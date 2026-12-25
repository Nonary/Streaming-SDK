//! Erasure recovery for Sunshine's Cauchy video parity and the fixed Opus matrix.
//! Eliminate only the missing columns. The normal, lossless path never builds a matrix.
use std::sync::LazyLock;
static ROWS: LazyLock<Vec<[u8; 256]>> = LazyLock::new(|| {
    (0..=255u8)
        .map(|x| {
            std::array::from_fn(|i| {
                let (mut a, mut b, mut result) = (x, i as u8, 0);
                while b != 0 {
                    if b & 1 != 0 {
                        result ^= a;
                    }
                    a = (a << 1) ^ if a & 128 != 0 { 29 } else { 0 };
                    b >>= 1;
                }
                result
            })
        })
        .collect()
});
fn inv(x: u8) -> u8 {
    ROWS[x as usize].iter().position(|&v| v == 1).unwrap_or(0) as u8
}
fn add(dest: &mut [u8], src: &[u8], coef: u8) {
    let row = &ROWS[coef as usize];
    for (out, &v) in dest.iter_mut().zip(src) {
        *out ^= row[v as usize];
    }
}
pub fn repair(shards: &mut [Vec<u8>], marks: &[u8], data: usize) -> bool {
    let Some(parity) = shards.len().checked_sub(data) else {
        return false;
    };
    recover(shards, marks, data, |r, c| inv((r ^ (parity + c)) as u8))
}
pub fn recover(
    shards: &mut [Vec<u8>],
    marks: &[u8],
    data: usize,
    coefficient: impl Fn(usize, usize) -> u8,
) -> bool {
    if data == 0
        || data > shards.len()
        || shards.len() > 255
        || marks.len() != shards.len()
        || shards.iter().any(|s| s.len() != shards[0].len())
    {
        return false;
    }
    let holes: Vec<_> = (0..data).filter(|&i| marks[i] != 0).collect();
    let mut system = Vec::with_capacity(holes.len());
    for r in (data..shards.len())
        .filter(|&i| marks[i] == 0)
        .take(holes.len())
    {
        let mut row: Vec<u8> = holes.iter().map(|&c| coefficient(r - data, c)).collect();
        row.extend_from_slice(&shards[r]);
        for c in 0..data {
            if marks[c] == 0 {
                add(
                    &mut row[holes.len()..],
                    &shards[c],
                    coefficient(r - data, c),
                );
            }
        }
        system.push(row);
    }
    if system.len() != holes.len() {
        return false;
    }
    for col in 0..holes.len() {
        let Some(pivot) = (col..system.len()).find(|&r| system[r][col] != 0) else {
            return false;
        };
        system.swap(col, pivot);
        let scale = &ROWS[inv(system[col][col]) as usize];
        for x in &mut system[col] {
            *x = scale[*x as usize];
        }
        let (before, rest) = system.split_at_mut(col);
        let (row, after) = rest.split_first_mut().unwrap();
        for other in before.iter_mut().chain(after) {
            let x = other[col];
            if x != 0 {
                add(other, row, x);
            }
        }
    }
    for (&c, row) in holes.iter().zip(system) {
        shards[c].copy_from_slice(&row[holes.len()..]);
    }
    true
}
