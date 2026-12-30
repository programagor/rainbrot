//! Colour from escape time: a ramp interpolated over log(escape time).

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Stop {
    pub escape_time: f64,
    pub rgb: [f64; 3],
    /// Size of the diffraction ripple, relative to the lens's own setting.
    #[serde(default = "one")]
    pub wavelength: f64,
}

fn one() -> f64 {
    1.0
}

/// What escape time decides about an orbit's photons.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Energy {
    pub rgb: [f64; 3],
    pub wavelength: f64,
}

#[derive(Clone, Debug)]
pub struct Emulsion {
    /// log(escape time), then r, g, b and wavelength
    stops: Vec<(f64, [f64; 4])>,
}

impl Emulsion {
    pub fn new(stops: &[Stop]) -> Result<Self, String> {
        if stops.is_empty() {
            return Err("the emulsion needs at least one stop".into());
        }
        let mut out: Vec<(f64, [f64; 4])> = Vec::new();
        for s in stops {
            if !(s.escape_time >= 1.0 && s.escape_time.is_finite()) {
                return Err("emulsion escape times must be at least 1".into());
            }
            if s.rgb.iter().chain([&s.wavelength]).any(|v| !(*v >= 0.0 && v.is_finite())) {
                return Err("emulsion colours and wavelengths cannot be negative".into());
            }
            let x = libm::log(s.escape_time);
            if out.last().is_some_and(|l| l.0 >= x) {
                return Err("emulsion stops must be in increasing order".into());
            }
            out.push((x, [s.rgb[0], s.rgb[1], s.rgb[2], s.wavelength]));
        }
        Ok(Self { stops: out })
    }

    /// Values before the first stop and after the last stay constant.
    pub fn energy(&self, escape_time: u64) -> Energy {
        let [r, g, b, wavelength] = self.ramp(escape_time);
        Energy { rgb: [r, g, b], wavelength }
    }

    fn ramp(&self, escape_time: u64) -> [f64; 4] {
        let x = libm::log(escape_time as f64);
        let i = self.stops.partition_point(|s| s.0 <= x);
        if i == 0 {
            return self.stops[0].1;
        }
        if i == self.stops.len() {
            return self.stops[i - 1].1;
        }
        let ((x0, a), (x1, b)) = (self.stops[i - 1], self.stops[i]);
        let t = (x - x0) / (x1 - x0);
        std::array::from_fn(|ch| a[ch] + (b[ch] - a[ch]) * t)
    }
}
