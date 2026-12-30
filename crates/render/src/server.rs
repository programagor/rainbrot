//! The coordinator. It cuts jobs into leases, and merges what comes back.
//!
//! Each frame's canvases are kept in one file, whose headers list the samples that
//! are in it. That file is replaced in one step, so the counts and the list always
//! agree, whatever happens in between. Leases are kept in memory only.

use crate::animate::{canvas_path, develop_all, ranges, read_header};
use crate::protocol::{read_all, write_all, Alive, Answer, Ask, Lease, Task};
use crate::{white_level, write_png, Look};
use anyhow::{anyhow, bail, Context, Result};
use rainbrot_core::animation::Movie;
use rainbrot_core::canvas::{gaps, join_ranges, Exposure, Header, Range};
use rainbrot_core::project::Project;
use std::collections::{BTreeMap, HashMap};
use std::fs::File;
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Sender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};
use tiny_http::{Header as HttpHeader, Method, Request, Response};

#[derive(clap::Args)]
pub struct Options {
    /// Projects to render. Unfinished jobs in the output folder carry on as well
    projects: Vec<PathBuf>,
    /// Folder for the results, with one folder for each job
    #[arg(short, long, default_value = "out")]
    output: PathBuf,
    /// Address to listen on. Use 0.0.0.0:7878 to let other computers in. There is no
    /// password, so do that only on a network you trust
    #[arg(long, default_value = "127.0.0.1:7878")]
    listen: String,
    /// Seconds of work to hand out at a time
    #[arg(long, default_value_t = 60.0)]
    lease: f64,
    /// Seconds without a sign of life until a worker's samples go to someone else
    #[arg(long, default_value_t = 60.0)]
    timeout: f64,
    /// Stop when all jobs are finished
    #[arg(long)]
    once: bool,
    #[command(flatten)]
    look: Look,
    /// In animations, brightness changes are spread over about this many seconds
    #[arg(long, default_value_t = 1.0)]
    settle: f64,
}

/// Samples in a worker's first lease, and how much faster later ones may grow.
const FIRST: u64 = 1 << 17;
const GROWTH: f64 = 8.0;

struct Frame {
    project: Project,
    id: String,
    wanted: Vec<Range>,
    done: Vec<Range>,
    complete: bool,
}

struct Job {
    movie: Movie,
    frames: Vec<Frame>,
    /// Whether the last steps have been started.
    finishing: bool,
    /// What happened to them.
    outcome: Option<Result<(), String>>,
}

struct Held {
    worker: String,
    job: String,
    parts: Vec<(u32, Vec<Range>)>,
    until: Instant,
}

struct Worker {
    device: String,
    /// Samples per second for each job.
    speeds: HashMap<String, f64>,
    last: Instant,
    /// Samples accepted from this worker's leases.
    samples: u64,
}

#[derive(Default)]
struct State {
    jobs: BTreeMap<String, Job>,
    leases: HashMap<String, Held>,
    workers: BTreeMap<String, Worker>,
    counter: u64,
}

struct Server {
    options: Options,
    /// Makes lease names differ from those before a restart.
    started: u128,
    state: Mutex<State>,
    /// Held while a frame's file is read, merged and replaced.
    files: Mutex<()>,
    finish: Mutex<Sender<String>>,
}

/// An answer other than success.
struct Refusal(u16, String);

impl From<anyhow::Error> for Refusal {
    fn from(e: anyhow::Error) -> Self {
        Refusal(500, format!("{e:#}"))
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// A job takes its name from its file. It becomes a folder and part of addresses.
pub fn job_name(path: &Path) -> Result<String> {
    let name = path.file_stem().and_then(|s| s.to_str()).unwrap_or_default().to_string();
    check_name(&name)?;
    Ok(name)
}

fn check_name(name: &str) -> Result<()> {
    let plain = |c: char| c.is_ascii_alphanumeric() || "-_.".contains(c);
    if name.is_empty() || name.starts_with('.') || !name.chars().all(plain) {
        bail!("{name:?} cannot be a job's name; use letters, digits, - and _");
    }
    Ok(())
}

/// Replaces a file in one step that also survives a power cut.
fn replace(path: &Path, write: impl FnOnce(&mut BufWriter<File>) -> std::io::Result<()>) -> Result<()> {
    let part = path.with_extension("part");
    let mut w = BufWriter::new(File::create(&part).with_context(|| format!("creating {part:?}"))?);
    write(&mut w)?;
    w.into_inner().map_err(|e| e.into_error())?.sync_all()?;
    std::fs::rename(&part, path)?;
    if let Some(dir) = path.parent() {
        File::open(dir)?.sync_all()?;
    }
    Ok(())
}

impl Job {
    fn new(movie: Movie) -> Result<Self> {
        let frames = (0..movie.frames)
            .map(|n| {
                let project = movie.frame(n).map_err(|e| anyhow!(e))?;
                let mut names: Vec<_> = project.views.iter().map(|v| &v.name).collect();
                names.sort();
                names.dedup();
                if names.len() < project.views.len() {
                    bail!("two views have the same name");
                }
                for v in &project.views {
                    check_name(&v.name)?;
                }
                let wanted = ranges(&project);
                if wanted.is_empty() {
                    bail!("there are no samples to render");
                }
                Ok(Frame { id: project.id(), wanted, done: vec![], complete: false, project })
            })
            .collect::<Result<_>>()?;
        Ok(Self { movie, frames, finishing: false, outcome: None })
    }

    fn samples(&self) -> (u64, u64) {
        let sum = |r: &[Range]| r.iter().map(|r| r.count).sum::<u64>();
        self.frames.iter().fold((0, 0), |(done, all), f| {
            let wanted = sum(&f.wanted);
            (done + wanted - sum(&gaps(&f.wanted, &f.done)), all + wanted)
        })
    }
}

impl Server {
    fn dir(&self, job: &str) -> PathBuf {
        self.options.output.join(job)
    }

    /// Where a frame's canvases are while samples are missing.
    fn partial(&self, job: &str, frame: u32) -> PathBuf {
        self.dir(job).join("unfinished").join(format!("{frame:05}.rains"))
    }

    fn finished(&self, job: &str, still: bool, view: &str, frame: u32) -> PathBuf {
        if still {
            self.dir(job).join(format!("{view}.rain"))
        } else {
            canvas_path(&self.dir(job), view, frame)
        }
    }

    /// The samples that are safely in a frame's files.
    fn stored(&self, job: &str, still: bool, frame: u32, f: &Frame) -> Vec<Range> {
        let ours = |h: &Header| h.project == f.id;
        let partial = File::open(self.partial(job, frame)).ok().and_then(|r| Header::read(r).ok());
        if let Some(h) = partial.filter(ours) {
            return h.ranges;
        }
        let mut headers = f
            .project
            .views
            .iter()
            .map(|v| read_header(&self.finished(job, still, &v.name, frame)).filter(ours));
        let Some(Some(first)) = headers.next() else { return vec![] };
        let equal = headers.all(|h| h.is_some_and(|h| h.ranges == first.ranges));
        if equal { first.ranges } else { vec![] }
    }

    /// The same with the counts, for merging.
    fn load(&self, job: &str, still: bool, frame: u32, f: &Frame) -> Result<Option<Vec<Exposure>>> {
        if f.done.is_empty() {
            return Ok(None);
        }
        let partial = self.partial(job, frame);
        let views = if partial.exists() {
            read_all(BufReader::new(File::open(&partial)?), f.project.views.len())?
        } else {
            let read = |v: &str| crate::read_canvas(&self.finished(job, still, v, frame));
            f.project.views.iter().map(|v| read(&v.name)).collect::<Result<_>>()?
        };
        if views.iter().any(|e| e.header.project != f.id || e.header.ranges != f.done) {
            bail!("{partial:?} has changed since it was read");
        }
        Ok(Some(views))
    }

    /// Adds a job, or more samples to one that is known.
    fn add(&self, name: &str, text: &str) -> Result<String> {
        check_name(name)?;
        let movie = Movie::from_toml(text).map_err(|e| anyhow!(e))?;
        let mut job = Job::new(movie)?;
        let _files = lock(&self.files);
        let mut state = lock(&self.state);
        let dir = self.dir(name);
        let file = dir.join("project.toml");
        if let Ok(old) = std::fs::read_to_string(&file) {
            let old = Movie::from_toml(&old).and_then(|m| Job::new(m).map_err(|e| format!("{e:#}")));
            let same = old.is_ok_and(|old| {
                old.frames.len() == job.frames.len()
                    && old.frames.iter().zip(&job.frames).all(|(a, b)| a.id == b.id)
            });
            if !same {
                bail!("there is already another job named {name:?} in {dir:?}");
            }
        }
        std::fs::create_dir_all(dir.join("unfinished"))?;
        let still = !job.movie.is_animated();
        if !still {
            for v in &job.frames[0].project.views {
                std::fs::create_dir_all(dir.join(&v.name))?;
            }
        }
        for n in 0..job.frames.len() {
            let done = self.stored(name, still, n as u32, &job.frames[n]);
            let f = &mut job.frames[n];
            f.done = done;
            if gaps(&f.wanted, &f.done).is_empty() {
                // It may have been stopped just before this step
                self.complete(name, still, n as u32, f)?;
                f.complete = true;
            }
        }
        replace(&file, |w| w.write_all(text.as_bytes()))?;
        let (done, all) = job.samples();
        state.jobs.insert(name.into(), job);
        self.check_finished(&mut state, name);
        Ok(format!("{name}: {:.1}% of {:.1} M samples are done", 100.0 * done as f64 / all as f64, all as f64 / 1e6))
    }

    /// Moves a complete frame to its final files.
    fn complete(&self, job: &str, still: bool, frame: u32, f: &Frame) -> Result<()> {
        let partial = self.partial(job, frame);
        if !partial.exists() {
            return Ok(());
        }
        let views = self.load(job, still, frame, f)?.context("a complete frame has canvases")?;
        for (v, e) in f.project.views.iter().zip(&views) {
            replace(&self.finished(job, still, &v.name, frame), |w| e.write(w))?;
        }
        std::fs::remove_file(partial)?;
        Ok(())
    }

    fn check_finished(&self, state: &mut State, name: &str) {
        let Some(job) = state.jobs.get_mut(name) else { return };
        if !job.finishing && job.frames.iter().all(|f| f.complete) {
            job.finishing = true;
            let _ = lock(&self.finish).send(name.into());
        }
    }

    /// Pictures and videos, once all counts are in.
    fn develop(&self, name: &str) -> Result<()> {
        let (views, frames, fps, animated) = {
            let state = lock(&self.state);
            let job = &state.jobs[name];
            let views: Vec<_> =
                job.frames[0].project.views.iter().map(|v| v.name.clone()).collect();
            (views, job.movie.frames, job.movie.fps, job.movie.is_animated())
        };
        let (dir, look) = (self.dir(name), &self.options.look);
        if animated {
            let numbers: Vec<u32> = (0..frames).collect();
            return develop_all(&dir, &views, &numbers, fps, look, self.options.settle);
        }
        for v in views {
            let e = crate::read_canvas(&self.finished(name, true, &v, 0))?;
            write_png(&dir.join(format!("{v}.png")), &e, look)?;
        }
        Ok(())
    }

    fn lease(&self, ask: Ask) -> Answer {
        let mut state = lock(&self.state);
        let state = &mut *state;
        let now = Instant::now();
        let worker = state.workers.entry(ask.worker.clone()).or_insert_with(|| Worker {
            device: String::new(),
            speeds: HashMap::new(),
            last: now,
            samples: 0,
        });
        worker.device = ask.device;
        worker.last = now;
        if let Some((job, speed)) = ask.speed.filter(|(_, s)| s.is_finite() && *s > 0.0) {
            let old = worker.speeds.get(&job).copied().unwrap_or(FIRST as f64 / self.options.lease);
            worker.speeds.insert(job, speed.min(old * GROWTH));
        }
        // Whoever asks for more has nothing left to do
        state.leases.retain(|_, l| l.until > now && l.worker != ask.worker);

        for (name, job) in &state.jobs {
            let mut budget = match worker.speeds.get(name) {
                Some(s) => (s * self.options.lease).max(1.0) as u64,
                None => FIRST,
            };
            let enough = budget / 10;
            let mut held: HashMap<u32, Vec<Range>> = HashMap::new();
            for l in state.leases.values().filter(|l| l.job == *name) {
                for (frame, r) in &l.parts {
                    held.entry(*frame).or_default().extend(r);
                }
            }
            let mut tasks = Vec::new();
            for (n, f) in job.frames.iter().enumerate().filter(|(_, f)| !f.complete) {
                let mut free = gaps(&f.wanted, &f.done);
                if let Some(h) = held.get(&(n as u32)) {
                    let mut h = h.clone();
                    h.sort();
                    free = gaps(&free, &h);
                }
                let mut take = Vec::new();
                for r in free {
                    let count = r.count.min(budget);
                    if count > 0 {
                        take.push(Range { count, ..r });
                        budget -= count;
                    }
                }
                if !take.is_empty() {
                    let project = toml::to_string(&f.project).expect("projects serialise");
                    tasks.push(Task {
                        frame: n as u32,
                        ranges: take,
                        project,
                        project_id: f.id.clone(),
                    });
                }
                if budget <= enough {
                    break;
                }
            }
            if !tasks.is_empty() {
                state.counter += 1;
                let id = format!("{}-{}", self.started, state.counter);
                state.leases.insert(
                    id.clone(),
                    Held {
                        worker: ask.worker,
                        job: name.clone(),
                        parts: tasks.iter().map(|t| (t.frame, t.ranges.clone())).collect(),
                        until: now + Duration::from_secs_f64(self.options.timeout),
                    },
                );
                let timeout = self.options.timeout;
                return Answer::Work(Lease { id, job: name.clone(), tasks, timeout });
            }
        }
        let busy = state.jobs.values().any(|j| j.frames.iter().any(|f| !f.complete));
        if busy { Answer::Wait } else { Answer::Idle }
    }

    fn alive(&self, a: Alive) {
        let mut state = lock(&self.state);
        let state = &mut *state;
        let now = Instant::now();
        let until = now + Duration::from_secs_f64(self.options.timeout);
        state.leases.retain(|_, l| l.until > now);
        let device = a.device;
        let worker = state.workers.entry(a.worker.clone()).or_insert_with(|| Worker {
            device,
            speeds: HashMap::new(),
            last: now,
            samples: 0,
        });
        worker.last = now;
        if let Some(l) = state.leases.get_mut(&a.lease) {
            l.until = until;
            return;
        }
        // From before a restart, or late. It can go on if nobody else has the samples
        let Some(job) = state.jobs.get(&a.job) else { return };
        let free = a.parts.iter().all(|(n, r)| {
            let Some(f) = job.frames.get(*n as usize) else { return false };
            let held = state.leases.values().filter(|l| l.job == a.job).flat_map(|l| {
                l.parts.iter().filter(|(m, _)| m == n).flat_map(|(_, r)| r.iter().copied())
            });
            gaps(r, &f.wanted).is_empty()
                && join_ranges(f.done.iter().copied().chain(held).chain(r.clone()).collect())
                    .is_ok()
        });
        if free && !a.parts.is_empty() {
            let held = Held { worker: a.worker, job: a.job, parts: a.parts, until };
            state.leases.insert(a.lease, held);
        }
    }

    fn result(&self, name: &str, frame: u32, body: impl Read) -> Result<String, Refusal> {
        // Without the lock, as this may take long
        let (count, id, sizes, wanted, still) = {
            let state = lock(&self.state);
            let job = state.jobs.get(name).ok_or(Refusal(404, "there is no such job".into()))?;
            let f = job
                .frames
                .get(frame as usize)
                .ok_or(Refusal(404, "there is no such frame".into()))?;
            let sizes: Vec<_> = f.project.views.iter().map(|v| (v.width, v.height)).collect();
            (sizes.len(), f.id.clone(), sizes, f.wanted.clone(), !job.movie.is_animated())
        };
        let bad = |e: String| Refusal(400, e);
        let most = sizes.iter().map(|(w, h)| *w as u64 * *h as u64 * 24 + (1 << 26)).sum();
        let plain = zstd::Decoder::new(body).map_err(|e| bad(e.to_string()))?.take(most);
        let new = read_all(plain, count).map_err(|e| bad(e.to_string()))?;
        let part = join_ranges(new[0].header.ranges.clone()).map_err(bad)?;
        for (n, (e, size)) in new.iter().zip(sizes).enumerate() {
            let h = &e.header;
            if h.project != id || h.view != n as u32 || (h.width, h.height) != size {
                return Err(bad("this canvas belongs to something else".into()));
            }
            if h.ranges != part {
                return Err(bad("the views hold different samples".into()));
            }
        }
        if part.is_empty() || !gaps(&part, &wanted).is_empty() {
            return Err(bad("these samples were not asked for".into()));
        }

        let _files = lock(&self.files);
        // Only this thread can change the frame's files and its `done` now
        let mut f = {
            let state = lock(&self.state);
            let f = &state.jobs[name].frames[frame as usize];
            let (project, id) = (f.project.clone(), f.id.clone());
            Frame { project, id, wanted: f.wanted.clone(), done: f.done.clone(), complete: false }
        };
        let done = join_ranges([f.done.clone(), part.clone()].concat())
            .map_err(|e| Refusal(409, e))?;
        let views = match self.load(name, still, frame, &f)? {
            None => new,
            Some(mut old) => {
                for (a, b) in old.iter_mut().zip(&new) {
                    a.merge(b).map_err(|e| Refusal(409, e))?;
                }
                old
            }
        };
        replace(&self.partial(name, frame), |w| write_all(&views, w))?;
        drop(views);
        f.done = done;
        {
            let mut state = lock(&self.state);
            let state = &mut *state;
            state.jobs.get_mut(name).unwrap().frames[frame as usize].done = f.done.clone();
            for l in state.leases.values_mut().filter(|l| l.job == name) {
                let has = |(n, r): &(u32, Vec<Range>)| *n == frame && gaps(r, &part).is_empty();
                if l.parts.iter().any(has) {
                    l.parts.retain(|p| !has(p));
                    if let Some(w) = state.workers.get_mut(&l.worker) {
                        w.samples += part.iter().map(|r| r.count).sum::<u64>();
                    }
                }
            }
        }
        if gaps(&f.wanted, &f.done).is_empty() {
            self.complete(name, still, frame, &f)?;
            let mut state = lock(&self.state);
            state.jobs.get_mut(name).unwrap().frames[frame as usize].complete = true;
            self.check_finished(&mut state, name);
        }
        Ok("merged".into())
    }

    /// The newest picture of a view, finished or not.
    fn picture(&self, name: &str, view: &str) -> Result<Vec<u8>> {
        let _files = lock(&self.files);
        let (f, frame, index, still) = {
            let state = lock(&self.state);
            let job = state.jobs.get(name).context("there is no such job")?;
            let has = |f: &Frame| !f.done.is_empty();
            let frame = job.frames.iter().rposition(has).context("there is nothing to see yet")?;
            let f = &job.frames[frame];
            let index = f.project.views.iter().position(|v| v.name == view);
            let index = index.context("there is no such view")?;
            let (project, id) = (f.project.clone(), f.id.clone());
            let f = Frame { project, id, wanted: vec![], done: f.done.clone(), complete: false };
            (f, frame as u32, index, !job.movie.is_animated())
        };
        let views = self.load(name, still, frame, &f)?.context("there is nothing to see yet")?;
        drop(_files);
        let (e, look) = (&views[index], &self.options.look);
        let pixels =
            rainbrot_core::develop::develop(&e.counts, white_level(e, look), look.exposure);
        let mut out = Vec::new();
        let mut enc = png::Encoder::new(&mut out, e.header.width, e.header.height);
        enc.set_color(png::ColorType::Rgb);
        enc.set_depth(png::BitDepth::Eight);
        enc.write_header()?.write_image_data(&pixels)?;
        Ok(out)
    }

    fn page(&self) -> String {
        let state = lock(&self.state);
        let mut out = String::from(
            "<!doctype html><meta charset=utf-8><meta name=viewport content='width=device-width'>\
             <meta http-equiv=refresh content=5><title>rainbrot</title><style>\
             body{background:#111;color:#ddd;font:16px system-ui;margin:2em auto;max-width:60em;\
             padding:0 1em}progress{width:100%}img{max-width:20em;margin:.5em .5em 0 0}\
             td,th{text-align:left;padding:.2em 1.5em .2em 0}</style><h1>rainbrot</h1>",
        );
        let now = Instant::now();
        let active = |w: &str| state.leases.values().find(|l| l.worker == w && l.until > now);
        for (name, job) in &state.jobs {
            let (done, all) = job.samples();
            let frames = job.frames.iter().filter(|f| f.complete).count();
            let share = done as f64 / all as f64;
            out += &format!("<h2>{}</h2><progress value={share}></progress><p>", escape(name));
            out += &format!(
                "{:.1}% of {:.1} M samples",
                (share * 1000.0).floor() / 10.0,
                all as f64 / 1e6
            );
            if job.movie.is_animated() {
                out += &format!(", {frames} of {} frames finished", job.frames.len());
            }
            let speed: f64 = state
                .workers
                .iter()
                .filter(|(w, _)| active(w).is_some_and(|l| l.job == *name))
                .filter_map(|(_, w)| w.speeds.get(name))
                .sum();
            out += &match &job.outcome {
                Some(Ok(())) => ", pictures ready".to_string(),
                Some(Err(e)) => format!(", but making pictures failed: {}", escape(e)),
                None if job.finishing => ", making pictures".to_string(),
                None if speed > 0.0 => {
                    format!(", about {:.0} min left", ((all - done) as f64 / speed / 60.0).ceil())
                }
                None => String::new(),
            };
            out += "</p>";
            if done > 0 {
                for v in &job.frames[0].project.views {
                    let (j, v) = (escape(name), escape(&v.name));
                    out += &format!("<img src='/picture/{j}/{v}?{done}' alt='{v}'>");
                }
            }
        }
        if state.jobs.is_empty() {
            out += "<p>There are no jobs. Add one with <code>rainbrot submit</code>.</p>";
        }
        out += "<h2>Workers</h2><table><tr><th>Name<th>Runs on<th>Doing<th>M samples<th>Last seen</tr>";
        for (name, w) in &state.workers {
            let doing = active(name).map_or("nothing".into(), |l| escape(&l.job));
            out += &format!(
                "<tr><td>{}<td>{}<td>{doing}<td>{:.1}<td>{} s ago</tr>",
                escape(name),
                escape(&w.device),
                w.samples as f64 / 1e6,
                w.last.elapsed().as_secs()
            );
        }
        out + "</table>"
    }

    fn answer(&self, r: &mut Request) -> Result<(&'static str, Vec<u8>), Refusal> {
        let url = r.url().split('?').next().unwrap_or("").to_string();
        let path: Vec<&str> = url.trim_matches('/').split('/').collect();
        let post = *r.method() == Method::Post;
        let small = |r: &mut Request| {
            let mut body = Vec::new();
            r.as_reader().take(1 << 26).read_to_end(&mut body).map(|_| body)
        };
        let broken = |e: &dyn std::fmt::Display| Refusal(400, e.to_string());
        const TEXT: &str = "text/plain; charset=utf-8";
        match (post, &path[..]) {
            (false, [""]) => Ok(("text/html; charset=utf-8", self.page().into_bytes())),
            (false, ["picture", job, view]) => self
                .picture(job, view)
                .map(|p| ("image/png", p))
                .map_err(|e| Refusal(404, e.to_string())),
            (true, ["lease"]) => {
                let body = small(r).map_err(|e| broken(&e))?;
                let ask = serde_json::from_slice(&body).map_err(|e| broken(&e))?;
                let answer = serde_json::to_vec(&self.lease(ask)).expect("plain data");
                Ok(("application/json", answer))
            }
            (true, ["alive"]) => {
                let body = small(r).map_err(|e| broken(&e))?;
                self.alive(serde_json::from_slice(&body).map_err(|e| broken(&e))?);
                Ok((TEXT, vec![]))
            }
            (true, ["result", job, frame]) => {
                let frame = frame.parse().map_err(|e| broken(&e))?;
                Ok((TEXT, self.result(job, frame, r.as_reader())?.into_bytes()))
            }
            (true, ["jobs", name]) => {
                let body = small(r).map_err(|e| broken(&e))?;
                let text = String::from_utf8(body).map_err(|e| broken(&e))?;
                let said = self.add(name, &text).map_err(|e| Refusal(409, format!("{e:#}")))?;
                eprintln!("{said}");
                Ok((TEXT, said.into_bytes()))
            }
            _ => Err(Refusal(404, "there is nothing here".into())),
        }
    }
}

fn escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('\'', "&#39;")
}

pub fn serve(options: Options) -> Result<()> {
    if !(options.lease > 0.0 && options.lease < 1e6 && options.timeout > 0.0 && options.timeout < 1e6)
    {
        bail!("lease and timeout must be above 0");
    }
    std::fs::create_dir_all(&options.output)?;
    let mut jobs: BTreeMap<String, PathBuf> = BTreeMap::new();
    for entry in std::fs::read_dir(&options.output)? {
        let file = entry?.path().join("project.toml");
        if file.is_file() {
            let name = file.parent().and_then(|p| p.file_name()).and_then(|n| n.to_str());
            jobs.insert(name.context("a job's folder has an unreadable name")?.into(), file);
        }
    }
    for p in &options.projects {
        jobs.insert(job_name(p)?, p.clone());
    }
    let http = tiny_http::Server::http(&options.listen)
        .map_err(|e| anyhow!("listening on {}: {e}", options.listen))?;
    let (finish, to_finish) = channel();
    let server = Arc::new(Server {
        started: std::time::UNIX_EPOCH.elapsed()?.as_nanos(),
        state: Mutex::default(),
        files: Mutex::default(),
        finish: Mutex::new(finish),
        options,
    });
    for (name, file) in jobs {
        let text = std::fs::read_to_string(&file).with_context(|| format!("reading {file:?}"))?;
        eprintln!("{}", server.add(&name, &text).with_context(|| format!("{file:?}"))?);
    }
    let address = http.server_addr();
    eprintln!("open http://{address} for progress, and start workers with");
    eprintln!("  rainbrot work http://{address}");

    let http = Arc::new(http);
    // Uploads can be slow, so there are more threads than processors would need
    for _ in 0..16 {
        let (server, http) = (server.clone(), http.clone());
        std::thread::spawn(move || {
            while let Ok(mut request) = http.recv() {
                let (status, kind, body) = match server.answer(&mut request) {
                    Ok((kind, body)) => (200, kind, body),
                    Err(Refusal(status, e)) => {
                        eprintln!("{} {}: {e}", request.method(), request.url());
                        (status, "text/plain; charset=utf-8", e.into_bytes())
                    }
                };
                let kind = HttpHeader::from_bytes("Content-Type", kind).expect("plain header");
                let answer = Response::from_data(body).with_status_code(status).with_header(kind);
                let _ = request.respond(answer);
            }
        });
    }
    loop {
        while let Ok(name) = to_finish.recv_timeout(Duration::from_millis(500)) {
            let outcome = server.develop(&name).map_err(|e| format!("{e:#}"));
            match &outcome {
                Ok(()) => eprintln!("{name}: finished, in {:?}", server.dir(&name)),
                Err(e) => eprintln!("{name}: all samples are in, but making pictures failed: {e}"),
            }
            if let Some(job) = lock(&server.state).jobs.get_mut(&name) {
                job.outcome = Some(outcome);
            }
        }
        if server.options.once && lock(&server.state).jobs.values().all(|j| j.outcome.is_some()) {
            // Time for the workers to hear that nothing is left
            std::thread::sleep(Duration::from_secs(5));
            return Ok(());
        }
    }
}
