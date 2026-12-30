//! Hand-made 4D points for checking the cameras and lenses.

/// The 32 edges of a 4D cube around the origin.
pub fn tesseract(size: f64) -> Vec<[f64; 4]> {
    (0..4)
        .flat_map(|axis| (0..8u32).map(move |corner| (axis, corner)))
        .flat_map(|(axis, corner)| {
            (0..=4000).map(move |t| {
                let mut p = [0.0; 4];
                let mut bit = 0;
                for (i, x) in p.iter_mut().enumerate() {
                    if i == axis {
                        *x = size * (t as f64 / 2000.0 - 1.0);
                    } else {
                        *x = if corner >> bit & 1 == 1 { size } else { -size };
                        bit += 1;
                    }
                }
                p
            })
        })
        .collect()
}

/// A 5 x 5 grid of lights: depth in 4D (k) grows to the right, and depth in 3D (j)
/// grows upwards.
pub fn lights(size: f64) -> Vec<[f64; 4]> {
    (0..25)
        .flat_map(|n| {
            let (a, b) = ((n % 5) as f64 / 2.0 - 1.0, (n / 5) as f64 / 2.0 - 1.0);
            std::iter::repeat_n([a * size, b * size, b * size, a * size], 20_000)
        })
        .collect()
}
