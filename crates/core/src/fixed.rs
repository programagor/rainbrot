//! Fixed-point numbers of 64 * L bits: 16 integer bits (one of them the sign)
//! and the rest fraction. Two's complement, lowest limb first.
//!
//! Orbit values that matter stay within a few units of zero, so an exponent
//! would buy little here, and the arithmetic is plain integer work that can move
//! to a GPU unchanged.

use crate::kernel::Real;

const INTEGER_BITS: u32 = 16;
/// Larger values are clamped to this. The project check keeps bailouts far
/// enough below it that nothing inside an orbit can overflow.
const LIMIT: f64 = 32000.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Fixed<const L: usize>(pub [u64; L]);

impl<const L: usize> Fixed<L> {
    #[inline(always)]
    fn is_negative(self) -> bool {
        self.0[L - 1] >> 63 == 1
    }

    #[inline(always)]
    fn neg(self) -> Self {
        let mut out = [0; L];
        let mut carry = true;
        for i in 0..L {
            let (v, c) = (!self.0[i]).overflowing_add(carry as u64);
            out[i] = v;
            carry = c;
        }
        Self(out)
    }

    /// Product of two values that are not negative, rounded down.
    #[inline(always)]
    fn mul_magnitudes(a: &[u64; L], b: &[u64; L]) -> Self {
        // Row by row. `high` is the running product shifted down one limb per
        // row, so every inner loop has a fixed length that compilers unroll.
        let mut high = [0u64; L];
        let mut below = 0u64;
        for &x in a {
            let mut carry = 0u64;
            let mut shifted = [0u64; L];
            for j in 0..L {
                let t = x as u128 * b[j] as u128 + high[j] as u128 + carry as u128;
                if j == 0 {
                    below = t as u64;
                } else {
                    shifted[j - 1] = t as u64;
                }
                carry = (t >> 64) as u64;
            }
            shifted[L - 1] = carry;
            high = shifted;
        }
        let mut out = [0u64; L];
        for i in 0..L {
            let lower = if i == 0 { below } else { high[i - 1] };
            out[i] = high[i] << INTEGER_BITS | lower >> (64 - INTEGER_BITS);
        }
        Self(out)
    }
}

impl<const L: usize> Real for Fixed<L> {
    const ZERO: Self = Self([0; L]);

    /// Exact, unless the value has bits below the last place.
    fn from_f64(x: f64) -> Self {
        let mut rest = x.abs().min(LIMIT);
        let mut out = [0; L];
        let mut scale = 2f64.powi(64 - INTEGER_BITS as i32);
        for limb in out.iter_mut().rev() {
            rest *= scale;
            *limb = rest as u64;
            rest -= *limb as f64;
            scale = 2f64.powi(64);
        }
        if x < 0.0 {
            Self(out).neg()
        } else {
            Self(out)
        }
    }

    #[inline(always)]
    fn to_f64(self) -> f64 {
        let m = Real::abs(self).0;
        const TOP: f64 = 1.0 / (1u64 << (64 - INTEGER_BITS)) as f64;
        let v = m[L - 1] as f64 * TOP + m[L - 2] as f64 * (TOP / 18_446_744_073_709_551_616.0);
        if self.is_negative() {
            -v
        } else {
            v
        }
    }

    #[inline(always)]
    fn add(self, o: Self) -> Self {
        let mut out = [0; L];
        let mut carry = false;
        for i in 0..L {
            let (v, c0) = self.0[i].overflowing_add(o.0[i]);
            let (v, c1) = v.overflowing_add(carry as u64);
            out[i] = v;
            carry = c0 | c1;
        }
        Self(out)
    }

    #[inline(always)]
    fn sub(self, o: Self) -> Self {
        let mut out = [0; L];
        let mut borrow = false;
        for i in 0..L {
            let (v, b0) = self.0[i].overflowing_sub(o.0[i]);
            let (v, b1) = v.overflowing_sub(borrow as u64);
            out[i] = v;
            borrow = b0 | b1;
        }
        Self(out)
    }

    #[inline(always)]
    fn mul(self, o: Self) -> Self {
        let product = Self::mul_magnitudes(&Real::abs(self).0, &Real::abs(o).0);
        if self.is_negative() != o.is_negative() {
            product.neg()
        } else {
            product
        }
    }

    #[inline(always)]
    fn rough(self) -> f64 {
        self.0[L - 1] as i64 as f64 * (1.0 / (1u64 << (64 - INTEGER_BITS)) as f64)
    }

    #[inline(always)]
    fn abs(self) -> Self {
        if self.is_negative() {
            self.neg()
        } else {
            self
        }
    }
}
