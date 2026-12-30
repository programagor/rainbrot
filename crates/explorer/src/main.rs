//! The interactive explorer: fly through a project, change anything in it, and
//! save it for the headless renderer.

mod engine;
mod fly;
mod panels;

use clap::Parser;
use eframe::egui::{self, CollapsingHeader, Key, PointerButton, Ui};
use engine::{Engine, Picture, Show, Wish, BARS};
use rainbrot_core::animation::Movie;
use rainbrot_core::beam::Beam;
use rainbrot_core::camera::{CameraDef, Projection};
use rainbrot_core::kernel::{Fate, Orbit};
use rainbrot_core::project::Project;
use std::path::{Path, PathBuf};

const START: &str = include_str!("../../../projects/first-still.toml");

/// Interactive explorer for quaternion burning ship nebulabrots.
#[derive(Parser)]
#[command(version)]
struct Cli {
    /// The project to open. Without one, a simple example is shown
    project: Option<PathBuf>,
    /// Draw on the CPU
    #[arg(long)]
    cpu: bool,
}

fn main() -> eframe::Result {
    let cli = Cli::parse();
    let (movie, path) = match &cli.project {
        None => (Movie::from_toml(START).expect("the example is valid"), "my-project.toml".into()),
        Some(path) => match open(path) {
            Ok(m) => (m, path.clone()),
            Err(e) => {
                eprintln!("{e}");
                std::process::exit(1);
            }
        },
    };
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default().with_inner_size([1280.0, 860.0]),
        ..Default::default()
    };
    eframe::run_native(
        "rainbrot explorer",
        options,
        Box::new(move |cc| {
            let ctx = cc.egui_ctx.clone();
            let engine = Engine::new(move || ctx.request_repaint());
            Ok(Box::new(App::new(engine, movie, path, !cli.cpu)))
        }),
    )
}

fn open(path: &Path) -> Result<Movie, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    Movie::from_toml(&text).map_err(|e| format!("{}: {e}", path.display()))
}

/// Writes next to the target first, so that a failure cannot damage a file.
fn save(path: &Path, project: &Project) -> Result<(), String> {
    project.check()?;
    let text = toml::to_string_pretty(project).map_err(|e| e.to_string())?;
    // Must come back as the same project
    let again = Project::from_toml(&text)?;
    if again.id() != project.id() {
        return Err("the saved project would differ".into());
    }
    let part = path.with_extension("part");
    std::fs::write(&part, text)
        .and_then(|()| std::fs::rename(&part, path))
        .map_err(|e| format!("{}: {e}", path.display()))
}

struct App {
    engine: Engine,
    movie: Movie,
    project: Project,
    path: String,
    /// The file this session last wrote, which may be replaced without asking.
    own_file: Option<String>,
    ask_replace: bool,
    message: String,
    time: f64,
    view: usize,
    show: Show,
    scene_escape: u64,
    orbit: Option<u64>,
    gpu: bool,
    paused: bool,
    exposure: f64,
    clip: f64,
    channel: Option<usize>,
    /// Longest side of the preview, in pixels.
    preview: u32,
    /// Iteration cap of the preview.
    cap: u64,
    sent: String,
    picture: Picture,
    texture: Option<egui::TextureHandle>,
}

impl App {
    fn new(engine: Engine, movie: Movie, path: PathBuf, gpu: bool) -> Self {
        let project = movie.frame(0).expect("movies are checked when opened");
        Self {
            engine,
            movie,
            project,
            path: path.display().to_string(),
            own_file: None,
            ask_replace: false,
            message: String::new(),
            time: 0.0,
            view: 0,
            show: Show::Fractal,
            scene_escape: 1000,
            orbit: None,
            gpu,
            paused: false,
            exposure: 1.0,
            clip: 0.1,
            channel: None,
            preview: 700,
            cap: 20_000,
            sent: String::new(),
            picture: Picture::default(),
            texture: None,
        }
    }

    fn wish(&self) -> Wish {
        let mut project = self.project.clone();
        let mut view = project.views.swap_remove(self.view);
        let scale = (self.preview as f64 / view.width.max(view.height) as f64).min(1.0);
        view.width = ((view.width as f64 * scale).round() as u32).max(1);
        view.height = ((view.height as f64 * scale).round() as u32).max(1);
        project.views = vec![view];
        project.fractal.max_iterations = project.fractal.max_iterations.min(self.cap);
        Wish {
            project,
            show: self.show,
            scene_escape: self.scene_escape,
            gpu: self.gpu,
            paused: self.paused,
            exposure: self.exposure,
            clip: self.clip,
            channel: self.channel,
        }
    }

    /// Tells the engine about changes. An invalid project is not sent.
    fn send(&mut self) {
        let wish = self.wish();
        let state = format!(
            "{} {:?} {} {} {} {} {} {:?}",
            serde_json::to_string(&wish.project).expect("projects serialise"),
            wish.show,
            wish.scene_escape,
            wish.gpu,
            wish.paused,
            wish.exposure,
            wish.clip,
            wish.channel,
        );
        if state != self.sent {
            self.sent = state;
            match wish.project.check() {
                Ok(()) => {
                    self.message.clear();
                    self.engine.wish(wish);
                }
                Err(e) => self.message = e,
            }
        }
    }

    fn file_panel(&mut self, ui: &mut Ui) {
        if ui.add(egui::TextEdit::singleline(&mut self.path).desired_width(f32::INFINITY)).changed() {
            self.ask_replace = false;
        }
        let path = PathBuf::from(&self.path);
        ui.horizontal(|ui| {
            if ui.button("Open").clicked() {
                match open(&path) {
                    Ok(m) => {
                        self.project = m.frame(0).expect("movies are checked when opened");
                        self.movie = m;
                        self.time = 0.0;
                        self.view = 0;
                        self.own_file = None;
                        self.message = "opened".into();
                    }
                    Err(e) => self.message = e,
                }
            }
            let label = if self.ask_replace { "Replace the existing file" } else { "Save" };
            if ui.button(label).clicked() {
                let known = self.own_file.as_ref() == Some(&self.path);
                if path.exists() && !known && !self.ask_replace {
                    self.ask_replace = true;
                } else {
                    self.ask_replace = false;
                    self.message = match save(&path, &self.project) {
                        Ok(()) => {
                            self.own_file = Some(self.path.clone());
                            format!("saved {}", self.path)
                        }
                        Err(e) => e,
                    };
                }
            }
            if ui
                .button("Copy the view")
                .on_hover_text("Puts this view's settings on the clipboard, for keyframes")
                .clicked()
            {
                let text = toml::to_string(&self.project.views[self.view]).unwrap_or_default();
                ui.ctx().copy_text(text);
            }
        });
        if self.ask_replace {
            ui.small("Comments and keyframes in that file will be lost.");
        }
        if self.movie.is_animated() {
            let end = (self.movie.frames - 1) as f64 / self.movie.fps;
            let slider = egui::Slider::new(&mut self.time, 0.0..=end).text("s");
            if ui.add(slider).changed() {
                match self.movie.at(self.time) {
                    Ok(p) => self.project = p,
                    Err(e) => self.message = e,
                }
            }
            ui.small("Moving through time drops your changes. Save keeps this moment as a still.");
        }
    }

    fn picture_panel(&mut self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            ui.checkbox(&mut self.gpu, "GPU");
            ui.checkbox(&mut self.paused, "Pause the search");
        });
        egui::Grid::new("picture").show(ui, |ui| {
            if self.project.views.len() > 1 {
                ui.label("View");
                let name = self.project.views[self.view].name.clone();
                egui::ComboBox::from_id_salt("view").selected_text(name).show_ui(ui, |ui| {
                    for (i, v) in self.project.views.iter().enumerate() {
                        ui.selectable_value(&mut self.view, i, &v.name);
                    }
                });
                ui.end_row();
            }
            ui.label("Brightness");
            ui.add(egui::Slider::new(&mut self.exposure, 0.05..=50.0).logarithmic(true));
            ui.end_row();
            ui.label("Clipped cells");
            ui.add(egui::Slider::new(&mut self.clip, 0.0..=5.0).suffix(" %"));
            ui.end_row();
            ui.label("Preview size");
            ui.add(egui::Slider::new(&mut self.preview, 100..=2000).suffix(" px"));
            ui.end_row();
            ui.label("Preview cap");
            panels::count(ui, &mut self.cap, 1);
            ui.end_row();
            ui.label("Shape");
            let v = &mut self.project.views[self.view];
            ui.horizontal(|ui| {
                ui.add(egui::DragValue::new(&mut v.width).range(1..=16384));
                ui.label("×");
                ui.add(egui::DragValue::new(&mut v.height).range(1..=16384));
            });
            ui.end_row();
            ui.label("Height shown");
            let speed = v.span * 0.01;
            let range = 1e-12..=1e6;
            ui.add(egui::DragValue::new(&mut v.span).speed(speed).range(range).max_decimals(12));
            ui.end_row();
        });
        if self.cap < self.project.fractal.max_iterations {
            ui.small(format!(
                "Orbits over {} steps are missing here, but not from the final render.",
                self.cap
            ));
        }
    }

    fn debug_panel(&mut self, ui: &mut Ui) {
        // Most orbits leave at once, and would show nothing
        let first = *self.orbit.get_or_insert_with(|| next_long(&self.project, 0));
        let orbit = Show::Orbit { beam: 0, sample: first };
        ui.horizontal_wrapped(|ui| {
            for (show, name) in [
                (Show::Fractal, "Fractal"),
                (Show::Beams, "c points"),
                (orbit, "One orbit"),
                (Show::Tesseract, "Tesseract"),
                (Show::Lights, "Grid of lights"),
            ] {
                ui.selectable_value(&mut self.show, show, name);
            }
        });
        if let Show::Orbit { sample, .. } = &mut self.show {
            ui.horizontal(|ui| {
                ui.label("Sample of beam 0");
                ui.add(egui::DragValue::new(sample));
                if ui.button("Next long one").clicked() {
                    *sample = next_long(&self.project, *sample + 1);
                }
            });
            self.orbit = Some(*sample);
            let limit = self.cap.min(self.project.fractal.max_iterations);
            ui.small(match fate(&self.project, *sample, limit) {
                Fate::Escaped(n) => format!("Escapes at step {n}"),
                Fate::Repeats => "Repeats, so it never escapes".into(),
                Fate::Capped => format!("Undecided after {limit} steps"),
            });
        }
        if self.show != Show::Fractal {
            ui.horizontal(|ui| {
                ui.label("Coloured as escape time");
                panels::count(ui, &mut self.scene_escape, 1);
            });
        }
        ui.horizontal(|ui| {
            ui.label("Channel");
            for (c, name) in [(None, "all"), (Some(0), "r"), (Some(1), "g"), (Some(2), "b")] {
                ui.selectable_value(&mut self.channel, c, name);
            }
        });
    }

    fn controls(&mut self, ui: &mut Ui) {
        let section = |name: &str, open: bool| CollapsingHeader::new(name).default_open(open);
        section("Project", true).show(ui, |ui| self.file_panel(ui));
        section("Picture", true).show(ui, |ui| self.picture_panel(ui));
        section("What is shown", false).show(ui, |ui| self.debug_panel(ui));
        section("4D camera", true).show(ui, |ui| {
            panels::camera::<4>(ui, &mut self.project.views[self.view].camera4, "rijk")
        });
        section("3D camera", true).show(ui, |ui| {
            panels::camera::<3>(ui, &mut self.project.views[self.view].camera3, "xyz")
        });
        section("Beams", false).show(ui, |ui| panels::beams(ui, &mut self.project.beams));
        section("Fractal", false).show(ui, |ui| panels::fractal(ui, &mut self.project.fractal));
        section("Photons", false).show(ui, |ui| {
            panels::photons(ui, &mut self.project.photons);
            let p = &self.picture;
            if self.show == Show::Fractal && p.drawn > 0 && p.samples[0] > 0 {
                let per_sample =
                    p.landed as f64 / (p.drawn as f64 / p.known as f64) / p.samples[0] as f64;
                let total = short(per_sample * p.samples[1] as f64);
                ui.small(format!("A full render lands about {total} photons in this view."));
            }
        });
        section("Emulsion", false).show(ui, |ui| {
            panels::emulsion(ui, &mut self.project.emulsion, &self.picture.histogram, BARS)
        });
        section("Flying", false).show(ui, |ui| {
            for line in [
                "Drag: swing the 3D camera around the focus",
                "Right drag: look around",
                "Middle drag: slide",
                "Wheel: zoom",
                "W S A D Q E: fly in 3D",
                "With Shift: the same in 4D (r, i and k)",
                "Ctrl + drag: turn j into k and i",
                "Z X with Shift: move along j",
            ] {
                ui.small(line);
            }
        });
    }

    fn status(&self, ui: &mut Ui) {
        let p = &self.picture;
        ui.horizontal(|ui| {
            if let Some(e) = &p.problem {
                ui.colored_label(ui.visuals().warn_fg_color, e);
            }
            if !self.message.is_empty() {
                ui.strong(&self.message);
            }
            ui.label(&p.device);
            if self.show == Show::Fractal {
                let [done, all] = p.samples;
                ui.label(format!(
                    "{} of {} samples, {} of {} orbits drawn",
                    short(done as f64),
                    short(all as f64),
                    short(p.drawn as f64),
                    short(p.known as f64),
                ));
                if p.stats.capped > 0 {
                    ui.label(format!("{} undecided at the cap", short(p.stats.capped as f64)));
                }
                if p.pool_is_full {
                    ui.label("(memory limit reached)");
                }
            }
            ui.label(format!("{} photons", short(p.landed as f64)));
        });
    }

    fn image(&mut self, ui: &mut Ui) {
        if let Some(p) = self.engine.picture(self.picture.number) {
            if !p.rgb.is_empty() {
                let image = egui::ColorImage::from_rgb(p.size, &p.rgb);
                let texture = self.texture.get_or_insert_with(|| {
                    ui.ctx().load_texture("picture", image.clone(), Default::default())
                });
                texture.set(image, Default::default());
            }
            self.picture = p;
        }
        let space = ui.available_rect_before_wrap();
        let v = &self.project.views[self.view];
        let shape = egui::vec2(v.width as f32, v.height as f32);
        let size = shape * (space.width() / shape.x).min(space.height() / shape.y);
        let place = egui::Rect::from_center_size(space.center(), size);
        let response = ui.interact(space, ui.scope_id().with("image"), egui::Sense::click_and_drag());
        if let Some(t) = &self.texture {
            let all = egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0));
            ui.painter().image(t.id(), place, all, egui::Color32::WHITE);
        }
        self.steer(ui, &response, place.height() as f64);
    }

    /// Mouse and keys.
    fn steer(&mut self, ui: &Ui, response: &egui::Response, height: f64) {
        let view = &mut self.project.views[self.view];
        let (keys, dt, wheel) = ui.input(|i| {
            (i.modifiers, i.stable_dt.min(0.1) as f64, i.smooth_scroll_delta().y as f64)
        });
        if response.hovered() && wheel != 0.0 {
            view.span = (view.span * (-wheel * 0.002).exp()).clamp(1e-12, 1e6);
        }
        let (c4, c3) = (&mut view.camera4, &mut view.camera3);
        let drag = response.drag_delta();
        let (dx, dy) = (drag.x as f64, drag.y as f64);
        if dx != 0.0 || dy != 0.0 {
            let (tx, ty) = (dx * 0.006, dy * 0.006);
            if response.dragged_by(PointerButton::Middle) {
                let unit = view.span / height;
                fly::shift::<3>(c3, "xyz", slide(c3, dx * unit, dy * unit));
            } else if keys.command || keys.ctrl {
                let ahead = fly::pivot::<4>(c4, "rijk");
                fly::rotate::<4>(c4, "rijk", &[(2, 3, tx), (1, 2, ty)], ahead);
            } else {
                // Around the focus, the near side follows the mouse. On the spot,
                // everything ahead follows it.
                let look = response.dragged_by(PointerButton::Secondary);
                let sign = if look { -1.0 } else { 1.0 };
                let (tx, ty) = (sign * tx, -sign * ty);
                if keys.shift {
                    let ahead = if look { 0.0 } else { fly::pivot::<4>(c4, "rijk") };
                    fly::rotate::<4>(c4, "rijk", &[(0, 3, tx), (1, 3, ty)], ahead);
                } else {
                    let ahead = if look { 0.0 } else { fly::pivot::<3>(c3, "xyz") };
                    fly::rotate::<3>(c3, "xyz", &[(0, 2, tx), (1, 2, ty)], ahead);
                }
            }
        }
        if ui.ctx().egui_wants_keyboard_input() {
            return;
        }
        let pressed = |more: Key, less: Key| {
            ui.input(|i| i.key_down(more) as i32 - i.key_down(less) as i32) as f64
        };
        let speed = 0.5 * view.span * dt;
        let [x, y, z, w] = [
            pressed(Key::D, Key::A),
            pressed(Key::E, Key::Q),
            pressed(Key::W, Key::S),
            pressed(Key::X, Key::Z),
        ]
        .map(|v| v * speed);
        if [x, y, z, w] != [0.0; 4] {
            if keys.shift {
                fly::shift::<4>(c4, "rijk", [x, y, w, z]);
            } else {
                fly::shift::<3>(c3, "xyz", [x, y, z]);
            }
            ui.ctx().request_repaint();
        }
    }
}

/// How far the camera moves so that what is in focus follows the mouse.
fn slide(c: &CameraDef, dx: f64, dy: f64) -> [f64; 3] {
    let scale = match c.projection {
        Projection::Orthographic => 1.0,
        _ => fly::pivot::<3>(c, "xyz").abs() / c.focal_length,
    };
    [-dx * scale, dy * scale, 0.0]
}

fn fate(project: &Project, sample: u64, cap: u64) -> Fate {
    let (b, f) = (&project.beams[0], &project.fractal);
    let c = Beam::new(&b.seed, b.shape.clone()).sample(sample);
    Orbit::new(c)
        .run(f.bailout * f.bailout, cap, u64::MAX, |_| ())
        .expect("without a step limit, an orbit is always decided")
}

/// The next sample of the first beam that escapes after 50 to 2000 steps, or the
/// one asked for if there is none nearby.
fn next_long(project: &Project, from: u64) -> u64 {
    (from..from + 20_000)
        .find(|n| matches!(fate(project, *n, 2000), Fate::Escaped(50..)))
        .unwrap_or(from)
}

/// 12.3 M
fn short(x: f64) -> String {
    for (size, name) in [(1e12, "T"), (1e9, "G"), (1e6, "M"), (1e3, "k")] {
        if x >= size {
            return format!("{:.1} {name}", x / size);
        }
    }
    format!("{x:.0}")
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut Ui, _: &mut eframe::Frame) {
        egui::Panel::bottom("status").show(ui, |ui| self.status(ui));
        egui::Panel::left("controls").default_size(330.0).show(ui, |ui| {
            egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| self.controls(ui));
        });
        egui::CentralPanel::no_frame().show(ui, |ui| self.image(ui));
        self.send();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_example_survives_saving() {
        let dir = std::env::temp_dir().join(format!("rainbrot-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for file in std::fs::read_dir("../../projects").unwrap() {
            let mut p = open(&file.unwrap().path()).unwrap().frame(0).unwrap();
            // As after a flight
            fly::rotate::<4>(&mut p.views[0].camera4, "rijk", &[(0, 3, 0.1), (2, 3, 0.2)], 1.3);
            fly::rotate::<3>(&mut p.views[0].camera3, "xyz", &[(0, 2, 0.1)], 1.3);
            let to = dir.join("saved.toml");
            save(&to, &p).unwrap();
            assert_eq!(open(&to).unwrap().frame(0).unwrap().id(), p.id());
        }
        std::fs::remove_dir_all(dir).unwrap();
    }
}
