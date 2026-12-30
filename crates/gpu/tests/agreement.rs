//! The GPU renderer against the CPU core. Without a Vulkan device these tests
//! pass without checking anything, unless RAINBROT_REQUIRE_GPU is set.

use rainbrot_core::canvas::{Exposure, Range};
use rainbrot_core::project::Project;
use rainbrot_core::render::{Renderer, Stats};
use rainbrot_gpu::GpuRenderer;

fn project(precision: &str, cap: u64, camera4: &str, camera3: &str) -> Project {
    Project::from_toml(&format!(
        r#"
        [fractal]
        max_iterations = {cap}
        precision = "{precision}"
        [[beam]]
        seed = "agreement"
        samples = 1
        shape = "uniform"
        min = [-2.5, -2.0, -2.0, -2.0]
        max = [1.5, 2.0, 2.0, 2.0]
        [photons]
        seed = "p"
        secondary_gain = 1.7
        tertiary_gain = 1.3
        [[emulsion]]
        escape_time = 3
        rgb = [0.2, 0.5, 2.0]
        wavelength = 0.5
        [[emulsion]]
        escape_time = 1000
        rgb = [1.5, 0.7, 0.1]
        wavelength = 2.0
        [[view]]
        name = "a"
        width = 64
        height = 48
        span = 4.0
        camera4 = {{ {camera4} }}
        camera3 = {{ {camera3} }}
        [[view]]
        name = "sharp"
        width = 40
        height = 40
        span = 3.0
        camera4 = {{ turns = [{{ plane = "rk", degrees = 40 }}, {{ plane = "ij", degrees = 10 }}] }}
        "#
    ))
    .unwrap()
}

fn gpu(p: &Project, slots: u32) -> Option<GpuRenderer> {
    match GpuRenderer::new(p.clone(), None, slots) {
        Ok(g) => Some(g),
        Err(e) if std::env::var_os("RAINBROT_REQUIRE_GPU").is_some() => panic!("{e}"),
        Err(e) => {
            eprintln!("not checked: {e}");
            None
        }
    }
}

type Outcome = (Vec<Exposure>, Stats);

/// The same samples on both, the GPU in small slots so that they get refilled.
fn both(p: &Project, count: u64) -> Option<(Outcome, Outcome)> {
    let mut g = gpu(p, 512)?;
    let range = Range { beam: 0, start: 5, count };
    let stats = g.expose(range, |_| ()).unwrap();
    let mut c = Renderer::new(p.clone()).unwrap();
    let cpu_stats = c.expose(range).unwrap();
    Some(((g.exposures().unwrap(), stats), (c.exposures(), cpu_stats)))
}

/// Share of photons in a different cell.
fn moved(a: &Exposure, b: &Exposure) -> f64 {
    assert_eq!(a.header, b.header);
    let off: u64 = a.counts.iter().zip(&b.counts).map(|(x, y)| x.abs_diff(*y)).sum();
    off as f64 / 2.0 / b.counts.iter().sum::<u64>() as f64
}

fn check(name: &str, p: &Project, count: u64, allowed: f64) {
    let Some(((ge, gs), (ce, cs))) = both(p, count) else { return };
    let fates = |s: &Stats| Stats { landed: 0, ..s.clone() };
    assert_eq!(fates(&gs), fates(&cs), "{name}");
    assert_eq!(gs.landed, ge.iter().flat_map(|e| &e.counts).sum::<u64>(), "{name}");
    let lost = gs.landed as f64 / cs.landed as f64 - 1.0;
    assert!(cs.landed > 20_000 && lost.abs() < 1e-3, "{name}: {} and {}", gs.landed, cs.landed);
    for (a, b) in ge.iter().zip(&ce) {
        let m = moved(a, b);
        eprintln!("{name}, view {}: {:.5}% of photons moved", a.header.view, m * 100.0);
        assert!(m < allowed, "{name}, view {}: {m}", a.header.view);
    }
}

#[test]
fn sharp_64_bit_renders_agree() {
    check("sharp", &project("f64", 20_000, "", ""), 100_000, 1e-3);
}

#[test]
fn every_projection_and_lens_agrees() {
    for (n, projection) in
        ["orthographic", "perspective", "equidistant", "stereographic", "mirror-ball", "equal-volume"]
            .iter()
            .enumerate()
    {
        let focus = ["shell", "flat"][n % 2];
        let other = ["flat", "shell"][n % 2];
        let ripple = [0.0, 0.004, 0.0004][n % 3];
        let cam4 = format!(
            r#"position = [-0.4, 0.1, 0, -3], projection = "{projection}", focal_length = 3,
            turns = [{{ plane = "rj", degrees = 15 }}],
            lens = {{ focus = "{focus}", distance = 2.7, aperture = 0.3, ripple = {ripple} }}"#
        )
        .replace('\n', "");
        let cam3 = format!(
            r#"position = [0, 0, -4], projection = "{projection}", focal_length = 4,
            lens = {{ focus = "{other}", distance = 3.5, aperture = 0.2, ripple = {ripple} }}"#
        )
        .replace('\n', "");
        check(projection, &project("f64", 3000, &cam4, &cam3), 40_000, 2e-3);
    }
}

#[test]
fn renders_in_32_bit_agree() {
    check("32-bit", &project("f32", 5000, "", ""), 100_000, 1e-3);
}

/// A slowly escaping orbit with over three million points, all in one pixel:
/// it needs checkpoints and pushes the cell far past 32 bits.
#[test]
fn a_long_orbit_is_drawn_in_full_and_cells_carry() {
    let mut p = project("f64", 10_000_000, "", "");
    let c = [0.25 + 1e-12, 0.0, 0.0, 0.0];
    p.beams[0].shape = rainbrot_core::beam::BeamShape::Uniform { min: c, max: c };
    p.photons.secondary_gain = 1.0;
    p.photons.tertiary_gain = 10_000.0;
    p.views[0].span = 1000.0;
    let Some(((ge, gs), (ce, cs))) = both(&p, 1) else { return };
    assert!(cs.points > 3_000_000 && ce[0].counts.iter().any(|c| *c > 10 << 32));
    assert_eq!(gs.points, cs.points);
    assert_eq!(ge[0], ce[0]);
}

#[test]
fn split_batches_match_one_batch_on_the_gpu() {
    let lens = r#"lens = { focus = "flat", distance = 0, aperture = 0.1, ripple = 0.003 }"#;
    let p = project("f64", 3000, lens, lens);
    let render = |ranges: &[(u64, u64)], slots| {
        let mut g = gpu(&p, slots)?;
        for &(start, count) in ranges {
            g.expose(Range { beam: 0, start, count }, |_| ()).unwrap();
        }
        Some(g.exposures().unwrap())
    };
    let Some(whole) = render(&[(0, 30_000)], 4096) else { return };
    assert_eq!(whole, render(&[(20_001, 9_999), (0, 1), (1, 20_000)], 64).unwrap());
}

/// Orbits that each pass a checkpoint. The GPU takes some, and gives the last ones
/// back half done.
#[test]
fn long_orbits_shared_by_cpu_and_gpu_are_followed_exactly() {
    // They close in on 0.5. The camera is moved so that this is not the edge of a
    // pixel, where 32-bit rounding would decide the cell.
    let mut p = project("f64", 10_000_000, "position = [0.013, 0.017]", "");
    p.beams[0].shape = rainbrot_core::beam::BeamShape::Uniform {
        min: [0.25 + 4e-12, 0.0, 0.0, 0.0],
        max: [0.25 + 8e-12, 0.0, 0.0, 0.0],
    };
    p.photons.secondary_gain = 0.01;
    let threads = std::thread::available_parallelism().map_or(4, |n| n.get()) as u64;
    let range = Range { beam: 0, start: 0, count: threads * 32 + 40 };
    let Some(mut g) = gpu(&p, 64) else { return };
    let stats = g.expose(range, |_| ()).unwrap();
    eprintln!("{} rounds of orbits on the GPU", g.orbit_timing.rounds);
    assert!(g.orbit_timing.rounds > 0);
    let mut c = Renderer::new(p).unwrap();
    let on_cpu = c.expose(range).unwrap();
    assert!(on_cpu.points > (1 << 20) * range.count);
    assert_eq!(Stats { landed: 0, ..stats }, Stats { landed: 0, ..on_cpu });
    for (a, b) in g.exposures().unwrap().iter().zip(&c.exposures()) {
        let m = moved(a, b);
        assert!(m < 1e-3, "{m}");
    }
}

#[test]
fn known_orbits_redraw_the_same_canvas_after_a_camera_change() {
    use rainbrot_core::{beam::Beam, render::find};
    let lens = r#"lens = { focus = "flat", distance = 0, aperture = 0.1, ripple = 0.003 }"#;
    let p = project("f64", 3000, lens, lens);
    let range = Range { beam: 0, start: 0, count: 30_000 };
    let Some(mut fresh) = gpu(&p, 1024) else { return };
    let landed = fresh.expose(range, |_| ()).unwrap().landed;
    let mut other = p.clone();
    other.views[0].camera4.position = vec![1.0, 0.5];
    other.emulsion[0].rgb = [2.0, 0.0, 0.0];
    let mut g = gpu(&other, 1024).unwrap();
    let beams = [Beam::new(&p.beams[0].seed, p.beams[0].shape.clone())];
    let known = find(&p, &beams, range).0;
    g.draw(&known).unwrap();
    assert!(g.restage(p.clone()).unwrap());
    let (a, b) = known.split_at(1000);
    assert_eq!(g.draw(a).unwrap() + g.draw(b).unwrap(), landed);
    for (x, y) in g.exposures().unwrap().iter().zip(fresh.exposures().unwrap()) {
        assert_eq!(x.counts, y.counts);
    }
    other.views[0].width = 10;
    assert!(!g.restage(other).unwrap());
}
