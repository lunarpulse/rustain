//! Tests of the bands the room view paints (Story 28.6, unit 6): below, at four fifths, and at
//! the limit, per dimension, by the known spend alone.

use super::Band;

#[test]
fn the_band_is_below_at_four_fifths_and_at_the_limit() {
    assert_eq!(Band::of(0, Some(100)), Band::Below);
    assert_eq!(Band::of(79, Some(100)), Band::Below);
    assert_eq!(Band::of(80, Some(100)), Band::Warning);
    assert_eq!(Band::of(99, Some(100)), Band::Warning);
    assert_eq!(Band::of(100, Some(100)), Band::Reached);
    assert_eq!(Band::of(u128::MAX / 8, Some(100)), Band::Reached);
}

#[test]
fn a_dimension_without_a_limit_has_no_band() {
    assert_eq!(Band::of(1_000_000, None), Band::Below);
}

#[test]
fn a_fraction_of_a_micro_dollar_limit_still_warns_at_the_exact_ratio() {
    // 5 x 4 >= 4 x 5: four fifths of 5 is exactly 4.
    assert_eq!(Band::of(4, Some(5)), Band::Warning);
    assert_eq!(Band::of(3, Some(5)), Band::Below);
}
