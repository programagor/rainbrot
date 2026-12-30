//! The CPU's share of the work. Worker threads draw c values, decide the short
//! orbits and some of the long ones, and cut escaping orbits into small pieces for
//! the GPU to draw. Who does what depends on timing, but the result does not.

use crate::{split_gain, words, GpuReal, PhotonSlot, RUNNING};
use rainbrot_core::beam::Beam;
use rainbrot_core::canvas::Range;
use rainbrot_core::emulsion::Emulsion;
use rainbrot_core::kernel::{step, Fate, Orbit, CHECKPOINT_EVERY};
use rainbrot_core::project::Project;
use rainbrot_core::render::{Known, Stats};
use rainbrot_core::rng::{photon_key, PhotonRng};
use std::collections::VecDeque;
use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::Duration;

/// Orbits shorter than this are always decided on the CPU, right after their c
/// is drawn. Most of the longer ones never escape.
const SHORT: u64 = 4096;
/// Samples in one job.
const CHUNK: u64 = 4096;
/// Steps in one job, so that a worker is soon free for something more urgent.
const SLICE: u64 = 1 << 18;
/// Most points in a piece that goes to the GPU, and the most work it should be, in
/// the shader's units. Equal pieces keep the GPU's threads equally busy.
const PIECE: u64 = 1024;
const PIECE_WORK: f64 = 8192.0;
/// Most pieces cut from one stretch in a job.
const MOST: u64 = 4096;
/// Pieces kept ready for the GPU.
const READY: usize = 3 * crate::QUEUE as usize;
/// Checkpoints kept for one orbit. Longer orbits keep every second one, then
/// every fourth, and so on.
const MAX_CHECKPOINTS: usize = 64;

/// The parts of the project that turn sample numbers into work.
#[derive(Clone)]
pub struct Host {
    pub project: Project,
    pub beams: Vec<Beam>,
    emulsion: Emulsion,
    photon_key: [u32; 8],
}

/// A long orbit that is not decided yet.
pub struct Tracked<T> {
    sample: u64,
    pub orbit: Orbit<T>,
    checkpoints: Vec<[T; 4]>,
    /// One checkpoint is kept for every `spacing` that pass by.
    spacing: u64,
    seen: u64,
}

impl<T: Copy> Tracked<T> {
    /// Adds the next checkpoint, and thins them out when there are too many.
    pub fn keep(&mut self, z: [T; 4]) {
        if self.seen % self.spacing == 0 {
            self.checkpoints.push(z);
            if self.checkpoints.len() > MAX_CHECKPOINTS {
                let mut at = 0;
                self.checkpoints.retain(|_| {
                    at += 1;
                    at % 2 == 1
                });
                self.spacing *= 2;
            }
        }
        self.seen += 1;
    }
}

/// Part of an escaping orbit that still has to be cut up. `start` is its first
/// piece, and the orbit goes on to point `to`.
struct Stretch<T> {
    start: PhotonSlot<T>,
    from: u64,
    to: u64,
    escapes: bool,
    /// Points per piece.
    piece: u64,
}

impl Host {
    pub fn new(project: Project) -> Result<Self, String> {
        Ok(Self {
            beams: project.beams.iter().map(|b| Beam::new(&b.seed, b.shape.clone())).collect(),
            emulsion: Emulsion::new(&project.emulsion)?,
            photon_key: photon_key(&project.photons.seed),
            project,
        })
    }

    /// Counts a decided orbit, and hands over the stretches to draw.
    fn settle<T: GpuReal>(
        &self,
        beam: u32,
        t: &Tracked<T>,
        fate: Fate,
        stats: &mut Stats,
        draw: impl FnMut(Stretch<T>),
    ) {
        let escape = match fate {
            Fate::Escaped(n) => n,
            Fate::Repeats => return stats.repeats += 1,
            Fate::Capped => return stats.capped += 1,
        };
        stats.count_escape(escape);
        self.stretches(beam, t, escape, draw);
    }

    /// The stretches of an escaping orbit.
    fn stretches<T: GpuReal>(
        &self,
        beam: u32,
        t: &Tracked<T>,
        escape: u64,
        mut draw: impl FnMut(Stretch<T>),
    ) {
        let energy = self.emulsion.energy(escape);
        if escape <= 2 || energy.rgb == [0.0; 3] || self.project.photons.secondary_gain == 0.0 {
            return;
        }
        // What the shader charges for a point, if every photon lands
        let photons = energy.rgb.iter().sum::<f64>() * self.project.photons.tertiary_gain;
        let secondaries = self.project.photons.secondary_gain * self.project.views.len() as f64;
        let work = 1.0 + secondaries * (6.0 + 2.0 * photons);
        let piece = ((PIECE_WORK / work) as u64).clamp(1, PIECE);
        let gain = energy.rgb.map(|v| split_gain(v * self.project.photons.tertiary_gain));
        let start = PhotonSlot {
            c: t.orbit.c,
            z: t.orbit.c,
            n: [0; 2],
            end: [0; 2],
            key: PhotonRng::new(&self.photon_key, beam, t.sample).key,
            view: 0,
            secondary: 0,
            whole: gain.map(|g| g.0),
            chance: gain.map(|g| g.1),
            wavelength: energy.wavelength as f32,
            status: RUNNING,
            escapes: 0,
            pad: 0,
        };
        let every = t.spacing * CHECKPOINT_EVERY;
        for (m, z) in t.checkpoints.iter().enumerate() {
            let from = 1 + m as u64 * every;
            if from >= escape {
                break;
            }
            let last = m + 1 == t.checkpoints.len();
            let to = if last { escape } else { (from + every).min(escape) };
            let start = PhotonSlot { z: *z, ..start };
            draw(Stretch { start, from, to, escapes: to == escape, piece });
        }
    }
}

/// Cuts pieces off a stretch, up to `SLICE` steps or `MOST` pieces. Returns the rest.
fn cut<T: GpuReal>(mut s: Stretch<T>, out: &mut Vec<PhotonSlot<T>>) -> Option<Stretch<T>> {
    let stop = s.to.min(s.from + SLICE.min(MOST * s.piece));
    while s.from < stop {
        let end = (s.from + s.piece).min(s.to);
        let last = end == s.to;
        out.push(PhotonSlot {
            n: words(s.from),
            end: words(end),
            escapes: (last && s.escapes) as u32,
            ..s.start
        });
        if !last {
            for _ in s.from..end {
                s.start.z = step(s.start.z, s.start.c);
            }
        }
        s.from = end;
    }
    (s.from < s.to).then_some(s)
}

/// What the workers and the GPU's thread pass to each other.
pub struct Shared<T> {
    range: Range,
    pub workers: usize,
    /// Undecided orbits to collect before drawing more samples can wait.
    enough_long: usize,
    state: Mutex<State<T>>,
    news: Condvar,
}

pub struct State<T> {
    first: u64,
    next: u64,
    end: u64,
    pub long: VecDeque<Tracked<T>>,
    stretches: VecDeque<Stretch<T>>,
    /// Pieces ready for the GPU.
    pub fine: VecDeque<PhotonSlot<T>>,
    pub stats: Stats,
    /// Workers in the middle of a job.
    working: usize,
    stop: bool,
    pub failed: bool,
}

impl<T> State<T> {
    pub fn done(&self) -> u64 {
        self.next - self.first
    }

    /// Whether every sample has been started.
    pub fn no_more_samples(&self) -> bool {
        self.next == self.end
    }

    pub fn finished(&self) -> bool {
        self.no_more_samples()
            && self.working == 0
            && self.long.is_empty()
            && self.stretches.is_empty()
            && self.fine.is_empty()
    }
}

enum Job<T> {
    Samples(std::ops::Range<u64>),
    Cut(Vec<Stretch<T>>),
    Long(Tracked<T>),
}

/// Tells everyone to stop when it goes away.
pub struct Stop<'a, T>(&'a Shared<T>);

impl<T> Drop for Stop<'_, T> {
    fn drop(&mut self) {
        self.0.lock().stop = true;
        self.0.news.notify_all();
    }
}

/// Reports a worker that panics, so that nobody waits for it.
struct Alarm<'a, T>(&'a Shared<T>);

impl<T> Drop for Alarm<'_, T> {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.0.lock().failed = true;
            self.0.news.notify_all();
        }
    }
}

impl<T> Shared<T> {
    pub fn new(range: Range, slots: usize, gpu_orbits: bool) -> Self {
        let workers = std::thread::available_parallelism().map_or(4, |n| n.get());
        Self {
            range,
            workers,
            enough_long: if gpu_orbits { 2 * slots } else { 4 * workers },
            state: Mutex::new(State {
                first: range.start,
                next: range.start,
                end: range.start + range.count,
                long: VecDeque::new(),
                stretches: VecDeque::new(),
                fine: VecDeque::new(),
                stats: Stats::default(),
                working: 0,
                stop: false,
                failed: false,
            }),
            news: Condvar::new(),
        }
    }

    pub fn lock(&self) -> MutexGuard<'_, State<T>> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Waits for news, but not for long.
    pub fn wait(&self, guard: MutexGuard<'_, State<T>>) {
        drop(self.news.wait_timeout(guard, Duration::from_millis(20)));
    }

    pub fn changed(&self) {
        self.news.notify_all();
    }

    pub fn stop_on_drop(&self) -> Stop<'_, T> {
        Stop(self)
    }
}

impl<T: GpuReal> Shared<T> {
    /// Nothing to search, only these orbits to draw.
    pub fn for_known(host: &Host, orbits: &[Known], slots: usize) -> Self {
        let new = Self::new(Range { beam: 0, start: 0, count: 0 }, slots, false);
        let mut stretches = VecDeque::new();
        for k in orbits {
            let c = k.c.map(T::from_f64);
            let t = Tracked {
                sample: k.sample,
                orbit: Orbit::new(c),
                checkpoints: vec![c],
                spacing: 1,
                seen: 1,
            };
            host.stretches(k.beam, &t, k.escape, |s| stretches.push_back(s));
        }
        new.lock().stretches = stretches;
        new
    }

    /// Takes in orbits that the GPU decided.
    pub fn decided(&self, host: &Host, orbits: Vec<(Tracked<T>, Fate)>) {
        let mut stats = Stats::default();
        let mut stretches = Vec::new();
        for (t, fate) in &orbits {
            host.settle(self.range.beam, t, *fate, &mut stats, |s| stretches.push(s));
        }
        let mut now = self.lock();
        now.stats = std::mem::take(&mut now.stats).add(&stats);
        now.stretches.extend(stretches);
        drop(now);
        self.changed();
    }

    fn pick(&self, now: &mut State<T>) -> Option<Job<T>> {
        let hungry = now.fine.len() < READY;
        if hungry && !now.stretches.is_empty() {
            let mut steps = 0;
            let mut some = Vec::new();
            while steps < SLICE {
                let Some(s) = now.stretches.pop_front() else { break };
                steps += s.to - s.from;
                some.push(s);
            }
            return Some(Job::Cut(some));
        }
        if hungry && now.next < now.end && now.long.len() < self.enough_long {
            let from = now.next;
            now.next = (from + CHUNK).min(now.end);
            return Some(Job::Samples(from..now.next));
        }
        now.long.pop_front().map(Job::Long)
    }

    /// What each worker thread does until it is told to stop.
    pub fn work(&self, host: &Host) {
        let _alarm = Alarm(self);
        let f = &host.project.fractal;
        let bailout2 = f.bailout * f.bailout;
        let cap = f.max_iterations;
        let mut now = self.lock();
        loop {
            if now.stop {
                return;
            }
            let Some(job) = self.pick(&mut now) else {
                now = self.news.wait(now).unwrap_or_else(|e| e.into_inner());
                continue;
            };
            now.working += 1;
            drop(now);

            let mut stats = Stats::default();
            let (mut long, mut rest, mut fine) = (Vec::new(), Vec::new(), Vec::new());
            match job {
                Job::Samples(samples) => {
                    for sample in samples {
                        let c = host.beams[self.range.beam as usize].sample(sample);
                        let mut orbit = Orbit::new(c.map(T::from_f64));
                        let fate = orbit.run(bailout2, cap, SHORT, |_| ());
                        stats.samples += 1;
                        if matches!(fate, Some(Fate::Repeats)) {
                            stats.repeats += 1;
                            continue;
                        }
                        let t = Tracked {
                            sample,
                            orbit,
                            checkpoints: vec![orbit.c],
                            spacing: 1,
                            seen: 1,
                        };
                        match fate {
                            None => long.push(t),
                            Some(fate) => {
                                host.settle(self.range.beam, &t, fate, &mut stats, |s| {
                                    rest.extend(cut(s, &mut fine))
                                })
                            }
                        }
                    }
                }
                Job::Cut(some) => {
                    rest.extend(some.into_iter().filter_map(|s| cut(s, &mut fine)));
                }
                Job::Long(mut t) => {
                    let mut orbit = t.orbit;
                    let fate = orbit.run(bailout2, cap, SLICE, |z| t.keep(z));
                    t.orbit = orbit;
                    match fate {
                        None => long.push(t),
                        Some(fate) => {
                            host.settle(self.range.beam, &t, fate, &mut stats, |s| rest.push(s))
                        }
                    }
                }
            }

            now = self.lock();
            now.working -= 1;
            now.stats = std::mem::take(&mut now.stats).add(&stats);
            now.fine.extend(fine);
            // Unfinished work goes first, so that little is in progress at a time
            for t in long {
                if t.orbit.n > SHORT + 1 {
                    now.long.push_front(t);
                } else {
                    now.long.push_back(t);
                }
            }
            for s in rest {
                now.stretches.push_front(s);
            }
            self.changed();
        }
    }
}
