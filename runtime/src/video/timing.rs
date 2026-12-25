//! Rate policy from Moonlight Qt VRR 93c43e74, vrrratepolicy.{h,cpp}.
//! This is a recommendation, not evidence of a VRR display or active scanout.
pub(super) fn protected_rate(refresh: i32) -> Option<i32> {
    let r = i64::from(refresh);
    (r > 1 && r < 3600).then(|| (r * (3600 - r) / 3600) as i32)
}
pub(super) fn has_headroom(source: i32, refresh: i32) -> bool {
    source > 0 && refresh > 0 && source <= refresh
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn qt_policy() {
        assert_eq!(protected_rate(120), Some(116));
        assert_eq!(protected_rate(60), Some(59));
        assert_eq!(protected_rate(0), None);
        assert!(has_headroom(120, 120));
        assert!(!has_headroom(121, 120));
        assert!(!has_headroom(0, 120));
    }
}
