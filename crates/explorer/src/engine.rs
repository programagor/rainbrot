//! Renders in the background. One thread searches for escaping orbits and keeps
//! them; another draws them, and starts again from the kept ones whenever the
//! picture changes. Orbits are drawn in the order they are found, so the picture
//! is at all times that of an ordinary render with fewer samples.

use rainbrot_core::beam::Beam;
use rainbrot_core::canvas::{Exposure, Range};
use rainbrot_core::develop::{develop, white_level};
use rainbrot_core::kernel::{classify, replay, Fate};
use rainbrot_core::project::{Precision, Project};
use rainbrot_core::render::{find, Known, Renderer, Stats};
use rainbrot_core::scene;
use rainbrot_gpu::GpuRenderer;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// Orbits to keep, at 56 bytes each.
const POOL: usize = 16_000_000;
/// Points that may wait to be drawn before the search pauses.
const BACKLOG: u64 = 20_000_000;
/// Bars per power of ten of escape time.
pub const BARS: usize = 8;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Show {
    Fractal,
    /// The c values themselves, whether or not they escape.
    Beams,
    /// One sample's orbit as a path.
    Orbit { beam: u32, sample: u64 },
    Tesseract,
    Lights,
}

#[derive(Clone)]
pub struct Wish {
    /// Its first view is shown.
    pub project: Project,
    pub show: Show,
    /// Escape time that the debug scenes carry.
    pub scene_escape: u64,
    pub gpu: bool,
    pub paused: bool,
    pub exposure: f64,
    pub clip: f64,
    pub channel: Option<usize>,
}

impl Wish {
    /// What the search depends on.
    fn search_key(&self) -> String {
        let p = &self.project;
        let beams: Vec<_> = p.beams.iter().map(|b| (&b.seed, &b.shape)).collect();
        serde_json::to_string(&(&p.fractal, beams)).expect("projects serialise")
    }

    /// What the canvas depends on, apart from the orbits.
    fn stage_key(&self) -> String {
        format!("{} {:?} {} {}", self.project.id(), self.show, self.scene_escape, self.gpu)
    }

    fn look_key(&self) -> (f64, f64, Option<usize>) {
        (self.exposure, self.clip, self.channel)
    }
}

/// The latest result.
#[derive(Clone, Default)]
pub struct Picture {
    pub size: [usize; 2],
    pub rgb: Vec<u8>,
    /// Counts up with every new picture.
    pub number: u64,
    pub landed: u64,
    /// Orbits in the picture, of the orbits found.
    pub drawn: usize,
    pub known: usize,
    pub stats: Stats,
    /// Samples searched, and samples in the project.
    pub samples: [u64; 2],
    pub histogram: Vec<u64>,
    pub pool_is_full: bool,
    pub device: String,
    pub problem: Option<String>,
}

struct Inner {
    wish: Option<Wish>,
    quit: bool,
    // The pool
    key: String,
    /// Changes whenever the pool starts afresh.
    epoch: u64,
    blocks: Vec<Arc<Vec<Known>>>,
    known: usize,
    done: Vec<u64>,
    stats: Stats,
    histogram: Vec<u64>,
    /// Points found but not drawn yet.
    waiting: u64,
    picture: Picture,
}

struct Shared {
    inner: Mutex<Inner>,
    news: Condvar,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn wait<'a>(&self, guard: MutexGuard<'a, Inner>) -> MutexGuard<'a, Inner> {
        self.news.wait(guard).unwrap_or_else(|e| e.into_inner())
    }
}

pub struct Engine {
    shared: Arc<Shared>,
    threads: Vec<std::thread::JoinHandle<()>>,
}

impl Engine {
    /// `on_picture` is called from another thread whenever there is a new picture.
    pub fn new(on_picture: impl Fn() + Send + 'static) -> Self {
        let shared = Arc::new(Shared {
            inner: Mutex::new(Inner {
                wish: None,
                quit: false,
                key: String::new(),
                epoch: 0,
                blocks: vec![],
                known: 0,
                done: vec![],
                stats: Stats::default(),
                histogram: vec![],
                waiting: 0,
                picture: Picture::default(),
            }),
            news: Condvar::new(),
        });
        let (a, b) = (shared.clone(), shared.clone());
        let threads = vec![
            std::thread::spawn(move || search(&a)),
            std::thread::spawn(move || Painter::new(&b).run(&on_picture)),
        ];
        Self { shared, threads }
    }

    pub fn wish(&self, wish: Wish) {
        self.shared.lock().wish = Some(wish);
        self.shared.news.notify_all();
    }

    /// The picture, if it is newer than number `seen`.
    pub fn picture(&self, seen: u64) -> Option<Picture> {
        let now = self.shared.lock();
        (now.picture.number > seen).then(|| now.picture.clone())
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        self.shared.lock().quit = true;
        self.shared.news.notify_all();
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
    }
}

fn search(shared: &Shared) {
    let mut chunk = 1u64 << 14;
    let mut beams: Vec<Beam> = vec![];
    let mut now = shared.lock();
    loop {
        if now.quit {
            return;
        }
        let Some(wish) = now.wish.clone() else {
            now = shared.wait(now);
            continue;
        };
        let key = wish.search_key();
        if now.key != key {
            now.epoch += 1;
            now.key = key;
            now.blocks.clear();
            now.known = 0;
            now.done = vec![0; wish.project.beams.len()];
            now.stats = Stats::default();
            now.histogram.clear();
            now.waiting = 0;
            beams = wish
                .project
                .beams
                .iter()
                .map(|b| Beam::new(&b.seed, b.shape.clone()))
                .collect();
            shared.news.notify_all();
        }
        // The beam that is furthest behind, so that the mix is right early on
        let next = (0..beams.len())
            .filter(|b| now.done[*b] < wish.project.beams[*b].samples)
            .min_by(|a, b| {
                let part = |i: usize| now.done[i] as f64 / wish.project.beams[i].samples as f64;
                part(*a).total_cmp(&part(*b))
            });
        let idle = wish.paused
            || wish.show != Show::Fractal
            || now.known >= POOL
            || now.waiting >= BACKLOG;
        let Some(beam) = next.filter(|_| !idle) else {
            now = shared.wait(now);
            continue;
        };
        let start = now.done[beam];
        let count = chunk.min(wish.project.beams[beam].samples - start);
        let epoch = now.epoch;
        drop(now);

        let begun = Instant::now();
        let range = Range { beam: beam as u32, start, count };
        let (known, stats) = find(&wish.project, &beams, range);
        if begun.elapsed() < Duration::from_millis(20) {
            chunk = (chunk * 2).min(1 << 22);
        } else if begun.elapsed() > Duration::from_millis(80) {
            chunk = (chunk / 2).max(1 << 8);
        }

        now = shared.lock();
        // Only this thread changes the epoch
        assert_eq!(now.epoch, epoch);
        for k in &known {
            let bar = ((k.escape as f64).log10() * BARS as f64) as usize;
            if now.histogram.len() <= bar {
                now.histogram.resize(bar + 1, 0);
            }
            now.histogram[bar] += 1;
        }
        now.done[beam] += count;
        now.stats = std::mem::take(&mut now.stats).add(&stats);
        now.waiting += stats.points;
        now.known += known.len();
        now.blocks.push(Arc::new(known));
        shared.news.notify_all();
    }
}

enum Device {
    Cpu(Box<Renderer>),
    Gpu(Box<GpuRenderer>),
}

impl Device {
    fn draw(&mut self, orbits: &[Known]) -> Result<u64, String> {
        match self {
            Self::Cpu(r) => Ok(r.draw(orbits)),
            Self::Gpu(g) => g.draw(orbits),
        }
    }

    fn canvas(&self) -> Result<Exposure, String> {
        Ok(match self {
            Self::Cpu(r) => r.exposures().swap_remove(0),
            Self::Gpu(g) => g.exposures()?.swap_remove(0),
        })
    }
}

struct Painter<'a> {
    shared: &'a Shared,
    device: Option<Device>,
    problem: Option<String>,
    stage: (String, u64),
    look: (f64, f64, Option<usize>),
    /// The next orbit to draw: block, and place in it.
    at: (usize, usize),
    drawn: usize,
    landed: u64,
    scene_done: bool,
    /// Points to draw in one go.
    batch: u64,
    canvas: Option<Exposure>,
    canvas_is_old: bool,
}

impl<'a> Painter<'a> {
    fn new(shared: &'a Shared) -> Self {
        Self {
            shared,
            device: None,
            problem: None,
            stage: (String::new(), 0),
            look: (0.0, 0.0, None),
            at: (0, 0),
            drawn: 0,
            landed: 0,
            scene_done: false,
            batch: 1 << 18,
            canvas: None,
            canvas_is_old: false,
        }
    }

    fn run(&mut self, on_picture: &dyn Fn()) {
        let mut changed = Instant::now();
        let mut shown = Instant::now() - Duration::from_secs(1);
        loop {
            let mut now = self.shared.lock();
            let (wish, restart, batch) = loop {
                if now.quit {
                    return;
                }
                if let Some(wish) = &now.wish {
                    let fractal = wish.show == Show::Fractal;
                    // Until the search has caught up, the pool belongs to the past
                    if !fractal || now.key == wish.search_key() {
                        let stage = (wish.stage_key(), if fractal { now.epoch } else { 0 });
                        let restart = self.stage != stage;
                        if restart {
                            self.stage = stage;
                            self.at = (0, 0);
                            self.drawn = 0;
                            self.scene_done = false;
                            now.waiting = now.stats.points;
                        }
                        let wish = now.wish.clone().unwrap();
                        let batch = if fractal { self.gather(&now) } else { vec![] };
                        let more = !batch.is_empty() || (!fractal && !self.scene_done);
                        if restart || more || self.look != wish.look_key() || self.canvas_is_old {
                            break (wish, restart, batch);
                        }
                    }
                }
                now = self.shared.wait(now);
            };
            drop(now);

            if restart {
                changed = Instant::now();
                self.landed = 0;
                self.canvas = None;
                self.set_up(&wish);
            }
            // Quick at first, for a smooth flight; then larger and more efficient
            let settled = changed.elapsed() > Duration::from_millis(400);
            let goal = Duration::from_millis(if settled { 100 } else { 20 });
            let points: u64 = batch.iter().map(|k| k.escape).sum();
            let begun = Instant::now();
            if let Err(e) = self.draw(&wish, &batch) {
                self.problem = Some(e);
                self.device = None;
            }
            let took = begun.elapsed();
            if took < goal / 2 && points >= self.batch / 2 {
                self.batch = (self.batch * 2).min(1 << 32);
            } else if took > goal * 2 {
                self.batch = (self.batch / 2).max(1 << 12);
            }

            let (finished, left) = {
                let mut now = self.shared.lock();
                now.waiting = now.waiting.saturating_sub(points);
                let next = now.blocks.get(self.at.0).is_some_and(|b| self.at.1 < b.len());
                (!next, now.waiting)
            };
            if left < BACKLOG {
                self.shared.news.notify_all();
            }
            let first = restart || self.canvas.is_none() || self.look != wish.look_key();
            if first || finished || shown.elapsed() > Duration::from_millis(100) {
                self.publish(&wish);
                shown = Instant::now();
                on_picture();
            } else {
                self.canvas_is_old = true;
            }
        }
    }

    /// The next orbits to draw.
    fn gather(&mut self, now: &Inner) -> Vec<Known> {
        let mut out = Vec::new();
        let mut points = 0;
        while let Some(block) = now.blocks.get(self.at.0) {
            let rest = &block[self.at.1..];
            let mut n = 0;
            while n < rest.len() && points < self.batch {
                points += rest[n].escape;
                n += 1;
            }
            out.extend_from_slice(&rest[..n]);
            self.at.1 += n;
            if n < rest.len() {
                break;
            }
            self.at = (self.at.0 + 1, 0);
        }
        self.drawn += out.len();
        out
    }

    fn set_up(&mut self, wish: &Wish) {
        self.problem = None;
        let p = &wish.project;
        // The debug scenes are small
        let floats = matches!(p.fractal.precision, Precision::F32 | Precision::F64);
        if wish.gpu && wish.show == Show::Fractal && floats {
            if let Some(Device::Gpu(g)) = &mut self.device {
                match g.restage(p.clone()) {
                    Ok(true) => return,
                    Ok(false) => {}
                    Err(e) => self.problem = Some(e),
                }
            }
            match GpuRenderer::new(p.clone(), None, 16384) {
                Ok(g) => {
                    self.problem = None;
                    self.device = Some(Device::Gpu(Box::new(g)));
                    return;
                }
                Err(e) => self.problem = Some(format!("not using the GPU: {e}")),
            }
        }
        self.device = match Renderer::new(p.clone()) {
            Ok(r) => Some(Device::Cpu(Box::new(r))),
            Err(e) => {
                self.problem = Some(e);
                None
            }
        };
    }

    fn draw(&mut self, wish: &Wish, batch: &[Known]) -> Result<(), String> {
        let Some(device) = &mut self.device else { return Ok(()) };
        if wish.show == Show::Fractal {
            if !batch.is_empty() {
                self.landed += device.draw(batch)?;
            }
        } else if !self.scene_done {
            self.scene_done = true;
            if let Device::Cpu(r) = device {
                self.landed = r.expose_scene(&scene_points(wish));
            }
        }
        Ok(())
    }

    fn publish(&mut self, wish: &Wish) {
        if let Some(device) = &self.device {
            match device.canvas() {
                Ok(e) => self.canvas = Some(e),
                Err(e) => self.problem = Some(e),
            }
        }
        self.canvas_is_old = false;
        self.look = wish.look_key();
        let mut size = [0, 0];
        let mut rgb = vec![];
        if let Some(e) = &self.canvas {
            size = [e.header.width as usize, e.header.height as usize];
            let white = white_level(&e.counts, wish.clip);
            rgb = develop(&e.counts, white, wish.exposure);
            if let Some(ch) = wish.channel {
                for px in rgb.chunks_exact_mut(3) {
                    px.fill(px[ch]);
                }
            }
        }
        let device = match &self.device {
            Some(Device::Gpu(g)) if g.is_software => format!("{} (software)", g.name),
            Some(Device::Gpu(g)) => g.name.clone(),
            _ => "CPU".into(),
        };
        let mut now = self.shared.lock();
        now.picture = Picture {
            size,
            rgb,
            number: now.picture.number + 1,
            landed: self.landed,
            drawn: self.drawn,
            known: now.known,
            stats: now.stats.clone(),
            samples: [now.done.iter().sum(), wish.project.beams.iter().map(|b| b.samples).sum()],
            histogram: now.histogram.clone(),
            pool_is_full: now.known >= POOL,
            device,
            problem: self.problem.clone(),
        };
    }
}

fn scene_points(wish: &Wish) -> Vec<([f64; 4], u64)> {
    let p = &wish.project;
    let plain = |points: Vec<[f64; 4]>| {
        points.into_iter().map(|z| (z, wish.scene_escape.max(1))).collect()
    };
    match wish.show {
        Show::Fractal => vec![],
        Show::Tesseract => plain(scene::tesseract(1.0)),
        Show::Lights => plain(scene::lights(1.0)),
        Show::Beams => {
            let total: u64 = p.beams.iter().map(|b| b.samples).sum::<u64>().max(1);
            let share = |b: u64| (300_000.0 * b as f64 / total as f64).ceil() as u64;
            plain(
                p.beams
                    .iter()
                    .flat_map(|b| {
                        let beam = Beam::new(&b.seed, b.shape.clone());
                        (0..share(b.samples)).map(move |n| beam.sample(n)).collect::<Vec<_>>()
                    })
                    .collect(),
            )
        }
        Show::Orbit { beam, sample } => {
            let Some(b) = p.beams.get(beam as usize) else { return vec![] };
            let c = Beam::new(&b.seed, b.shape.clone()).sample(sample);
            let f = &p.fractal;
            let fate = classify(c, f.bailout * f.bailout, f.max_iterations, &mut vec![]);
            let escape = if let Fate::Escaped(n) = fate { n } else { f.max_iterations };
            let mut path = Vec::new();
            // The point where it leaves is shown too
            replay(c, c, 1, escape.min(2000) + 1, |_, z| path.push(z));
            // Its own colour may be black, which would not help
            let escape = wish.scene_escape.max(1);
            let mut out = Vec::new();
            for w in path.windows(2) {
                // Faint lines between bright points
                out.extend((1..40).map(|t| {
                    let t = t as f64 / 40.0;
                    (std::array::from_fn(|i| w[0][i] + (w[1][i] - w[0][i]) * t), escape)
                }));
            }
            for z in path {
                out.extend(std::iter::repeat_n((z, escape), 40));
            }
            out
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wish() -> Wish {
        let text = std::fs::read_to_string("../../projects/bokeh.toml").unwrap();
        let mut project = Project::from_toml(&text).unwrap();
        project.fractal.max_iterations = 2000;
        project.views.remove(0);
        project.views[0].width = 60;
        project.views[0].height = 50;
        project.beams[0].samples = 40_000;
        let mut second = project.beams[0].clone();
        second.seed = "another".into();
        second.samples = 10_000;
        project.beams.push(second);
        Wish {
            project,
            show: Show::Fractal,
            scene_escape: 1000,
            gpu: false,
            paused: false,
            exposure: 1.0,
            clip: 0.1,
            channel: None,
        }
    }

    /// The finished picture, and how the headless renderer would show it.
    fn check(engine: &Engine, w: &Wish) {
        engine.wish(w.clone());
        let mut r = Renderer::new(w.project.clone()).unwrap();
        let mut landed = 0;
        for (beam, b) in (0..).zip(&w.project.beams) {
            landed += r.expose(Range { beam, start: 0, count: b.samples }).unwrap().landed;
        }
        let e = &r.exposures()[0];
        let want = develop(&e.counts, white_level(&e.counts, w.clip), w.exposure);
        let begun = Instant::now();
        loop {
            let p = engine.picture(0).unwrap_or_default();
            if p.landed == landed && p.drawn == p.known && p.rgb == want {
                assert_eq!(p.samples[0], p.samples[1]);
                return;
            }
            assert!(begun.elapsed() < Duration::from_secs(20), "{} of {landed}", p.landed);
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn finished_pictures_equal_the_headless_render_after_any_change() {
        let engine = Engine::new(|| ());
        let mut w = wish();
        check(&engine, &w);
        // Only the camera: the same orbits
        w.project.views[0].camera4.position[0] += 0.3;
        check(&engine, &w);
        w.exposure = 3.0;
        check(&engine, &w);
        // Another size, other colours, then another beam
        w.project.views[0].width = 90;
        w.project.emulsion[1].rgb = [2.0, 0.0, 1.0];
        check(&engine, &w);
        // Changes in quick succession
        for _ in 0..20 {
            w.project.views[0].camera3.position[0] += 0.01;
            w.project.fractal.max_iterations += 1;
            engine.wish(w.clone());
            std::thread::sleep(Duration::from_millis(3));
        }
        check(&engine, &w);
        w.show = Show::Tesseract;
        engine.wish(w.clone());
        w.show = Show::Fractal;
        check(&engine, &w);
    }

    #[test]
    fn every_debug_scene_shows_something() {
        let engine = Engine::new(|| ());
        let mut seen = 0;
        let w = wish();
        let beams: Vec<_> =
            w.project.beams.iter().map(|b| Beam::new(&b.seed, b.shape.clone())).collect();
        let known = find(&w.project, &beams, Range { beam: 0, start: 0, count: 5000 }).0;
        let long = known.iter().max_by_key(|k| k.escape).unwrap().sample;
        for show in
            [Show::Beams, Show::Orbit { beam: 0, sample: long }, Show::Tesseract, Show::Lights]
        {
            let mut w = wish();
            w.show = show;
            engine.wish(w);
            let begun = Instant::now();
            let p = loop {
                if let Some(p) = engine.picture(seen).filter(|p| p.landed > 0) {
                    break p;
                }
                assert!(begun.elapsed() < Duration::from_secs(20), "{show:?}");
                std::thread::sleep(Duration::from_millis(5));
            };
            seen = p.number;
            assert!(p.rgb.iter().any(|v| *v > 0), "{show:?}");
        }
    }
}
