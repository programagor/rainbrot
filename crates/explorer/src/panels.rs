//! Controls for each part of a project.

use crate::fly;
use eframe::egui::{self, Color32, DragValue, Grid, Ui};
use rainbrot_core::beam::BeamShape;
use rainbrot_core::camera::{CameraDef, Focus, LensDef, Projection, Turn};
use rainbrot_core::emulsion::{Emulsion, Stop};
use rainbrot_core::project::{BeamDef, Fractal, Photons, Precision};

fn number(ui: &mut Ui, x: &mut f64, speed: f64) {
    // Finer steps for smaller values, so that zero can be left and reached
    let speed = (x.abs() * 0.01).clamp(speed * 0.01, speed);
    ui.add(DragValue::new(x).speed(speed).max_decimals(12));
}

fn at_least(ui: &mut Ui, x: &mut f64, speed: f64, least: f64) {
    let speed = (x.abs() * 0.01).clamp(speed * 0.01, speed);
    ui.add(DragValue::new(x).speed(speed).max_decimals(12).range(least..=f64::INFINITY));
}

pub fn count(ui: &mut Ui, x: &mut u64, least: u64) {
    let speed = (*x as f64 * 0.01).max(0.1);
    ui.add(DragValue::new(x).speed(speed).range(least..=1u64 << 55));
}

fn four(ui: &mut Ui, label: &str, x: &mut [f64; 4], least: f64) {
    ui.label(label);
    for v in x {
        at_least(ui, v, 0.01, least);
    }
    ui.end_row();
}

pub fn fractal(ui: &mut Ui, f: &mut Fractal) {
    Grid::new("fractal").show(ui, |ui| {
        ui.label("Iteration cap");
        count(ui, &mut f.max_iterations, 1);
        ui.end_row();
        ui.label("Bailout");
        at_least(ui, &mut f.bailout, 0.1, 2.0);
        ui.end_row();
        ui.label("Precision");
        egui::ComboBox::from_id_salt("precision").selected_text(format!("{:?}", f.precision)).show_ui(
            ui,
            |ui| {
                for p in [
                    Precision::F32,
                    Precision::F64,
                    Precision::Fixed128,
                    Precision::Fixed256,
                    Precision::Fixed512,
                ] {
                    ui.selectable_value(&mut f.precision, p, format!("{p:?}"));
                }
            },
        );
        ui.end_row();
    });
}

pub fn beams(ui: &mut Ui, beams: &mut Vec<BeamDef>) {
    let mut remove = None;
    let several = beams.len() > 1;
    for (i, b) in beams.iter_mut().enumerate() {
        ui.push_id(i, |ui| {
            ui.horizontal(|ui| {
                ui.strong(format!("Beam {i}"));
                let gaussian = matches!(b.shape, BeamShape::Gaussian { .. });
                if ui.selectable_label(gaussian, "gaussian").clicked() && !gaussian {
                    if let BeamShape::Uniform { min, max } = &b.shape {
                        // The same middle and spread
                        b.shape = BeamShape::Gaussian {
                            mu: std::array::from_fn(|i| 0.5 * (min[i] + max[i])),
                            sigma: std::array::from_fn(|i| (max[i] - min[i]).abs() / 12f64.sqrt()),
                            matrix: None,
                        };
                    }
                }
                if ui.selectable_label(!gaussian, "box").clicked() && gaussian {
                    if let BeamShape::Gaussian { mu, sigma, .. } = &b.shape {
                        let half = |i: usize| sigma[i] * 3f64.sqrt();
                        b.shape = BeamShape::Uniform {
                            min: std::array::from_fn(|i| mu[i] - half(i)),
                            max: std::array::from_fn(|i| mu[i] + half(i)),
                        };
                    }
                }
                if several && ui.small_button("remove").clicked() {
                    remove = Some(i);
                }
            });
            ui.horizontal(|ui| {
                ui.label("Seed");
                ui.add(egui::TextEdit::singleline(&mut b.seed).desired_width(130.0));
                ui.label("samples");
                count(ui, &mut b.samples, 0);
            });
            Grid::new("shape").show(ui, |ui| {
                ui.label("");
                for a in ["r", "i", "j", "k"] {
                    ui.label(a);
                }
                ui.end_row();
                match &mut b.shape {
                    BeamShape::Gaussian { mu, sigma, matrix } => {
                        four(ui, "mu", mu, f64::NEG_INFINITY);
                        four(ui, "sigma", sigma, 0.0);
                        if let Some(m) = matrix {
                            for (row, a) in m.iter_mut().zip(["to r", "to i", "to j", "to k"]) {
                                four(ui, a, row, f64::NEG_INFINITY);
                            }
                        }
                    }
                    BeamShape::Uniform { min, max } => {
                        four(ui, "min", min, f64::NEG_INFINITY);
                        four(ui, "max", max, f64::NEG_INFINITY);
                    }
                }
            });
            if let BeamShape::Gaussian { matrix, .. } = &mut b.shape {
                let mut on = matrix.is_some();
                if ui.checkbox(&mut on, "transformation matrix").changed() {
                    let one = std::array::from_fn(|i| std::array::from_fn(|j| (i == j) as u8 as f64));
                    *matrix = on.then_some(one);
                }
            }
        });
        ui.separator();
    }
    if let Some(i) = remove {
        beams.remove(i);
    }
    if ui.button("Add a beam").clicked() {
        let mut new = beams[beams.len() - 1].clone();
        // The same seed would draw the same samples again
        new.seed = format!("{} {}", new.seed, beams.len());
        beams.push(new);
    }
}

pub fn photons(ui: &mut Ui, p: &mut Photons) {
    Grid::new("photons").show(ui, |ui| {
        ui.label("Bokeh seed");
        ui.add_sized([130.0, 18.0], egui::TextEdit::singleline(&mut p.seed));
        ui.end_row();
        ui.label("Secondaries per point");
        at_least(ui, &mut p.secondary_gain, 0.1, 0.0);
        ui.end_row();
        ui.label("Tertiary gain");
        at_least(ui, &mut p.tertiary_gain, 0.1, 0.0);
        ui.end_row();
    });
}

/// The ramp over the escape times that were found, then its stops.
pub fn emulsion(ui: &mut Ui, stops: &mut Vec<Stop>, histogram: &[u64], bars: usize) {
    if let Ok(ramp) = Emulsion::new(stops) {
        let brightest = stops.iter().flat_map(|s| s.rgb).fold(1e-9, f64::max);
        let (place, _) = ui.allocate_exact_size(
            egui::vec2(ui.available_width(), 70.0),
            egui::Sense::hover(),
        );
        let paint = ui.painter_at(place);
        paint.rect_filled(place, 0.0, Color32::from_gray(20));
        let last = stops.iter().map(|s| s.escape_time).fold(10.0, f64::max).log10();
        let across = last.max(histogram.len() as f64 / bars as f64).max(1.0);
        let most = histogram.iter().max().copied().unwrap_or(0).max(1) as f64;
        for px in 0..place.width() as usize {
            let decade = px as f64 / place.width() as f64 * across;
            let rgb = ramp.energy(10f64.powf(decade).round() as u64).rgb;
            let [r, g, b] = rgb.map(|v| ((v / brightest).sqrt() * 255.0) as u8);
            let x = place.left() + px as f32;
            let line = |from: f32, to: f32, colour| {
                paint.line_segment([egui::pos2(x, from), egui::pos2(x, to)], (1.0, colour));
            };
            line(place.bottom() - 14.0, place.bottom(), Color32::from_rgb(r, g, b));
            let n = histogram.get((decade * bars as f64) as usize).copied().unwrap_or(0) as f64;
            let height = ((1.0 + n).ln() / (1.0 + most).ln()) as f32 * 50.0;
            line(place.bottom() - 17.0 - height, place.bottom() - 17.0, Color32::from_gray(150));
        }
        for d in 1..across.ceil() as i32 {
            let x = place.left() + place.width() * (d as f64 / across) as f32;
            let (at, corner) = (egui::pos2(x, place.top()), egui::Align2::LEFT_TOP);
            let font = egui::FontId::proportional(10.0);
            paint.text(at, corner, format!("1e{d}"), font, Color32::from_gray(200));
        }
        ui.small("Bars: orbits found, on a log scale. Below: the ramp.");
    }
    let mut remove = None;
    Grid::new("stops").show(ui, |ui| {
        for t in ["Escape time", "r", "g", "b", "ripple", ""] {
            ui.label(t);
        }
        ui.end_row();
        let several = stops.len() > 1;
        for (i, s) in stops.iter_mut().enumerate() {
            at_least(ui, &mut s.escape_time, 1000.0, 1.0);
            for v in &mut s.rgb {
                at_least(ui, v, 0.02, 0.0);
            }
            at_least(ui, &mut s.wavelength, 0.02, 0.0);
            if several && ui.small_button("remove").clicked() {
                remove = Some(i);
            }
            ui.end_row();
        }
    });
    if let Some(i) = remove {
        stops.remove(i);
    }
    if ui.button("Add a stop").clicked() {
        let mut new = stops[stops.len() - 1].clone();
        new.escape_time *= 10.0;
        stops.push(new);
    }
}

const PROJECTIONS: [(Projection, &str); 6] = [
    (Projection::Orthographic, "orthographic"),
    (Projection::Perspective, "perspective"),
    (Projection::Equidistant, "equidistant fisheye"),
    (Projection::Stereographic, "stereographic fisheye"),
    (Projection::MirrorBall, "mirror ball"),
    (Projection::EqualVolume, "equal-volume fisheye"),
];

pub fn camera<const N: usize>(ui: &mut Ui, c: &mut CameraDef, axes: &str) {
    c.position.resize(N, 0.0);
    ui.horizontal(|ui| {
        ui.label("Projection");
        let name = PROJECTIONS.iter().find(|p| p.0 == c.projection).unwrap().1;
        egui::ComboBox::from_id_salt(("projection", N)).selected_text(name).show_ui(ui, |ui| {
            for (p, name) in PROJECTIONS {
                ui.selectable_value(&mut c.projection, p, name);
            }
        });
        if c.projection != Projection::Orthographic {
            ui.label("focal length");
            at_least(ui, &mut c.focal_length, 0.02, 1e-6);
        }
    });
    ui.horizontal(|ui| {
        ui.label("Position");
        for v in &mut c.position {
            number(ui, v, 0.02);
        }
    });
    if c.projection == Projection::Orthographic {
        if ui.small_button("Look at the origin from here").clicked() {
            // Everything stays in place, but things can now be near and far
            let far = 4.0;
            c.projection = Projection::Perspective;
            c.focal_length = far;
            let mut back = [0.0; N];
            back[N - 1] = fly::pivot::<N>(&CameraDef { lens: None, ..c.clone() }, axes) - far;
            fly::shift::<N>(c, axes, back);
        }
    }
    ui.label("Turns, in order");
    let mut remove = None;
    for (i, t) in c.turns.iter_mut().enumerate() {
        ui.push_id((N, i), |ui| {
            ui.horizontal(|ui| {
                egui::ComboBox::from_id_salt("plane").width(40.0).selected_text(&t.plane).show_ui(
                    ui,
                    |ui| {
                        for (a, x) in axes.char_indices() {
                            for y in axes[a + 1..].chars() {
                                let plane = format!("{x}{y}");
                                ui.selectable_value(&mut t.plane, plane.clone(), plane);
                            }
                        }
                    },
                );
                ui.add(DragValue::new(&mut t.degrees).speed(0.5).suffix("°").max_decimals(6));
                if ui.small_button("remove").clicked() {
                    remove = Some(i);
                }
            });
        });
    }
    if let Some(i) = remove {
        c.turns.remove(i);
    }
    ui.horizontal(|ui| {
        if ui.small_button("Add a turn").clicked() {
            c.turns.push(Turn { plane: axes[..2].into(), degrees: 0.0 });
        }
        if ui.small_button("Reset the camera").clicked() {
            *c = CameraDef { lens: c.lens.clone(), ..Default::default() };
        }
    });
    let mut on = c.lens.is_some();
    if ui.checkbox(&mut on, "lens (bokeh)").changed() {
        let distance = fly::pivot::<N>(c, axes);
        let perspective = c.projection != Projection::Orthographic;
        c.lens = on.then_some(LensDef {
            focus: Focus::Shell,
            distance: if perspective && distance <= 0.0 { 1.0 } else { distance },
            aperture: 0.1,
            ripple: 0.0,
        });
    }
    if let Some(l) = &mut c.lens {
        Grid::new(("lens", N)).show(ui, |ui| {
            ui.label("In focus");
            ui.horizontal(|ui| {
                ui.selectable_value(&mut l.focus, Focus::Shell, "shell");
                ui.selectable_value(&mut l.focus, Focus::Flat, "flat");
            });
            ui.end_row();
            ui.label("Distance");
            if c.projection == Projection::Orthographic {
                number(ui, &mut l.distance, 0.02);
            } else {
                at_least(ui, &mut l.distance, 0.02, 1e-6);
            }
            ui.end_row();
            ui.label("Aperture");
            at_least(ui, &mut l.aperture, 0.01, 0.0);
            ui.end_row();
            ui.label("Ripple");
            at_least(ui, &mut l.ripple, 0.001, 0.0);
            ui.end_row();
        });
    }
}
