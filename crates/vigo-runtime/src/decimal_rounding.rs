//! Preserve JavaScript toFixed's decimal tie rule at migrated display boundaries.

/// `Number(value.toFixed(digits))`, keeping the sign of a zero.
#[cfg(any(feature = "node", feature = "standalone", test))]
pub(crate) fn rounded(value: f64, digits: usize) -> f64 {
    assert!(digits <= 12);
    if value.is_finite()
        && let Some(scaled) = half_rounded_up(value.abs(), digits)
    {
        let scale = 10_u128.pow(digits as u32);
        let sign = if value.is_sign_negative() { "-" } else { "" };
        return format!("{sign}{}.{:0digits$}", scaled / scale, scaled % scale)
            .parse()
            .unwrap();
    }
    format!("{value:.digits$}").parse().unwrap_or(value)
}

/// `value.toFixed(digits)`: the exact binary value rounded to `digits`
/// decimals, an exact half away from zero.
#[cfg(any(feature = "standalone", test))]
pub(crate) fn to_fixed(value: f64, digits: usize) -> String {
    if value.is_nan() {
        return "NaN".into();
    }
    if value.abs() >= 1e21 {
        return vigo_format::js::number_string(value);
    }
    let value = if value == 0. { 0. } else { value };
    let Some(scaled) = half_rounded_up(value.abs(), digits) else {
        return format!("{value:.digits$}");
    };
    let mut text = scaled.to_string();
    if text.len() <= digits {
        text.insert_str(0, &"0".repeat(digits + 1 - text.len()));
    }
    if digits > 0 {
        text.insert(text.len() - digits, '.');
    }
    if value < 0. {
        text.insert(0, '-');
    }
    text
}

/// `magnitude × 10^digits` rounded up, when it lies exactly halfway between
/// two integers: there Rust's formatting rounds to even and toFixed away from
/// zero. The tie is found in the binary value, without a float multiplication
/// that can turn a nearby value into an apparent tie.
fn half_rounded_up(magnitude: f64, digits: usize) -> Option<u128> {
    let bits = magnitude.to_bits();
    let exponent = ((bits >> 52) & 0x7ff) as i32;
    let fraction = u128::from(bits & ((1 << 52) - 1));
    let (mantissa, power) = if exponent == 0 {
        (fraction, -1074)
    } else {
        (fraction | (1 << 52), exponent - 1075)
    };
    if power >= 0 || -power > 120 {
        return None;
    }
    let shift = (-power) as u32;
    let scaled = mantissa * 10_u128.pow(digits as u32);
    let remainder = scaled & ((1_u128 << shift) - 1);
    (remainder == 1_u128 << (shift - 1)).then_some((scaled >> shift) + 1)
}

#[cfg(test)]
mod tests {
    use super::{rounded, to_fixed};
    #[test]
    fn decimal_ties_match_javascript_without_rounding_nearby_values_twice() {
        assert_eq!(rounded(0.125, 2), 0.13);
        assert_eq!(rounded(-0.125, 2), -0.13);
        assert_eq!(rounded(1.005, 2), 1.00);
        assert_eq!(rounded(0.0078125, 6), 0.007813);
        assert_eq!(rounded(0.0001220703125, 12), 0.000122070313);
        assert_eq!(rounded(1.0000000000005, 12), 1.000000000001);
        assert_eq!(rounded(f64::from_bits(0.125_f64.to_bits() - 1), 2), 0.12);
        assert_eq!(rounded(f64::from_bits(0.125_f64.to_bits() + 1), 2), 0.13);
        assert!(rounded(-0.0001, 3).is_sign_negative());
    }

    #[test]
    fn to_fixed_writes_exact_halves_away_from_zero() {
        assert_eq!(to_fixed(0.0625, 3), "0.063");
        assert_eq!(to_fixed(-0.0625, 3), "-0.063");
        assert_eq!(to_fixed(0.1875, 3), "0.188");
        assert_eq!(to_fixed(1.005, 2), "1.00");
        assert_eq!(to_fixed(2.5, 0), "3");
        assert_eq!(to_fixed(-0., 3), "0.000");
        assert_eq!(to_fixed(-0.0001, 3), "-0.000");
        assert_eq!(to_fixed(480.0166666, 3), "480.017");
        assert_eq!(to_fixed(0.0005, 3), "0.001");
        assert_eq!(to_fixed(f64::NAN, 3), "NaN");
        assert_eq!(to_fixed(1e21, 2), "1e+21");
    }
}
