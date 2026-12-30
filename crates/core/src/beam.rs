//! c samplers. Sample `n` of a beam is a pure function of (seed, n), so a batch
//! is simply a range of sample numbers. c is never steered towards the view.

use crate::rng::{chacha20_block, key_from_seed, open01};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "shape", rename_all = "lowercase", deny_unknown_fields)]
pub enum BeamShape {
    /// c = mu + matrix * (sigma * n), with n standard normal. Order: r, i, j, k.
    Gaussian {
        mu: [f64; 4],
        sigma: [f64; 4],
        #[serde(default, skip_serializing_if = "Option::is_none")]
        matrix: Option<[[f64; 4]; 4]>,
    },
    /// Uniform inside a box. A zero-width side gives a slice of 4D space.
    Uniform { min: [f64; 4], max: [f64; 4] },
}

#[derive(Clone)]
pub struct Beam {
    key: [u32; 8],
    shape: BeamShape,
}

impl Beam {
    pub fn new(seed: &str, shape: BeamShape) -> Self {
        Self { key: key_from_seed("rainbrot 2026 c-sampling", seed), shape }
    }

    /// Uses `libm` rather than the platform's maths library, so that every
    /// machine gets the same bits.
    pub fn sample(&self, n: u64) -> [f64; 4] {
        let block = chacha20_block(&self.key, n, 0);
        let u: [f64; 4] =
            std::array::from_fn(|i| open01(block[4 * i] as u64 | (block[4 * i + 1] as u64) << 32));
        match &self.shape {
            BeamShape::Uniform { min, max } => {
                std::array::from_fn(|i| min[i] + (max[i] - min[i]) * u[i])
            }
            BeamShape::Gaussian { mu, sigma, matrix } => {
                // Box-Muller, two pairs
                let pair = |a: f64, b: f64| {
                    let r = libm::sqrt(-2.0 * libm::log(a));
                    let t = std::f64::consts::TAU * b;
                    (r * libm::cos(t), r * libm::sin(t))
                };
                let (n0, n1) = pair(u[0], u[1]);
                let (n2, n3) = pair(u[2], u[3]);
                let s = [n0 * sigma[0], n1 * sigma[1], n2 * sigma[2], n3 * sigma[3]];
                let t = match matrix {
                    None => s,
                    Some(m) => std::array::from_fn(|i| {
                        m[i][0] * s[0] + m[i][1] * s[1] + m[i][2] * s[2] + m[i][3] * s[3]
                    }),
                };
                std::array::from_fn(|i| mu[i] + t[i])
            }
        }
    }
}
