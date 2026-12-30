//! Integer photon counts, three channels per pixel, and the file they live in.

use serde::{Deserialize, Serialize};
use std::io::{self, Read, Write};
use std::sync::atomic::{AtomicU64, Ordering};

pub struct Canvas {
    pub width: u32,
    pub height: u32,
    /// Row by row from the top, r g b interleaved.
    cells: Vec<AtomicU64>,
}

impl Canvas {
    pub fn new(width: u32, height: u32) -> Self {
        let n = width as usize * height as usize * 3;
        Self { width, height, cells: (0..n).map(|_| AtomicU64::new(0)).collect() }
    }

    #[inline(always)]
    pub fn add(&self, x: u32, y: u32, channel: usize, photons: u64) {
        let i = (y as usize * self.width as usize + x as usize) * 3 + channel;
        // Relaxed is enough: only the totals matter, not the order.
        self.cells[i].fetch_add(photons, Ordering::Relaxed);
    }

    pub fn clear(&self) {
        self.cells.iter().for_each(|c| c.store(0, Ordering::Relaxed));
    }

    pub fn counts(&self) -> Vec<u64> {
        self.cells.iter().map(|c| c.load(Ordering::Relaxed)).collect()
    }
}

/// A range of one beam's samples.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Range {
    pub beam: u32,
    pub start: u64,
    pub count: u64,
}

/// A finished or partial result: which samples went in, and the counts.
#[derive(Clone, Debug, PartialEq)]
pub struct Exposure {
    pub header: Header,
    pub counts: Vec<u64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Header {
    /// Identifies everything that affects the counts, apart from sample ranges.
    pub project: String,
    pub view: u32,
    pub width: u32,
    pub height: u32,
    /// Sorted, never overlapping, adjacent ranges joined.
    pub ranges: Vec<Range>,
}

const MAGIC: &[u8; 8] = b"RAINBRT1";

fn bad(msg: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg.into())
}

/// Sorts and joins ranges, and refuses any sample that appears twice.
pub fn join_ranges(mut ranges: Vec<Range>) -> Result<Vec<Range>, String> {
    ranges.retain(|r| r.count > 0);
    ranges.sort();
    let mut out: Vec<Range> = Vec::new();
    for r in ranges {
        let end = r.start.checked_add(r.count).ok_or("sample range is too large")?;
        match out.last_mut() {
            Some(l) if l.beam == r.beam && l.start + l.count > r.start => {
                return Err(format!(
                    "beam {} sample {} would be counted twice",
                    r.beam, r.start
                ));
            }
            Some(l) if l.beam == r.beam && l.start + l.count == r.start => l.count = end - l.start,
            _ => out.push(r),
        }
    }
    Ok(out)
}

/// The parts of `wanted` that are not in `taken`. Both must be sorted and must not
/// overlap within themselves, as `join_ranges` returns them.
pub fn gaps(wanted: &[Range], taken: &[Range]) -> Vec<Range> {
    let mut out = Vec::new();
    for w in wanted {
        let (mut at, end) = (w.start, w.start + w.count);
        for t in taken.iter().filter(|t| t.beam == w.beam) {
            let (from, to) = (t.start.max(at), (t.start + t.count).min(end));
            if from < to {
                if at < from {
                    out.push(Range { beam: w.beam, start: at, count: from - at });
                }
                at = to;
            }
        }
        if at < end {
            out.push(Range { beam: w.beam, start: at, count: end - at });
        }
    }
    out
}

impl Exposure {
    pub fn merge(&mut self, other: &Exposure) -> Result<(), String> {
        let (a, b) = (&self.header, &other.header);
        if a.project != b.project {
            return Err("the canvases come from different project versions".into());
        }
        if (a.view, a.width, a.height) != (b.view, b.width, b.height) {
            return Err("the canvases show different views".into());
        }
        let ranges = join_ranges([a.ranges.clone(), b.ranges.clone()].concat())?;
        for (x, y) in self.counts.iter_mut().zip(&other.counts) {
            *x = x.checked_add(*y).ok_or("a canvas cell overflowed")?;
        }
        self.header.ranges = ranges;
        Ok(())
    }

    pub fn write(&self, mut w: impl Write) -> io::Result<()> {
        let header = serde_json::to_vec(&self.header)?;
        w.write_all(MAGIC)?;
        w.write_all(&(header.len() as u64).to_le_bytes())?;
        w.write_all(&header)?;
        for c in &self.counts {
            w.write_all(&c.to_le_bytes())?;
        }
        w.flush()
    }

    /// Reads a file that holds one canvas.
    pub fn read(mut r: impl Read) -> io::Result<Self> {
        let e = Self::read_next(&mut r)?;
        match r.read(&mut [0])? {
            0 => Ok(e),
            _ => Err(bad("canvas file has the wrong size")),
        }
    }

    /// Reads one canvas and leaves what follows it.
    pub fn read_next(mut r: impl Read) -> io::Result<Self> {
        let header = Header::read(&mut r)?;
        let size = header.body_size();
        let mut body = Vec::new();
        r.take(size).read_to_end(&mut body)?;
        if body.len() as u64 != size {
            return Err(bad("canvas file has the wrong size"));
        }
        let counts =
            body.chunks_exact(8).map(|b| u64::from_le_bytes(b.try_into().unwrap())).collect();
        Ok(Self { header, counts })
    }
}

impl Header {
    /// Bytes of counts that follow the header.
    pub fn body_size(&self) -> u64 {
        self.width as u64 * self.height as u64 * 24
    }

    /// Reads the start of a canvas, without its counts.
    pub fn read(mut r: impl Read) -> io::Result<Self> {
        let mut magic = [0; 8];
        r.read_exact(&mut magic)?;
        if &magic != MAGIC {
            return Err(bad("not a rainbrot canvas"));
        }
        let mut len = [0; 8];
        r.read_exact(&mut len)?;
        let len = u64::from_le_bytes(len);
        if len > 1 << 26 {
            return Err(bad("canvas header is too long"));
        }
        let mut header = vec![0; len as usize];
        r.read_exact(&mut header)?;
        Ok(serde_json::from_slice(&header)?)
    }
}
