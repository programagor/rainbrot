//! The GPU version of the renderer. It gives the same photons as the CPU core:
//! c values and colours are still worked out by the core, 64-bit orbits match it
//! bit for bit, and photon counts match exactly. Only the places where photons
//! land are rounded differently, as cameras and bokeh use 32-bit floats here.
//!
//! Work is cut into short rounds. Each pass has a fixed set of slots; a round
//! advances every slot by a limited amount, and the host then refills the slots
//! that finished. No GPU job runs long enough to trip the driver's timeout, and
//! an orbit can be as long as the project allows.

mod host;
mod shader;

use bytemuck::{Pod, Zeroable};
use rainbrot_core::camera::{Camera, CameraDef, Focus, Projection};
use rainbrot_core::canvas::{join_ranges, Exposure, Header, Range};
use rainbrot_core::kernel::{Fate, Orbit, Real, CHECKPOINT_EVERY};
use rainbrot_core::lens::Pattern;
use rainbrot_core::project::{Precision, Project};
use rainbrot_core::render::{Known, Stats};
use host::{Host, Shared, Tracked};
use std::time::{Duration, Instant};

/// Pieces the GPU can hold. A power of two.
const QUEUE: u32 = 1 << 16;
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
    escapes: u32,
    pad: u32,
}

/// What a photon round reports. Matches `Queue` in the shader.
#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct QueueData {
    next: u32,
    landed: [u32; 2],
    running: u32,
    used: u32,
    strayed: u32,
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

fn any_lens(p: &Project) -> bool {
    p.views.iter().any(|v| v.camera4.lens.is_some() || v.camera3.lens.is_some())
}

fn check_gain(p: &Project) -> Result<(), String> {
    let brightest = p.emulsion.iter().flat_map(|s| s.rgb).fold(0.0, f64::max);
    if brightest * p.photons.tertiary_gain > MAX_TERTIARY {
        return Err(format!(
            "on the GPU, tertiary gain times the brightest colour must be at most {MAX_TERTIARY}"
        ));
    }
    Ok(())
}

/// The views, with their canvases one after another in one buffer, and how many
/// cells that buffer needs.
fn view_data(project: &Project) -> Result<(Vec<ViewData>, u64), String> {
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
    Ok((views, cells))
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
    /// What the host reads after a round, if not the slots.
    result: Option<wgpu::Buffer>,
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
    /// Share of the slots that had work, added up over the rounds.
    pub used: f64,
}

impl PassTiming {
    fn add(&mut self, begun: Instant, used: f64) {
        self.time += begun.elapsed();
        self.rounds += 1;
        self.used += used;
    }
}

const ROUND: Duration = Duration::from_millis(60);

pub struct GpuRenderer {
    host: Host,
    device: wgpu::Device,
    queue: wgpu::Queue,
    /// Name of the device, and whether it is a CPU pretending to be a GPU.
    pub name: String,
    pub is_software: bool,
    slots: u32,
    /// Whether the GPU helps the CPU with long orbits when it has no photons to
    /// make. This affects speed only.
    pub gpu_orbits: bool,
    /// Time spent on orbits and on photons, including copies to and from the GPU.
    pub orbit_timing: PassTiming,
    pub photon_timing: PassTiming,
    classify: Pass,
    photons: Pass,
    views: wgpu::Buffer,
    pieces: wgpu::Buffer,
    canvas: wgpu::Buffer,
    ranges: Vec<Range>,
}

impl GpuRenderer {
    /// `device` picks a GPU by part of its name. Without it, a real GPU is
    /// preferred over a software one. `slots` is how many orbits run at once.
    pub fn new(project: Project, device: Option<&str>, slots: u32) -> Result<Self, String> {
        project.check()?;
        let double = match project.fractal.precision {
            Precision::F32 => false,
            Precision::F64 => true,
            _ => return Err("the GPU renderer has no wide fixed-point kernels yet".into()),
        };
        check_gain(&project)?;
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

        let (views, cells) = view_data(&project)?;
        let most = device.limits().max_storage_buffer_binding_size.min(1 << 33);
        if cells * 8 > most {
            return Err(format!(
                "the canvases need {} MB, and {} allows {} MB",
                (cells * 8) >> 20,
                info.name,
                most >> 20
            ));
        }

        let (starts, shares) = if any_lens(&project) { pattern_tables() } else { (vec![0], vec![0]) };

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
            usage: U::STORAGE | U::COPY_SRC | U::COPY_DST,
            mapped_at_creation: false,
        });
        let real = if double { 8 } else { 4 };
        let buffer = |label, size, usage| {
            device.create_buffer(&wgpu::BufferDescriptor {
                label: Some(label),
                size,
                usage,
                mapped_at_creation: false,
            })
        };
        let photon_slot = 8 * real + 72;
        let pieces =
            buffer("pieces", photon_slot * QUEUE as u64, U::STORAGE | U::COPY_DST);
        let state = buffer(
            "queue",
            size_of::<QueueData>() as u64,
            U::STORAGE | U::COPY_SRC | U::COPY_DST,
        );
        let pass = |label,
                    source,
                    slot_size: u64,
                    extra: &[&wgpu::Buffer],
                    result: Option<wgpu::Buffer>,
                    amount,
                    limit| {
            let code = shader::compile(source, double)?;
            Pass::new(&device, label, &code, slot_size, slots, extra, result)
                .map(|p| Pass { amount, limit, ..p })
        };
        let classify =
            pass("classify", include_str!("classify.wgsl"), 16 * real + 16, &[], None, 1024, 1 << 20)?;
        let photons = pass(
            "photons",
            include_str!("photons.wgsl"),
            photon_slot,
            &[&views, &canvas, &starts, &shares, &pieces, &state],
            Some(state.clone()),
            2048,
            1 << 20,
        )?;
        Ok(Self {
            host: Host::new(project)?,
            name: info.name,
            is_software: info.device_type == wgpu::DeviceType::Cpu,
            device,
            queue,
            slots,
            gpu_orbits: true,
            orbit_timing: PassTiming::default(),
            photon_timing: PassTiming::default(),
            classify,
            photons,
            views,
            pieces,
            canvas,
            ranges: vec![],
        })
    }

    /// Adds one range of samples to the canvases. `progress` hears how many
    /// samples have been started. Large ranges are more efficient, because the
    /// last few long orbits of a range leave most of the GPU idle.
    pub fn expose(&mut self, range: Range, progress: impl FnMut(u64)) -> Result<Stats, String> {
        if range.beam as usize >= self.host.beams.len() {
            return Err(format!("there is no beam {}", range.beam));
        }
        let ranges = join_ranges([self.ranges.clone(), vec![range]].concat())?;
        let stats = match self.host.project.fractal.precision {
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
        let shared = Shared::<T>::new(range, self.slots as usize, self.gpu_orbits);
        self.share(shared, &mut progress)
    }

    /// Draws orbits that `rainbrot_core::render::find` returned for the same beams
    /// and fractal. Returns how many photons landed.
    pub fn draw(&mut self, orbits: &[Known]) -> Result<u64, String> {
        let stats = match self.host.project.fractal.precision {
            Precision::F32 => self.draw_as::<f32>(orbits),
            _ => self.draw_as::<f64>(orbits),
        }?;
        Ok(stats.landed)
    }

    fn draw_as<T: GpuReal>(&mut self, orbits: &[Known]) -> Result<Stats, String> {
        let shared = Shared::<T>::for_known(&self.host, orbits, self.slots as usize);
        self.share(shared, &mut |_| ())
    }

    /// Changes everything but the size of the canvases, and empties them. Returns
    /// false, without doing anything, if that needs a new renderer.
    pub fn restage(&mut self, project: Project) -> Result<bool, String> {
        project.check()?;
        let old = &self.host.project;
        let sizes = |p: &Project| p.views.iter().map(|v| (v.width, v.height)).collect::<Vec<_>>();
        if sizes(old) != sizes(&project)
            || old.fractal.precision != project.fractal.precision
            || any_lens(old) != any_lens(&project)
        {
            return Ok(false);
        }
        check_gain(&project)?;
        self.queue.write_buffer(&self.views, 0, bytemuck::cast_slice(&view_data(&project)?.0));
        self.host = Host::new(project)?;
        self.clear();
        Ok(true)
    }

    /// Empties the canvases.
    pub fn clear(&mut self) {
        let mut encoder = self.device.create_command_encoder(&Default::default());
        encoder.clear_buffer(&self.canvas, 0, None);
        self.queue.submit([encoder.finish()]);
        self.ranges.clear();
    }

    fn share<T: GpuReal>(
        &mut self,
        shared: Shared<T>,
        progress: &mut impl FnMut(u64),
    ) -> Result<Stats, String> {
        let host = self.host.clone();
        std::thread::scope(|scope| {
            for _ in 0..shared.workers {
                scope.spawn(|| shared.work(&host));
            }
            // Lets the workers go however this ends
            let _stop = shared.stop_on_drop();
            self.feed(&host, &shared, progress)
        })
    }

    /// Keeps the GPU busy with what the workers prepare. Photons come first,
    /// since only the GPU makes them.
    fn feed<T: GpuReal>(
        &mut self,
        host: &Host,
        shared: &Shared<T>,
        progress: &mut impl FnMut(u64),
    ) -> Result<Stats, String> {
        let f = &host.project.fractal;
        let count = self.slots as usize;
        let mut tracked: Vec<Option<Tracked<T>>> = (0..count).map(|_| None).collect();
        let mut orbit_slots = vec![ClassifySlot::<T>::zeroed(); count];
        orbit_slots.iter_mut().for_each(|s| s.status = EMPTY);
        self.queue.write_buffer(&self.classify.slots, 0, bytemuck::cast_slice(&orbit_slots));
        let mut empty = vec![PhotonSlot::<T>::zeroed(); count];
        empty.iter_mut().for_each(|s| s.status = EMPTY);
        self.queue.write_buffer(&self.photons.slots, 0, bytemuck::cast_slice(&empty));
        drop(empty);

        // The ring of pieces: `next` is the first one not started, `tail` the end
        let (mut next, mut tail, mut running) = (0u32, 0u32, 0u32);
        let mut landed = 0;
        let mut told = 0;
        loop {
            let mut changed = Vec::new();
            let mut busy = tracked.iter().flatten().count();
            let mut now = shared.lock();
            if now.failed {
                return Err("a CPU thread stopped unexpectedly".into());
            }
            if now.done() > told {
                told = now.done();
                progress(told);
            }

            let room = QUEUE - tail.wrapping_sub(next);
            let more: Vec<PhotonSlot<T>> = {
                let n = now.fine.len().min(room as usize);
                now.fine.drain(..n).collect()
            };

            if self.gpu_orbits {
                // Once there are no more samples, leave enough for the workers, and
                // give orbits back when they run dry. A few orbits on the GPU take
                // as long as thousands.
                let last = now.no_more_samples();
                let keep = if last { shared.workers * 32 } else { 0 };
                if last && busy > 0 && now.long.len() < shared.workers {
                    let give = if busy < count / 8 { busy } else { keep.min(busy / 2) };
                    let mut left = give;
                    for i in 0..count {
                        if left == 0 {
                            break;
                        }
                        let Some(mut t) = tracked[i].take() else { continue };
                        left -= 1;
                        let slot = &mut orbit_slots[i];
                        t.orbit =
                            Orbit { c: slot.c, z: slot.z, saved: slot.saved, n: number(slot.n) };
                        slot.status = EMPTY;
                        changed.push(i);
                        now.long.push_back(t);
                    }
                    busy -= give;
                } else if !last || now.long.len() >= keep + count / 8 {
                    for i in 0..count {
                        if tracked[i].is_some() {
                            continue;
                        }
                        if now.long.len() <= keep {
                            break;
                        }
                        let t = now.long.pop_front().unwrap();
                        let o = &t.orbit;
                        orbit_slots[i] = ClassifySlot {
                            c: o.c,
                            z: o.z,
                            saved: o.saved,
                            checkpoint: o.z,
                            n: words(o.n),
                            status: RUNNING,
                            checkpoints: 0,
                        };
                        tracked[i] = Some(t);
                        changed.push(i);
                        busy += 1;
                    }
                }
            }
            let waiting = tail.wrapping_sub(next) as usize + more.len();
            let photons = waiting > 0 || running > 0;
            if !photons && busy == 0 && changed.is_empty() {
                if now.finished() {
                    let mut stats = std::mem::take(&mut now.stats);
                    stats.landed = landed;
                    return Ok(stats);
                }
                shared.wait(now);
                continue;
            }
            drop(now);
            shared.changed();

            // The ring may wrap in the middle of the new pieces
            let at = (tail & (QUEUE - 1)) as usize;
            let (a, b) = more.split_at(more.len().min(QUEUE as usize - at));
            for (at, part) in [(at, a), (0, b)] {
                if !part.is_empty() {
                    let size = size_of::<PhotonSlot<T>>();
                    self.queue.write_buffer(
                        &self.pieces,
                        (at * size) as u64,
                        bytemuck::cast_slice(part),
                    );
                }
            }
            tail = tail.wrapping_add(more.len() as u32);
            for run in changed.chunk_by(|a, b| a + 1 == *b) {
                let (a, b) = (run[0], run[run.len() - 1] + 1);
                self.queue.write_buffer(
                    &self.classify.slots,
                    (a * size_of::<ClassifySlot<T>>()) as u64,
                    bytemuck::cast_slice(&orbit_slots[a..b]),
                );
            }

            // Pass 2
            if photons && (waiting >= count || busy == 0) {
                let begun = Instant::now();
                let gain = split_gain(host.project.photons.secondary_gain);
                let params = [
                    self.photons.amount,
                    host.project.views.len() as u32,
                    gain.0,
                    gain.1,
                    tail,
                    ((f.bailout * f.bailout) as f32).to_bits(),
                ];
                self.queue.write_buffer(&self.photons.params, 0, bytemuck::cast_slice(&params));
                let mut state = [QueueData { next, ..Zeroable::zeroed() }];
                self.queue.write_buffer(
                    self.photons.result.as_ref().unwrap(),
                    0,
                    bytemuck::cast_slice(&state),
                );
                let took =
                    self.photons.round(&self.device, &self.queue, self.slots, &mut state)?;
                let [state] = state;
                if state.strayed > 0 {
                    return Err("a replayed orbit did not retrace its first run; \
                                this GPU's arithmetic is not repeatable"
                        .into());
                }
                // Slots that found the queue empty counted on past its end
                next = if tail.wrapping_sub(state.next) as i32 <= 0 { tail } else { state.next };
                running = state.running;
                landed += number(state.landed);
                let used = (state.used as f64 / 1000.0 / count as f64).min(1.0);
                self.photons.tune(took, used);
                self.photon_timing.add(begun, used);
                continue;
            }

            // Pass 1
            if busy == 0 {
                continue;
            }
            let begun = Instant::now();
            let mut params = Vec::new();
            params.extend_from_slice(bytemuck::bytes_of(&T::from_f64(f.bailout * f.bailout)));
            params.extend_from_slice(bytemuck::cast_slice(&[
                self.classify.amount,
                f.max_iterations as u32,
                (f.max_iterations >> 32) as u32,
                (CHECKPOINT_EVERY - 1) as u32,
            ]));
            self.queue.write_buffer(&self.classify.params, 0, &params);
            let before: Vec<u64> = orbit_slots.iter().map(|s| number(s.n)).collect();
            let took =
                self.classify.round(&self.device, &self.queue, self.slots, &mut orbit_slots)?;
            let mut steps = 0;
            let mut decided = Vec::new();
            for i in 0..count {
                let Some(t) = &mut tracked[i] else { continue };
                let slot = &mut orbit_slots[i];
                steps += number(slot.n) - before[i];
                // A round is no longer than the gap between two checkpoints
                if (number(slot.n) - 1) / CHECKPOINT_EVERY > (before[i] - 1) / CHECKPOINT_EVERY {
                    t.keep(slot.checkpoint);
                }
                let fate = match slot.status {
                    RUNNING => continue,
                    ESCAPED => Fate::Escaped(number(slot.n)),
                    REPEATS => Fate::Repeats,
                    _ => Fate::Capped,
                };
                slot.status = EMPTY;
                decided.push((tracked[i].take().unwrap(), fate));
            }
            shared.decided(host, decided);
            let used = steps as f64 / (self.classify.amount as f64 * count as f64);
            self.classify.tune(took, used);
            self.orbit_timing.add(begun, used);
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
        let id = self.host.project.id();
        let mut start = 0;
        Ok(self
            .host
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

impl Pass {
    fn new(
        device: &wgpu::Device,
        label: &str,
        spirv: &[u32],
        slot_size: u64,
        slots: u32,
        extra: &[&wgpu::Buffer],
        result: Option<wgpu::Buffer>,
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
        let read = result.as_ref().map_or(size, |r| r.size());
        let readback = buffer(read, U::MAP_READ | U::COPY_DST);
        let all: Vec<&wgpu::Buffer> =
            [&slot_buffer, &params].into_iter().chain(extra.iter().copied()).collect();
        // Slots, the canvas and the state of the queue are written to
        let layout: Vec<_> = (0..all.len() as u32)
            .map(|binding| wgpu::BindGroupLayoutEntry {
                binding,
                visibility: wgpu::ShaderStages::COMPUTE,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Storage {
                        read_only: ![0, 3, 7].contains(&binding),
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
            result,
            readback,
            amount: 0,
            limit: 0,
        })
    }

    /// Runs one round and reads `out` back from the pass's result buffer. Returns
    /// how long it took.
    fn round<S: Pod>(
        &self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        slots: u32,
        out: &mut [S],
    ) -> Result<Duration, String> {
        let result = self.result.as_ref().unwrap_or(&self.slots);
        let mut encoder = device.create_command_encoder(&Default::default());
        {
            let mut pass = encoder.begin_compute_pass(&Default::default());
            pass.set_pipeline(&self.pipeline);
            pass.set_bind_group(0, &self.group, &[]);
            pass.dispatch_workgroups(slots / 64, 1, 1);
        }
        encoder.copy_buffer_to_buffer(result, 0, &self.readback, 0, result.size());
        let begun = Instant::now();
        queue.submit([encoder.finish()]);
        read_back(device, &self.readback, out)?;
        Ok(begun.elapsed())
    }

    /// Aims for rounds long enough to be efficient and short enough to be safe.
    /// `used` is the share of the slots' time that was used. A round that ran out
    /// of work says nothing about how long a full one takes.
    fn tune(&mut self, took: Duration, used: f64) {
        if took > ROUND * 2 {
            self.amount = (self.amount / 2).max(64);
        } else if took < ROUND / 2 && used > 0.5 {
            self.amount = (self.amount * 2).min(self.limit);
        }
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
