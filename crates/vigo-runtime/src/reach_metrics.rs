//! Studio compares the requested viewport, but measures area on each
//! expanded grid. Keep full precision until the final display encoding.
use base64::{Engine, engine::general_purpose::STANDARD};
use napi::bindgen_prelude::Float64Array;
use napi_derive::napi;
use serde_json::json;

#[napi]
pub fn reach_counts(values: Float64Array, cutoffs: Vec<f64>) -> Vec<u32> {
    cutoffs
        .into_iter()
        .map(|cutoff| {
            values
                .iter()
                .filter(|&&v| v.is_finite() && v <= cutoff)
                .count() as u32
        })
        .collect()
}

#[napi]
pub fn reach_compare(
    before: Float64Array,
    after: Float64Array,
    cutoffs: Vec<f64>,
) -> napi::Result<String> {
    if before.len() != after.len() {
        return Err(napi::Error::from_reason(
            "Reach comparison rasters must have equal lengths",
        ));
    }
    let mut counts = Vec::with_capacity(cutoffs.len());
    let mut stats = Vec::with_capacity(cutoffs.len());
    for cutoff in cutoffs {
        let (mut improved, mut worsened, mut new, mut lost, mut common) =
            (0usize, 0usize, 0usize, 0usize, 0usize);
        let mut saved = 0.;
        for (&a, &b) in before.iter().zip(after.iter()) {
            let from = a.is_finite() && a <= cutoff;
            let to = b.is_finite() && b <= cutoff;
            // Crossing a cutoff is independent of Studio's 0.05 minute
            // tolerance for a material change in duration.
            improved += usize::from(to && (!a.is_finite() || b < a - 0.05));
            worsened += usize::from(from && (!b.is_finite() || b > a + 0.05));
            match (from, to) {
                (true, true) => {
                    common += 1;
                    saved += a - b;
                }
                (false, true) => new += 1,
                (true, false) => lost += 1,
                _ => {}
            }
        }
        counts.push(
            json!({"cutoffMinutes":cutoff,"improvedPixels":improved,"worsenedPixels":worsened}),
        );
        stats.push(json!({"cutoffMinutes":cutoff,"newPixels":new,"lostPixels":lost,
            "commonPixels":common,"meanSavedMinutes":if common==0 {0.} else {saved / common as f64}}));
    }
    Ok(json!({"counts":counts,"stats":stats}).to_string())
}

#[napi]
pub fn reach_encode(values: Float64Array) -> String {
    let mut bytes = Vec::with_capacity(values.len() * 2);
    for &value in values.iter() {
        let cell = if value.is_finite() {
            ((value * 10.).round() as u16).min(u16::MAX - 1)
        } else {
            u16::MAX
        };
        bytes.extend_from_slice(&cell.to_le_bytes());
    }
    STANDARD.encode(bytes)
}
