//! Cameras. The 4D camera turns a point into 3D plus a depth, and the 3D camera
//! turns that into 2D plus a depth. The last coordinate is the viewing axis.

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Projection {
    /// Drop the last coordinate.
    #[default]
    Orthographic,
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
}

impl Default for CameraDef {
    fn default() -> Self {
        Self { position: vec![], turns: vec![], projection: Projection::Orthographic }
    }
}

#[derive(Clone, Debug)]
pub struct Camera<const N: usize> {
    pub position: [f64; N],
    pub rotation: [[f64; N]; N],
    pub projection: Projection,
}

impl<const N: usize> Camera<N> {
    /// `axes` names the coordinates, "rijk" in 4D and "xyz" in 3D.
    pub fn new(def: &CameraDef, axes: &str) -> Result<Self, String> {
        assert_eq!(axes.len(), N);
        if def.position.len() > N {
            return Err(format!("camera position has more than {N} coordinates"));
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
        Ok(Self { position, rotation, projection: def.projection })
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
}

impl Camera<4> {
    #[inline(always)]
    pub fn project(&self, p: [f64; 4]) -> ([f64; 3], f64) {
        let v = self.view(p);
        match self.projection {
            Projection::Orthographic => ([v[0], v[1], v[2]], v[3]),
        }
    }
}

impl Camera<3> {
    #[inline(always)]
    pub fn project(&self, p: [f64; 3]) -> ([f64; 2], f64) {
        let v = self.view(p);
        match self.projection {
            Projection::Orthographic => ([v[0], v[1]], v[2]),
        }
    }
}
