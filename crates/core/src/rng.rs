//! Counter-based random numbers. Both generators are pure functions of a key
//! and a position, so any machine can start anywhere in a stream.

/// One 64-byte ChaCha20 block, with a 64-bit block counter and 64-bit nonce.
pub fn chacha20_block(key: &[u32; 8], counter: u64, nonce: u64) -> [u32; 16] {
    #[inline(always)]
    fn quarter(s: &mut [u32; 16], a: usize, b: usize, c: usize, d: usize) {
        s[a] = s[a].wrapping_add(s[b]);
        s[d] = (s[d] ^ s[a]).rotate_left(16);
        s[c] = s[c].wrapping_add(s[d]);
        s[b] = (s[b] ^ s[c]).rotate_left(12);
        s[a] = s[a].wrapping_add(s[b]);
        s[d] = (s[d] ^ s[a]).rotate_left(8);
        s[c] = s[c].wrapping_add(s[d]);
        s[b] = (s[b] ^ s[c]).rotate_left(7);
    }
    let mut init = [0u32; 16];
    init[..4].copy_from_slice(&[0x6170_7865, 0x3320_646e, 0x7962_2d32, 0x6b20_6574]);
    init[4..12].copy_from_slice(key);
    init[12] = counter as u32;
    init[13] = (counter >> 32) as u32;
    init[14] = nonce as u32;
    init[15] = (nonce >> 32) as u32;
    let mut s = init;
    for _ in 0..10 {
        quarter(&mut s, 0, 4, 8, 12);
        quarter(&mut s, 1, 5, 9, 13);
        quarter(&mut s, 2, 6, 10, 14);
        quarter(&mut s, 3, 7, 11, 15);
        quarter(&mut s, 0, 5, 10, 15);
        quarter(&mut s, 1, 6, 11, 12);
        quarter(&mut s, 2, 7, 8, 13);
        quarter(&mut s, 3, 4, 9, 14);
    }
    for i in 0..16 {
        s[i] = s[i].wrapping_add(init[i]);
    }
    s
}

/// Philox4x32-10 (Salmon et al., 2011). Fast, and not cryptographic: used for
/// photons only, never for choosing c.
#[inline]
pub fn philox4x32(mut ctr: [u32; 4], mut key: [u32; 2]) -> [u32; 4] {
    for round in 0..10 {
        if round > 0 {
            key[0] = key[0].wrapping_add(0x9E37_79B9);
            key[1] = key[1].wrapping_add(0xBB67_AE85);
        }
        let p0 = 0xD251_1F53u64 * ctr[0] as u64;
        let p1 = 0xCD9E_8D57u64 * ctr[2] as u64;
        ctr = [
            (p1 >> 32) as u32 ^ ctr[1] ^ key[0],
            p1 as u32,
            (p0 >> 32) as u32 ^ ctr[3] ^ key[1],
            p0 as u32,
        ];
    }
    ctr
}

/// Turns seed text into a ChaCha20 key. `purpose` keeps the c stream and the
/// photon stream apart even when their seeds are the same text.
pub fn key_from_seed(purpose: &str, seed: &str) -> [u32; 8] {
    let bytes = blake3::derive_key(purpose, seed.as_bytes());
    std::array::from_fn(|i| u32::from_le_bytes(bytes[4 * i..4 * i + 4].try_into().unwrap()))
}

/// The key every photon of a project comes from.
pub fn photon_key(seed: &str) -> [u32; 8] {
    key_from_seed("rainbrot 2026 photons", seed)
}

/// Uniform in the open interval (0, 1), from the top 52 bits.
#[inline]
pub fn open01(bits: u64) -> f64 {
    ((bits >> 12) as f64 + 0.5) * (1.0 / (1u64 << 52) as f64)
}

/// Rounds up or down at random so that the average is exactly `x`.
#[inline]
pub fn random_round(x: f64, bits: u32) -> u64 {
    let whole = x.floor();
    let up = (bits as f64) < (x - whole) * 4_294_967_296.0;
    whole as u64 + up as u64
}

/// Random numbers for the photons of one orbit.
#[derive(Clone, Copy)]
pub struct PhotonRng {
    pub key: [u32; 2],
}

/// What a photon draw is for. Part of the counter, so draws never collide.
#[derive(Clone, Copy)]
#[repr(u32)]
pub enum Draw {
    SecondaryCount = 0,
    TertiaryCount = 1,
    SecondaryPlace = 2,
    /// Followed by one value for each colour channel.
    TertiaryPlaceRed = 3,
    TertiaryPlaceGreen = 4,
    TertiaryPlaceBlue = 5,
}

impl PhotonRng {
    pub fn new(photon_key: &[u32; 8], beam: u32, sample: u64) -> Self {
        let b = chacha20_block(photon_key, sample, beam as u64);
        Self { key: [b[0], b[1]] }
    }

    /// `iteration` must be below 2^56.
    #[inline]
    pub fn draw(&self, what: Draw, iteration: u64, secondary: u32, tertiary: u32) -> [u32; 4] {
        debug_assert!(iteration < 1 << 56);
        let hi = (iteration >> 32) as u32 | (what as u32) << 24;
        philox4x32([iteration as u32, hi, secondary, tertiary], self.key)
    }
}
