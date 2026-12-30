//! The project file: everything needed to reproduce a render.

use crate::beam::BeamShape;
use crate::camera::{Camera, CameraDef};
use crate::emulsion::{Emulsion, Stop};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Project {
    pub fractal: Fractal,
    #[serde(rename = "beam")]
    pub beams: Vec<BeamDef>,
    pub photons: Photons,
    #[serde(rename = "emulsion")]
    pub emulsion: Vec<Stop>,
    #[serde(rename = "view")]
    pub views: Vec<View>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub enum Precision {
    #[serde(rename = "f32")]
    F32,
    #[default]
    #[serde(rename = "f64")]
    F64,
    #[serde(rename = "fixed128")]
    Fixed128,
    #[serde(rename = "fixed256")]
    Fixed256,
    #[serde(rename = "fixed512")]
    Fixed512,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Fractal {
    pub max_iterations: u64,
    #[serde(default = "default_bailout")]
    pub bailout: f64,
    #[serde(default)]
    pub precision: Precision,
}

fn default_bailout() -> f64 {
    4.0
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BeamDef {
    pub seed: String,
    pub samples: u64,
    #[serde(flatten)]
    pub shape: BeamShape,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Photons {
    pub seed: String,
    /// Secondary photons per Z point. May be below 1.
    pub secondary_gain: f64,
    /// Tertiary photons per secondary photon, multiplied by the emulsion's r, g, b.
    pub tertiary_gain: f64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct View {
    pub name: String,
    pub width: u32,
    pub height: u32,
    /// Height of the visible area, in the units of the fractal.
    pub span: f64,
    #[serde(default)]
    pub camera4: CameraDef,
    #[serde(default)]
    pub camera3: CameraDef,
}

impl Project {
    pub fn from_toml(text: &str) -> Result<Self, String> {
        let p: Project = toml::from_str(text).map_err(|e| e.to_string())?;
        p.check()?;
        Ok(p)
    }

    pub fn check(&self) -> Result<(), String> {
        let f = &self.fractal;
        if !(f.bailout >= 2.0 && f.bailout.is_finite()) {
            return Err("bailout must be at least 2, or orbits could return after leaving".into());
        }
        let fixed = !matches!(f.precision, Precision::F32 | Precision::F64);
        if fixed && f.bailout > 100.0 {
            return Err("fixed-point kernels need a bailout of at most 100".into());
        }
        if f.max_iterations == 0 || f.max_iterations >= 1 << 56 {
            return Err("max_iterations is out of range".into());
        }
        if self.beams.is_empty() || self.views.is_empty() {
            return Err("a project needs at least one beam and one view".into());
        }
        let ph = &self.photons;
        for g in [ph.secondary_gain, ph.tertiary_gain] {
            if !(0.0..=4e9).contains(&g) {
                return Err("photon gains must be between 0 and 4 billion".into());
            }
        }
        for v in &self.views {
            if v.width == 0 || v.height == 0 || !(v.span > 0.0 && v.span.is_finite()) {
                return Err(format!("view {:?} has no area", v.name));
            }
            Camera::<4>::new(&v.camera4, "rijk")?;
            Camera::<3>::new(&v.camera3, "xyz")?;
        }
        let brightest = self.emulsion.iter().flat_map(|s| s.rgb).fold(0.0, f64::max);
        if brightest * ph.tertiary_gain > 4e9 {
            return Err("tertiary gain times the brightest colour must stay below 4 billion".into());
        }
        Emulsion::new(&self.emulsion)?;
        Ok(())
    }

    /// Hash of everything that affects the counts. Sample totals are left out,
    /// so a render can be extended later and still merge with the earlier part.
    pub fn id(&self) -> String {
        let mut p = self.clone();
        for b in &mut p.beams {
            b.samples = 0;
        }
        let text = serde_json::to_string(&p).expect("a project always serialises");
        blake3::hash(text.as_bytes()).to_hex()[..32].to_string()
    }
}
