//! Runs the whole pipeline over ranges of samples.

use crate::beam::Beam;
use crate::camera::Camera;
use crate::canvas::{Canvas, Exposure, Header, Range};
use crate::emulsion::Emulsion;
use crate::fixed::Fixed;
use crate::kernel::{classify, replay, Fate, Quat, Real, CHECKPOINT_EVERY};
use crate::project::{Precision, Project};
use crate::rng::{key_from_seed, random_round, Draw, PhotonRng};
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

struct Film {
    camera4: Camera<4>,
    camera3: Camera<3>,
    canvas: Canvas,
    /// Pixels per unit.
    scale: f64,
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
                Ok(Film {
                    camera4: Camera::new(&v.camera4, "rijk")?,
                    camera3: Camera::new(&v.camera3, "xyz")?,
                    canvas: Canvas::new(v.width, v.height),
                    scale: v.height as f64 / v.span,
                })
            })
            .collect::<Result<_, String>>()?;
        Ok(Self {
            beams: project.beams.iter().map(|b| Beam::new(&b.seed, b.shape.clone())).collect(),
            emulsion: Emulsion::new(&project.emulsion)?,
            photon_key: key_from_seed("rainbrot 2026 photons", &project.photons.seed),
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
        stats.escaped += 1;
        stats.by_decade[escape.ilog10() as usize] += 1;
        // Drawn points are Z_2 up to the last one inside the bailout. Z_1 = c is
        // left out, since it would only draw the shape of the beam.
        let points = escape.saturating_sub(2);
        stats.points += points;
        let gains = self.emulsion.rgb(escape).map(|v| v * self.project.photons.tertiary_gain);
        if points == 0 || gains == [0.0; 3] {
            return;
        }
        let rng = PhotonRng::new(&self.photon_key, beam, sample);
        let segment = |m: usize| {
            let from = 1 + m as u64 * CHECKPOINT_EVERY;
            let to = (from + CHECKPOINT_EVERY).min(escape);
            let mut landed = 0;
            replay(c, checkpoints[m], from, to, |n, z| {
                if n >= 2 {
                    landed += self.expose_point(&rng, n, z.map(T::to_f64), gains);
                }
            });
            landed
        };
        let segments = (escape - 1).div_ceil(CHECKPOINT_EVERY) as usize;
        stats.landed += if segments == 1 {
            segment(0)
        } else {
            (0..segments).into_par_iter().map(segment).sum()
        };
    }

    /// One Z point through both cameras. Returns the photons that landed.
    #[inline(always)]
    fn expose_point(&self, rng: &PhotonRng, n: u64, z: [f64; 4], gains: [f64; 3]) -> u64 {
        let gain2 = self.project.photons.secondary_gain;
        let secondaries = random_round(gain2, rng.draw(Draw::SecondaryCount, n, 0, 0)[0]);
        let mut landed = 0;
        for film in &self.films {
            // No blur yet, so every secondary lands in the same place, and a
            // point outside the view can be dropped before making photons.
            let (p3, _depth4) = film.camera4.project(z);
            let (p2, _depth3) = film.camera3.project(p3);
            let Some((x, y)) = film.pixel(p2) else { continue };
            let mut photons = [0u64; 3];
            for s in 0..secondaries {
                let bits = rng.draw(Draw::TertiaryCount, n, s as u32, 0);
                for ch in 0..3 {
                    photons[ch] += random_round(gains[ch], bits[ch]);
                }
            }
            for ch in 0..3 {
                if photons[ch] > 0 {
                    film.canvas.add(x, y, ch, photons[ch]);
                    landed += photons[ch];
                }
            }
        }
        landed
    }
}
