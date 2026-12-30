//! What the coordinator and its workers say to each other, as JSON over HTTP.
//!
//! - `POST /lease` with `Ask`, answered by `Answer`
//! - `POST /alive` with `Alive`, while the work goes on
//! - `POST /result/<job>/<frame>` with that frame's canvases, compressed by zstd
//! - `POST /jobs/<name>` with a project file
//!
//! A result says which samples it holds, and is judged by that alone. A lease only
//! keeps two workers from doing the same samples.

use rainbrot_core::canvas::{Exposure, Range};
use serde::{Deserialize, Serialize};
use std::io::{self, Read, Write};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Ask {
    /// Different for every worker process.
    pub worker: String,
    pub device: String,
    /// Speed of the last lease: its job, and samples per second.
    pub speed: Option<(String, f64)>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum Answer {
    Work(Lease),
    /// Everything is handed out, but not everything has come back.
    Wait,
    /// All jobs are finished.
    Idle,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Lease {
    pub id: String,
    pub job: String,
    pub tasks: Vec<Task>,
    /// The lease ends after this many seconds without a sign of life.
    pub timeout: f64,
}

/// Samples of one frame. A still has only frame 0.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Task {
    pub frame: u32,
    pub ranges: Vec<Range>,
    /// The frame's project as TOML, which keeps every number exact.
    pub project: String,
    pub project_id: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Alive {
    pub worker: String,
    pub device: String,
    pub lease: String,
    pub job: String,
    /// What is still to come. A coordinator that was restarted takes it over.
    pub parts: Vec<(u32, Vec<Range>)>,
}

/// One canvas after another.
pub fn write_all(views: &[Exposure], mut w: impl Write) -> io::Result<()> {
    views.iter().try_for_each(|e| e.write(&mut w))
}

pub fn read_all(mut r: impl Read, count: usize) -> io::Result<Vec<Exposure>> {
    let views = (0..count).map(|_| Exposure::read_next(&mut r)).collect::<io::Result<_>>()?;
    match r.read(&mut [0])? {
        0 => Ok(views),
        _ => Err(io::Error::new(io::ErrorKind::InvalidData, "too many canvases")),
    }
}
