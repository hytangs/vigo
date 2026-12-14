//! Little-endian arrays as base64 text for typed-array callers.
use base64::{Engine, engine::general_purpose::STANDARD};

fn encode<T: Copy, const N: usize>(values: &[T], bytes: impl Fn(T) -> [u8; N]) -> String {
    // A multiple of three leaves padding only at the end of the array.
    let mut block = [[0u8; N]; 768];
    let mut text = String::with_capacity((values.len() * N).div_ceil(3) * 4);
    for chunk in values.chunks(block.len()) {
        for (slot, &value) in block.iter_mut().zip(chunk) {
            *slot = bytes(value);
        }
        STANDARD.encode_string(block[..chunk.len()].as_flattened(), &mut text);
    }
    text
}

/// Unreached and non-finite cells are +infinity in the typed array.
pub(super) fn f64s(values: &[f64]) -> String {
    encode(values, |value| {
        if value.is_finite() {
            value
        } else {
            f64::INFINITY
        }
        .to_le_bytes()
    })
}

pub(super) fn u32s(values: &[u32]) -> String {
    encode(values, u32::to_le_bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn matches_standard_base64_with_padding() {
        for n in [0, 1, 2, 3, 767, 768, 769, 1538] {
            let ints: Vec<u32> = (0..n).collect();
            let floats: Vec<f64> = ints.iter().map(|&x| f64::from(x) - 0.25).collect();
            let bytes = ints
                .iter()
                .flat_map(|v| v.to_le_bytes())
                .collect::<Vec<_>>();
            assert_eq!(u32s(&ints), STANDARD.encode(bytes));
            let bytes = floats
                .iter()
                .flat_map(|v| v.to_le_bytes())
                .collect::<Vec<_>>();
            assert_eq!(f64s(&floats), STANDARD.encode(bytes));
        }
        assert_eq!(u32s(&[1]), "AQAAAA==");
        assert_eq!(f64s(&[f64::NAN]), f64s(&[f64::INFINITY]));
    }
}
