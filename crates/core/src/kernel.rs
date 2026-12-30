//! The fractal: Z -> (|Zr| + |Zi|i + |Zj|j + |Zk|k)^2 + c.
//!
//! Orbits are numbered from Z_1 = c. An orbit's escape time is the first n with
//! |Z_n| > bailout.

/// A number type the kernel can iterate in.
pub trait Real: Copy + PartialEq + Send + Sync {
    const ZERO: Self;
    fn from_f64(x: f64) -> Self;
    fn to_f64(self) -> f64;
    fn add(self, o: Self) -> Self;
    fn sub(self, o: Self) -> Self;
    fn mul(self, o: Self) -> Self;
    fn abs(self) -> Self;
    #[inline(always)]
    fn square(self) -> Self {
        self.mul(self)
    }
    /// Good to about 1e-14 in absolute terms, for the bailout test.
    #[inline(always)]
    fn rough(self) -> f64 {
        self.to_f64()
    }
}

macro_rules! native_real {
    ($t:ty) => {
        impl Real for $t {
            const ZERO: Self = 0.0;
            #[inline(always)]
            fn from_f64(x: f64) -> Self { x as $t }
            #[inline(always)]
            fn to_f64(self) -> f64 { self as f64 }
            #[inline(always)]
            fn add(self, o: Self) -> Self { self + o }
            #[inline(always)]
            fn sub(self, o: Self) -> Self { self - o }
            #[inline(always)]
            fn mul(self, o: Self) -> Self { self * o }
            #[inline(always)]
            fn abs(self) -> Self { <$t>::abs(self) }
        }
    };
}
native_real!(f32);
native_real!(f64);

pub type Quat<T> = [T; 4];

#[inline(always)]
pub fn step<T: Real>(z: Quat<T>, c: Quat<T>) -> Quat<T> {
    let [r, i, j, k] = [z[0].abs(), z[1].abs(), z[2].abs(), z[3].abs()];
    let r2 = r.add(r);
    [
        r.square().sub(i.square()).sub(j.square()).sub(k.square()).add(c[0]),
        r2.mul(i).add(c[1]),
        r2.mul(j).add(c[2]),
        r2.mul(k).add(c[3]),
    ]
}

#[inline(always)]
pub fn norm2<T: Real>(z: Quat<T>) -> f64 {
    let v = z.map(|x| x.rough());
    v[0] * v[0] + v[1] * v[1] + v[2] * v[2] + v[3] * v[3]
}

/// Pass 1 saves the orbit this often, so that pass 2 can replay long orbits in
/// independent pieces.
pub const CHECKPOINT_EVERY: u64 = 1 << 20;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fate {
    /// First n with |Z_n| > bailout.
    Escaped(u64),
    /// The orbit returned exactly to an earlier value, so at this precision it
    /// can never escape.
    Repeats,
    /// Undecided at the iteration cap.
    Capped,
}

/// An orbit part way through pass 1. It can be put down and picked up again.
#[derive(Clone, Copy, Debug)]
pub struct Orbit<T> {
    pub c: Quat<T>,
    /// Z_n
    pub z: Quat<T>,
    /// Brent's cycle search compares with this value, re-saved at powers of two.
    pub saved: Quat<T>,
    pub n: u64,
}

impl<T: Real> Orbit<T> {
    pub fn new(c: Quat<T>) -> Self {
        Self { c, z: c, saved: c, n: 1 }
    }

    /// Takes at most `steps` steps. Returns nothing if the orbit is still
    /// undecided. `checkpoint` hears Z_(1 + m * CHECKPOINT_EVERY) for m > 0.
    #[inline(always)]
    pub fn run(
        &mut self,
        bailout2: f64,
        cap: u64,
        steps: u64,
        mut checkpoint: impl FnMut(Quat<T>),
    ) -> Option<Fate> {
        let Self { c, mut z, mut saved, mut n } = *self;
        let stop = n.saturating_add(steps).min(cap);
        let fate = loop {
            // Written so that a NaN counts as escaped
            if !(norm2(z) <= bailout2) {
                break Some(Fate::Escaped(n));
            }
            if n >= stop {
                break (n >= cap).then_some(Fate::Capped);
            }
            z = step(z, c);
            n += 1;
            if z == saved {
                break Some(Fate::Repeats);
            }
            if n & (n - 1) == 0 {
                saved = z;
            }
            if (n - 1) % CHECKPOINT_EVERY == 0 {
                checkpoint(z);
            }
        };
        *self = Self { c, z, saved, n };
        fate
    }
}

/// Pass 1: decides an orbit's fate. `checkpoints[m]` receives Z_(1 + m * CHECKPOINT_EVERY).
pub fn classify<T: Real>(
    c: Quat<T>,
    bailout2: f64,
    cap: u64,
    checkpoints: &mut Vec<Quat<T>>,
) -> Fate {
    checkpoints.clear();
    checkpoints.push(c);
    Orbit::new(c)
        .run(bailout2, cap, u64::MAX, |z| checkpoints.push(z))
        .expect("without a step limit, an orbit is always decided")
}

/// Pass 2: calls `f(n, Z_n)` for n in `from..to`, given Z_from.
#[inline(always)]
pub fn replay<T: Real>(
    c: Quat<T>,
    mut z: Quat<T>,
    from: u64,
    to: u64,
    mut f: impl FnMut(u64, Quat<T>),
) {
    for n in from..to {
        f(n, z);
        z = step(z, c);
    }
}
