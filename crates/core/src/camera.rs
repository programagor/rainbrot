//! Cameras. The 4D camera turns a point into a place in a 3D sensor, and the 3D
//! camera turns that into a place on a 2D sensor. Each also works out how
//! blurred the point is. The last coordinate is the viewing axis.

use serde::{Deserialize, Serialize};

/// How the angle from the viewing axis becomes a distance on the sensor.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Projection {
    /// Drop the last coordinate. Every point is seen from the same direction.
    #[default]
    Orthographic,
    /// tan(angle). Points beside or behind the camera are not seen.
    Perspective,
    /// angle
    Equidistant,
    /// 2 tan(angle / 2)
    Stereographic,
    /// 2 sin(angle / 2), the view in a distant reflecting sphere
    MirrorBall,
    /// Equal solid angles cover equal volumes (4D camera) or areas (3D camera).
    /// In 3D this is the same as the mirror ball.
    #[serde(alias = "equal-area")]
    EqualVolume,
}

/// What stays sharp.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Focus {
    /// Everything at one distance from the camera: a sphere around it.
    Shell,
    /// Everything at one depth along the viewing axis.
    Flat,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LensDef {
    pub focus: Focus,
    /// Distance from the camera that is in focus.
    pub distance: f64,
    /// Radius of the opening. For an orthographic camera, the blur radius gained
    /// per unit of distance from the focus.
    pub aperture: f64,
    /// Size of the diffraction ripple on the sensor, multiplied by the
    /// emulsion's wavelength. Zero turns it off.
    #[serde(default)]
    pub ripple: f64,
}

/// A turn by `degrees` in the plane of two axes, taking the first towards the second.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Turn {
    pub plane: String,
    pub degrees: f64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CameraDef {
    /// Missing coordinates are zero.
    pub position: Vec<f64>,
    /// Applied to the scene in order.
    pub turns: Vec<Turn>,
    pub projection: Projection,
    /// Scales the image. Not used by an orthographic camera.
    pub focal_length: f64,
    /// Without a lens, everything is sharp.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lens: Option<LensDef>,
}

impl Default for CameraDef {
    fn default() -> Self {
        Self { position: vec![], turns: vec![], projection: Projection::Orthographic, focal_length: 1.0, lens: None }
    }
}

#[derive(Clone, Debug)]
pub struct Camera<const N: usize> {
    pub position: [f64; N],
    pub rotation: [[f64; N]; N],
    pub projection: Projection,
    pub focal_length: f64,
    pub lens: Option<LensDef>,
}

impl<const N: usize> Camera<N> {
    /// `axes` names the coordinates, "rijk" in 4D and "xyz" in 3D.
    pub fn new(def: &CameraDef, axes: &str) -> Result<Self, String> {
        assert_eq!(axes.len(), N);
        if def.position.len() > N {
            return Err(format!("camera position has more than {N} coordinates"));
        }
        if !(def.focal_length > 0.0 && def.focal_length.is_finite()) {
            return Err("focal_length must be above 0".into());
        }
        if let Some(l) = &def.lens {
            let sizes_ok = [l.aperture, l.ripple].iter().all(|v| *v >= 0.0 && v.is_finite());
            if !sizes_ok || !l.distance.is_finite() {
                return Err("lens aperture and ripple cannot be negative".into());
            }
            if l.distance <= 0.0 && def.projection != Projection::Orthographic {
                return Err("the focus distance must be above 0".into());
            }
        }
        let mut position = [0.0; N];
        position[..def.position.len()].copy_from_slice(&def.position);
        let mut rotation = [[0.0; N]; N];
        for (i, row) in rotation.iter_mut().enumerate() {
            row[i] = 1.0;
        }
        for turn in &def.turns {
            let ids: Vec<usize> = turn.plane.chars().filter_map(|ch| axes.find(ch)).collect();
            let (a, b) = match ids[..] {
                [a, b] if a != b && turn.plane.chars().count() == 2 => (a, b),
                _ => return Err(format!("plane {:?} must name two of {axes:?}", turn.plane)),
            };
            let t = turn.degrees.to_radians();
            let (s, c) = (libm::sin(t), libm::cos(t));
            let (ra, rb) = (rotation[a], rotation[b]);
            for i in 0..N {
                rotation[a][i] = c * ra[i] - s * rb[i];
                rotation[b][i] = s * ra[i] + c * rb[i];
            }
        }
        Ok(Self {
            position,
            rotation,
            projection: def.projection,
            focal_length: def.focal_length,
            lens: def.lens.clone(),
        })
    }

    /// The point in the camera's own axes.
    #[inline(always)]
    pub fn view(&self, p: [f64; N]) -> [f64; N] {
        std::array::from_fn(|r| {
            let mut sum = 0.0;
            for i in 0..N {
                sum += self.rotation[r][i] * (p[i] - self.position[i]);
            }
            sum
        })
    }

    /// The sharp image of a point, or None if the camera cannot see it. The last
    /// element is not a coordinate: it is the blur radius on the sensor.
    #[inline(always)]
    pub fn see(&self, p: [f64; N]) -> Option<[f64; N]> {
        let mut out = self.view(p);
        let depth = out[N - 1];
        if self.projection == Projection::Orthographic {
            let blur = self.lens.as_ref().map_or(0.0, |l| {
                let d = match l.focus {
                    Focus::Shell => length(&out),
                    Focus::Flat => depth,
                };
                l.aperture * (d - l.distance).abs()
            });
            out[N - 1] = blur;
            return Some(out);
        }
        let side = length(&out[..N - 1]);
        let far = length(&out);
        if far == 0.0 || (self.projection == Projection::Perspective && depth <= 0.0) {
            return None;
        }
        let scale = if self.projection == Projection::Perspective {
            1.0 / depth
        } else if side == 0.0 {
            // Straight ahead, where the scale does not matter, or straight
            // behind, where no direction on the sensor is right
            if depth < 0.0 {
                return None;
            }
            0.0
        } else {
            sensor_radius::<N>(self.projection, libm::atan2(side, depth)) / side
        };
        let blur = self.lens.as_ref().map_or(0.0, |l| {
            let d = match l.focus {
                Focus::Shell => far,
                Focus::Flat => depth,
            };
            // A ray through the lens at height h lands h * (1/focus - 1/d) from
            // the ray through its centre
            l.aperture * self.focal_length * (1.0 / l.distance - 1.0 / d).abs()
        });
        for x in &mut out[..N - 1] {
            *x *= scale * self.focal_length;
        }
        out[N - 1] = blur;
        Some(out)
    }
}

#[inline(always)]
fn length(v: &[f64]) -> f64 {
    v.iter().map(|x| x * x).sum::<f64>().sqrt()
}

/// Distance from the sensor's centre for a focal length of 1, in N dimensions.
pub fn sensor_radius<const N: usize>(projection: Projection, angle: f64) -> f64 {
    match projection {
        Projection::Orthographic => libm::sin(angle),
        Projection::Perspective => libm::tan(angle),
        Projection::Equidistant => angle,
        Projection::Stereographic => 2.0 * libm::tan(0.5 * angle),
        Projection::EqualVolume if N == 4 => {
            // The cap of a unit 3-sphere has volume 2 pi (a - sin a cos a), and a
            // ball of radius r has 4/3 pi r^3
            let a2 = angle * angle;
            let cap = if angle < 0.05 {
                a2 * angle * (2.0 / 3.0 - a2 * (2.0 / 15.0 - a2 * (4.0 / 315.0)))
            } else {
                angle - libm::sin(angle) * libm::cos(angle)
            };
            libm::cbrt(1.5 * cap)
        }
        Projection::MirrorBall | Projection::EqualVolume => 2.0 * libm::sin(0.5 * angle),
    }
}
