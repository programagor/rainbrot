//! Runs the whole pipeline over ranges of samples.

use crate::beam::Beam;
use crate::camera::{Camera, CameraDef};
use crate::canvas::{Canvas, Exposure, Header, Range};
use crate::emulsion::{Emulsion, Energy};
use crate::fixed::Fixed;
use crate::kernel::{Orbit, classify, replay, step, Fate, Quat, Real, CHECKPOINT_EVERY};
use crate::lens::{scatter2, scatter3, Pattern};
use crate::project::{Precision, Project};
use crate::rng::{photon_key, random_round, Draw, PhotonRng};
use rayon::prelude::*;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    pub samples: u64,
    pub escaped: u64,
    pub repeats: u64,
    /// Orbits still undecided at the iteration cap. They are not drawn.
    pub capped: u64,
    /// Z points of escaping orbits, whether or not they hit a canvas.
    pub points: u64,
    /// Tertiary photons that landed on a canvas.
    pub landed: u64,
    /// Escaped orbits by power of ten of escape time.
    pub by_decade: [u64; 20],
}

impl Stats {
    /// Counts one escaping orbit.
    pub fn count_escape(&mut self, escape: u64) {
        self.escaped += 1;
        self.by_decade[escape.ilog10() as usize] += 1;
        self.points += escape.saturating_sub(2);
    }

    pub fn add(mut self, o: &Stats) -> Stats {
        self.samples += o.samples;
        self.escaped += o.escaped;
        self.repeats += o.repeats;
        self.capped += o.capped;
        self.points += o.points;
        self.landed += o.landed;
        for (a, b) in self.by_decade.iter_mut().zip(o.by_decade) {
            *a += b;
        }
        self
    }
}

/// An escaping orbit, which can be drawn again without another search.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Known {
    pub beam: u32,
    pub sample: u64,
    pub c: [f64; 4],
    pub escape: u64,
}

/// Searches a range of samples without drawing. Returns, in order, the escaping
/// orbits that have points to draw.
pub fn find(project: &Project, beams: &[Beam], range: Range) -> (Vec<Known>, Stats) {
    match project.fractal.precision {
        Precision::F32 => find_as::<f32>(project, beams, range),
        Precision::F64 => find_as::<f64>(project, beams, range),
        Precision::Fixed128 => find_as::<Fixed<2>>(project, beams, range),
        Precision::Fixed256 => find_as::<Fixed<4>>(project, beams, range),
        Precision::Fixed512 => find_as::<Fixed<8>>(project, beams, range),
    }
}

fn find_as<T: Real>(project: &Project, beams: &[Beam], range: Range) -> (Vec<Known>, Stats) {
    let f = &project.fractal;
    let sampler = &beams[range.beam as usize];
    let found: Vec<(Vec<Known>, Stats)> = (range.start..range.start + range.count)
        .into_par_iter()
        .fold(Default::default, |(mut known, mut stats): (Vec<Known>, Stats), sample| {
            let c = sampler.sample(sample);
            stats.samples += 1;
            match Orbit::new(c.map(T::from_f64)).run(
                f.bailout * f.bailout,
                f.max_iterations,
                u64::MAX,
                |_| (),
            ) {
                Some(Fate::Escaped(escape)) => {
                    stats.count_escape(escape);
                    if escape > 2 {
                        known.push(Known { beam: range.beam, sample, c, escape });
                    }
                }
                Some(Fate::Repeats) => stats.repeats += 1,
                _ => stats.capped += 1,
            }
            (known, stats)
        })
        .collect();
    let mut all = (Vec::new(), Stats::default());
    for (known, stats) in found {
        all.0.extend(known);
        all.1 = all.1.add(&stats);
    }
    all
}

struct Film {
    camera4: Camera<4>,
    camera3: Camera<3>,
    canvas: Canvas,
    /// Pixels per unit.
    scale: f64,
    /// Scatter tables, for the cameras that have a lens.
    ball: Option<&'static Pattern>,
    disk: Option<&'static Pattern>,
    ripple4: f64,
    ripple3: f64,
}

impl Film {
    /// The pixel a point on the 2D sensor falls in. y points up.
    #[inline(always)]
    fn pixel(&self, p: [f64; 2]) -> Option<(u32, u32)> {
        let x = p[0] * self.scale + self.canvas.width as f64 * 0.5;
        let y = self.canvas.height as f64 * 0.5 - p[1] * self.scale;
        (x >= 0.0 && y >= 0.0 && x < self.canvas.width as f64 && y < self.canvas.height as f64)
            .then_some((x as u32, y as u32))
    }
}

pub struct Renderer {
    project: Project,
    beams: Vec<Beam>,
    emulsion: Emulsion,
    photon_key: [u32; 8],
    films: Vec<Film>,
    ranges: Vec<Range>,
}

/// Samples handled by one task. Affects speed only, never the result.
const CHUNK: u64 = 4096;

impl Renderer {
    pub fn new(project: Project) -> Result<Self, String> {
        project.check()?;
        let films = project
            .views
            .iter()
            .map(|v| {
                let ripple = |c: &CameraDef| c.lens.as_ref().map_or(0.0, |l| l.ripple);
                Ok(Film {
                    camera4: Camera::new(&v.camera4, "rijk")?,
                    camera3: Camera::new(&v.camera3, "xyz")?,
                    ball: v.camera4.lens.as_ref().map(|_| Pattern::get(3)),
                    disk: v.camera3.lens.as_ref().map(|_| Pattern::get(2)),
                    ripple4: ripple(&v.camera4),
                    ripple3: ripple(&v.camera3),
                    canvas: Canvas::new(v.width, v.height),
                    scale: v.height as f64 / v.span,
                })
            })
            .collect::<Result<_, String>>()?;
        Ok(Self {
            beams: project.beams.iter().map(|b| Beam::new(&b.seed, b.shape.clone())).collect(),
            emulsion: Emulsion::new(&project.emulsion)?,
            photon_key: photon_key(&project.photons.seed),
            films,
            ranges: vec![],
            project,
        })
    }

    /// Adds one range of samples to the canvases. Refuses samples already done.
    pub fn expose(&mut self, range: Range) -> Result<Stats, String> {
        if range.beam as usize >= self.beams.len() {
            return Err(format!("there is no beam {}", range.beam));
        }
        self.ranges =
            crate::canvas::join_ranges([self.ranges.clone(), vec![range]].concat())?;
        Ok(match self.project.fractal.precision {
            Precision::F32 => self.run::<f32>(range),
            Precision::F64 => self.run::<f64>(range),
            Precision::Fixed128 => self.run::<Fixed<2>>(range),
            Precision::Fixed256 => self.run::<Fixed<4>>(range),
            Precision::Fixed512 => self.run::<Fixed<8>>(range),
        })
    }

    pub fn exposures(&self) -> Vec<Exposure> {
        self.films
            .iter()
            .enumerate()
            .map(|(view, film)| Exposure {
                header: Header {
                    project: self.project.id(),
                    view: view as u32,
                    width: film.canvas.width,
                    height: film.canvas.height,
                    ranges: self.ranges.clone(),
                },
                counts: film.canvas.counts(),
            })
            .collect()
    }

    fn run<T: Real>(&self, range: Range) -> Stats {
        let chunks = range.count.div_ceil(CHUNK);
        (0..chunks)
            .into_par_iter()
            .map_init(Vec::new, |checkpoints, chunk| {
                let start = range.start + chunk * CHUNK;
                let end = (start + CHUNK).min(range.start + range.count);
                let mut stats = Stats::default();
                for sample in start..end {
                    self.one_sample::<T>(range.beam, sample, checkpoints, &mut stats);
                }
                stats
            })
            .reduce(Stats::default, |a, b| a.add(&b))
    }

    fn one_sample<T: Real>(
        &self,
        beam: u32,
        sample: u64,
        checkpoints: &mut Vec<Quat<T>>,
        stats: &mut Stats,
    ) {
        let c = self.beams[beam as usize].sample(sample).map(T::from_f64);
        let f = &self.project.fractal;
        stats.samples += 1;
        let escape = match classify(c, f.bailout * f.bailout, f.max_iterations, checkpoints) {
            Fate::Escaped(n) => n,
            Fate::Repeats => {
                stats.repeats += 1;
                return;
            }
            Fate::Capped => {
                stats.capped += 1;
                return;
            }
        };
        stats.count_escape(escape);
        stats.landed += self.draw_orbit(beam, sample, c, escape, checkpoints);
    }

    /// Photons of one escaping orbit. Returns how many landed.
    fn draw_orbit<T: Real>(
        &self,
        beam: u32,
        sample: u64,
        c: Quat<T>,
        escape: u64,
        checkpoints: &[Quat<T>],
    ) -> u64 {
        // Drawn points are Z_2 up to the last one inside the bailout. Z_1 = c is
        // left out, since it would only draw the shape of the beam.
        let energy = self.energy(escape);
        if escape <= 2 || energy.rgb == [0.0; 3] {
            return 0;
        }
        let rng = PhotonRng::new(&self.photon_key, beam, sample);
        let segment = |m: usize| {
            let from = 1 + m as u64 * CHECKPOINT_EVERY;
            let to = (from + CHECKPOINT_EVERY).min(escape);
            let mut landed = 0;
            replay(c, checkpoints[m], from, to, |n, z| {
                if n >= 2 {
                    landed += self.expose_point(&rng, n, z.map(T::to_f64), &energy);
                }
            });
            landed
        };
        let segments = (escape - 1).div_ceil(CHECKPOINT_EVERY) as usize;
        if segments == 1 {
            segment(0)
        } else {
            (0..segments).into_par_iter().map(segment).sum()
        }
    }

    /// Draws orbits that `find` returned for the same beams and fractal. Returns
    /// how many photons landed.
    pub fn draw(&self, orbits: &[Known]) -> u64 {
        match self.project.fractal.precision {
            Precision::F32 => self.draw_known::<f32>(orbits),
            Precision::F64 => self.draw_known::<f64>(orbits),
            Precision::Fixed128 => self.draw_known::<Fixed<2>>(orbits),
            Precision::Fixed256 => self.draw_known::<Fixed<4>>(orbits),
            Precision::Fixed512 => self.draw_known::<Fixed<8>>(orbits),
        }
    }

    fn draw_known<T: Real>(&self, orbits: &[Known]) -> u64 {
        let one = |k: &Known| {
            let c = k.c.map(T::from_f64);
            let mut checkpoints = vec![c];
            let mut z = c;
            for n in 1..k.escape.saturating_sub(1) {
                if k.escape <= CHECKPOINT_EVERY {
                    break;
                }
                z = step(z, c);
                if n % CHECKPOINT_EVERY == 0 {
                    checkpoints.push(z);
                }
            }
            self.draw_orbit(k.beam, k.sample, c, k.escape, &checkpoints)
        };
        orbits.par_iter().with_min_len(16).map(one).sum()
    }

    /// Empties the canvases.
    pub fn clear(&mut self) {
        self.films.iter().for_each(|f| f.canvas.clear());
        self.ranges.clear();
    }

    /// Debug: sends hand-made 4D points through everything after the kernel, as
    /// if each belonged to an orbit with the given escape time.
    pub fn expose_scene(&self, points: &[([f64; 4], u64)]) -> u64 {
        points
            .par_iter()
            .enumerate()
            .map(|(n, (z, escape))| {
                let rng = PhotonRng::new(&self.photon_key, u32::MAX, n as u64);
                self.expose_point(&rng, 0, *z, &self.energy(*escape))
            })
            .sum()
    }

    /// The emulsion's answer, with the tertiary gain already in the colours.
    fn energy(&self, escape: u64) -> Energy {
        let mut e = self.emulsion.energy(escape);
        e.rgb = e.rgb.map(|v| v * self.project.photons.tertiary_gain);
        e
    }

    /// One Z point through both cameras. Returns the photons that landed.
    #[inline(always)]
    fn expose_point(&self, rng: &PhotonRng, n: u64, z: [f64; 4], energy: &Energy) -> u64 {
        let gain = self.project.photons.secondary_gain;
        let secondaries = random_round(gain, rng.draw(Draw::SecondaryCount, n, 0, 0)[0]);
        self.films.iter().map(|f| f.expose(rng, n, z, energy, secondaries)).sum()
    }
}

impl Film {
    #[inline(always)]
    fn expose(
        &self,
        rng: &PhotonRng,
        n: u64,
        z: [f64; 4],
        energy: &Energy,
        secondaries: u64,
    ) -> u64 {
        let Some([x, y, w, blur4]) = self.camera4.see(z) else { return 0 };
        let Some(ball) = self.ball else {
            // Every secondary is in the same place, so look at it only once
            let Some(place) = self.camera3.see([x, y, w]) else { return 0 };
            return (0..secondaries).map(|s| self.develop(rng, n, s as u32, place, energy)).sum();
        };
        let ripple = self.ripple4 * energy.wavelength;
        let mut landed = 0;
        for s in 0..secondaries as u32 {
            let d = scatter3(ball, blur4, ripple, rng.draw(Draw::SecondaryPlace, n, s, 0));
            if let Some(place) = self.camera3.see([x + d[0], y + d[1], w + d[2]]) {
                landed += self.develop(rng, n, s, place, energy);
            }
        }
        landed
    }

    /// Turns one secondary photon into tertiary photons on the canvas. `place`
    /// is its sharp position on the 2D sensor and its blur radius.
    #[inline(always)]
    fn develop(&self, rng: &PhotonRng, n: u64, s: u32, place: [f64; 3], energy: &Energy) -> u64 {
        let [x, y, blur] = place;
        let ripple = self.ripple3 * energy.wavelength;
        // Skip secondaries whose photons all miss, before making the photons
        let reach = if self.disk.is_some() { Pattern::reach(blur, ripple) } else { 0.0 };
        let half = |cells: u32| 0.5 * cells as f64 / self.scale + reach;
        if !(x.abs() <= half(self.canvas.width) && y.abs() <= half(self.canvas.height)) {
            return 0;
        }
        let bits = rng.draw(Draw::TertiaryCount, n, s, 0);
        let mut landed = 0;
        for (ch, what) in
            [Draw::TertiaryPlaceRed, Draw::TertiaryPlaceGreen, Draw::TertiaryPlaceBlue]
                .into_iter()
                .enumerate()
        {
            let photons = random_round(energy.rgb[ch], bits[ch]);
            let Some(disk) = self.disk else {
                if let (Some((px, py)), true) = (self.pixel([x, y]), photons > 0) {
                    self.canvas.add(px, py, ch, photons);
                    landed += photons;
                }
                continue;
            };
            for t in 0..photons as u32 {
                let d = scatter2(disk, blur, ripple, rng.draw(what, n, s, t));
                if let Some((px, py)) = self.pixel([x + d[0], y + d[1]]) {
                    self.canvas.add(px, py, ch, 1);
                    landed += 1;
                }
            }
        }
        landed
    }
}
