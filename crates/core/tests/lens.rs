//! Projections, blur and ripple, on scenes whose answers are known.

use rainbrot_core::camera::{sensor_radius, Camera, CameraDef, Focus, LensDef, Projection};
use rainbrot_core::canvas::Range;
use rainbrot_core::lens::{scatter2, scatter3, Pattern};
use rainbrot_core::project::Project;
use rainbrot_core::render::Renderer;
use rainbrot_core::rng::{open01, philox4x32};
use std::f64::consts::PI;

fn lens(focus: Focus, distance: f64, aperture: f64) -> Option<LensDef> {
    Some(LensDef { focus, distance, aperture, ripple: 0.0 })
}

fn camera<const N: usize>(projection: Projection, lens: Option<LensDef>) -> Camera<N> {
    let def = CameraDef { projection, lens, ..Default::default() };
    Camera::new(&def, &"rijk"[..N].replace("rij", if N == 3 { "xyz" } else { "rij" })).unwrap()
}

fn uniforms(n: u32, stream: u32) -> [f64; 4] {
    let a = philox4x32([n, stream, 0, 0], [3, 4]);
    let b = philox4x32([n, stream, 1, 0], [3, 4]);
    std::array::from_fn(|i| open01(a[i] as u64 | (b[i] as u64) << 32))
}

// ---------- projections ----------

#[test]
fn projections_match_their_formulas() {
    use Projection::*;
    // 60 degrees off axis, at distance 2, towards the first coordinate
    let p = [3f64.sqrt(), 0.0, 0.0, 1.0];
    let t = PI / 3.0;
    let cap = (1.5 * (t - t.sin() * t.cos())).cbrt();
    for (projection, want) in [
        (Orthographic, 3f64.sqrt()),
        (Perspective, 3f64.sqrt()),
        (Equidistant, t),
        (Stereographic, 2.0 * (t / 2.0).tan()),
        (MirrorBall, 1.0),
        (EqualVolume, cap),
    ] {
        let got = camera::<4>(projection, None).see(p).unwrap();
        assert!((got[0] - want).abs() < 1e-12, "{projection:?}: {got:?}, not {want}");
        assert_eq!(got[1..], [0.0, 0.0, 0.0]);
    }
}

#[test]
fn perspective_hides_what_is_behind_and_fisheyes_do_not() {
    let behind = [1.0, 0.0, 0.0, -1.0];
    assert!(camera::<4>(Projection::Perspective, None).see(behind).is_none());
    let seen = camera::<4>(Projection::Equidistant, None).see(behind).unwrap();
    assert!((seen[0] - 0.75 * PI).abs() < 1e-12);
}

#[test]
fn every_projection_agrees_near_the_axis() {
    use Projection::*;
    for p in [Orthographic, Perspective, Equidistant, Stereographic, MirrorBall, EqualVolume] {
        for angle in [1e-6, 1e-3, 0.0499, 0.0501] {
            let r4 = sensor_radius::<4>(p, angle);
            assert!((r4 / angle - 1.0).abs() < angle * angle + 1e-9, "{p:?} at {angle}: {r4}");
        }
    }
}

/// Directions spread evenly over the sphere must fill the sensor evenly.
#[test]
fn equal_volume_is_equal_and_the_4d_mirror_ball_is_not() {
    fn unevenness<const N: usize>(projection: Projection) -> f64 {
        let cam = camera::<N>(projection, None);
        let edge = sensor_radius::<N>(projection, PI);
        let (mut bins, n) = ([0f64; 10], 200_000);
        for i in 0..n {
            // Normals from Box-Muller give even directions
            let u = uniforms(i, N as u32);
            let normal = |a: f64, b: f64| {
                let r = (-2.0 * a.ln()).sqrt();
                [r * (2.0 * PI * b).cos(), r * (2.0 * PI * b).sin()]
            };
            let all = [normal(u[0], u[1]), normal(u[2], u[3])].concat();
            let s = cam.see(std::array::from_fn(|k| all[k])).unwrap();
            let r = s[..N - 1].iter().map(|x| x * x).sum::<f64>().sqrt();
            bins[((r / edge).powi(N as i32 - 1) * 10.0).min(9.0) as usize] += 1.0;
        }
        let want = n as f64 / 10.0;
        bins.iter().map(|b| (b - want).powi(2) / want).sum()
    }
    assert!(unevenness::<4>(Projection::EqualVolume) < 33.7);
    assert!(unevenness::<3>(Projection::EqualVolume) < 33.7);
    assert!(unevenness::<3>(Projection::MirrorBall) < 33.7);
    assert!(unevenness::<4>(Projection::MirrorBall) > 1000.0);
}

// ---------- blur ----------

/// Traces rays from a point through the edge of the lens instead of using the
/// blur formula.
#[test]
fn blur_radius_matches_traced_rays() {
    let (focus, aperture) = (3.0, 0.2);
    let cam = camera::<3>(Projection::Perspective, lens(Focus::Flat, focus, aperture));
    for depth in [0.5, 1.0, 2.9, 3.0, 7.0, 1000.0] {
        let p = [0.4, -0.3, depth];
        let [x, _, blur] = cam.see(p).unwrap();
        // The ray from the lens edge (aperture, 0, 0) through p crosses the focus
        // plane at some height, and is drawn where the lens centre sees that height
        let t = focus / depth;
        let height = aperture + (p[0] - aperture) * t;
        let traced = (height / focus - x).abs();
        assert!((traced - blur).abs() < 1e-12, "depth {depth}: {traced} and {blur}");
    }
}

#[test]
fn shell_and_flat_focus_keep_the_right_points_sharp() {
    let on_shell = [1.2, 0.0, 0.0, 1.6]; // distance 2, depth 1.6
    let on_plane = [1.2, 0.0, 0.0, 2.0]; // depth 2, further than 2 away
    for projection in [Projection::Orthographic, Projection::Perspective, Projection::Equidistant] {
        let blur = |focus, p| camera::<4>(projection, lens(focus, 2.0, 0.1)).see(p).unwrap()[3];
        assert!(blur(Focus::Shell, on_shell) < 1e-15);
        assert!(blur(Focus::Shell, on_plane) > 0.005);
        assert!(blur(Focus::Flat, on_plane) < 1e-15);
        assert!(blur(Focus::Flat, on_shell) > 0.005);
    }
}

// ---------- ripple ----------

#[test]
fn in_focus_patterns_are_the_airy_patterns() {
    // Disk: shares of light within the first three dark rings, from the exact
    // 1 - J0^2 - J1^2 with J1 = 0 there. The table spreads the 0.3% beyond its end.
    let disk = Pattern::get(2);
    for (ring, share) in [(3.8317, 0.8378), (7.0156, 0.9099), (10.1735, 0.9376)] {
        assert!((disk.share_within(0.0, ring) - share).abs() < 0.005, "ring {ring}");
    }
    // No light arrives at a dark ring, so the share is flat there
    for (table, dark) in [(disk, 3.8317), (Pattern::get(3), 4.4934)] {
        let slope = |v: f64| table.share_within(0.0, v + 0.1) - table.share_within(0.0, v - 0.1);
        assert!(slope(dark) < 0.02 * slope(dark / 2.0));
        assert!(slope(dark) < 0.2 * slope(dark + 1.3));
    }
}

#[test]
fn strong_blur_approaches_the_plain_ball_or_disk() {
    for d in [2, 3] {
        let table = Pattern::get(d);
        for part in [0.3f64, 0.5, 0.8] {
            let got = table.share_within(128.0, 128.0 * part);
            assert!((got - part.powi(d as i32)).abs() < 0.03, "{d}D within {part}: {got}");
        }
        assert!(table.share_within(128.0, 128.0) > 0.92);
    }
}

#[test]
fn blurred_patterns_have_rings_inside() {
    for d in [2, 3] {
        let table = Pattern::get(d);
        // Brightness by distance, for a blur of 40 ripples
        let light: Vec<f64> = (40..320)
            .map(|n| {
                let v = n as f64 * 0.1;
                let shell = (v + 0.1).powi(d as i32) - (v - 0.1).powi(d as i32);
                (table.share_within(40.0, v + 0.1) - table.share_within(40.0, v - 0.1)) / shell
            })
            .collect();
        let peaks = light.windows(3).filter(|w| w[1] > w[0] && w[1] > w[2]).count();
        assert!(peaks >= 4, "{d}D has {peaks} rings");
    }
}

#[test]
fn photons_follow_the_table_and_point_every_way() {
    let n = 200_000u32;
    for (blur, ripple) in [(1.0, 0.0), (0.0, 0.1), (1.0, 0.1), (1.0, 0.0737), (1.0, 0.001)] {
        for d in [2usize, 3] {
            let table = Pattern::get(d);
            let u = if ripple > 0.0 { blur / ripple } else { f64::MAX };
            let (mut near, mut centre, mut spread) = (0.0, [0.0; 3], [0.0; 3]);
            let limit = 0.6 * f64::max(blur, 4.0 * ripple);
            for i in 0..n {
                let bits = philox4x32([i, d as u32, 0, 0], [9, 9]);
                let p = if d == 3 {
                    scatter3(table, blur, ripple, bits)
                } else {
                    let [x, y] = scatter2(table, blur, ripple, bits);
                    [x, y, 0.0]
                };
                let r = p.iter().map(|x| x * x).sum::<f64>().sqrt();
                assert!(r <= Pattern::reach(blur, ripple) * (1.0 + 1e-12));
                near += (r < limit) as u32 as f64 / n as f64;
                for a in 0..d {
                    centre[a] += p[a] / r / n as f64;
                    spread[a] += (p[a] / r).powi(2) / n as f64;
                }
            }
            let want = if u > 128.0 {
                if ripple > 0.0 { table.share_within(128.0, 128.0 * limit) } else { limit.powi(d as i32) }
            } else {
                // Blend the two nearest rows, as the sampler does
                let (row, f) = ((u * 2.0).floor() / 2.0, (u * 2.0).fract());
                let at = |u| table.share_within(u, limit / ripple);
                at(row) * (1.0 - f) + at(f64::min(row + 0.5, 128.0)) * f
            };
            assert!((near - want).abs() < 0.008, "{d}D {blur} {ripple}: {near}, not {want}");
            for a in 0..d {
                assert!(centre[a].abs() < 0.01);
                assert!((spread[a] - 1.0 / d as f64).abs() < 0.01);
            }
        }
    }
}

// ---------- whole pipeline ----------

fn project(lens4: &str, lens3: &str, span: f64) -> Project {
    Project::from_toml(&format!(
        r#"
        [fractal]
        max_iterations = 2000
        [[beam]]
        seed = "b"
        samples = 1
        shape = "uniform"
        min = [-2.5, -2.0, -2.0, -2.0]
        max = [1.5, 2.0, 2.0, 2.0]
        [photons]
        seed = "p"
        secondary_gain = 40
        tertiary_gain = 5
        [[emulsion]]
        escape_time = 10
        rgb = [1.0, 0.5, 0.2]
        wavelength = 1.0
        [[emulsion]]
        escape_time = 1000
        rgb = [1.0, 0.5, 0.2]
        wavelength = 3.0
        [[view]]
        name = "v"
        width = 101
        height = 101
        span = {span}
        camera4 = {{ position = [0, 0, 0, -3], projection = "perspective" {lens4} }}
        camera3 = {{ position = [0, 0, -4], projection = "perspective" {lens3} }}
        "#
    ))
    .unwrap()
}

/// Root mean square distance of a scene's photons from the canvas centre.
fn spread(p: &Project, points: &[([f64; 4], u64)]) -> (f64, u64) {
    let r = Renderer::new(p.clone()).unwrap();
    let landed = r.expose_scene(points);
    let scale = p.views[0].span / 101.0;
    let (mut sum, mut n) = (0.0, 0.0);
    for (i, c) in r.exposures()[0].counts.iter().enumerate() {
        let (x, y) = ((i / 3 % 101) as f64 - 50.0, (i / 303) as f64 - 50.0);
        sum += *c as f64 * (x * x + y * y);
        n += *c as f64;
    }
    assert_eq!(n as u64, landed);
    ((sum / n).sqrt() * scale, landed)
}

#[test]
fn a_blurred_point_has_the_size_the_formula_gives() {
    let scene = vec![([0.0; 4], 10); 2000];
    // 2000 points x 40 secondaries x 5 x 1.7
    let all = 680_000.0;
    let (r, n) = spread(&project("", "", 1.0), &scene);
    assert!(r == 0.0 && (n as f64 / all - 1.0).abs() < 0.01, "sharp: {r}, {n}");

    // 3D blur only. Blur radius 0.8 * (1/2 - 1/4) = 0.2, and a disk's RMS radius
    // is R / sqrt(2)
    let lens3 = r#", lens = { focus = "flat", distance = 2, aperture = 0.8 }"#;
    let (r, n) = spread(&project("", lens3, 1.0), &scene);
    assert!((r - 0.2 / 2f64.sqrt()).abs() < 0.002, "3D blur: {r}");
    assert!((n as f64 / all - 1.0).abs() < 0.01);

    // 4D blur only. A ball of radius 1.2 * (1/2 - 1/3) = 0.2 in the 3D sensor,
    // seen from 4 away: two of its three axes, R sqrt(2/5) / 4
    let lens4 = r#", lens = { focus = "shell", distance = 2, aperture = 1.2 }"#;
    let (r, n) = spread(&project(lens4, "", 0.2), &scene);
    assert!((r - 0.2 * 0.4f64.sqrt() / 4.0).abs() < 0.0005, "4D blur: {r}");
    assert!((n as f64 / all - 1.0).abs() < 0.01);
}

#[test]
fn ripple_grows_with_escape_time() {
    let lens3 = r#", lens = { focus = "flat", distance = 4, aperture = 0.8, ripple = 0.002 }"#;
    let p = project("", lens3, 1.0);
    let half_light = |escape| {
        let r = Renderer::new(p.clone()).unwrap();
        r.expose_scene(&vec![([0.0; 4], escape); 2000]);
        let counts = &r.exposures()[0].counts;
        let mut rings: Vec<(f64, u64)> = counts
            .chunks(3)
            .enumerate()
            .map(|(i, c)| {
                let (x, y) = ((i % 101) as f64 - 50.0, (i / 101) as f64 - 50.0);
                (x.hypot(y), c.iter().sum())
            })
            .collect();
        rings.sort_by(|a, b| a.0.total_cmp(&b.0));
        let total: u64 = rings.iter().map(|r| r.1).sum();
        let mut sum = 0;
        rings.iter().find(|r| { sum += r.1; sum * 10 >= total * 9 }).unwrap().0
    };
    let (short, middle, long) = (half_light(10), half_light(100), half_light(1000));
    assert!(short < middle && middle < long, "{short} {middle} {long}");
    assert!((long / short - 3.0).abs() < 0.8, "{short} {long}");
}

#[test]
fn a_closed_lens_changes_nothing() {
    let shut = r#", lens = { focus = "flat", distance = 2, aperture = 0 }"#;
    let render = |p: Project| {
        let mut r = Renderer::new(p).unwrap();
        r.expose(Range { beam: 0, start: 0, count: 20_000 }).unwrap();
        r.exposures().remove(0).counts
    };
    let sharp = render(project("", "", 2.0));
    assert!(sharp.iter().sum::<u64>() > 10_000);
    assert_eq!(sharp, render(project(shut, shut, 2.0)));
}

#[test]
fn batches_still_match_with_both_lenses_open() {
    let open = r#", lens = { focus = "shell", distance = 2.5, aperture = 0.3, ripple = 0.004 }"#;
    let p = project(open, open, 2.0);
    let render = |ranges: &[(u64, u64)]| {
        let mut sum: Option<rainbrot_core::canvas::Exposure> = None;
        for &(start, count) in ranges {
            let mut r = Renderer::new(p.clone()).unwrap();
            r.expose(Range { beam: 0, start, count }).unwrap();
            let e = r.exposures().remove(0);
            match &mut sum {
                None => sum = Some(e),
                Some(s) => s.merge(&e).unwrap(),
            }
        }
        sum.unwrap()
    };
    let whole = render(&[(0, 10_000)]);
    assert!(whole.counts.iter().sum::<u64>() > 10_000);
    assert_eq!(whole, render(&[(7_001, 2_999), (0, 1), (1, 7_000)]));
}
