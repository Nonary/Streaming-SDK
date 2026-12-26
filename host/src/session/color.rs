//! Bounded SDR color plans. The host selects the implementation and input.
use crate::encoder::TuningValue;
use std::collections::BTreeMap;

type Rows = [[u16; 4]; 3];
const KEYS: [&str; 3] = ["frame_plan_r_v1", "frame_plan_g_v1", "frame_plan_b_v1"];

/// An affine transform on normalized SDR RGB after display calibration.
/// Each row is [red, green, blue, bias] in thousandths. Nonnegative rows
/// with sums at most 1000 map the whole RGB cube into itself. This lets
/// an encoder fuse the effect into conversion without intermediate clipping.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(
    feature = "json",
    derive(serde::Serialize, serde::Deserialize),
    serde(try_from = "Rows")
)]
pub struct ColorMatrix(Rows);

impl TryFrom<Rows> for ColorMatrix {
    type Error = &'static str;
    fn try_from(rows: Rows) -> Result<Self, Self::Error> {
        Self::new(rows).ok_or("RGB plan row exceeds the normalized channel range")
    }
}

impl ColorMatrix {
    pub const IDENTITY: Self = Self([[1000, 0, 0, 0], [0, 1000, 0, 0], [0, 0, 1000, 0]]);

    pub fn new(rows: Rows) -> Option<Self> {
        rows.iter()
            .all(|row| row.iter().map(|&v| u32::from(v)).sum::<u32>() <= 1000)
            .then_some(Self(rows))
    }

    pub fn rows(&self) -> &Rows {
        &self.0
    }

    /// Evaluate a single RGB sample in integer code units. The caller
    /// supplies the channel maximum (255, 1023 or 65535), excluding alpha.
    #[inline]
    pub fn apply_rgb(self, rgb: [u16; 3], maximum: u16) -> [u16; 3] {
        let [r, g, b] = rgb.map(u32::from);
        self.0.map(|row| {
            let [x, y, z, bias] = row.map(u32::from);
            ((x * r + y * g + z * b + bias * u32::from(maximum) + 500) / 1000) as u16
        })
    }

    /// Return conversion(self(rgb)), with the same output units as conversion.
    /// The input to both matrices is normalized RGB.
    pub fn compose(self, conversion: [[f32; 4]; 3]) -> [[f32; 4]; 3] {
        if self == Self::IDENTITY {
            return conversion;
        }
        conversion.map(|row| {
            std::array::from_fn(|i| {
                let weight = |c: usize| row[c] * f32::from(self.0[c][i]);
                (weight(0) + weight(1) + weight(2)) * 0.001 + if i == 3 { row[3] } else { 0.0 }
            })
        })
    }

    /// Carry a validated transform through the existing encoder configuration.
    /// A row occupies four ten-bit fields, low to high, in a positive integer.
    pub fn write_tuning(self, tuning: &mut BTreeMap<String, TuningValue>) {
        for (key, row) in KEYS.into_iter().zip(self.0) {
            let packed = row
                .into_iter()
                .rev()
                .fold(0i64, |p, v| (p << 10) | i64::from(v));
            tuning.insert(key.into(), TuningValue::Integer(packed));
        }
    }

    pub fn clear_tuning(tuning: &mut BTreeMap<String, TuningValue>) {
        for key in KEYS {
            tuning.remove(key);
        }
    }

    /// Reject partial, out-of-range and incorrectly typed tuning snapshots.
    pub fn from_tuning(tuning: &BTreeMap<String, TuningValue>) -> Option<Self> {
        let mut rows = [[0; 4]; 3];
        for (key, row) in KEYS.into_iter().zip(&mut rows) {
            let TuningValue::Integer(v) = *tuning.get(key)? else {
                return None;
            };
            if !(0..1 << 40).contains(&v) {
                return None;
            }
            *row = std::array::from_fn(|i| ((v >> (10 * i)) & 1023) as u16);
        }
        Self::new(rows)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn transform_is_bounded_even_for_untrusted_rows() {
        assert!(ColorMatrix::new([[u16::MAX, 1, 0, 0]; 3]).is_none());
        assert!(ColorMatrix::new([[800, 0, 0, 201]; 3]).is_none());
        let mut tuning = BTreeMap::new();
        let m = ColorMatrix::new([[0, 500, 0, 500], [0, 0, 1000, 0], [0; 4]]).unwrap();
        m.write_tuning(&mut tuning);
        assert_eq!(ColorMatrix::from_tuning(&tuning), Some(m));
        tuning.insert(KEYS[0].into(), TuningValue::Integer(1 << 40));
        assert_eq!(ColorMatrix::from_tuning(&tuning), None);
        tuning.remove(KEYS[0]);
        assert_eq!(ColorMatrix::from_tuning(&tuning), None);
        ColorMatrix::clear_tuning(&mut tuning);
        assert!(tuning.is_empty());
    }
    #[test]
    fn composed_conversion_preserves_offset_and_channel_order() {
        let m = ColorMatrix::new([[0, 500, 0, 500], [0, 0, 1000, 0], [0; 4]]).unwrap();
        assert_eq!(m.apply_rgb([1, 0, 255], 255), [128, 255, 0]);
        assert_eq!(m.apply_rgb([0, 1023, 512], 1023), [1023, 512, 0]);
        assert_eq!(m.apply_rgb([0, 65535, 0], 65535), [65535, 0, 0]);
        let c = [[100., -2., 9., 16.]; 3];
        assert_eq!(ColorMatrix::IDENTITY.compose(c), c);
        let output = m.compose(c);
        for (actual, expected) in output[0].iter().zip([0., 50., -2., 66.]) {
            assert!((actual - expected).abs() < 0.0001);
        }
    }
    #[cfg(feature = "json")]
    #[test]
    fn wire_requires_valid_shape_and_bounded_parameters() {
        let encoded = serde_json::to_string(&ColorMatrix::IDENTITY).unwrap();
        assert_eq!(
            serde_json::from_str::<ColorMatrix>(&encoded).unwrap(),
            ColorMatrix::IDENTITY
        );
        assert!(serde_json::from_str::<ColorMatrix>(&encoded.replace("1000", "1001")).is_err());
        assert!(serde_json::from_str::<ColorMatrix>("[[0,0,0,0]]").is_err());
    }
}
