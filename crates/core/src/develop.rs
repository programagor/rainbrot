//! Turns photon counts into 8-bit pixels.

use rayon::prelude::*;

/// The count that reaches full brightness: `clip` percent of the cells that hold
/// photons are brighter. One level for all channels keeps the emulsion's colours.
pub fn white_level(counts: &[u64], clip: f64) -> f64 {
    let mut lit: Vec<u64> = counts.iter().copied().filter(|c| *c > 0).collect();
    if lit.is_empty() {
        return 1.0;
    }
    let skip = (lit.len() as f64 * clip.clamp(0.0, 100.0) / 100.0) as usize;
    let at = lit.len() - 1 - skip.min(lit.len() - 1);
    *lit.select_nth_unstable(at).1 as f64
}

/// The curve from the original raindraw.m: sqrt(x * (2 - x)).
pub fn develop(counts: &[u64], white: f64, exposure: f64) -> Vec<u8> {
    counts
        .par_iter()
        .with_min_len(1 << 14)
        .map(|c| {
            let x = (*c as f64 / white * exposure).min(1.0);
            ((x * (2.0 - x)).sqrt() * 255.0).round() as u8
        })
        .collect()
}
