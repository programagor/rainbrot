use rainbrot_core::animation::Movie;
use rainbrot_core::beam::BeamShape;

const BASE: &str = r#"
[fractal]
max_iterations = 100
[[beam]]
seed = "s"
samples = 1000
shape = "gaussian"
mu = [-1.75, -0.03, 0, 0]
sigma = [0.1, 0.1, 0, 0]
[photons]
seed = "p"
secondary_gain = 1
tertiary_gain = 1
[[emulsion]]
escape_time = 1
rgb = [1, 1, 1]
[[view]]
name = "main"
width = 8
height = 8
span = 4
camera4 = { turns = [{ plane = "rk", degrees = 0 }], lens = { focus = "flat", distance = 1, aperture = 0.1 } }
"#;

fn movie(tracks: &str) -> Result<Movie, String> {
    Movie::from_toml(&format!("{BASE}\n[animation]\nseconds = 4.1\nfps = 10\n{tracks}"))
}

fn track(path: &str, keys: &str, more: &str) -> String {
    format!("[[animation.track]]\npath = \"{path}\"\nkeys = {keys}\n{more}\n")
}

#[test]
fn cameras_focus_and_beams_follow_their_keys() {
    let m = movie(
        &[
            track("beam.0.sigma", "[[1, [0.1, 0.1, 0, 0]], [3, [0.1, 0.1, 0.2, 0.4]]]", ""),
            track("view.main.camera4.turns.0.degrees", "[[0, 0], [4, 90]]", "curve = \"linear\""),
            track("view.main.camera4.lens.distance", "[[0, 1], [4, 2]]", ""),
            track("view.main.camera4.lens.ripple", "[[0, 0], [2, 0.5]]", "curve = \"hold\""),
            track("view.main.span", "[[0, 4], [4, 0.04]]", "log = true\ncurve = \"linear\""),
            track("beam.0.samples", "[[0, 1000], [4, 2001]]", "curve = \"linear\""),
        ]
        .join("\n"),
    )
    .unwrap();
    assert_eq!(m.frames, 41);
    let look = |n| {
        let p = m.frame(n).unwrap();
        let BeamShape::Gaussian { sigma, .. } = p.beams[0].shape.clone() else { panic!() };
        let l = p.views[0].camera4.lens.clone().unwrap();
        let turn = p.views[0].camera4.turns[0].degrees;
        (sigma, turn, l.distance, l.ripple, p.views[0].span, p.beams[0].samples)
    };
    // Before its first key, the beam is exactly flat
    assert_eq!(look(0), ([0.1, 0.1, 0.0, 0.0], 0.0, 1.0, 0.0, 4.0, 1000));
    assert_eq!(look(10).0, [0.1, 0.1, 0.0, 0.0]);
    let (sigma, turn, distance, ripple, span, samples) = look(20);
    assert!((sigma[2] - 0.1).abs() < 1e-12 && (sigma[3] - 0.2).abs() < 1e-12);
    assert!((turn - 45.0).abs() < 1e-12 && (distance - 1.5).abs() < 1e-12);
    assert!(ripple == 0.5 && (span - 0.4).abs() < 1e-12);
    assert_eq!(samples, 1501);
    let end = look(40);
    assert!(end.0 == [0.1, 0.1, 0.2, 0.4] && end.1 == 90.0 && end.2 == 2.0);
}

#[test]
fn smooth_curves_pass_through_keys_without_overshooting_or_jerking() {
    let t = track("view.main.span", "[[0, 1], [1, 2], [1.5, 8], [3, 8], [4, 3]]", "");
    let m = movie(&t).unwrap();
    let at = |s: f64| m.at(s).unwrap().views[0].span;
    for (time, want) in [(0.0, 1.0), (1.0, 2.0), (1.5, 8.0), (2.2, 8.0), (3.0, 8.0), (4.0, 3.0)] {
        assert!((at(time) - want).abs() < 1e-12);
    }
    let mut before = at(0.0);
    for n in 1..=4000 {
        let now = at(n as f64 / 1000.0);
        let rising = n <= 3000;
        assert!(if rising { now >= before - 1e-12 } else { now <= before + 1e-12 }, "{n}");
        before = now;
    }
    // The speed is the same just before and just after a key
    let speed = |s: f64| (at(s + 1e-5) - at(s)) / 1e-5;
    assert!((speed(1.0 - 1e-5) - speed(1.0)).abs() < 1e-2 && speed(1.0) > 0.5);
}

#[test]
fn mistakes_are_refused() {
    for (t, say) in [
        (track("view.other.span", "[[0, 1]]", ""), "other"),
        (track("beam.1.sigma", "[[0, 1]]", ""), "\"1\""),
        (track("beam.0.sgima", "[[0, [1, 1, 1, 1]]]", ""), "sgima"),
        (track("view.main.width", "[[0, 8]]", ""), "size"),
        (track("view.main.span", "[[0, 1], [0, 2]]", ""), "increase"),
        (track("view.main.span", "[[0, 1], [1, -1]]", "log = true"), "above 0"),
        (track("view.main.span", "[[0, 1], [1, -1]]", ""), "no area"),
        (track("view.main.span", "[]", ""), "no keys"),
        (track("beam.0.mu", "[[0, [1, 2, 3, 4]], [1, [1, 2]]]", ""), "same number"),
        (track("view.main.camera4.lens.focus", "[[0, \"shell\"]]", ""), "not a number"),
        (track("view.main.span", "[[0, 1]]", "") + &track("view.main.span", "[[0, 1]]", ""), "twice"),
    ] {
        let e = movie(&t).expect_err(say);
        assert!(e.contains(say), "{e}");
    }
    let still = Movie::from_toml(BASE).unwrap();
    assert!(!still.is_animated() && still.frame(0).is_ok() && still.frame(1).is_err());
}
