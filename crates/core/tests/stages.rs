//! One or more tests per pipeline stage, then the whole pipeline.

use rainbrot_core::beam::{Beam, BeamShape};
use rainbrot_core::camera::{Camera, CameraDef, Turn};
use rainbrot_core::canvas::{join_ranges, Canvas, Exposure, Range};
use rainbrot_core::emulsion::{Emulsion, Stop};
use rainbrot_core::kernel::{classify, replay, step, Fate, CHECKPOINT_EVERY};
use rainbrot_core::project::Project;
use rainbrot_core::render::{Renderer, Stats};
use rainbrot_core::rng::{chacha20_block, philox4x32, random_round, Draw, PhotonRng};

// ---------- random numbers ----------

#[test]
fn chacha20_matches_rfc_8439_block() {
    // RFC 8439, section 2.3.2. Its 32-bit counter and 96-bit nonce fill the same
    // four words as our 64-bit counter and nonce.
    let key = std::array::from_fn(|i| {
        let b = 4 * i as u32;
        b | (b + 1) << 8 | (b + 2) << 16 | (b + 3) << 24
    });
    let block = chacha20_block(&key, 1 | 0x0900_0000 << 32, 0x4a00_0000);
    assert_eq!(
        block,
        [
            0xe4e7f110, 0x15593bd1, 0x1fdd0f50, 0xc47120a3, 0xc7f4d1c7, 0x0368c033, 0x9aaa2204,
            0x4e6cd4c3, 0x466482d2, 0x09aa9f07, 0x05d7c214, 0xa2028bd9, 0xd19c12b5, 0xb94e16de,
            0xe883d0cb, 0x4e3c50a2,
        ]
    );
}

#[test]
fn philox_matches_random123_vectors() {
    assert_eq!(philox4x32([0; 4], [0; 2]), [0x6627e8d5, 0xe169c58d, 0xbc57ac4c, 0x9b00dbd8]);
    assert_eq!(
        philox4x32([u32::MAX; 4], [u32::MAX; 2]),
        [0x408f276d, 0x41c83b0e, 0xa20bc7c6, 0x6d5451fd]
    );
    assert_eq!(
        philox4x32([0x243f6a88, 0x85a308d3, 0x13198a2e, 0x03707344], [0xa4093822, 0x299f31d0]),
        [0xd16cfe09, 0x94fdcceb, 0x5001e420, 0x24126ea1]
    );
}

#[test]
fn random_rounding_keeps_the_average() {
    let rng = PhotonRng::new(&[7; 8], 0, 0);
    for gain in [0.02, 0.7, 1.6, 2.2, 3.0, 700.25] {
        let n = 400_000u64;
        let sum: u64 =
            (0..n).map(|i| random_round(gain, rng.draw(Draw::TertiaryCount, i, 0, 0)[0])).sum();
        let frac = gain - gain.floor();
        let sigma = (frac * (1.0 - frac) / n as f64).sqrt();
        let mean = sum as f64 / n as f64;
        assert!((mean - gain).abs() <= 5.0 * sigma + 1e-9, "gain {gain}, mean {mean}");
    }
}

// ---------- c sampler ----------

fn moments(beam: &Beam, n: u64) -> ([f64; 4], [[f64; 4]; 4]) {
    let mut mean = [0.0; 4];
    let mut prod = [[0.0; 4]; 4];
    for s in 0..n {
        let c = beam.sample(s);
        for a in 0..4 {
            mean[a] += c[a] / n as f64;
            for b in 0..4 {
                prod[a][b] += c[a] * c[b] / n as f64;
            }
        }
    }
    let cov = std::array::from_fn(|a| std::array::from_fn(|b| prod[a][b] - mean[a] * mean[b]));
    (mean, cov)
}

#[test]
fn gaussian_beam_has_the_asked_mean_and_covariance() {
    let mu = [-0.5, 0.1, 0.0, 2.0];
    let sigma = [1.0, 0.5, 0.25, 0.0];
    let m = [[1.0, 0.5, 0.0, 0.0], [0.0, 1.0, 0.0, 0.0], [0.3, 0.0, 1.0, 0.0], [0.0, 0.0, 0.0, 1.0]];
    let beam = Beam::new("g", BeamShape::Gaussian { mu, sigma, matrix: Some(m) });
    let (mean, cov) = moments(&beam, 400_000);
    for a in 0..4 {
        assert!((mean[a] - mu[a]).abs() < 0.01, "mean {a}: {}", mean[a]);
        for b in 0..4 {
            let want: f64 = (0..4).map(|k| m[a][k] * sigma[k] * sigma[k] * m[b][k]).sum();
            assert!((cov[a][b] - want).abs() < 0.015, "cov {a}{b}: {} not {want}", cov[a][b]);
        }
    }
}

#[test]
fn uniform_beam_fills_its_box_and_slices_stay_flat() {
    let (min, max) = ([-2.0, -1.0, 0.0, 0.3], [2.0, 1.0, 0.5, 0.3]);
    let beam = Beam::new("u", BeamShape::Uniform { min, max });
    let mut bins = [[0u32; 10]; 3];
    let n = 200_000;
    for s in 0..n {
        let c = beam.sample(s);
        assert_eq!(c[3], 0.3);
        for a in 0..3 {
            assert!(c[a] > min[a] && c[a] < max[a]);
            bins[a][((c[a] - min[a]) / (max[a] - min[a]) * 10.0) as usize] += 1;
        }
    }
    let want = n as f64 / 10.0;
    for row in bins {
        let chi2: f64 = row.iter().map(|&b| (b as f64 - want).powi(2) / want).sum();
        assert!(chi2 < 33.7, "chi squared {chi2}"); // 1 in 10,000 for 9 degrees of freedom
    }
}

#[test]
fn different_seeds_give_different_streams() {
    let shape = BeamShape::Uniform { min: [0.0; 4], max: [1.0; 4] };
    assert_ne!(Beam::new("a", shape.clone()).sample(5), Beam::new("b", shape).sample(5));
}

// ---------- fractal kernel ----------

fn wide_beam(seed: &str) -> Beam {
    Beam::new(
        seed,
        BeamShape::Uniform { min: [-2.5, -2.0, -2.0, -2.0], max: [1.5, 2.0, 2.0, 2.0] },
    )
}

#[test]
fn step_matches_a_hand_worked_example() {
    // |Z| = (1, 2, 3, 4): 1 - 4 - 9 - 16 = -28, and 2 * 1 * (2, 3, 4)
    assert_eq!(step([-1.0, 2.0, -3.0, 4.0], [0.5, 1.0, -1.0, 0.0]), [-27.5, 5.0, 5.0, 8.0]);
}

/// If c's i, j, k share a sign, the orbit is a 2D burning ship whose imaginary
/// part is the length of (i, j, k).
#[test]
fn same_sign_c_matches_the_2d_burning_ship() {
    let beam = wide_beam("ship");
    let (mut compared, mut late) = (0, 0);
    for s in 0..100_000 {
        let mut c = beam.sample(s);
        let sign = if s % 2 == 0 { 1.0 } else { -1.0 };
        for v in &mut c[1..] {
            *v = v.abs() * sign * 0.6;
        }
        let ci = sign * (c[1] * c[1] + c[2] * c[2] + c[3] * c[3]).sqrt();
        let (mut x, mut y, mut n) = (c[0], ci, 1);
        while x * x + y * y <= 16.0 && n < 40 {
            (x, y) = (x * x - y * y + c[0], 2.0 * (x * y).abs() + ci);
            n += 1;
        }
        // Rounding separates longer orbits, so compare the short ones
        if n < 25 {
            assert_eq!(classify(c, 16.0, 1000, &mut vec![]), Fate::Escaped(n), "c = {c:?}");
            compared += 1;
            late += (n > 10) as u32;
        }
    }
    assert!(compared > 50_000 && late > 100, "{compared} compared, {late} late");
}

#[test]
fn a_known_cycle_is_recognised() {
    // c = -1 goes -1, 0, -1, 0
    assert_eq!(classify([-1.0, 0.0, 0.0, 0.0], 16.0, 1000, &mut vec![]), Fate::Repeats);
    assert_eq!(classify([-1.0, 0.0, 0.0, 0.0], 16.0, 1, &mut vec![]), Fate::Capped);
}

/// Rejecting repeats must not reject anything that would have escaped.
#[test]
fn orbits_called_repeating_never_escape() {
    let beam = wide_beam("repeats");
    let mut found = 0;
    for s in 0..60_000 {
        let c = beam.sample(s);
        if classify(c, 16.0, 20_000, &mut vec![]) == Fate::Repeats {
            replay(c, c, 1, 60_000, |n, z| {
                assert!(z.iter().map(|v| v * v).sum::<f64>() <= 16.0, "escaped at {n}")
            });
            found += 1;
        }
    }
    assert!(found > 50, "only {found} repeating orbits");
}

// ---------- Z points ----------

#[test]
fn replay_reaches_the_escape_and_not_before() {
    let beam = wide_beam("replay");
    let mut long = 0;
    for s in 0..100_000 {
        let c = beam.sample(s);
        let Fate::Escaped(t) = classify(c, 16.0, 10_000, &mut vec![]) else { continue };
        replay(c, c, 1, t + 1, |n, z| {
            let outside = z.iter().map(|v| v * v).sum::<f64>() > 16.0;
            assert_eq!(outside, n == t);
        });
        long += (t > 100) as u32;
    }
    assert!(long > 20);
}

#[test]
fn checkpoints_lie_on_the_orbit() {
    // The non-escaping orbit c = -1.9 is chaotic, so it runs to the cap
    let c = [-1.9, 0.0, 0.0, 0.0];
    let mut saved = vec![];
    assert_eq!(classify(c, 16.0, 3 * CHECKPOINT_EVERY, &mut saved), Fate::Capped);
    assert_eq!(saved.len(), 3);
    replay(c, c, 1, 2 * CHECKPOINT_EVERY + 2, |n, z| {
        if (n - 1) % CHECKPOINT_EVERY == 0 {
            assert_eq!(z, saved[((n - 1) / CHECKPOINT_EVERY) as usize]);
        }
    });
}

/// Components of c with the same sign stay in proportion, which confines every
/// orbit to a 3D subspace.
#[test]
fn orbits_stay_in_a_3d_subspace() {
    let beam = wide_beam("subspace");
    for s in 0..20_000 {
        let c = beam.sample(s);
        let (a, b) = [(1, 2), (1, 3), (2, 3)]
            .into_iter()
            .find(|&(a, b)| (c[a] > 0.0) == (c[b] > 0.0))
            .expect("two of three signs always agree");
        let Fate::Escaped(t) = classify(c, 16.0, 1000, &mut vec![]) else { continue };
        replay(c, c, 1, t, |_, z| assert!((z[a] * c[b] - z[b] * c[a]).abs() < 1e-10));
    }
}

// ---------- cameras ----------

#[test]
fn cameras_put_known_points_where_expected() {
    let turn = |plane: &str, degrees| Turn { plane: plane.into(), degrees };
    let cam4 = Camera::<4>::new(
        &CameraDef { position: vec![1.0], turns: vec![turn("rk", 90.0)], ..Default::default() },
        "rijk",
    )
    .unwrap();
    // Relative (2, 5, 6, 7); r turns onto k, and k onto -r
    let [a, b, c, depth] = cam4.view([3.0, 5.0, 6.0, 7.0]);
    for (got, want) in [a, b, c, depth].iter().zip([-7.0, 5.0, 6.0, 2.0]) {
        assert!((got - want).abs() < 1e-12);
    }
    let cam3 =
        Camera::<3>::new(&CameraDef { turns: vec![turn("xy", 90.0)], ..Default::default() }, "xyz")
            .unwrap();
    let [x, y, blur] = cam3.see([1.0, 0.0, 4.0]).unwrap();
    assert!(x.abs() < 1e-12 && (y - 1.0).abs() < 1e-12 && blur == 0.0);
    let wrong = CameraDef { turns: vec![turn("xx", 1.0)], ..Default::default() };
    assert!(Camera::<3>::new(&wrong, "xyz").is_err());
}

#[test]
fn combined_turns_preserve_lengths() {
    let turns = ["ri", "rj", "rk", "ij", "ik", "jk"]
        .iter()
        .enumerate()
        .map(|(n, p)| Turn { plane: p.to_string(), degrees: 17.0 * (n as f64 + 1.0) })
        .collect();
    let cam = Camera::<4>::new(&CameraDef { turns, ..Default::default() }, "rijk").unwrap();
    let v = cam.view([1.0, -2.0, 3.0, 0.5]);
    let len: f64 = v.iter().map(|x| x * x).sum();
    assert!((len - 14.25).abs() < 1e-12);
}

// ---------- emulsion ----------

#[test]
fn emulsion_interpolates_over_the_logarithm() {
    let stop = |escape_time, rgb| Stop { escape_time, rgb, wavelength: escape_time };
    let e = Emulsion::new(&[
        stop(10.0, [0.0, 1.0, 2.0]),
        stop(1000.0, [1.0, 1.0, 0.0]),
        stop(10000.0, [5.0, 0.0, 0.0]),
    ])
    .unwrap();
    let near = |t, want: [f64; 3]| {
        for (g, w) in e.energy(t).rgb.iter().zip(want) {
            assert!((g - w).abs() < 1e-12, "{t}: {:?}", e.energy(t));
        }
    };
    near(1, [0.0, 1.0, 2.0]);
    near(10, [0.0, 1.0, 2.0]);
    near(100, [0.5, 1.0, 1.0]);
    near(1000, [1.0, 1.0, 0.0]);
    near(1_000_000, [5.0, 0.0, 0.0]);
    assert!((e.energy(100).wavelength - 505.0).abs() < 1e-9);
    assert!(Emulsion::new(&[stop(5.0, [0.0; 3]), stop(5.0, [1.0; 3])]).is_err());
}

// ---------- canvas ----------

#[test]
fn many_threads_on_one_cell_lose_nothing_past_32_bits() {
    let canvas = Canvas::new(2, 2);
    std::thread::scope(|s| {
        for _ in 0..8 {
            s.spawn(|| {
                for _ in 0..100_000 {
                    canvas.add(1, 0, 2, 100_000);
                }
            });
        }
    });
    let mut want = vec![0; 12];
    want[5] = 80_000_000_000;
    assert_eq!(canvas.counts(), want);
}

#[test]
fn ranges_join_and_refuse_overlaps() {
    let r = |beam, start, count| Range { beam, start, count };
    assert_eq!(
        join_ranges(vec![r(0, 10, 5), r(1, 0, 3), r(0, 0, 10), r(0, 20, 1)]).unwrap(),
        vec![r(0, 0, 15), r(0, 20, 1), r(1, 0, 3)]
    );
    assert!(join_ranges(vec![r(0, 0, 10), r(0, 9, 5)]).is_err());
}

// ---------- whole pipeline ----------

fn project(extra_gain: f64) -> Project {
    Project::from_toml(&format!(
        r#"
        [fractal]
        max_iterations = 5000
        [[beam]]
        seed = "one"
        samples = 1
        shape = "uniform"
        min = [-2.5, -2.0, -2.0, -2.0]
        max = [1.5, 2.0, 2.0, 2.0]
        [[beam]]
        seed = "two"
        samples = 1
        shape = "gaussian"
        mu = [-0.5, 0.0, 0.0, 0.0]
        sigma = [1.0, 0.5, 0.5, 0.0]
        [photons]
        seed = "p"
        secondary_gain = {}
        tertiary_gain = 0.8
        [[emulsion]]
        escape_time = 3
        rgb = [0.7, 1.6, 2.2]
        [[view]]
        name = "a"
        width = 40
        height = 30
        span = 3.0
        [[view]]
        name = "b"
        width = 20
        height = 20
        span = 100.0
        camera4 = {{ turns = [{{ plane = "rk", degrees = 30 }}] }}
        "#,
        1.5 * extra_gain
    ))
    .unwrap()
}

fn render(p: &Project, ranges: &[(u32, u64, u64)]) -> (Vec<Exposure>, Stats) {
    let mut r = Renderer::new(p.clone()).unwrap();
    let mut stats = Stats::default();
    for &(beam, start, count) in ranges {
        stats = stats.add(&r.expose(Range { beam, start, count }).unwrap());
    }
    (r.exposures(), stats)
}

#[test]
fn split_batches_match_one_batch_cell_for_cell() {
    let p = project(1.0);
    let (whole, whole_stats) = render(&p, &[(0, 0, 100_000), (1, 0, 50_000)]);
    assert!(whole[0].counts.iter().sum::<u64>() > 10_000);
    // Uneven pieces, out of order, on separate renderers, saved and loaded
    let pieces = [(1, 0, 50_000), (0, 77_777, 22_223), (0, 0, 1), (0, 1, 77_776)];
    let mut sum: Option<Vec<Exposure>> = None;
    let mut stats = Stats::default();
    for piece in pieces {
        let (part, s) = render(&p, &[piece]);
        stats = stats.add(&s);
        let part: Vec<Exposure> = part
            .iter()
            .map(|e| {
                let mut file = vec![];
                e.write(&mut file).unwrap();
                Exposure::read(&file[..]).unwrap()
            })
            .collect();
        match &mut sum {
            None => sum = Some(part),
            Some(sum) => sum.iter_mut().zip(&part).for_each(|(a, b)| a.merge(b).unwrap()),
        }
    }
    assert_eq!(sum.unwrap(), whole);
    assert_eq!(stats, whole_stats);
}

#[test]
fn merging_refuses_repeats_and_other_projects() {
    let p = project(1.0);
    let (a, _) = render(&p, &[(0, 0, 100)]);
    assert!(a[0].clone().merge(&a[0]).unwrap_err().contains("twice"));
    let (b, _) = render(&project(2.0), &[(0, 100, 100)]);
    assert!(a[0].clone().merge(&b[0]).unwrap_err().contains("versions"));
    let mut more_samples = p.clone();
    more_samples.beams[0].samples = 99;
    assert_eq!(p.id(), more_samples.id());
}

/// View "b" is wide enough to catch every point, so the totals are predictable.
#[test]
fn every_photon_is_accounted_for() {
    let p = project(1.0);
    let (out, stats) = render(&p, &[(0, 0, 200_000)]);
    assert_eq!(stats.samples, stats.escaped + stats.repeats + stats.capped);
    let landed: u64 = out.iter().flat_map(|e| &e.counts).sum();
    assert_eq!(landed, stats.landed);
    // Photons per point: 1.5 * 0.8 * (0.7, 1.6, 2.2)
    for (ch, rgb) in [0.7, 1.6, 2.2].into_iter().enumerate() {
        let got = out[1].counts.iter().skip(ch).step_by(3).sum::<u64>() as f64;
        let want = stats.points as f64 * 1.5 * 0.8 * rgb;
        assert!((got / want - 1.0).abs() < 0.01, "channel {ch}: {got}, expected {want}");
    }
}

/// Just right of the cusp at 1/4, escape takes about pi / sqrt(distance) steps,
/// which gives an orbit long enough to be replayed in several pieces.
#[test]
fn an_orbit_longer_than_a_checkpoint_draws_every_point_once() {
    let mut p = project(1.0);
    let c = [0.25 + 1e-12, 0.0, 0.0, 0.0];
    p.fractal.max_iterations = 10_000_000;
    p.beams.truncate(1);
    p.beams[0].shape = BeamShape::Uniform { min: c, max: c };
    p.photons.secondary_gain = 1.0;
    p.photons.tertiary_gain = 1.0;
    p.emulsion = vec![Stop { escape_time: 1.0, rgb: [1.0; 3], wavelength: 1.0 }];
    let (out, stats) = render(&p, &[(0, 0, 1)]);
    let expected = std::f64::consts::PI / 1e-12f64.sqrt();
    assert!((stats.points as f64 / expected - 1.0).abs() < 0.001, "{} points", stats.points);
    assert!(stats.points > 2 * CHECKPOINT_EVERY);
    assert_eq!(out[1].counts.iter().sum::<u64>(), 3 * stats.points);
}

#[test]
fn known_orbits_draw_the_same_canvas_as_a_search() {
    use rainbrot_core::render::{find, Known};
    let mut p = Project::from_toml(&std::fs::read_to_string("../../projects/bokeh.toml").unwrap()).unwrap();
    p.fractal.max_iterations = 5000;
    p.views.iter_mut().for_each(|v| (v.width, v.height) = (64, 64));
    let range = Range { beam: 0, start: 3, count: 20_000 };
    let mut whole = Renderer::new(p.clone()).unwrap();
    let stats = whole.expose(range).unwrap();
    let beams: Vec<_> = p.beams.iter().map(|b| Beam::new(&b.seed, b.shape.clone())).collect();
    let (known, found) = find(&p, &beams, range);
    assert_eq!(found, Stats { landed: 0, ..stats.clone() });
    let mut again = Renderer::new(p.clone()).unwrap();
    again.draw(&known[..100]);
    again.clear();
    assert_eq!(known.chunks(777).map(|k| again.draw(k)).sum::<u64>(), stats.landed);
    for (a, b) in whole.exposures().iter().zip(again.exposures()) {
        assert_eq!(a.counts, b.counts);
    }
    // An orbit that needs checkpoints
    let c = [0.25 + 5e-12, 0.0, 0.0, 0.0];
    p.fractal.max_iterations = 10_000_000;
    p.beams[0].shape = BeamShape::Uniform { min: c, max: c };
    let one = Range { beam: 0, start: 0, count: 1 };
    let mut whole = Renderer::new(p.clone()).unwrap();
    whole.expose(one).unwrap();
    let (known, _): (Vec<Known>, _) = find(&p, &[Beam::new("x", p.beams[0].shape.clone())], one);
    assert!(known[0].escape > 1 << 20);
    let again = Renderer::new(p).unwrap();
    again.draw(&known);
    assert_eq!(whole.exposures()[0].counts, again.exposures()[0].counts);
}
