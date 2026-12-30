//! Bokeh. One stage scatters photons around a sharp image point, in a ball for
//! the 4D camera (D = 3) and in a disk for the 3D camera (D = 2).
//!
//! Blur and ripple come from one diffraction integral over the lens opening:
//!
//!   I(v; u) = | integral_0^1 K(v p) exp(i u p^2 / 2) p^(D-1) dp |^2
//!
//! where K is J0 for a disk opening and sin(x)/x for a ball opening,
//! u = blur radius / ripple size, and v = distance from the point / ripple size.
//! At focus (u = 0) this is the Airy pattern, and for large u it becomes the
//! plain disk or ball of radius u, with rings inside it.

use rayon::prelude::*;
use std::sync::OnceLock;

/// Blur in ripple units is tabulated in these steps up to `U_MAX`. Beyond it,
/// the last pattern is stretched, as its rings are already finer than 2% of the
/// blur radius.
pub const U_STEP: f64 = 0.5;
pub const U_MAX: f64 = 128.0;
pub const V_STEP: f64 = 0.1;
/// How far each pattern reaches past its geometric edge. The light beyond this,
/// about 0.3% of an Airy pattern, is spread over the rest.
pub const V_TAIL: f64 = 200.0;

/// Share of the light within each distance, for every tabulated blur.
pub struct Pattern {
    dimension: usize,
    /// `inside[row][n]` is the share within n * V_STEP.
    inside: Vec<Vec<f64>>,
}

/// Nodes and weights on (0, 1), as panels of 16-point Gauss-Legendre.
fn quadrature(panels: usize) -> Vec<(f64, f64)> {
    const N: usize = 16;
    let mut base = Vec::new();
    for i in 0..N {
        let mut x = libm::cos(std::f64::consts::PI * (i as f64 + 0.75) / (N as f64 + 0.5));
        let mut slope = 0.0;
        for _ in 0..50 {
            let (mut p0, mut p1) = (1.0, x);
            for k in 2..=N {
                let k = k as f64;
                (p0, p1) = (p1, ((2.0 * k - 1.0) * x * p1 - (k - 1.0) * p0) / k);
            }
            slope = N as f64 * (x * p1 - p0) / (x * x - 1.0);
            x -= p1 / slope;
        }
        base.push((x, 2.0 / ((1.0 - x * x) * slope * slope)));
    }
    let h = 1.0 / panels as f64;
    (0..panels)
        .flat_map(|p| {
            base.iter().map(move |(x, w)| ((p as f64 + 0.5 + 0.5 * x) * h, 0.5 * h * w))
        })
        .collect()
}

impl Pattern {
    /// The shared table for `dimension` 2 or 3, worked out on first use.
    pub fn get(dimension: usize) -> &'static Pattern {
        static TABLES: [OnceLock<Pattern>; 2] = [OnceLock::new(), OnceLock::new()];
        TABLES[dimension - 2].get_or_init(|| Pattern::compute(dimension))
    }

    fn compute(dimension: usize) -> Pattern {
        let nodes = quadrature(64);
        let columns = |u: f64| ((u + V_TAIL) / V_STEP) as usize + 1;
        // K(v p) p^(D-1) dp for every distance and node
        let kernel: Vec<Vec<f64>> = (0..columns(U_MAX))
            .into_par_iter()
            .map(|n| {
                let v = n as f64 * V_STEP;
                nodes
                    .iter()
                    .map(|&(p, w)| {
                        let x = v * p;
                        match dimension {
                            2 => libm::j0(x) * p * w,
                            _ if x < 1e-8 => p * p * w,
                            _ => libm::sin(x) / x * p * p * w,
                        }
                    })
                    .collect()
            })
            .collect();
        let rows = (U_MAX / U_STEP) as usize + 1;
        let inside = (0..rows)
            .into_par_iter()
            .map(|row| {
                let u = row as f64 * U_STEP;
                let phase: Vec<(f64, f64)> = nodes
                    .iter()
                    .map(|(p, _)| {
                        let t = 0.5 * u * p * p;
                        (libm::cos(t), libm::sin(t))
                    })
                    .collect();
                // Light per unit of distance
                let density: Vec<f64> = (0..columns(u))
                    .map(|n| {
                        let (mut re, mut im) = (0.0, 0.0);
                        for (k, (c, s)) in kernel[n].iter().zip(&phase) {
                            re += k * c;
                            im += k * s;
                        }
                        let v = n as f64 * V_STEP;
                        (re * re + im * im) * if dimension == 2 { v } else { v * v }
                    })
                    .collect();
                let mut sum = 0.0;
                let mut inside = vec![0.0];
                for pair in density.windows(2) {
                    sum += 0.5 * (pair[0] + pair[1]) * V_STEP;
                    inside.push(sum);
                }
                inside.iter_mut().for_each(|x| *x /= sum);
                inside
            })
            .collect();
        Pattern { dimension, inside }
    }

    /// Distance from the sharp point at which one photon lands.
    /// `q` and `pick` are uniform in (0, 1).
    #[inline]
    pub fn distance(&self, blur: f64, ripple: f64, q: f64, pick: f64) -> f64 {
        if ripple <= 0.0 {
            // Plain ball or disk
            return blur * if self.dimension == 2 { q.sqrt() } else { libm::cbrt(q) };
        }
        let u = blur / ripple;
        if u >= U_MAX {
            return self.look_up(self.inside.len() - 1, q) * (blur / U_MAX);
        }
        // A blur between two rows picks either in proportion, which blends them
        let at = u / U_STEP;
        let row = at as usize + (pick < at.fract()) as usize;
        self.look_up(row, q) * ripple
    }

    /// The largest value `distance` can return for this blur and ripple.
    pub fn reach(blur: f64, ripple: f64) -> f64 {
        if ripple <= 0.0 {
            blur
        } else {
            let u = blur / ripple;
            if u >= U_MAX {
                blur * ((U_MAX + V_TAIL) / U_MAX)
            } else {
                blur + (V_TAIL + U_STEP) * ripple
            }
        }
    }

    fn look_up(&self, row: usize, q: f64) -> f64 {
        let inside = &self.inside[row];
        let n = inside.partition_point(|x| *x < q).clamp(1, inside.len() - 1);
        let (a, b) = (inside[n - 1], inside[n]);
        let part = if b > a { ((q - a) / (b - a)).clamp(0.0, 1.0) } else { 0.5 };
        ((n - 1) as f64 + part) * V_STEP
    }

    /// The whole table: for each blur, the share within each distance.
    pub fn rows(&self) -> &[Vec<f64>] {
        &self.inside
    }

    /// Share of the light within `v` ripple units, for a tabulated blur of `u`.
    pub fn share_within(&self, u: f64, v: f64) -> f64 {
        let inside = &self.inside[(u / U_STEP).round() as usize];
        inside[((v / V_STEP).round() as usize).min(inside.len() - 1)]
    }
}

/// Uniform in (0, 1) from 32 bits.
#[inline(always)]
fn unit(bits: u32) -> f64 {
    (bits as f64 + 0.5) * (1.0 / 4_294_967_296.0)
}

/// Where one photon lands, relative to the sharp point, in a ball.
#[inline]
pub fn scatter3(table: &Pattern, blur: f64, ripple: f64, bits: [u32; 4]) -> [f64; 3] {
    let r = table.distance(blur, ripple, unit(bits[0]), unit(bits[1]));
    let z = 2.0 * unit(bits[2]) - 1.0;
    let ring = (1.0 - z * z).sqrt();
    let (s, c) = libm::sincos(std::f64::consts::TAU * unit(bits[3]));
    [r * ring * c, r * ring * s, r * z]
}

/// As `scatter3`, in a disk.
#[inline]
pub fn scatter2(table: &Pattern, blur: f64, ripple: f64, bits: [u32; 4]) -> [f64; 2] {
    let r = table.distance(blur, ripple, unit(bits[0]), unit(bits[1]));
    let (s, c) = libm::sincos(std::f64::consts::TAU * unit(bits[2]));
    [r * c, r * s]
}
