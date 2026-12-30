//! The GPU version of the renderer. It gives the same photons as the CPU core:
//! c values and colours are still worked out by the core, 64-bit orbits match it
//! bit for bit, and photon counts match exactly. Only the places where photons
//! land are rounded differently, as cameras and bokeh use 32-bit floats here.
//!
//! Work is cut into short rounds. Each pass has a fixed set of slots; a round
//! advances every slot by a limited amount, and the host then refills the slots
//! that finished. No GPU job runs long enough to trip the driver's timeout, and
//! an orbit can be as long as the project allows.

mod shader;

use bytemuck::{Pod, Zeroable};
use rainbrot_core::beam::Beam;
use rainbrot_core::camera::{Camera, CameraDef, Focus, Projection};
use rainbrot_core::canvas::{join_ranges, Exposure, Header, Range};
use rainbrot_core::emulsion::{Emulsion, Energy};
use rainbrot_core::kernel::{classify, Fate, Real, CHECKPOINT_EVERY};
use rainbrot_core::lens::Pattern;
use rainbrot_core::project::{Precision, Project};
use rainbrot_core::render::Stats;
use rainbrot_core::rng::{photon_key, PhotonRng};
use rayon::prelude::*;
use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// Orbits shorter than this are decided on the CPU. Nearly all are, and they are
/// not worth a trip to the GPU.
const SHORT: u64 = 256;
/// Samples the CPU looks at in one go.
const CHUNK: u64 = 1 << 18;
/// Checkpoints kept for one orbit. Longer orbits keep every second one, then
/// every fourth, and so on.
const MAX_CHECKPOINTS: usize = 64;
/// Most tertiary photons per secondary, in one channel. A secondary is never
/// split between rounds, so this bounds how far a round can overrun.
const MAX_TERTIARY: f64 = 20_000.0;

const RUNNING: u32 = 0;
const ESCAPED: u32 = 1;
const REPEATS: u32 = 2;
/// Marks a slot with nothing in it.
const EMPTY: u32 = 9;

/// A number type the shaders can hold.
pub trait GpuReal: Real + Pod {
    const DOUBLE: bool;
}
impl GpuReal for f32 {
    const DOUBLE: bool = false;
}
impl GpuReal for f64 {
    const DOUBLE: bool = true;
}

#[repr(C)]
#[derive(Clone, Copy)]
struct ClassifySlot<T> {
    c: [T; 4],
    z: [T; 4],
    saved: [T; 4],
    checkpoint: [T; 4],
    n: [u32; 2],
    status: u32,
    checkpoints: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct PhotonSlot<T> {
    c: [T; 4],
    z: [T; 4],
    n: [u32; 2],
    end: [u32; 2],
    key: [u32; 2],
    view: u32,
    secondary: u32,
    whole: [u32; 3],
    chance: [u32; 3],
    wavelength: f32,
    status: u32,
    landed: u32,
    pad: u32,
}

// Safety: both hold only numbers, and their sizes leave no padding: 4 words after
// 16 reals, and 18 words after 8 reals.
unsafe impl<T: Pod> Zeroable for ClassifySlot<T> {}
unsafe impl<T: Pod> Pod for ClassifySlot<T> {}
unsafe impl<T: Pod> Zeroable for PhotonSlot<T> {}
unsafe impl<T: Pod> Pod for PhotonSlot<T> {}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct CameraData {
    rotation: [[f32; 4]; 4],
    position: [f32; 4],
    projection: u32,
    lens: u32,
    focal_length: f32,
    distance: f32,
    aperture: f32,
    ripple: f32,
    pad: [u32; 2],
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct ViewData {
    camera4: CameraData,
    camera3: CameraData,
    scale: f32,
    first_cell: u32,
    width: u32,
    height: u32,
}

impl CameraData {
    fn new<const N: usize>(def: &CameraDef, axes: &str) -> Result<Self, String> {
        let cam = Camera::<N>::new(def, axes)?;
        let mut out = Self::zeroed();
        for r in 0..N {
            out.position[r] = cam.position[r] as f32;
            for i in 0..N {
                out.rotation[r][i] = cam.rotation[r][i] as f32;
            }
        }
        out.projection = match cam.projection {
            Projection::Orthographic => 0,
            Projection::Perspective => 1,
            Projection::Equidistant => 2,
            Projection::Stereographic => 3,
            Projection::MirrorBall => 4,
            Projection::EqualVolume => 5,
        };
        out.focal_length = cam.focal_length as f32;
        if let Some(l) = &cam.lens {
            out.lens = if l.focus == Focus::Shell { 1 } else { 2 };
            out.distance = l.distance as f32;
            out.aperture = l.aperture as f32;
            out.ripple = l.ripple as f32;
        }
        Ok(out)
    }
}

/// The certain part of a photon count, and the chance of one more in units of
/// 2^-32. Agrees with `random_round` for every random number.
fn split_gain(x: f64) -> (u32, u32) {
    let whole = x.floor();
    (whole as u32, ((x - whole) * 4_294_967_296.0).ceil() as u32)
}

fn words(n: u64) -> [u32; 2] {
    [n as u32, (n >> 32) as u32]
}

fn number(w: [u32; 2]) -> u64 {
    w[0] as u64 | (w[1] as u64) << 32
}

/// One pass: its pipeline, its slots, and how much to do in a round.
struct Pass {
    pipeline: wgpu::ComputePipeline,
    group: wgpu::BindGroup,
    slots: wgpu::Buffer,
    params: wgpu::Buffer,
    readback: wgpu::Buffer,
    /// Steps or photon work per slot per round, tuned to take about `ROUND`.
    amount: u32,
    limit: u32,
}

/// Where the time went in one pass, over all rounds so far.
#[derive(Clone, Copy, Debug, Default)]
pub struct PassTiming {
    pub time: Duration,
    pub rounds: u64,
    /// Slots in use, added up over the rounds.
    pub busy: u64,
}

impl PassTiming {
    fn add(&mut self, begun: Instant, busy: usize) {
        self.time += begun.elapsed();
        self.rounds += 1;
        self.busy += busy as u64;
    }
}

const ROUND: Duration = Duration::from_millis(60);

pub struct GpuRenderer {
    project: Project,
    beams: Vec<Beam>,
    emulsion: Emulsion,
    photon_key: [u32; 8],
    device: wgpu::Device,
    queue: wgpu::Queue,
    /// Name of the device, and whether it is a CPU pretending to be a GPU.
    pub name: String,
    pub is_software: bool,
    slots: u32,
    /// Time spent on orbits and on photons, including copies to and from the GPU.
    pub orbit_timing: PassTiming,
    pub photon_timing: PassTiming,
    classify: Pass,
    photons: Pass,
    canvas: wgpu::Buffer,
    ranges: Vec<Range>,
}

/// An orbit that is being classified.
struct Tracked<T> {
    sample: u64,
    checkpoints: Vec<[T; 4]>,
    /// One checkpoint is kept for every `spacing` that pass by.
    spacing: u64,
    seen: u64,
}

/// A piece of an escaping orbit that waits to be drawn.
struct Piece<T> {
    c: [T; 4],
    z: [T; 4],
    from: u64,
    to: u64,
    escapes: bool,
    key: [u32; 2],
    energy: Energy,
}

impl GpuRenderer {
    pub fn slots(&self) -> u32 {
        self.slots
    }

    /// `device` picks a GPU by part of its name. Without it, a real GPU is
    /// preferred over a software one. `slots` is how many orbits run at once.
    pub fn new(project: Project, device: Option<&str>, slots: u32) -> Result<Self, String> {
        project.check()?;
        let double = match project.fractal.precision {
            Precision::F32 => false,
            Precision::F64 => true,
            _ => return Err("the GPU renderer has no wide fixed-point kernels yet".into()),
        };
        let brightest = project.emulsion.iter().flat_map(|s| s.rgb).fold(0.0, f64::max);
        if brightest * project.photons.tertiary_gain > MAX_TERTIARY {
            return Err(format!(
                "on the GPU, tertiary gain times the brightest colour must be at most {MAX_TERTIARY}"
            ));
        }
        let slots = slots.max(1).next_multiple_of(64);
        pollster::block_on(Self::open(project, device, slots, double))
    }

    async fn open(
        project: Project,
        wanted: Option<&str>,
        slots: u32,
        double: bool,
    ) -> Result<Self, String> {
        let mut desc = wgpu::InstanceDescriptor::new_without_display_handle();
        desc.backends = wgpu::Backends::VULKAN;
        let mut adapters =
            wgpu::Instance::new(desc).enumerate_adapters(wgpu::Backends::VULKAN).await;
        adapters.sort_by_key(|a| match a.get_info().device_type {
            wgpu::DeviceType::DiscreteGpu => 0,
            wgpu::DeviceType::IntegratedGpu => 1,
            wgpu::DeviceType::VirtualGpu => 2,
            wgpu::DeviceType::Other => 3,
            wgpu::DeviceType::Cpu => 4,
        });
        let names: Vec<String> = adapters.iter().map(|a| a.get_info().name).collect();
        let adapter = adapters
            .into_iter()
            .find(|a| {
                let name = a.get_info().name.to_lowercase();
                wanted.is_none_or(|w| name.contains(&w.to_lowercase()))
            })
            .ok_or_else(|| format!("no matching Vulkan device; found {names:?}"))?;
        let info = adapter.get_info();
        let mut features = wgpu::Features::PASSTHROUGH_SHADERS;
        if double {
            features |= wgpu::Features::SHADER_F64;
        }
        if !adapter.features().contains(features) {
            return Err(format!("{} does not support 64-bit floats in shaders", info.name));
        }
        let (device, queue) = adapter
            .request_device(&wgpu::DeviceDescriptor {
                required_features: features,
                required_limits: adapter.limits(),
                ..Default::default()
            })
            .await
            .map_err(|e| e.to_string())?;

        // The views, with their canvases one after another in one buffer
        let mut cells = 0u64;
        let mut views = Vec::new();
        for v in &project.views {
            views.push(ViewData {
                camera4: CameraData::new::<4>(&v.camera4, "rijk")?,
                camera3: CameraData::new::<3>(&v.camera3, "xyz")?,
                scale: (v.height as f64 / v.span) as f32,
                first_cell: cells as u32,
                width: v.width,
                height: v.height,
            });
            cells += v.width as u64 * v.height as u64 * 3;
        }
        let most = device.limits().max_storage_buffer_binding_size.min(1 << 33);
        if cells * 8 > most {
            return Err(format!(
                "the canvases need {} MB, and {} allows {} MB",
                cells * 8 >> 20,
                info.name,
                most >> 20
            ));
        }

        let any_lens =
            project.views.iter().any(|v| v.camera4.lens.is_some() || v.camera3.lens.is_some());
        let (starts, shares) = if any_lens { pattern_tables() } else { (vec![0], vec![0]) };

        use wgpu::BufferUsages as U;
        let filled = |label, data: &[u8]| {
            let b = device.create_buffer(&wgpu::BufferDescriptor {
                label: Some(label),
                size: data.len() as u64,
                usage: U::STORAGE | U::COPY_DST,
                mapped_at_creation: false,
            });
            queue.write_buffer(&b, 0, data);
            b
        };
        let views = filled("views", bytemuck::cast_slice(&views));
        let starts = filled("row starts", bytemuck::cast_slice(&starts));
        let shares = filled("shares", bytemuck::cast_slice(&shares));
        let canvas = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("canvas"),
            size: cells * 8,
            usage: U::STORAGE | U::COPY_SRC,
            mapped_at_creation: false,
        });
        let real = if double { 8 } else { 4 };
        let pass = |label, source, slot_size: u64, extra: &[&wgpu::Buffer], amount, limit| {
            Pass::new(&device, label, &shader::compile(source, double)?, slot_size, slots, extra)
                .map(|p| Pass { amount, limit, ..p })
        };
        let classify =
            pass("classify", include_str!("classify.wgsl"), 16 * real + 16, &[], 1024, 1 << 20)?;
        let photons = pass(
            "photons",
            include_str!("photons.wgsl"),
            8 * real + 72,
            &[&views, &canvas, &starts, &shares],
            512,
            1 << 24,
        )?;
        Ok(Self {
            beams: project.beams.iter().map(|b| Beam::new(&b.seed, b.shape.clone())).collect(),
            emulsion: Emulsion::new(&project.emulsion)?,
            photon_key: photon_key(&project.photons.seed),
            name: info.name,
            is_software: info.device_type == wgpu::DeviceType::Cpu,
            device,
            queue,
            slots,
            orbit_timing: PassTiming::default(),
            photon_timing: PassTiming::default(),
            classify,
            photons,
            canvas,
            ranges: vec![],
            project,
        })
    }

    /// Adds one range of samples to the canvases. `progress` hears how many
    /// samples have been started. Large ranges are more efficient, because the
    /// last few long orbits of a range leave most of the GPU idle.
    pub fn expose(&mut self, range: Range, progress: impl FnMut(u64)) -> Result<Stats, String> {
        if range.beam as usize >= self.beams.len() {
            return Err(format!("there is no beam {}", range.beam));
        }
        let ranges = join_ranges([self.ranges.clone(), vec![range]].concat())?;
        let stats = match self.project.fractal.precision {
            Precision::F32 => self.run::<f32>(range, progress),
            _ => self.run::<f64>(range, progress),
        }?;
        self.ranges = ranges;
        Ok(stats)
    }

    fn run<T: GpuReal>(
        &mut self,
        range: Range,
        mut progress: impl FnMut(u64),
    ) -> Result<Stats, String> {
        let f = self.project.fractal.clone();
        let bailout2 = f.bailout * f.bailout;
        let mut stats = Stats::default();
        let mut next = range.start;
        let end = range.start + range.count;
        let mut long: VecDeque<(u64, [T; 4])> = VecDeque::new();
        let mut pieces: VecDeque<Piece<T>> = VecDeque::new();
        let count = self.slots as usize;

        let mut tracked: Vec<Option<Tracked<T>>> = (0..count).map(|_| None).collect();
        let mut orbit_slots = vec![ClassifySlot::<T>::zeroed(); count];
        orbit_slots.iter_mut().for_each(|s| s.status = EMPTY);
        // Per slot: whether the piece should end outside the bailout
        let mut drawing: Vec<Option<bool>> = vec![None; count];
        let mut photon_slots = vec![PhotonSlot::<T>::zeroed(); count];
        photon_slots.iter_mut().for_each(|s| s.status = EMPTY);
        self.queue.write_buffer(&self.classify.slots, 0, bytemuck::cast_slice(&orbit_slots));
        self.queue.write_buffer(&self.photons.slots, 0, bytemuck::cast_slice(&photon_slots));

        loop {
            // New samples, unless there is plenty to do
            while next < end && long.len() < count && pieces.len() < 2 * count {
                let to = (next + CHUNK).min(end);
                let found = self.look_at::<T>(range.beam, next..to, bailout2, &mut stats);
                for (sample, c, fate) in found {
                    match fate {
                        Some(n) => self.add_pieces(
                            range.beam, sample, c, n, &[c], 1, &mut pieces, &mut stats,
                        ),
                        None => long.push_back((sample, c)),
                    }
                }
                next = to;
                progress(next - range.start);
            }

            // Pass 1
            let mut changed = Vec::new();
            for (i, slot) in tracked.iter_mut().enumerate() {
                if slot.is_none() {
                    let Some((sample, c)) = long.pop_front() else { break };
                    *slot = Some(Tracked { sample, checkpoints: vec![c], spacing: 1, seen: 1 });
                    orbit_slots[i] = ClassifySlot {
                        c,
                        z: c,
                        saved: c,
                        checkpoint: c,
                        n: [1, 0],
                        status: RUNNING,
                        checkpoints: 0,
                    };
                    changed.push(i);
                }
            }
            let busy = tracked.iter().flatten().count();
            let classifying = busy > 0;
            if classifying {
                let begun = Instant::now();
                let mut params = Vec::new();
                params.extend_from_slice(bytemuck::bytes_of(&T::from_f64(bailout2)));
                params.extend_from_slice(bytemuck::cast_slice(&[
                    self.classify.amount,
                    f.max_iterations as u32,
                    (f.max_iterations >> 32) as u32,
                    (CHECKPOINT_EVERY - 1) as u32,
                ]));
                self.classify.round(
                    &self.device, &self.queue, &params, &changed, &mut orbit_slots,
                )?;
                self.orbit_timing.add(begun, busy);
                for i in 0..count {
                    let Some(t) = &mut tracked[i] else { continue };
                    let slot = &mut orbit_slots[i];
                    if slot.checkpoints as u64 >= t.seen {
                        t.keep(slot.checkpoint);
                    }
                    if slot.status == RUNNING {
                        continue;
                    }
                    let t = tracked[i].take().unwrap();
                    match slot.status {
                        ESCAPED => self.add_pieces(
                            range.beam, t.sample, slot.c, number(slot.n), &t.checkpoints,
                            t.spacing, &mut pieces, &mut stats,
                        ),
                        REPEATS => stats.repeats += 1,
                        _ => stats.capped += 1,
                    }
                    slot.status = EMPTY;
                }
            }

            // Pass 2
            let mut changed = Vec::new();
            for (i, slot) in drawing.iter_mut().enumerate() {
                if slot.is_none() {
                    let Some(p) = pieces.pop_front() else { break };
                    *slot = Some(p.escapes);
                    let gain = p.energy.rgb.map(split_gain);
                    photon_slots[i] = PhotonSlot {
                        c: p.c,
                        z: p.z,
                        n: words(p.from),
                        end: words(p.to),
                        key: p.key,
                        view: 0,
                        secondary: 0,
                        whole: gain.map(|g| g.0),
                        chance: gain.map(|g| g.1),
                        wavelength: p.energy.wavelength as f32,
                        status: RUNNING,
                        landed: 0,
                        pad: 0,
                    };
                    changed.push(i);
                }
            }
            let busy = drawing.iter().flatten().count();
            let drawing_any = busy > 0;
            if drawing_any {
                let begun = Instant::now();
                let gain = split_gain(self.project.photons.secondary_gain);
                let params = [
                    self.photons.amount,
                    self.project.views.len() as u32,
                    gain.0,
                    gain.1,
                ];
                self.photons.round(
                    &self.device, &self.queue, bytemuck::cast_slice(&params), &changed,
                    &mut photon_slots,
                )?;
                self.photon_timing.add(begun, busy);
                for i in 0..count {
                    let Some(escapes) = drawing[i] else { continue };
                    let slot = &mut photon_slots[i];
                    stats.landed += slot.landed as u64;
                    if slot.status == RUNNING {
                        continue;
                    }
                    let z = slot.z.map(T::to_f64);
                    let outside = !(z.iter().map(|x| x * x).sum::<f64>() <= bailout2);
                    // 32-bit sums are rounded, so allow for that right at the edge
                    let edge = (z.iter().map(|x| x * x).sum::<f64>() / bailout2 - 1.0).abs();
                    if outside != escapes && edge > 1e-5 {
                        return Err("a replayed orbit did not retrace its first run; \
                                    this GPU's arithmetic is not repeatable"
                            .into());
                    }
                    drawing[i] = None;
                    slot.status = EMPTY;
                }
            }
            if !classifying && !drawing_any && next == end && long.is_empty() && pieces.is_empty()
            {
                return Ok(stats);
            }
        }
    }

    /// Draws c values and decides the short orbits. Returns escaping orbits that
    /// need drawing (with their escape time) and orbits that need the GPU.
    fn look_at<T: GpuReal>(
        &self,
        beam: u32,
        samples: std::ops::Range<u64>,
        bailout2: f64,
        stats: &mut Stats,
    ) -> Vec<(u64, [T; 4], Option<u64>)> {
        let cap = self.project.fractal.max_iterations;
        let sampler = &self.beams[beam as usize];
        let fates: Vec<(u64, [T; 4], Fate)> = samples
            .into_par_iter()
            .map_init(Vec::new, |checkpoints, sample| {
                let c = sampler.sample(sample).map(T::from_f64);
                (sample, c, classify(c, bailout2, cap.min(SHORT), checkpoints))
            })
            .collect();
        stats.samples += fates.len() as u64;
        let mut out = Vec::new();
        for (sample, c, fate) in fates {
            match fate {
                Fate::Escaped(n) => out.push((sample, c, Some(n))),
                Fate::Repeats => stats.repeats += 1,
                Fate::Capped if cap <= SHORT => stats.capped += 1,
                Fate::Capped => out.push((sample, c, None)),
            }
        }
        out
    }

    /// Counts an escaping orbit and queues it for drawing.
    #[allow(clippy::too_many_arguments)]
    fn add_pieces<T: GpuReal>(
        &self,
        beam: u32,
        sample: u64,
        c: [T; 4],
        escape: u64,
        checkpoints: &[[T; 4]],
        spacing: u64,
        pieces: &mut VecDeque<Piece<T>>,
        stats: &mut Stats,
    ) {
        stats.escaped += 1;
        stats.by_decade[escape.ilog10() as usize] += 1;
        let points = escape.saturating_sub(2);
        stats.points += points;
        let mut energy = self.emulsion.energy(escape);
        energy.rgb = energy.rgb.map(|v| v * self.project.photons.tertiary_gain);
        if points == 0 || energy.rgb == [0.0; 3] || self.project.photons.secondary_gain == 0.0 {
            return;
        }
        let key = PhotonRng::new(&self.photon_key, beam, sample).key;
        let every = spacing * CHECKPOINT_EVERY;
        for (m, z) in checkpoints.iter().enumerate() {
            let from = 1 + m as u64 * every;
            if from >= escape {
                break;
            }
            let last = m + 1 == checkpoints.len();
            let to = if last { escape } else { (from + every).min(escape) };
            pieces.push_back(Piece { c, z: *z, from, to, escapes: to == escape, key, energy });
        }
    }

    pub fn exposures(&self) -> Result<Vec<Exposure>, String> {
        let size = self.canvas.size();
        let copy = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("canvas copy"),
            size,
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let mut encoder = self.device.create_command_encoder(&Default::default());
        encoder.copy_buffer_to_buffer(&self.canvas, 0, &copy, 0, size);
        self.queue.submit([encoder.finish()]);
        // Little-endian, so low word then high word is a u64
        let mut cells = vec![0u64; size as usize / 8];
        read_back(&self.device, &copy, &mut cells)?;
        let id = self.project.id();
        let mut start = 0;
        Ok(self
            .project
            .views
            .iter()
            .enumerate()
            .map(|(view, v)| {
                let len = v.width as usize * v.height as usize * 3;
                start += len;
                Exposure {
                    header: Header {
                        project: id.clone(),
                        view: view as u32,
                        width: v.width,
                        height: v.height,
                        ranges: self.ranges.clone(),
                    },
                    counts: cells[start - len..start].to_vec(),
                }
            })
            .collect())
    }
}

impl<T: Copy> Tracked<T> {
    /// Adds the next checkpoint, and thins them out when there are too many.
    fn keep(&mut self, z: [T; 4]) {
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

impl Pass {
    fn new(
        device: &wgpu::Device,
        label: &str,
        spirv: &[u32],
        slot_size: u64,
        slots: u32,
        extra: &[&wgpu::Buffer],
    ) -> Result<Self, String> {
        use wgpu::BufferUsages as U;
        let buffer = |size, usage| {
            device.create_buffer(&wgpu::BufferDescriptor {
                label: Some(label),
                size,
                usage,
                mapped_at_creation: false,
            })
        };
        let size = slot_size * slots as u64;
        let slot_buffer = buffer(size, U::STORAGE | U::COPY_SRC | U::COPY_DST);
        let params = buffer(32, U::STORAGE | U::COPY_DST);
        let readback = buffer(size, U::MAP_READ | U::COPY_DST);
        let all: Vec<&wgpu::Buffer> =
            [&slot_buffer, &params].into_iter().chain(extra.iter().copied()).collect();
        // Slots and the canvas are written to
        let layout: Vec<_> = (0..all.len() as u32)
            .map(|binding| wgpu::BindGroupLayoutEntry {
                binding,
                visibility: wgpu::ShaderStages::COMPUTE,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Storage {
                        read_only: binding != 0 && binding != 3,
                    },
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
                count: None,
            })
            .collect();
        let group_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some(label),
            entries: &layout,
        });
        let entries: Vec<_> = (0..)
            .zip(&all)
            .map(|(binding, b)| wgpu::BindGroupEntry {
                binding,
                resource: b.as_entire_binding(),
            })
            .collect();
        let group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some(label),
            layout: &group_layout,
            entries: &entries,
        });
        // Safety: naga has validated this module, and the shader stays within its
        // buffers: slots are bounded by the dispatch size, cells by the canvas test
        // and table rows by the blur limit.
        let module = unsafe {
            device.create_shader_module_passthrough(wgpu::ShaderModuleDescriptorPassthrough {
                label: Some(label),
                entry_points: vec![wgpu::PassthroughShaderEntryPoint {
                    name: "main".into(),
                    workgroup_size: (64, 1, 1),
                }]
                .into(),
                spirv: Some(spirv.into()),
                ..Default::default()
            })
        };
        let pipeline = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: Some(label),
            layout: Some(&device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some(label),
                bind_group_layouts: &[Some(&group_layout)],
                immediate_size: 0,
            })),
            module: &module,
            entry_point: Some("main"),
            compilation_options: Default::default(),
            cache: None,
        });
        Ok(Self {
            pipeline,
            group,
            slots: slot_buffer,
            params,
            readback,
            amount: 0,
            limit: 0,
        })
    }

    /// Uploads the changed slots, runs one round, and reads every slot back.
    fn round<S: Pod>(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        params: &[u8],
        changed: &[usize],
        slots: &mut [S],
    ) -> Result<(), String> {
        let size = size_of::<S>();
        queue.write_buffer(&self.params, 0, params);
        for run in changed.chunk_by(|a, b| a + 1 == *b) {
            let (a, b) = (run[0], run[run.len() - 1] + 1);
            queue.write_buffer(
                &self.slots,
                (a * size) as u64,
                bytemuck::cast_slice(&slots[a..b]),
            );
        }
        let mut encoder = device.create_command_encoder(&Default::default());
        {
            let mut pass = encoder.begin_compute_pass(&Default::default());
            pass.set_pipeline(&self.pipeline);
            pass.set_bind_group(0, &self.group, &[]);
            pass.dispatch_workgroups(slots.len() as u32 / 64, 1, 1);
        }
        encoder.copy_buffer_to_buffer(&self.slots, 0, &self.readback, 0, self.slots.size());
        let begun = Instant::now();
        queue.submit([encoder.finish()]);
        read_back(device, &self.readback, slots)?;
        // Aim for rounds long enough to be efficient and short enough to be safe
        let took = begun.elapsed();
        if took < ROUND / 2 {
            self.amount = (self.amount * 2).min(self.limit);
        } else if took > ROUND * 2 {
            self.amount = (self.amount / 2).max(64);
        }
        Ok(())
    }
}

fn read_back<S: Pod>(
    device: &wgpu::Device,
    buffer: &wgpu::Buffer,
    out: &mut [S],
) -> Result<(), String> {
    let (tx, rx) = std::sync::mpsc::channel();
    buffer.map_async(wgpu::MapMode::Read, .., move |r| {
        let _ = tx.send(r);
    });
    device.poll(wgpu::PollType::wait_indefinitely()).map_err(|e| e.to_string())?;
    rx.recv().map_err(|e| e.to_string())?.map_err(|e| format!("the GPU stopped: {e}"))?;
    {
        let view = buffer.get_mapped_range(..).map_err(|e| format!("{e:?}"))?;
        bytemuck::cast_slice_mut::<S, u8>(out).copy_from_slice(&view);
    }
    buffer.unmap();
    Ok(())
}

/// The core's scatter tables as integers: row starts, then all rows. The disk
/// comes first and the ball second.
fn pattern_tables() -> (Vec<u32>, Vec<u32>) {
    let (mut starts, mut shares) = (Vec::new(), Vec::new());
    for dimension in [2, 3] {
        for row in Pattern::get(dimension).rows() {
            starts.push(shares.len() as u32);
            // `share < bits` here is the core's `inside < (bits + 0.5) / 2^32`
            shares.extend(row.iter().map(|x| (x * 4_294_967_296.0 - 0.5).floor() as u32));
        }
        starts.push(shares.len() as u32);
    }
    (starts, shares)
}
