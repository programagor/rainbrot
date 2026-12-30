//! Renders animated projects frame by frame.

use crate::{read_canvas, white_level, write_canvas, write_png_with, GpuChoice, Look};
use anyhow::{anyhow, bail, Context, Result};
use rainbrot_core::animation::Movie;
use rainbrot_core::canvas::{Exposure, Header, Range};
use rainbrot_core::project::Project;
use rainbrot_core::render::Renderer;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Memory for the canvases of frames that are rendered together.
pub const TOGETHER: usize = 1 << 29;

pub struct Job<'a> {
    pub movie: Movie,
    pub output: &'a Path,
    pub first: u32,
    pub last: Option<u32>,
    pub every: u32,
    pub quality: f64,
    pub gpu: Option<&'a GpuChoice>,
    pub look: &'a Look,
    pub settle: f64,
}

pub fn canvas_path(output: &Path, view: &str, frame: u32) -> PathBuf {
    output.join(view).join(format!("{frame:05}.rain"))
}

pub fn ranges(p: &Project) -> Vec<Range> {
    (0..)
        .zip(&p.beams)
        .map(|(beam, b)| Range { beam, start: 0, count: b.samples })
        .filter(|r| r.count > 0)
        .collect()
}

/// Whether every canvas of a frame is there, from this very project.
fn is_done(output: &Path, frame: u32, p: &Project) -> bool {
    let id = p.id();
    p.views.iter().all(|v| {
        read_header(&canvas_path(output, &v.name, frame))
            .is_some_and(|h| h.project == id && h.ranges == ranges(p))
    })
}

/// The header of a canvas file, if the file is there and has the right length.
pub fn read_header(path: &Path) -> Option<Header> {
    let mut file = std::fs::File::open(path).ok()?;
    let size = file.metadata().ok()?.len();
    let header = Header::read(&mut file).ok()?;
    let at = std::io::Seek::stream_position(&mut file).ok()?;
    (at + header.body_size() == size).then_some(header)
}

/// Everything about a project apart from its views, and its sample counts.
pub fn orbits_of(p: &Project) -> (String, Vec<Range>) {
    (Project { views: vec![], ..p.clone() }.id(), ranges(p))
}

/// Renders samples of frames that differ only in their views. They share their
/// orbits, and each gets the canvases it would have got alone.
pub fn expose(
    group: &[(u32, Project)],
    ranges: &[Range],
    gpu: Option<&GpuChoice>,
) -> Result<Vec<Exposure>> {
    let mut all = group[0].1.clone();
    all.views = group.iter().flat_map(|(_, p)| p.views.clone()).collect();
    let mut exposures = match gpu {
        Some(gpu) => {
            let mut g = gpu.open(all.clone())?;
            for &r in ranges {
                g.expose(r, |_| ()).map_err(|e| anyhow!(e))?;
            }
            g.exposures().map_err(|e| anyhow!(e))?
        }
        None => {
            let mut c = Renderer::new(all.clone()).map_err(|e| anyhow!(e))?;
            for &r in ranges {
                c.expose(r).map_err(|e| anyhow!(e))?;
            }
            c.exposures()
        }
    };
    let owners = group.iter().flat_map(|(_, p)| (0..p.views.len()).map(move |v| (p.id(), v)));
    for (e, (id, view)) in exposures.iter_mut().zip(owners) {
        e.header.project = id;
        e.header.view = view as u32;
    }
    Ok(exposures)
}

/// Averages logarithms over neighbouring frames, so that brightness follows the
/// scene without flickering.
fn settle(levels: &[f64], width: f64) -> Vec<f64> {
    if width <= 0.0 {
        return levels.to_vec();
    }
    let n = levels.len() as f64;
    (0..levels.len())
        .map(|i| {
            let (mut sum, mut weight) = (0.0, 0.0);
            // Mirrored at the ends, so that these are not pulled inwards
            let reach = (3.0 * width).ceil().min(n) as i64;
            for d in -reach..=reach {
                let period = 2 * levels.len() as i64;
                let at = (i as i64 + d).rem_euclid(period);
                let at = if at >= levels.len() as i64 { period - 1 - at } else { at };
                let w = (-0.5 * (d as f64 / width).powi(2)).exp();
                sum += w * levels[at as usize].ln();
                weight += w;
            }
            (sum / weight).exp()
        })
        .collect()
}

pub fn animate(job: Job) -> Result<()> {
    let Job { movie, output, .. } = &job;
    if !movie.is_animated() {
        bail!("this project has no [animation] table");
    }
    if !(job.quality > 0.0 && job.quality.is_finite()) {
        bail!("quality must be above 0");
    }
    let last = job.last.unwrap_or(movie.frames - 1).min(movie.frames - 1);
    let numbers: Vec<u32> = (job.first..=last).step_by(job.every as usize).collect();
    if numbers.is_empty() {
        bail!("there are no frames to render; the last one is {}", movie.frames - 1);
    }
    let mut frames = Vec::new();
    for &n in &numbers {
        let mut p = movie.frame(n).map_err(|e| anyhow!(e))?;
        for b in &mut p.beams {
            b.samples = (b.samples as f64 * job.quality).ceil() as u64;
        }
        frames.push((n, p));
    }
    let views: Vec<String> = frames[0].1.views.iter().map(|v| v.name.clone()).collect();
    for v in &views {
        std::fs::create_dir_all(output.join(v))?;
    }

    let mut todo: Vec<(u32, Project)> =
        frames.into_iter().filter(|(n, p)| !is_done(output, *n, p)).collect();
    let total = todo.len();
    if total < numbers.len() {
        eprintln!("{} of {} frames were already there", numbers.len() - total, numbers.len());
    }
    let begun = Instant::now();
    let mut spoke = begun;
    let mut done = 0;
    while !todo.is_empty() {
        let orbits = orbits_of(&todo[0].1);
        let most = (TOGETHER / canvas_size(&todo[0].1)).max(1);
        let count = todo.iter().take(most).take_while(|(_, p)| orbits_of(p) == orbits).count();
        let group: Vec<_> = todo.drain(..count).collect();
        let mut exposures = expose(&group, &orbits.1, job.gpu)?.into_iter();
        for (n, p) in &group {
            for v in &p.views {
                let e = exposures.next().expect("one canvas for each view");
                write_canvas(&canvas_path(output, &v.name, *n), &e)?;
            }
        }
        done += count;
        if spoke.elapsed() > Duration::from_secs(5) || done == total {
            spoke = Instant::now();
            let left = begun.elapsed().as_secs_f64() / done as f64 * (total - done) as f64;
            eprintln!("{done} of {total} frames, about {left:.0} s left");
        }
    }

    develop_all(output, &views, &numbers, movie.fps / job.every as f64, job.look, job.settle)
}

/// Bytes of a project's canvases.
pub fn canvas_size(p: &Project) -> usize {
    p.views.iter().map(|v| v.width as usize * v.height as usize * 24).sum()
}

/// Makes pictures and a video from finished frames.
pub fn develop_all(
    output: &Path,
    views: &[String],
    numbers: &[u32],
    fps: f64,
    look: &Look,
    seconds: f64,
) -> Result<()> {
    for view in views {
        let levels = numbers
            .iter()
            .map(|n| Ok(white_level(&read_canvas(&canvas_path(output, view, *n))?, look)))
            .collect::<Result<Vec<_>>>()?;
        let levels = settle(&levels, 0.5 * seconds * fps);
        let mut pictures = Vec::new();
        for (n, white) in numbers.iter().zip(levels) {
            let e = read_canvas(&canvas_path(output, view, *n))?;
            let png = output.join(view).join(format!("{n:05}.png"));
            write_png_with(&png, &e, white, look)?;
            pictures.push(png);
        }
        video(&output.join(format!("{view}.mp4")), fps, &pictures)?;
    }
    Ok(())
}

/// Frame numbers can have gaps, so the pictures go to ffmpeg through a pipe.
fn video(to: &Path, fps: f64, pictures: &[PathBuf]) -> Result<()> {
    let started = Command::new("ffmpeg")
        .args(["-y", "-loglevel", "error", "-f", "image2pipe", "-c:v", "png"])
        .args(["-framerate", &fps.to_string(), "-i", "-"])
        // Players expect even sizes and this pixel format
        .args(["-vf", "pad=ceil(iw/2)*2:ceil(ih/2)*2"])
        .args(["-c:v", "libx264", "-crf", "16", "-pix_fmt", "yuv420p"])
        .arg(to)
        .stdin(Stdio::piped())
        .spawn();
    let mut ffmpeg = match started {
        Ok(child) => child,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            eprintln!("the pictures are ready; install ffmpeg to get {}", to.display());
            return Ok(());
        }
        Err(e) => return Err(e).context("starting ffmpeg"),
    };
    let mut pipe = ffmpeg.stdin.take().expect("stdin is piped");
    // If this fails, ffmpeg has stopped, and its exit status says more
    let sent = pictures.iter().try_for_each(|p| {
        std::io::copy(&mut std::fs::File::open(p)?, &mut pipe).map(|_| ())
    });
    drop(pipe);
    let status = ffmpeg.wait()?;
    if !status.success() {
        bail!("ffmpeg failed: {status}");
    }
    sent.context("sending pictures to ffmpeg")?;
    eprintln!("wrote {}", to.display());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settling_keeps_steady_levels_and_removes_flicker() {
        for (a, b) in settle(&[7.0; 5], 40.0).iter().zip([7.0; 5]) {
            assert!((a - b).abs() < 1e-9);
        }
        let flicker: Vec<f64> = (0..60).map(|i| 100.0 * if i % 2 == 0 { 1.1 } else { 0.9 }).collect();
        let calm = settle(&flicker, 6.0);
        assert!(calm.windows(2).all(|w| (w[1] / w[0] - 1.0).abs() < 1e-3));
        assert_eq!(settle(&flicker, 0.0), flicker);
    }

    /// Two frames that differ in their camera alone, and one with another beam.
    #[test]
    fn frames_match_ordinary_renders() {
        let text = std::fs::read_to_string("../../projects/flat-to-4d.toml").unwrap();
        let text = text
            .replace("samples = 4000000", "samples = 20000")
            .replace("[5, [0.8, 0.6, 0.6, 0.6]]", "[3, [0.8, 0.6, 0.6, 0.6]]")
            .replace("= 640", "= 64");
        let movie = Movie::from_toml(&text).unwrap();
        let frames: Vec<_> = [90, 120].map(|n| (n, movie.frame(n).unwrap())).into();
        assert_eq!(orbits_of(&frames[0].1), orbits_of(&frames[1].1));
        assert_ne!(orbits_of(&frames[0].1), orbits_of(&movie.frame(60).unwrap()));
        let together = expose(&frames, &ranges(&frames[0].1), None).unwrap();
        for ((_, p), e) in frames.iter().zip(&together) {
            let mut alone = Renderer::new(p.clone()).unwrap();
            alone.expose(Range { beam: 0, start: 0, count: 20_000 }).unwrap();
            assert!(e.counts.iter().sum::<u64>() > 10_000);
            assert_eq!(*e, alone.exposures()[0]);
        }
        assert_ne!(together[0].counts, together[1].counts);
    }
}
