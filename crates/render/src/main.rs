use anyhow::{anyhow, bail, Context, Result};
use clap::{Parser, Subcommand};
use rainbrot_core::animation::Movie;
use rainbrot_core::beam::Beam;
use rainbrot_core::canvas::{Exposure, Range};
use rainbrot_core::kernel;
use rainbrot_core::project::Project;
use rainbrot_core::render::{Renderer, Stats};
use rainbrot_gpu::GpuRenderer;
mod animate;

use std::fs::File;
use std::io::{BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Headless renderer for quaternion burning ship nebulabrots.
#[derive(Parser)]
#[command(version)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Render a project, or one batch of it, to a raw canvas and a PNG per view
    Render {
        project: PathBuf,
        /// Folder for the results
        #[arg(short, long, default_value = "out")]
        output: PathBuf,
        /// Render only this beam (counted from 0). Needed for --start and --count
        #[arg(long)]
        beam: Option<u32>,
        /// First sample of the batch
        #[arg(long, default_value_t = 0, requires = "beam")]
        start: u64,
        /// Samples in the batch. The default is the rest of the beam
        #[arg(long, requires = "beam")]
        count: Option<u64>,
        #[command(flatten)]
        gpu: GpuChoice,
        /// Render on the GPU instead of the CPU
        #[arg(long = "gpu")]
        gpu_on: bool,
        #[command(flatten)]
        look: Look,
        /// Frame of an animated project, counted from 0
        #[arg(long, default_value_t = 0)]
        frame: u32,
    },
    /// Render an animated project to numbered frames, and to a video if ffmpeg is
    /// installed. Finished frames are kept, so a stopped render can carry on
    Animate {
        project: PathBuf,
        /// Folder for the results
        #[arg(short, long, default_value = "out")]
        output: PathBuf,
        /// First frame
        #[arg(long, default_value_t = 0)]
        first: u32,
        /// Last frame. The default is the end
        #[arg(long)]
        last: Option<u32>,
        /// Render only every so many frames, for a quick look
        #[arg(long, default_value_t = 1, value_parser = clap::value_parser!(u32).range(1..))]
        every: u32,
        /// Multiply every beam's samples by this
        #[arg(long, default_value_t = 1.0)]
        quality: f64,
        #[command(flatten)]
        gpu: GpuChoice,
        /// Render on the GPU instead of the CPU
        #[arg(long = "gpu")]
        gpu_on: bool,
        #[command(flatten)]
        look: Look,
        /// Brightness changes are spread over about this many seconds
        #[arg(long, default_value_t = 1.0)]
        settle: f64,
    },
    /// Time the CPU against the GPU on the first beam, and compare the results
    Bench {
        project: PathBuf,
        #[arg(long, default_value_t = 1_000_000)]
        count: u64,
        #[command(flatten)]
        gpu: GpuChoice,
    },
    /// Add raw canvases of the same view together
    Merge {
        #[arg(required = true)]
        inputs: Vec<PathBuf>,
        #[arg(short, long)]
        output: PathBuf,
    },
    /// Measure how much canvases differ from the first, at several block sizes
    Compare {
        #[arg(required = true, num_args = 2..)]
        inputs: Vec<PathBuf>,
    },
    /// Turn a raw canvas into a PNG
    Develop {
        input: PathBuf,
        #[arg(short, long)]
        output: PathBuf,
        #[command(flatten)]
        look: Look,
    },
    /// Debug: send a hand-made scene through a project's cameras and lenses
    Scene {
        project: PathBuf,
        #[arg(long, value_enum, default_value_t = SceneKind::Tesseract)]
        kind: SceneKind,
        /// Half the width of the scene
        #[arg(long, default_value_t = 1.0)]
        size: f64,
        /// Escape time the photons carry, which sets colour and ripple
        #[arg(long, default_value_t = 1000)]
        escape_time: u64,
        #[arg(short, long, default_value = "out")]
        output: PathBuf,
        #[command(flatten)]
        look: Look,
    },
    /// Debug: print the first c samples of a beam as CSV
    Samples {
        project: PathBuf,
        #[arg(long, default_value_t = 0)]
        beam: u32,
        #[arg(long, default_value_t = 0)]
        start: u64,
        #[arg(long, default_value_t = 1000)]
        count: u64,
    },
    /// Debug: print one sample's fate and its 64-bit orbit as CSV
    Orbit {
        project: PathBuf,
        #[arg(long, default_value_t = 0)]
        beam: u32,
        sample: u64,
        /// Print at most this many points
        #[arg(long, default_value_t = 1000)]
        limit: u64,
    },
}

#[derive(Clone, Copy, clap::ValueEnum)]
enum SceneKind {
    /// The 32 edges of a 4D cube
    Tesseract,
    /// A 5 x 5 grid of points: depth in 4D (k) grows to the right, and depth in
    /// 3D (j) grows upwards
    Lights,
}

/// Points of a debug scene, centred on the origin.
fn scene_points(kind: SceneKind, size: f64) -> Vec<[f64; 4]> {
    match kind {
        SceneKind::Tesseract => (0..4)
            .flat_map(|axis| (0..8u32).map(move |corner| (axis, corner)))
            .flat_map(|(axis, corner)| {
                (0..=4000).map(move |t| {
                    let mut p = [0.0; 4];
                    let mut bit = 0;
                    for (i, x) in p.iter_mut().enumerate() {
                        if i == axis {
                            *x = size * (t as f64 / 2000.0 - 1.0);
                        } else {
                            *x = if corner >> bit & 1 == 1 { size } else { -size };
                            bit += 1;
                        }
                    }
                    p
                })
            })
            .collect(),
        SceneKind::Lights => (0..25)
            .flat_map(|n| {
                let (a, b) = ((n % 5) as f64 / 2.0 - 1.0, (n / 5) as f64 / 2.0 - 1.0);
                std::iter::repeat_n([a * size, b * size, b * size, a * size], 20_000)
            })
            .collect(),
    }
}

#[derive(clap::Args)]
struct GpuChoice {
    /// Use the first GPU with this in its name. The default prefers a real GPU
    #[arg(long)]
    gpu_name: Option<String>,
    /// Pieces of work the GPU does at once
    #[arg(long, default_value_t = 16384)]
    gpu_slots: u32,
}

impl GpuChoice {
    fn open(&self, project: Project) -> Result<GpuRenderer> {
        let g = GpuRenderer::new(project, self.gpu_name.as_deref(), self.gpu_slots)
            .map_err(|e| anyhow!(e))?;
        static TOLD: std::sync::Once = std::sync::Once::new();
        TOLD.call_once(|| {
            let note = if g.is_software { " (software, not a real GPU)" } else { "" };
            eprintln!("using {}{note}", g.name);
        });
        Ok(g)
    }
}

#[derive(clap::Args)]
struct Look {
    /// Brightness multiplier
    #[arg(long, default_value_t = 1.0)]
    exposure: f64,
    /// This share of non-empty cells reaches full brightness, in percent
    #[arg(long, default_value_t = 0.1)]
    clip: f64,
}

fn read_movie(path: &Path) -> Result<Movie> {
    let text = std::fs::read_to_string(path).with_context(|| format!("reading {path:?}"))?;
    Movie::from_toml(&text).map_err(|e| anyhow!("{path:?}: {e}"))
}

/// A project, or the first frame of an animated one.
fn read_project(path: &Path) -> Result<Project> {
    read_movie(path)?.frame(0).map_err(|e| anyhow!("{path:?}: {e}"))
}

fn read_canvas(path: &Path) -> Result<Exposure> {
    let file = File::open(path).with_context(|| format!("opening {path:?}"))?;
    Exposure::read(BufReader::new(file)).with_context(|| format!("reading {path:?}"))
}

/// Writes next to the target first, so an interrupted save cannot destroy an
/// earlier result.
fn write_canvas(path: &Path, e: &Exposure) -> Result<()> {
    let part = path.with_extension("part");
    e.write(BufWriter::new(File::create(&part)?))?;
    std::fs::rename(&part, path)?;
    Ok(())
}

/// The count that reaches full brightness.
fn white_level(e: &Exposure, look: &Look) -> f64 {
    let mut lit: Vec<u64> = e.counts.iter().copied().filter(|c| *c > 0).collect();
    // One white level for all channels, so the emulsion's colours are kept
    if lit.is_empty() {
        1.0
    } else {
        let skip = (lit.len() as f64 * look.clip.clamp(0.0, 100.0) / 100.0) as usize;
        let at = lit.len() - 1 - skip.min(lit.len() - 1);
        *lit.select_nth_unstable(at).1 as f64
    }
}

fn write_png(path: &Path, e: &Exposure, look: &Look) -> Result<()> {
    write_png_with(path, e, white_level(e, look), look)
}

fn write_png_with(path: &Path, e: &Exposure, white: f64, look: &Look) -> Result<()> {
    let pixels: Vec<u8> = e
        .counts
        .iter()
        .map(|c| {
            // The curve from the original raindraw.m: sqrt(x * (2 - x))
            let x = (*c as f64 / white * look.exposure).min(1.0);
            ((x * (2.0 - x)).sqrt() * 255.0).round() as u8
        })
        .collect();
    let file = BufWriter::new(File::create(path).with_context(|| format!("creating {path:?}"))?);
    let mut enc = png::Encoder::new(file, e.header.width, e.header.height);
    enc.set_color(png::ColorType::Rgb);
    enc.set_depth(png::BitDepth::Eight);
    enc.write_header()?.write_image_data(&pixels)?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn render(
    path: &Path,
    output: &Path,
    beam: Option<u32>,
    start: u64,
    count: Option<u64>,
    gpu: Option<&GpuChoice>,
    look: &Look,
    frame: u32,
) -> Result<()> {
    let project = read_movie(path)?.frame(frame).map_err(|e| anyhow!("{path:?}: {e}"))?;
    let ranges: Vec<Range> = match beam {
        None => (0..)
            .zip(&project.beams)
            .map(|(beam, b)| Range { beam, start: 0, count: b.samples })
            .collect(),
        Some(beam) => {
            let def = project.beams.get(beam as usize).context("there is no such beam")?;
            let count = count.unwrap_or(def.samples.saturating_sub(start));
            vec![Range { beam, start, count }]
        }
    };
    let total: u64 = ranges.iter().map(|r| r.count).sum();
    if total == 0 {
        bail!("there are no samples to render");
    }
    std::fs::create_dir_all(output)?;
    let views = project.views.clone();
    let mut on_gpu = gpu.map(|g| g.open(project.clone())).transpose()?;
    let mut renderer = Renderer::new(project).map_err(|e| anyhow!(e))?;
    let begun = Instant::now();
    let mut spoke = begun;
    let mut stats = Stats::default();
    let step = (total / 200).clamp(1 << 14, 1 << 24);
    let mut report = |samples: u64| {
        if spoke.elapsed() > Duration::from_secs(5) {
            spoke = Instant::now();
            let share = samples as f64 / total as f64;
            let left = begun.elapsed().as_secs_f64() * (1.0 / share - 1.0);
            eprintln!("{:5.1}% done, about {left:.0} s left", share * 100.0);
        }
    };
    for r in ranges {
        if let Some(g) = &mut on_gpu {
            let before = stats.samples;
            let part = g.expose(r, |n| report(before + n)).map_err(|e| anyhow!(e))?;
            stats = stats.add(&part);
            continue;
        }
        let mut done = 0;
        while done < r.count {
            let n = step.min(r.count - done);
            let part = Range { beam: r.beam, start: r.start + done, count: n };
            stats = stats.add(&renderer.expose(part).map_err(|e| anyhow!(e))?);
            done += n;
            report(stats.samples);
        }
    }
    let exposures = match &on_gpu {
        Some(g) => g.exposures().map_err(|e| anyhow!(e))?,
        None => renderer.exposures(),
    };
    for (view, e) in views.iter().zip(exposures) {
        write_canvas(&output.join(format!("{}.rain", view.name)), &e)?;
        write_png(&output.join(format!("{}.png", view.name)), &e, look)?;
    }
    eprintln!("finished in {:.1} s", begun.elapsed().as_secs_f64());
    eprintln!("samples          {}", stats.samples);
    eprintln!("escaped, drawn   {}", stats.escaped);
    eprintln!("never escape     {}", stats.repeats);
    eprintln!("undecided at cap {}", stats.capped);
    eprintln!("Z points         {}", stats.points);
    eprintln!("photons landed   {}", stats.landed);
    for (d, n) in stats.by_decade.iter().enumerate().filter(|(_, n)| **n > 0) {
        eprintln!("escape time from 1e{d}: {n}");
    }
    Ok(())
}

/// Relative difference per channel: the root of sum (a - b)^2 / sum a * b, after
/// adding up cells in square blocks. Canvases of independent samples give the
/// level that plain sampling noise reaches.
fn compare(paths: &[PathBuf]) -> Result<()> {
    let first = read_canvas(&paths[0])?;
    let (w, h) = (first.header.width as usize, first.header.height as usize);
    println!("canvas,block,red,green,blue");
    for path in &paths[1..] {
        let other = read_canvas(path)?;
        if (other.header.width as usize, other.header.height as usize) != (w, h) {
            bail!("{path:?} has a different size");
        }
        for block in [1usize, 8, 32] {
            let across = w.div_ceil(block);
            let binned = |counts: &[u64]| {
                let mut out = vec![[0f64; 3]; across * h.div_ceil(block)];
                for (i, px) in counts.chunks_exact(3).enumerate() {
                    let cell = &mut out[i / w / block * across + i % w / block];
                    (0..3).for_each(|ch| cell[ch] += px[ch] as f64);
                }
                out
            };
            let (a, b) = (binned(&first.counts), binned(&other.counts));
            let d: [f64; 3] = std::array::from_fn(|ch| {
                let (mut diff, mut size) = (0.0, 0.0);
                for (x, y) in a.iter().zip(&b) {
                    diff += (x[ch] - y[ch]).powi(2);
                    size += x[ch] * y[ch];
                }
                (diff / size).sqrt()
            });
            println!("{},{block},{:.4},{:.4},{:.4}", path.display(), d[0], d[1], d[2]);
        }
    }
    Ok(())
}

fn bench(path: &Path, count: u64, gpu: &GpuChoice) -> Result<()> {
    let project = read_project(path)?;
    let range = Range { beam: 0, start: 0, count };
    let mut c = Renderer::new(project.clone()).map_err(|e| anyhow!(e))?;
    let begun = Instant::now();
    let on_cpu = c.expose(range).map_err(|e| anyhow!(e))?;
    let cpu_time = begun.elapsed().as_secs_f64();
    println!("CPU alone: {cpu_time:.2} s, {} photons landed", on_cpu.landed);
    for gpu_orbits in [false, true] {
        let mut g = gpu.open(project.clone())?;
        g.gpu_orbits = gpu_orbits;
        let begun = Instant::now();
        let on_gpu = g.expose(range, |_| ()).map_err(|e| anyhow!(e))?;
        let time = begun.elapsed().as_secs_f64();
        let who = if gpu_orbits { "CPU and GPU" } else { "CPU" };
        println!("GPU photons, orbits on {who}: {time:.2} s, {:.2}x", cpu_time / time);
        for (name, t) in [("orbits", g.orbit_timing), ("photons", g.photon_timing)] {
            if t.rounds > 0 {
                let used = t.used / t.rounds as f64 * 100.0;
                let secs = t.time.as_secs_f64();
                println!("  {name}: {secs:.2} s in {} rounds, {used:.0}% used", t.rounds);
            }
        }
        let same = Stats { landed: 0, ..on_gpu.clone() } == Stats { landed: 0, ..on_cpu.clone() };
        let same = if same { "match exactly" } else { "DIFFER" };
        println!("  escape times {same}, {} photons landed", on_gpu.landed);
        for (a, b) in g.exposures().map_err(|e| anyhow!(e))?.iter().zip(c.exposures()) {
            let off: u64 = a.counts.iter().zip(&b.counts).map(|(x, y)| x.abs_diff(*y)).sum();
            let all = b.counts.iter().sum::<u64>().max(1);
            let share = off as f64 / 2.0 / all as f64 * 100.0;
            println!("  view {}: {share:.4}% of photons in another cell", a.header.view);
        }
    }
    Ok(())
}

fn main() -> Result<()> {
    match Cli::parse().command {
        Command::Render { project, output, beam, start, count, gpu, gpu_on, look, frame } => {
            render(&project, &output, beam, start, count, gpu_on.then_some(&gpu), &look, frame)
        }
        Command::Animate {
            project, output, first, last, every, quality, gpu, gpu_on, look, settle,
        } => animate::animate(animate::Job {
            movie: read_movie(&project)?,
            output: &output,
            first,
            last,
            every,
            quality,
            gpu: gpu_on.then_some(&gpu),
            look: &look,
            settle,
        }),
        Command::Bench { project, count, gpu } => bench(&project, count, &gpu),
        Command::Merge { inputs, output } => {
            let mut sum = read_canvas(&inputs[0])?;
            for path in &inputs[1..] {
                sum.merge(&read_canvas(path)?).map_err(|e| anyhow!("{path:?}: {e}"))?;
            }
            write_canvas(&output, &sum)
        }
        Command::Compare { inputs } => compare(&inputs),
        Command::Develop { input, output, look } => {
            write_png(&output, &read_canvas(&input)?, &look)
        }
        Command::Scene { project, kind, size, escape_time, output, look } => {
            let project = read_project(&project)?;
            let views = project.views.clone();
            let renderer = Renderer::new(project).map_err(|e| anyhow!(e))?;
            let points: Vec<_> =
                scene_points(kind, size).into_iter().map(|p| (p, escape_time.max(1))).collect();
            println!("photons landed {}", renderer.expose_scene(&points));
            std::fs::create_dir_all(&output)?;
            for (view, e) in views.iter().zip(renderer.exposures()) {
                write_png(&output.join(format!("{}-scene.png", view.name)), &e, &look)?;
            }
            Ok(())
        }
        Command::Samples { project, beam, start, count } => {
            let project = read_project(&project)?;
            let def = project.beams.get(beam as usize).context("there is no such beam")?;
            let sampler = Beam::new(&def.seed, def.shape.clone());
            let mut out = BufWriter::new(std::io::stdout().lock());
            writeln!(out, "sample,r,i,j,k")?;
            for n in start..start.saturating_add(count) {
                let [r, i, j, k] = sampler.sample(n);
                writeln!(out, "{n},{r},{i},{j},{k}")?;
            }
            Ok(())
        }
        Command::Orbit { project, beam, sample, limit } => {
            let project = read_project(&project)?;
            let def = project.beams.get(beam as usize).context("there is no such beam")?;
            let c = Beam::new(&def.seed, def.shape.clone()).sample(sample);
            let f = &project.fractal;
            let fate =
                kernel::classify(c, f.bailout * f.bailout, f.max_iterations, &mut Vec::new());
            eprintln!("{fate:?}");
            let end = match fate {
                kernel::Fate::Escaped(n) => n.min(limit),
                _ => limit,
            };
            let mut out = BufWriter::new(std::io::stdout().lock());
            writeln!(out, "n,r,i,j,k")?;
            let mut result = Ok(());
            kernel::replay(c, c, 1, end + 1, |n, [r, i, j, k]| {
                if result.is_ok() {
                    result = writeln!(out, "{n},{r},{i},{j},{k}");
                }
            });
            Ok(result?)
        }
    }
}
