//! Renders for a coordinator.

use crate::animate::{canvas_size, expose, orbits_of, TOGETHER};
use crate::protocol::{write_all, Alive, Answer, Ask, Lease};
use crate::GpuChoice;
use anyhow::{anyhow, bail, Context, Result};
use rainbrot_core::canvas::Range;
use rainbrot_core::project::{Precision, Project};
use std::path::Path;
use std::sync::mpsc::{channel, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(clap::Args)]
pub struct Options {
    /// The coordinator, such as http://192.168.1.5:7878
    server: String,
    /// Name to show on the coordinator's page. The default is this computer's name
    #[arg(long)]
    name: Option<String>,
    /// Stop when all jobs are finished, instead of waiting for more
    #[arg(long)]
    once: bool,
    #[command(flatten)]
    gpu: GpuChoice,
    /// Render on the GPU instead of the CPU
    #[arg(long = "gpu")]
    gpu_on: bool,
}

/// How long to keep trying when the coordinator does not answer.
const PATIENCE: Duration = Duration::from_secs(600);

struct Client {
    agent: ureq::Agent,
    server: String,
}

/// Status and text of an answer.
type Reply = (u16, String);

impl Client {
    fn new(server: &str) -> Self {
        let config = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .timeout_connect(Some(Duration::from_secs(10)))
            .timeout_global(Some(Duration::from_secs(600)))
            .build();
        Self { agent: config.into(), server: server.trim_end_matches('/').to_string() }
    }

    fn post(&self, path: &str, body: &[u8]) -> Result<Reply> {
        let mut answer = self.agent.post(format!("{}{path}", self.server)).send(body)?;
        let text = answer.body_mut().with_config().limit(1 << 30).read_to_string()?;
        Ok((answer.status().as_u16(), text))
    }

    /// Tries again for a while when the coordinator cannot be reached or has a
    /// problem of its own.
    fn insist(&self, path: &str, body: &[u8]) -> Result<Reply> {
        let begun = Instant::now();
        let mut pause = Duration::from_millis(500);
        loop {
            let problem = match self.post(path, body) {
                Ok((status, text)) if status >= 500 => anyhow!("{text}"),
                Ok(reply) => return Ok(reply),
                Err(e) => e,
            };
            if begun.elapsed() > PATIENCE {
                return Err(problem.context(format!("giving up on {}", self.server)));
            }
            eprintln!("{}: {problem:#}; trying again", self.server);
            std::thread::sleep(pause);
            pause = (pause * 2).min(Duration::from_secs(15));
        }
    }
}

pub fn work(o: Options) -> Result<()> {
    let client = Arc::new(Client::new(&o.server));
    let host = std::fs::read_to_string("/proc/sys/kernel/hostname").unwrap_or_default();
    let name = o.name.clone().unwrap_or_else(|| match host.trim() {
        "" => "worker".into(),
        h => h.into(),
    });
    let worker = format!("{name} ({})", std::process::id());
    let device = if o.gpu_on { "GPU" } else { "CPU" }.to_string();
    let mut speed = None;
    let mut told_waiting = false;
    loop {
        let ask = Ask { worker: worker.clone(), device: device.clone(), speed: speed.clone() };
        let (status, text) = client.insist("/lease", &serde_json::to_vec(&ask)?)?;
        if status != 200 {
            bail!("the coordinator refused: {text}");
        }
        match serde_json::from_str(&text).context("reading the coordinator's answer")? {
            Answer::Idle if o.once => return Ok(()),
            Answer::Idle | Answer::Wait => {
                if !std::mem::replace(&mut told_waiting, true) {
                    eprintln!("waiting for work");
                }
                std::thread::sleep(Duration::from_secs(2));
            }
            Answer::Work(lease) => {
                told_waiting = false;
                let samples: u64 =
                    lease.tasks.iter().flat_map(|t| &t.ranges).map(|r| r.count).sum();
                let begun = Instant::now();
                run(&o, &client, &worker, &device, &lease)?;
                let took = begun.elapsed().as_secs_f64();
                eprintln!(
                    "{}: {} frame(s), {:.1} M samples in {took:.1} s",
                    lease.job,
                    lease.tasks.len(),
                    samples as f64 / 1e6
                );
                speed = Some((lease.job, samples as f64 / took.max(1e-3)));
            }
        }
    }
}

fn run(
    o: &Options,
    client: &Arc<Client>,
    worker: &str,
    device: &str,
    lease: &Lease,
) -> Result<()> {
    let alive = Arc::new(Mutex::new(Alive {
        worker: worker.into(),
        device: device.into(),
        lease: lease.id.clone(),
        job: lease.job.clone(),
        parts: lease.tasks.iter().map(|t| (t.frame, t.ranges.clone())).collect(),
    }));
    let (stop, stopped) = channel::<()>();
    let pulse = {
        let (client, alive) = (client.clone(), alive.clone());
        let every = Duration::from_secs_f64((lease.timeout / 4.0).max(0.05));
        std::thread::spawn(move || {
            while let Err(RecvTimeoutError::Timeout) = stopped.recv_timeout(every) {
                let body = serde_json::to_vec(&*alive.lock().unwrap()).expect("plain data");
                // Missing one is harmless, and the results say more
                let _ = client.post("/alive", &body);
            }
        })
    };
    let result = render(o, client, lease, |frame| {
        alive.lock().unwrap().parts.retain(|(f, _)| *f != frame);
    });
    drop(stop);
    let _ = pulse.join();
    result
}

fn render(o: &Options, client: &Client, lease: &Lease, sent: impl Fn(u32)) -> Result<()> {
    let mut tasks: Vec<(u32, Project, &[Range])> = Vec::new();
    for t in &lease.tasks {
        let p = Project::from_toml(&t.project).map_err(|e| anyhow!(e))?;
        if p.id() != t.project_id {
            bail!("the coordinator has another version of rainbrot");
        }
        tasks.push((t.frame, p, &t.ranges));
    }
    while !tasks.is_empty() {
        let same = |(_, p, r): &(u32, Project, &[Range])| (orbits_of(p).0, r.to_vec());
        let first = same(&tasks[0]);
        let most = (TOGETHER / canvas_size(&tasks[0].1)).max(1);
        let count = tasks.iter().take(most).take_while(|t| same(t) == first).count();
        let group: Vec<_> = tasks.drain(..count).map(|(n, p, _)| (n, p)).collect();
        // The GPU has no wide kernels yet
        let floats = matches!(group[0].1.fractal.precision, Precision::F32 | Precision::F64);
        let gpu = (o.gpu_on && floats).then_some(&o.gpu);
        let mut exposures = expose(&group, &first.1, gpu)?.into_iter();
        for (frame, p) in &group {
            let views: Vec<_> = exposures.by_ref().take(p.views.len()).collect();
            let mut body = zstd::Encoder::new(Vec::new(), 1)?;
            write_all(&views, &mut body)?;
            let path = format!("/result/{}/{frame}", lease.job);
            let (status, text) = client.insist(&path, &body.finish()?)?;
            if status != 200 {
                // Such as samples that came from someone else in the meantime
                eprintln!("frame {frame} was not needed: {text}");
            }
            sent(*frame);
        }
    }
    Ok(())
}

pub fn submit(server: &str, path: &Path, name: Option<String>) -> Result<()> {
    crate::read_movie(path)?;
    let text = std::fs::read(path)?;
    let name = match name {
        Some(n) => n,
        None => crate::server::job_name(path)?,
    };
    let (status, answer) = Client::new(server).post(&format!("/jobs/{name}"), &text)?;
    if status != 200 {
        bail!("{answer}");
    }
    println!("{answer}");
    Ok(())
}
