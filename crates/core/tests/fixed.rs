//! The wide fixed-point kernels, against exact integers and true wide floats.

use astro_float::{BigFloat, RoundingMode};
use num_bigint::{BigInt, Sign};
use rainbrot_core::beam::{Beam, BeamShape};
use rainbrot_core::fixed::Fixed;
use rainbrot_core::kernel::{classify, replay, Fate, Real};
use rainbrot_core::rng::philox4x32;

fn big<const L: usize>(x: Fixed<L>) -> BigInt {
    let bytes: Vec<u8> = x.0.iter().flat_map(|l| l.to_le_bytes()).collect();
    BigInt::from_signed_bytes_le(&bytes)
}

/// Random values within +-128, some with long runs of ones or zeros.
fn random<const L: usize>(n: u32) -> Fixed<L> {
    let mut limbs = [0; L];
    for (i, limb) in limbs.iter_mut().enumerate() {
        let r = philox4x32([n, i as u32, 0, 0], [1, 2]);
        *limb = match r[2] % 5 {
            0 => 0,
            1 => u64::MAX,
            _ => r[0] as u64 | (r[1] as u64) << 32,
        };
    }
    limbs[L - 1] = ((limbs[L - 1] as i64) >> 8) as u64;
    Fixed(limbs)
}

fn arithmetic<const L: usize>() {
    let fraction = 64 * L - 16;
    for n in 0..20_000 {
        let (a, b) = (random::<L>(2 * n), random::<L>(2 * n + 1));
        assert_eq!(big(a.add(b)), big(a) + big(b));
        assert_eq!(big(a.sub(b)), big(a) - big(b));
        assert_eq!(big(a.abs()), BigInt::from_biguint(Sign::Plus, big(a).magnitude().clone()));
        let exact = (big(a).magnitude() * big(b).magnitude()) >> fraction;
        let got = big(a.mul(b));
        let short = BigInt::from(exact) - BigInt::from(got.magnitude().clone());
        assert_eq!(short, BigInt::from(0));
        if got.sign() != Sign::NoSign {
            assert_eq!(got.sign() == Sign::Minus, (big(a) * big(b)).sign() == Sign::Minus);
        }
        let f = a.to_f64();
        assert!((a.rough() - f).abs() < 1e-14 + f.abs() * 4e-16);
        let error = Fixed::<L>::from_f64(f).sub(a).to_f64().abs();
        assert!(error <= f.abs() * 4e-16 + 1e-30, "{f} is off by {error}");
    }
}

#[test]
fn arithmetic_matches_exact_integers() {
    arithmetic::<2>();
    arithmetic::<4>();
    arithmetic::<8>();
}

#[test]
fn sampled_c_values_convert_exactly_and_large_ones_clamp() {
    for x in [-1.75, 0.1, -1e-9, 3.999999999, 0.0] {
        assert_eq!(Fixed::<2>::from_f64(x).to_f64(), x);
        assert_eq!(Fixed::<8>::from_f64(x).to_f64(), x);
    }
    assert_eq!(Fixed::<4>::from_f64(-1e300).to_f64(), -32000.0);
}

const BITS: usize = 1024;
const RM: RoundingMode = RoundingMode::ToEven;

/// Distance between a fixed-point and a 1024-bit floating-point value.
fn gap<const L: usize>(x: Fixed<L>, y: &BigFloat) -> f64 {
    let mut v = BigFloat::from_word(0, BITS);
    let m = x.abs();
    let two64 = BigFloat::from_f64(2f64.powi(64), BITS);
    for limb in m.0.iter().rev() {
        v = v.mul(&two64, BITS, RM).add(&BigFloat::from_word(*limb, BITS), BITS, RM);
    }
    let mut scale = BigFloat::from_f64(65536.0, BITS);
    for _ in 0..L {
        scale = scale.div(&two64, BITS, RM);
    }
    v = v.mul(&scale, BITS, RM);
    if x != m {
        v = v.neg();
    }
    let d = v.sub(y, BITS, RM).abs();
    d.to_string().parse().unwrap_or(f64::NAN)
}

/// True floats with 1024 bits stand in for exact arithmetic. A chaotic orbit
/// loses a steady number of bits per step, so each width must stay close for as
/// long as its own bits last, and more bits must last longer.
#[test]
fn orbits_follow_true_wide_floats_until_their_bits_run_out() {
    let beam = Beam::new(
        "wide",
        BeamShape::Uniform { min: [-2.0, -1.0, -1.0, -1.0], max: [0.5, 1.0, 1.0, 1.0] },
    );
    fn agreed<const L: usize>(c: [f64; 4], truth: &[[BigFloat; 4]]) -> usize {
        let c = c.map(Fixed::<L>::from_f64);
        let mut agreed = 0;
        replay(c, c, 1, truth.len() as u64 + 1, |n, z| {
            let t = &truth[n as usize - 1];
            if agreed == n as usize - 1 && (0..4).all(|i| gap(z[i], &t[i]) < 1e-6) {
                agreed = n as usize;
            }
        });
        agreed
    }
    let (mut tested, mut told_apart) = (0, 0);
    for s in 0..2000 {
        let c = beam.sample(s);
        match classify(c, 16.0, 3000, &mut vec![]) {
            Fate::Escaped(t) if t > 400 => {}
            Fate::Capped => {}
            _ => continue,
        }
        let cb = c.map(|v| BigFloat::from_f64(v, BITS));
        let mut z = cb.clone();
        let mut truth = vec![z.clone()];
        for _ in 1..600 {
            let a = z.clone().map(|v| v.abs());
            let sq = |i: usize| a[i].mul(&a[i], BITS, RM);
            let r2 = a[0].add(&a[0], BITS, RM);
            let re = sq(0).sub(&sq(1), BITS, RM).sub(&sq(2), BITS, RM).sub(&sq(3), BITS, RM);
            z = std::array::from_fn(|i| {
                if i == 0 { re.clone() } else { r2.mul(&a[i], BITS, RM) }.add(&cb[i], BITS, RM)
            });
            let size: f64 = z.iter().map(|v| v.to_string().parse::<f64>().unwrap().powi(2)).sum();
            if size > 16.0 {
                break;
            }
            truth.push(z.clone());
        }
        let n = [agreed::<2>(c, &truth), agreed::<4>(c, &truth), agreed::<8>(c, &truth)];
        assert!(n[0] >= 40.min(truth.len()) && n[0] <= n[1] && n[1] <= n[2], "{n:?}");
        // If 128 bits ran out, 512 bits must last at least three times as long
        if n[0] < truth.len() {
            assert!(n[2] >= (3 * n[0]).min(truth.len()), "{n:?} of {}", truth.len());
            told_apart += 1;
        }
        tested += 1;
        if tested == 12 {
            break;
        }
    }
    assert!(tested >= 5 && told_apart >= 3, "{tested} orbits, {told_apart} told apart");
}
