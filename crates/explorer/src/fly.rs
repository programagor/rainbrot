//! Moves a camera around, and turns the result back into a project's settings.

use rainbrot_core::camera::{Camera, CameraDef, Turn};

type Matrix<const N: usize> = [[f64; N]; N];

/// A turn by `t` radians of the camera's own axes `a` and `b`.
fn turn<const N: usize>(m: &mut Matrix<N>, a: usize, b: usize, t: f64) {
    let (s, c) = t.sin_cos();
    let (ra, rb) = (m[a], m[b]);
    for i in 0..N {
        m[a][i] = c * ra[i] - s * rb[i];
        m[b][i] = s * ra[i] + c * rb[i];
    }
}

/// One turn per plane that gives the same rotation. There are three planes in 3D
/// and six in 4D.
fn turns_from<const N: usize>(mut m: Matrix<N>, axes: &str) -> Vec<Turn> {
    let name = |i: usize| axes.as_bytes()[i] as char;
    let mut undo = Vec::new();
    for a in 0..N {
        for b in a + 1..N {
            let t = (-m[b][a]).atan2(m[a][a]);
            turn(&mut m, a, b, t);
            undo.push(Turn { plane: format!("{}{}", name(a), name(b)), degrees: -t.to_degrees() });
        }
    }
    undo.reverse();
    undo.retain(|t| t.degrees != 0.0);
    undo
}

/// Scene coordinates of a direction given in the camera's axes.
fn outwards<const N: usize>(m: &Matrix<N>, v: [f64; N]) -> [f64; N] {
    std::array::from_fn(|i| (0..N).map(|r| m[r][i] * v[r]).sum())
}

/// How far ahead the middle of attention is: the focus, or else the origin.
pub fn pivot<const N: usize>(def: &CameraDef, axes: &str) -> f64 {
    let Ok(cam) = Camera::<N>::new(def, axes) else { return 0.0 };
    match &def.lens {
        Some(l) => l.distance,
        None => -(0..N).map(|i| cam.rotation[N - 1][i] * cam.position[i]).sum::<f64>(),
    }
}

/// Turns the camera by radians in planes of its own axes. It swings around the
/// point `pivot` ahead of it; with a pivot of 0 it turns on the spot.
pub fn rotate<const N: usize>(
    def: &mut CameraDef,
    axes: &str,
    turns: &[(usize, usize, f64)],
    pivot: f64,
) {
    let Ok(cam) = Camera::<N>::new(def, axes) else { return };
    let mut m = cam.rotation;
    let ahead = |m: &Matrix<N>| {
        let mut v = [0.0; N];
        v[N - 1] = pivot;
        outwards(m, v)
    };
    let before = ahead(&m);
    for &(a, b, t) in turns {
        turn(&mut m, a, b, t);
    }
    let after = ahead(&m);
    def.position = (0..N).map(|i| cam.position[i] + before[i] - after[i]).collect();
    def.turns = turns_from(m, axes);
}

/// Moves the camera along its own axes.
pub fn shift<const N: usize>(def: &mut CameraDef, axes: &str, by: [f64; N]) {
    let Ok(cam) = Camera::<N>::new(def, axes) else { return };
    let step = outwards(&cam.rotation, by);
    def.position = (0..N).map(|i| cam.position[i] + step[i]).collect();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn def(turns: &[(&str, f64)], position: &[f64]) -> CameraDef {
        CameraDef {
            position: position.to_vec(),
            turns: turns.iter().map(|(p, d)| Turn { plane: p.to_string(), degrees: *d }).collect(),
            ..Default::default()
        }
    }

    fn close<const N: usize>(a: &Matrix<N>, b: &Matrix<N>) {
        for (x, y) in a.iter().flatten().zip(b.iter().flatten()) {
            assert!((x - y).abs() < 1e-12, "{a:?} {b:?}");
        }
    }

    #[test]
    fn any_rotation_becomes_one_turn_per_plane() {
        let d = def(&[("rk", 35.0), ("ij", 125.0), ("jr", -70.0), ("ki", 200.0), ("rk", 10.0)], &[]);
        let m = Camera::<4>::new(&d, "rijk").unwrap().rotation;
        let turns = turns_from(m, "rijk");
        assert!(turns.len() <= 6);
        close(&m, &Camera::<4>::new(&CameraDef { turns, ..d }, "rijk").unwrap().rotation);
        assert!(turns_from(Camera::<3>::new(&def(&[], &[]), "xyz").unwrap().rotation, "xyz").is_empty());
    }

    #[test]
    fn swinging_keeps_the_pivot_in_the_middle() {
        let mut d = def(&[("rk", 35.0), ("ij", 25.0)], &[-1.0, 0.5, 0.0, -3.0]);
        let see = |d: &CameraDef, p| Camera::<4>::new(d, "rijk").unwrap().see(p).unwrap();
        let cam = Camera::<4>::new(&d, "rijk").unwrap();
        let p = outwards(&cam.rotation, [0.0, 0.0, 0.0, 2.0]);
        let p = std::array::from_fn(|i| p[i] + cam.position[i]);
        rotate::<4>(&mut d, "rijk", &[(0, 3, 0.7), (1, 3, -0.4), (2, 3, 0.2)], 2.0);
        assert!(see(&d, p)[..3].iter().all(|x| x.abs() < 1e-12));
        // The near side of the scene follows a turn towards positive r
        let mut e = def(&[], &[0.0, 0.0, 0.0, -2.0]);
        rotate::<4>(&mut e, "rijk", &[(0, 3, 0.1)], 2.0);
        assert!(see(&e, [0.0, 0.0, 0.0, -0.5])[0] > 0.0);
    }

    #[test]
    fn shifting_follows_the_cameras_axes() {
        let mut d = def(&[("xz", 90.0)], &[]);
        let before = Camera::<3>::new(&d, "xyz").unwrap().see([0.3, 0.2, 0.1]).unwrap();
        shift::<3>(&mut d, "xyz", [0.5, 0.0, 0.0]);
        let after = Camera::<3>::new(&d, "xyz").unwrap().see([0.3, 0.2, 0.1]).unwrap();
        assert!((before[0] - after[0] - 0.5).abs() < 1e-12 && (before[1] - after[1]).abs() < 1e-12);
    }
}
