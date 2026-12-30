//! Keyframes. A project file may hold an `[animation]` table whose tracks change
//! any number in the project over time. Every frame is then an ordinary project,
//! and renders to the same canvas as if it had been written by hand.

use crate::project::Project;
use serde::Deserialize;
use toml::{Table, Value};

/// How values between two keys are found.
#[derive(Clone, Copy, Debug, Default, PartialEq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Curve {
    /// Starts and stops gently, moves evenly through the keys between, and never
    /// overshoots them.
    #[default]
    Smooth,
    Linear,
    /// Jumps at each key.
    Hold,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct TrackDef {
    /// Such as `view.main.camera4.position`, `beam.0.sigma` or
    /// `view.main.camera3.turns.0.degrees`. Views go by name, the rest by number.
    path: String,
    /// Pairs of a time in seconds and a value.
    keys: Vec<(f64, Value)>,
    #[serde(default)]
    curve: Curve,
    /// Interpolates ratios instead of differences, which suits zooms.
    #[serde(default)]
    log: bool,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct AnimationDef {
    seconds: f64,
    #[serde(default = "default_fps")]
    fps: f64,
    #[serde(default, rename = "track")]
    tracks: Vec<TrackDef>,
}

fn default_fps() -> f64 {
    30.0
}

#[derive(Clone, Debug)]
struct Track {
    path: Vec<String>,
    times: Vec<f64>,
    /// One list of numbers per key. They are logarithms if `log` is set.
    values: Vec<Vec<f64>>,
    /// The first key's value, for its nesting.
    shape: Value,
    curve: Curve,
    log: bool,
}

/// A project file, with or without animation.
#[derive(Clone, Debug)]
pub struct Movie {
    base: Table,
    tracks: Vec<Track>,
    pub fps: f64,
    /// A project without animation has one frame.
    pub frames: u32,
}

impl Movie {
    /// Checks every key and the first and last frames.
    pub fn from_toml(text: &str) -> Result<Self, String> {
        let mut base: Table = toml::from_str(text).map_err(|e| e.to_string())?;
        let Some(animation) = base.remove("animation") else {
            // Straight from the text, for errors with line numbers
            Project::from_toml(text)?;
            return Ok(Self { base, tracks: vec![], fps: default_fps(), frames: 1 });
        };
        let def: AnimationDef =
            animation.try_into().map_err(|e: toml::de::Error| format!("animation: {e}"))?;
        let frames = (def.seconds * def.fps).round();
        if !(def.fps > 0.0 && (1.0..=1e6).contains(&frames)) {
            return Err("animation: seconds and fps must give 1 to 1,000,000 frames".into());
        }
        let tracks = def
            .tracks
            .into_iter()
            .map(|t| {
                let path = t.path.clone();
                Track::new(t).map_err(|e| format!("track {path:?}: {e}"))
            })
            .collect::<Result<Vec<_>, _>>()?;
        for (i, t) in tracks.iter().enumerate() {
            if tracks[..i].iter().any(|o| o.path == t.path) {
                return Err(format!("track {:?} appears twice", t.path.join(".")));
            }
        }
        let movie = Self { base, tracks, fps: def.fps, frames: frames as u32 };
        let last = (movie.frames - 1) as f64 / movie.fps;
        let mut times = vec![0.0, last];
        times.extend(movie.tracks.iter().flat_map(|t| &t.times).filter(|t| (0.0..last).contains(*t)));
        for time in times {
            movie.at(time)?;
        }
        Ok(movie)
    }

    pub fn is_animated(&self) -> bool {
        self.frames > 1
    }

    pub fn frame(&self, n: u32) -> Result<Project, String> {
        if n >= self.frames {
            return Err(format!("there are only {} frames, counted from 0", self.frames));
        }
        self.at(n as f64 / self.fps)
    }

    /// The project at a time in seconds.
    pub fn at(&self, time: f64) -> Result<Project, String> {
        let mut table = self.base.clone();
        for t in &self.tracks {
            let path = t.path.join(".");
            let whole = ["samples", "max_iterations"].contains(&t.path.last().unwrap().as_str());
            let value = t.value(time, whole);
            put(&mut table, &t.path, value).map_err(|e| format!("track {path:?}: {e}"))?;
        }
        let project: Project =
            Value::Table(table).try_into().map_err(|e: toml::de::Error| format!("at {time} s: {e}"))?;
        project.check().map_err(|e| format!("at {time} s: {e}"))?;
        Ok(project)
    }
}

/// The numbers in a value, in order.
fn flatten(v: &Value, out: &mut Vec<f64>) -> Result<(), String> {
    match v {
        Value::Integer(n) => out.push(*n as f64),
        Value::Float(x) if x.is_finite() => out.push(*x),
        Value::Array(a) => a.iter().try_for_each(|v| flatten(v, out))?,
        _ => return Err(format!("{v} is not a number or a list of numbers")),
    }
    Ok(())
}

fn same_shape(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Array(a), Value::Array(b)) => {
            a.len() == b.len() && a.iter().zip(b).all(|(a, b)| same_shape(a, b))
        }
        (Value::Array(_), _) | (_, Value::Array(_)) => false,
        _ => true,
    }
}

/// The value again, with its numbers replaced.
fn refill(shape: &Value, numbers: &mut impl Iterator<Item = f64>, whole: bool) -> Value {
    match shape {
        Value::Array(a) => {
            Value::Array(a.iter().map(|v| refill(v, numbers, whole)).collect())
        }
        _ => {
            let x = numbers.next().expect("as many numbers as the shape has");
            if whole { Value::Integer(x.round() as i64) } else { Value::Float(x) }
        }
    }
}

fn put(table: &mut Table, path: &[String], value: Value) -> Result<(), String> {
    let (last, parents) = path.split_last().ok_or("the path is empty")?;
    let mut at: Option<&mut Value> = None;
    for (i, name) in parents.iter().enumerate() {
        let next = match at {
            None => table.get_mut(name),
            Some(Value::Table(t)) => t.get_mut(name),
            Some(Value::Array(a)) => {
                let n = if i == 1 && path[0] == "view" {
                    a.iter().position(|v| {
                        v.get("name").and_then(Value::as_str) == Some(name.as_str())
                    })
                } else {
                    name.parse().ok()
                };
                n.and_then(|n| a.get_mut(n))
            }
            Some(_) => None,
        };
        at = Some(next.ok_or_else(|| format!("there is no {name:?} in the project"))?);
    }
    match at {
        Some(Value::Table(t)) => {
            t.insert(last.clone(), value);
        }
        Some(Value::Array(a)) => {
            let cell = last.parse().ok().and_then(|n: usize| a.get_mut(n));
            *cell.ok_or_else(|| format!("there is no {last:?} in the project"))? = value;
        }
        _ => return Err("the path must lead to a number or a list of numbers".into()),
    }
    Ok(())
}

impl Track {
    fn new(def: TrackDef) -> Result<Self, String> {
        let path: Vec<String> = def.path.split('.').map(String::from).collect();
        if ["width", "height"].contains(&path.last().unwrap().as_str()) {
            return Err("the size of the canvas cannot change".into());
        }
        let shape = def.keys.first().ok_or("there are no keys")?.1.clone();
        let mut times = Vec::new();
        let mut values = Vec::new();
        for (time, v) in &def.keys {
            if !time.is_finite() || times.last().is_some_and(|t| t >= time) {
                return Err("times must increase from key to key".into());
            }
            if !same_shape(&shape, v) {
                return Err("every key needs the same number of values".into());
            }
            let mut numbers = Vec::new();
            flatten(v, &mut numbers)?;
            if def.log {
                if numbers.iter().any(|x| *x <= 0.0) {
                    return Err("with log = true, every value must be above 0".into());
                }
                numbers.iter_mut().for_each(|x| *x = libm::log(*x));
            }
            times.push(*time);
            values.push(numbers);
        }
        Ok(Self { path, times, values, shape, curve: def.curve, log: def.log })
    }

    /// Before the first key and after the last, the value stays the same.
    fn value(&self, time: f64, whole: bool) -> Value {
        let after = self.times.partition_point(|t| *t <= time);
        let numbers: Vec<f64> = if after == 0 {
            self.values[0].clone()
        } else if after == self.times.len() || self.curve == Curve::Hold {
            self.values[after - 1].clone()
        } else {
            let (a, b) = (after - 1, after);
            let gap = self.times[b] - self.times[a];
            let s = (time - self.times[a]) / gap;
            (0..self.values[a].len())
                .map(|i| {
                    let (x, y) = (self.values[a][i], self.values[b][i]);
                    if self.curve == Curve::Linear || x == y {
                        return x + (y - x) * s;
                    }
                    let (p, q) = (self.slope(a, i) * gap, self.slope(b, i) * gap);
                    let (s2, s3) = (s * s, s * s * s);
                    x + (y - x) * (3.0 * s2 - 2.0 * s3)
                        + p * (s3 - 2.0 * s2 + s)
                        + q * (s3 - s2)
                })
                .collect()
        };
        let mut numbers =
            numbers.into_iter().map(|x| if self.log { libm::exp(x) } else { x });
        refill(&self.shape, &mut numbers, whole)
    }

    /// Slope of the smooth curve at a key (Fritsch and Butland). It is zero at
    /// both ends and at every turning point, so the curve cannot overshoot.
    fn slope(&self, key: usize, i: usize) -> f64 {
        if key == 0 || key + 1 == self.times.len() {
            return 0.0;
        }
        let part = |a: usize| {
            let gap = self.times[a + 1] - self.times[a];
            (gap, (self.values[a + 1][i] - self.values[a][i]) / gap)
        };
        let ((h0, d0), (h1, d1)) = (part(key - 1), part(key));
        if d0 * d1 <= 0.0 {
            return 0.0;
        }
        let (w0, w1) = (2.0 * h1 + h0, h1 + 2.0 * h0);
        (w0 + w1) / (w0 / d0 + w1 / d1)
    }
}
