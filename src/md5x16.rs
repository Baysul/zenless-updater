//! MD5 over sixteen independent streams at once.
//!
//! One MD5 stream is a serial dependency chain, so a single file cannot be hashed faster
//! than one core's latency allows. Independent files and chunks can share vector registers
//! instead, which hashes about twelve times as many bytes per core with AVX2 and six times
//! as many with the SSE2 baseline. Digests are identical to ordinary MD5.

// Vector operations must be inlined into the function that enables their CPU features.
#![allow(clippy::inline_always)]
#[cfg(test)]
use std::array;

/// Streams advanced together by one [`compress`] call, whatever the vector width.
pub const LANES: usize = 16;
pub const BLOCK: usize = 64;
/// Words A to D of every lane, stored by word so that each row loads as vectors.
pub type State = [[u32; LANES]; 4];

pub const INIT: [u32; 4] = [0x6745_2301, 0xefcd_ab89, 0x98ba_dcfe, 0x1032_5476];

/// Advance every lane by `blocks` 64-byte blocks.
///
/// # Panics
/// Panics when a lane holds fewer than `blocks` blocks.
pub fn compress(state: &mut State, lanes: &[&[u8]; LANES], blocks: usize) {
    assert!(lanes.iter().all(|lane| lane.len() / BLOCK >= blocks));
    let data = lanes.map(<[u8]>::as_ptr);
    // SAFETY: every lane was just checked to hold `blocks` readable blocks, and each
    // backend only runs on processors that support its instructions.
    unsafe {
        #[cfg(target_arch = "x86_64")]
        if is_x86_feature_detected!("avx2") {
            avx2(state, &data, blocks);
        } else {
            groups::<std::arch::x86_64::__m128i, 2>(state, &data, blocks);
        }
        #[cfg(target_arch = "aarch64")]
        groups::<std::arch::aarch64::uint32x4_t, 4>(state, &data, blocks);
        #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
        groups::<u32, 2>(state, &data, blocks);
    }
}

/// Advance one lane alone. A lone stream is faster without the vector lanes.
///
/// # Panics
/// Panics when `lane` is not below [`LANES`] or `data` holds fewer than `blocks` blocks.
pub fn compress_one(state: &mut State, lane: usize, data: &[u8], blocks: usize) {
    assert!(lane < LANES && data.len() / BLOCK >= blocks);
    // SAFETY: only `lane` is accessed, and it holds `blocks` readable blocks.
    unsafe { group::<u32, 1>(state, lane, &[data.as_ptr(); LANES], blocks) }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn avx2(state: &mut State, data: &[*const u8; LANES], blocks: usize) {
    // SAFETY: forwarded from the caller, with AVX2 enabled for the inlined operations.
    unsafe { groups::<std::arch::x86_64::__m256i, 2>(state, data, blocks) }
}

/// # Safety
/// Every pointer must be readable for `blocks` blocks, and the processor must support `V`.
#[inline(always)]
unsafe fn groups<V: Vector, const R: usize>(
    state: &mut State,
    data: &[*const u8; LANES],
    blocks: usize,
) {
    for first in (0..LANES).step_by(V::WIDTH * R) {
        // SAFETY: forwarded from the caller; `first` leaves room for a whole group.
        unsafe { group::<V, R>(state, first, data, blocks) }
    }
}

macro_rules! step {
    ($mix:expr, $m:ident, $a:ident $b:ident $c:ident $d:ident, $word:literal, $left:literal, $k:literal) => {
        let k = V::splat($k);
        for r in 0..R {
            $a[r] = $a[r]
                .add($m[r][$word])
                .add(k)
                .add($mix($b[r], $c[r], $d[r]))
                .rotate::<$left, { 32 - $left }>()
                .add($b[r]);
        }
    };
}

macro_rules! round {
    ($mix:expr, $m:ident, $a:ident $b:ident $c:ident $d:ident, $s1:literal $s2:literal $s3:literal $s4:literal,
     $($w1:literal $k1:literal $w2:literal $k2:literal $w3:literal $k3:literal $w4:literal $k4:literal)*) => {$(
        step!($mix, $m, $a $b $c $d, $w1, $s1, $k1);
        step!($mix, $m, $d $a $b $c, $w2, $s2, $k2);
        step!($mix, $m, $c $d $a $b, $w3, $s3, $k3);
        step!($mix, $m, $b $c $d $a, $w4, $s4, $k4);
    )*};
}

/// Hash `R` vectors of lanes, starting at lane `first`. Interleaving several vectors keeps
/// the execution units busy while each one waits for its own previous step.
///
/// # Safety
/// `first + R * V::WIDTH` must not exceed [`LANES`], the pointers of those lanes must be
/// readable for `blocks` blocks, and the processor must support `V`.
#[inline(always)]
#[allow(clippy::many_single_char_names, clippy::too_many_lines)] // Names from RFC 1321.
unsafe fn group<V: Vector, const R: usize>(
    state: &mut State,
    first: usize,
    data: &[*const u8; LANES],
    blocks: usize,
) {
    // SAFETY: the caller guarantees the lane range, the readable input and the CPU support.
    unsafe {
        // Loops rather than closures, which would not inherit the enabled CPU features.
        let mut words = [[V::splat(0); R]; 4];
        for (word, row) in words.iter_mut().zip(state.iter()) {
            for (r, vector) in word.iter_mut().enumerate() {
                *vector = V::load(&row[first + r * V::WIDTH..]);
            }
        }
        for block in 0..blocks {
            let mut m = [[V::splat(0); 16]; R];
            for (r, message) in m.iter_mut().enumerate() {
                *message = V::message(&data[first + r * V::WIDTH..], block * BLOCK);
            }
            let [mut a, mut b, mut c, mut d] = words;
            round!(V::choose, m, a b c d, 7 12 17 22,
                0 0xd76a_a478 1 0xe8c7_b756 2 0x2420_70db 3 0xc1bd_ceee
                4 0xf57c_0faf 5 0x4787_c62a 6 0xa830_4613 7 0xfd46_9501
                8 0x6980_98d8 9 0x8b44_f7af 10 0xffff_5bb1 11 0x895c_d7be
                12 0x6b90_1122 13 0xfd98_7193 14 0xa679_438e 15 0x49b4_0821);
            round!(|b, c, d| V::choose(d, b, c), m, a b c d, 5 9 14 20,
                1 0xf61e_2562 6 0xc040_b340 11 0x265e_5a51 0 0xe9b6_c7aa
                5 0xd62f_105d 10 0x0244_1453 15 0xd8a1_e681 4 0xe7d3_fbc8
                9 0x21e1_cde6 14 0xc337_07d6 3 0xf4d5_0d87 8 0x455a_14ed
                13 0xa9e3_e905 2 0xfcef_a3f8 7 0x676f_02d9 12 0x8d2a_4c8a);
            round!(V::parity, m, a b c d, 4 11 16 23,
                5 0xfffa_3942 8 0x8771_f681 11 0x6d9d_6122 14 0xfde5_380c
                1 0xa4be_ea44 4 0x4bde_cfa9 7 0xf6bb_4b60 10 0xbebf_bc70
                13 0x289b_7ec6 0 0xeaa1_27fa 3 0xd4ef_3085 6 0x0488_1d05
                9 0xd9d4_d039 12 0xe6db_99e5 15 0x1fa2_7cf8 2 0xc4ac_5665);
            round!(V::last, m, a b c d, 6 10 15 21,
                0 0xf429_2244 7 0x432a_ff97 14 0xab94_23a7 5 0xfc93_a039
                12 0x655b_59c3 3 0x8f0c_cc92 10 0xffef_f47d 1 0x8584_5dd1
                8 0x6fa8_7e4f 15 0xfe2c_e6e0 6 0xa301_4314 13 0x4e08_11a1
                4 0xf753_7e82 11 0xbd3a_f235 2 0x2ad7_d2bb 9 0xeb86_d391);
            for (word, update) in words.iter_mut().zip([a, b, c, d]) {
                for r in 0..R {
                    word[r] = word[r].add(update[r]);
                }
            }
        }
        for (row, word) in state.iter_mut().zip(words) {
            for (r, vector) in word.into_iter().enumerate() {
                vector.store(&mut row[first + r * V::WIDTH..]);
            }
        }
    }
}

/// `WIDTH` 32-bit words, one per lane.
///
/// # Safety
/// Methods must only be called on processors supporting the implementing vector type.
/// `load` and `store` need `WIDTH` words. `message` needs `WIDTH` pointers that are each
/// readable for one block at the given byte offset.
#[allow(clippy::missing_safety_doc)] // Shared contract above.
trait Vector: Copy {
    const WIDTH: usize;
    unsafe fn load(words: &[u32]) -> Self;
    unsafe fn store(self, words: &mut [u32]);
    unsafe fn splat(word: u32) -> Self;
    unsafe fn add(self, other: Self) -> Self;
    unsafe fn rotate<const LEFT: i32, const RIGHT: i32>(self) -> Self;
    /// `b` where `mask` is set, `c` elsewhere.
    unsafe fn choose(mask: Self, b: Self, c: Self) -> Self;
    unsafe fn parity(b: Self, c: Self, d: Self) -> Self;
    unsafe fn last(b: Self, c: Self, d: Self) -> Self;
    /// Word `i` of every lane's block, for each `i`.
    unsafe fn message(lanes: &[*const u8], offset: usize) -> [Self; 16];
}

impl Vector for u32 {
    const WIDTH: usize = 1;
    #[inline(always)]
    unsafe fn load(words: &[u32]) -> Self {
        words[0]
    }
    #[inline(always)]
    unsafe fn store(self, words: &mut [u32]) {
        words[0] = self;
    }
    #[inline(always)]
    unsafe fn splat(word: u32) -> Self {
        word
    }
    #[inline(always)]
    unsafe fn add(self, other: Self) -> Self {
        self.wrapping_add(other)
    }
    #[inline(always)]
    unsafe fn rotate<const LEFT: i32, const RIGHT: i32>(self) -> Self {
        self.rotate_left(LEFT.unsigned_abs())
    }
    #[inline(always)]
    unsafe fn choose(mask: Self, b: Self, c: Self) -> Self {
        c ^ (mask & (b ^ c))
    }
    #[inline(always)]
    unsafe fn parity(b: Self, c: Self, d: Self) -> Self {
        b ^ c ^ d
    }
    #[inline(always)]
    unsafe fn last(b: Self, c: Self, d: Self) -> Self {
        c ^ (b | !d)
    }
    #[inline(always)]
    unsafe fn message(lanes: &[*const u8], offset: usize) -> [Self; 16] {
        // SAFETY: one block is readable at `offset`; the read is unaligned.
        let block = unsafe { lanes[0].add(offset).cast::<[[u8; 4]; 16]>().read() };
        block.map(u32::from_le_bytes)
    }
}

#[cfg(target_arch = "x86_64")]
mod x86 {
    use super::Vector;
    #[allow(clippy::wildcard_imports)]
    use std::arch::x86_64::*;

    impl Vector for __m256i {
        const WIDTH: usize = 8;
        #[inline(always)]
        unsafe fn load(words: &[u32]) -> Self {
            unsafe { _mm256_loadu_si256(words[..8].as_ptr().cast()) }
        }
        #[inline(always)]
        unsafe fn store(self, words: &mut [u32]) {
            unsafe { _mm256_storeu_si256(words[..8].as_mut_ptr().cast(), self) }
        }
        #[inline(always)]
        unsafe fn splat(word: u32) -> Self {
            unsafe { _mm256_set1_epi32(word.cast_signed()) }
        }
        #[inline(always)]
        unsafe fn add(self, other: Self) -> Self {
            unsafe { _mm256_add_epi32(self, other) }
        }
        #[inline(always)]
        unsafe fn rotate<const LEFT: i32, const RIGHT: i32>(self) -> Self {
            unsafe {
                _mm256_or_si256(
                    _mm256_slli_epi32::<LEFT>(self),
                    _mm256_srli_epi32::<RIGHT>(self),
                )
            }
        }
        #[inline(always)]
        unsafe fn choose(mask: Self, b: Self, c: Self) -> Self {
            unsafe { _mm256_xor_si256(c, _mm256_and_si256(mask, _mm256_xor_si256(b, c))) }
        }
        #[inline(always)]
        unsafe fn parity(b: Self, c: Self, d: Self) -> Self {
            unsafe { _mm256_xor_si256(b, _mm256_xor_si256(c, d)) }
        }
        #[inline(always)]
        unsafe fn last(b: Self, c: Self, d: Self) -> Self {
            unsafe {
                let not_d = _mm256_xor_si256(d, _mm256_set1_epi32(-1));
                _mm256_xor_si256(c, _mm256_or_si256(b, not_d))
            }
        }
        #[inline(always)]
        unsafe fn message(lanes: &[*const u8], offset: usize) -> [Self; 16] {
            unsafe {
                let low = transpose(lanes, offset);
                let high = transpose(lanes, offset + 32);
                let mut words = [low[0]; 16];
                words[..8].copy_from_slice(&low);
                words[8..].copy_from_slice(&high);
                words
            }
        }
    }

    /// Turn eight rows of eight words into one vector per word position. Written without
    /// closures: they would be compiled separately, without AVX2, and never inlined.
    #[inline(always)]
    unsafe fn transpose(lanes: &[*const u8], offset: usize) -> [__m256i; 8] {
        unsafe {
            let mut row = [_mm256_setzero_si256(); 8];
            for (row, lane) in row.iter_mut().zip(&lanes[..8]) {
                *row = _mm256_loadu_si256(lane.add(offset).cast());
            }
            let mut pair = row;
            for i in (0..8).step_by(2) {
                pair[i] = _mm256_unpacklo_epi32(row[i], row[i + 1]);
                pair[i + 1] = _mm256_unpackhi_epi32(row[i], row[i + 1]);
            }
            let mut quad = pair;
            for i in [0, 4] {
                quad[i] = _mm256_unpacklo_epi64(pair[i], pair[i + 2]);
                quad[i + 1] = _mm256_unpackhi_epi64(pair[i], pair[i + 2]);
                quad[i + 2] = _mm256_unpacklo_epi64(pair[i + 1], pair[i + 3]);
                quad[i + 3] = _mm256_unpackhi_epi64(pair[i + 1], pair[i + 3]);
            }
            let mut words = quad;
            for i in 0..4 {
                words[i] = _mm256_permute2x128_si256::<0x20>(quad[i], quad[i + 4]);
                words[i + 4] = _mm256_permute2x128_si256::<0x31>(quad[i], quad[i + 4]);
            }
            words
        }
    }

    impl Vector for __m128i {
        const WIDTH: usize = 4;
        #[inline(always)]
        unsafe fn load(words: &[u32]) -> Self {
            unsafe { _mm_loadu_si128(words[..4].as_ptr().cast()) }
        }
        #[inline(always)]
        unsafe fn store(self, words: &mut [u32]) {
            unsafe { _mm_storeu_si128(words[..4].as_mut_ptr().cast(), self) }
        }
        #[inline(always)]
        unsafe fn splat(word: u32) -> Self {
            unsafe { _mm_set1_epi32(word.cast_signed()) }
        }
        #[inline(always)]
        unsafe fn add(self, other: Self) -> Self {
            unsafe { _mm_add_epi32(self, other) }
        }
        #[inline(always)]
        unsafe fn rotate<const LEFT: i32, const RIGHT: i32>(self) -> Self {
            unsafe { _mm_or_si128(_mm_slli_epi32::<LEFT>(self), _mm_srli_epi32::<RIGHT>(self)) }
        }
        #[inline(always)]
        unsafe fn choose(mask: Self, b: Self, c: Self) -> Self {
            unsafe { _mm_xor_si128(c, _mm_and_si128(mask, _mm_xor_si128(b, c))) }
        }
        #[inline(always)]
        unsafe fn parity(b: Self, c: Self, d: Self) -> Self {
            unsafe { _mm_xor_si128(b, _mm_xor_si128(c, d)) }
        }
        #[inline(always)]
        unsafe fn last(b: Self, c: Self, d: Self) -> Self {
            unsafe {
                let not_d = _mm_xor_si128(d, _mm_set1_epi32(-1));
                _mm_xor_si128(c, _mm_or_si128(b, not_d))
            }
        }
        #[inline(always)]
        unsafe fn message(lanes: &[*const u8], offset: usize) -> [Self; 16] {
            unsafe {
                // Transpose each quarter block: four rows of four words.
                let mut words = [_mm_setzero_si128(); 16];
                for quarter in 0..4 {
                    let mut row = [_mm_setzero_si128(); 4];
                    for (row, lane) in row.iter_mut().zip(&lanes[..4]) {
                        *row = _mm_loadu_si128(lane.add(offset + quarter * 16).cast());
                    }
                    let low = _mm_unpacklo_epi32(row[0], row[1]);
                    let low_pair = _mm_unpacklo_epi32(row[2], row[3]);
                    let high = _mm_unpackhi_epi32(row[0], row[1]);
                    let high_pair = _mm_unpackhi_epi32(row[2], row[3]);
                    words[quarter * 4] = _mm_unpacklo_epi64(low, low_pair);
                    words[quarter * 4 + 1] = _mm_unpackhi_epi64(low, low_pair);
                    words[quarter * 4 + 2] = _mm_unpacklo_epi64(high, high_pair);
                    words[quarter * 4 + 3] = _mm_unpackhi_epi64(high, high_pair);
                }
                words
            }
        }
    }
}

#[cfg(target_arch = "aarch64")]
mod arm {
    use super::Vector;
    #[allow(clippy::wildcard_imports)]
    use std::arch::aarch64::*;

    impl Vector for uint32x4_t {
        const WIDTH: usize = 4;
        #[inline(always)]
        unsafe fn load(words: &[u32]) -> Self {
            unsafe { vld1q_u32(words[..4].as_ptr()) }
        }
        #[inline(always)]
        unsafe fn store(self, words: &mut [u32]) {
            unsafe { vst1q_u32(words[..4].as_mut_ptr(), self) }
        }
        #[inline(always)]
        unsafe fn splat(word: u32) -> Self {
            unsafe { vdupq_n_u32(word) }
        }
        #[inline(always)]
        unsafe fn add(self, other: Self) -> Self {
            unsafe { vaddq_u32(self, other) }
        }
        #[inline(always)]
        unsafe fn rotate<const LEFT: i32, const RIGHT: i32>(self) -> Self {
            unsafe { vsriq_n_u32::<RIGHT>(vshlq_n_u32::<LEFT>(self), self) }
        }
        #[inline(always)]
        unsafe fn choose(mask: Self, b: Self, c: Self) -> Self {
            unsafe { vbslq_u32(mask, b, c) }
        }
        #[inline(always)]
        unsafe fn parity(b: Self, c: Self, d: Self) -> Self {
            unsafe { veorq_u32(b, veorq_u32(c, d)) }
        }
        #[inline(always)]
        unsafe fn last(b: Self, c: Self, d: Self) -> Self {
            unsafe { veorq_u32(c, vornq_u32(b, d)) }
        }
        #[inline(always)]
        unsafe fn message(lanes: &[*const u8], offset: usize) -> [Self; 16] {
            unsafe {
                // Words are little-endian on every supported AArch64 Linux target.
                let mut words = [vdupq_n_u32(0); 16];
                for quarter in 0..4 {
                    let mut row = [vdupq_n_u32(0); 4];
                    for (row, lane) in row.iter_mut().zip(&lanes[..4]) {
                        *row = vreinterpretq_u32_u8(vld1q_u8(lane.add(offset + quarter * 16)));
                    }
                    let even = vreinterpretq_u64_u32(vtrn1q_u32(row[0], row[1]));
                    let even_pair = vreinterpretq_u64_u32(vtrn1q_u32(row[2], row[3]));
                    let odd = vreinterpretq_u64_u32(vtrn2q_u32(row[0], row[1]));
                    let odd_pair = vreinterpretq_u64_u32(vtrn2q_u32(row[2], row[3]));
                    words[quarter * 4] = vreinterpretq_u32_u64(vtrn1q_u64(even, even_pair));
                    words[quarter * 4 + 1] = vreinterpretq_u32_u64(vtrn1q_u64(odd, odd_pair));
                    words[quarter * 4 + 2] = vreinterpretq_u32_u64(vtrn2q_u64(even, even_pair));
                    words[quarter * 4 + 3] = vreinterpretq_u32_u64(vtrn2q_u64(odd, odd_pair));
                }
                words
            }
        }
    }
}

/// Check the backends this processor would not normally choose.
#[cfg(test)]
pub fn check_portable(lanes: &[&[u8]; LANES], blocks: usize, expected: &State) {
    assert!(lanes.iter().all(|lane| lane.len() / BLOCK >= blocks));
    let data = lanes.map(<[u8]>::as_ptr);
    let start: State = array::from_fn(|word| [INIT[word]; LANES]);
    let mut state = start;
    // SAFETY: the lanes were just checked, and plain integers need no CPU features.
    unsafe { groups::<u32, 2>(&mut state, &data, blocks) };
    assert_eq!(&state, expected, "portable");
    #[cfg(target_arch = "x86_64")]
    {
        state = start;
        // SAFETY: as above; SSE2 is part of the x86_64 baseline.
        unsafe { groups::<std::arch::x86_64::__m128i, 2>(&mut state, &data, blocks) };
        assert_eq!(&state, expected, "SSE2");
    }
}
