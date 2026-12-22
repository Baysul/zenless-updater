//! Hash many file ranges at once, using one reusable buffer per worker.
use crate::{
    cancelled,
    md5x16::{self, BLOCK, INIT, LANES, State},
};
use anyhow::{Context, Result};
use std::{array, fs::File, io, os::unix::fs::FileExt, sync::Arc};

pub type Md5 = [u8; 16];

/// Bytes read per lane at a time. Sixteen lanes then fit in a typical 512 KiB L2 cache.
const READ: usize = 32 * 1024;
/// Room for the final padding. It also keeps lanes from competing for the same L1 sets.
const STRIDE: usize = READ + 2 * BLOCK;
/// How far ahead the kernel is asked to read. Lanes alternate between files, so without
/// this a disk with a small default read-ahead would seek for every short read.
const READ_AHEAD: u64 = 1024 * 1024;

pub fn parse(hash: &str) -> Option<Md5> {
    let digits = hash.as_bytes();
    if digits.len() != 32 {
        return None;
    }
    let mut bytes = [0u8; 16];
    for (byte, pair) in bytes.iter_mut().zip(digits.as_chunks::<2>().0) {
        let high = char::from(pair[0]).to_digit(16)?;
        let low = char::from(pair[1]).to_digit(16)?;
        *byte = u8::try_from(high * 16 + low).ok()?;
    }
    Some(bytes)
}

pub fn hex(hash: &Md5) -> String {
    format!("{:x}", md5::Digest(*hash))
}

pub struct Range {
    pub file: Arc<File>,
    pub offset: u64,
    pub length: u64,
}

struct Lane<T> {
    tag: T,
    file: Arc<File>,
    position: u64,
    end: u64,
    length: u64,
    advised: u64,
    /// Unhashed whole blocks in this lane's part of the buffer.
    ready: std::ops::Range<usize>,
    /// The padding that ends the message is already in the buffer.
    padded: bool,
}

impl<T> Lane<T> {
    fn new(tag: T, range: Range) -> Result<Self> {
        Ok(Self {
            tag,
            file: range.file,
            position: range.offset,
            end: range
                .offset
                .checked_add(range.length)
                .context("File range overflow")?,
            length: range.length,
            advised: range.offset,
            ready: 0..0,
            padded: false,
        })
    }

    /// Returns false when the file ends before the requested range does.
    fn refill(&mut self, buffer: &mut [u8]) -> Result<bool> {
        cancelled()?;
        self.advise();
        let count = usize::try_from((self.end - self.position).min(READ as u64))?;
        match self.file.read_exact_at(&mut buffer[..count], self.position) {
            Ok(()) => (),
            Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(false),
            Err(error) => return Err(error).context("Reading file to verify"),
        }
        self.position += count as u64;
        let mut filled = count;
        if self.position == self.end && count < READ {
            let sealed = (count + 9).next_multiple_of(BLOCK);
            buffer[count..sealed].fill(0);
            buffer[count] = 0x80;
            buffer[sealed - 8..sealed].copy_from_slice(&(self.length << 3).to_le_bytes());
            filled = sealed;
            self.padded = true;
        }
        self.ready = 0..filled;
        Ok(true)
    }

    #[cfg(target_os = "linux")]
    fn advise(&mut self) {
        use std::os::fd::AsRawFd;
        if self.advised < self.end && self.position + READ_AHEAD / 2 >= self.advised {
            let length = (self.end - self.advised).min(READ_AHEAD);
            if let (Ok(offset), Ok(count)) = (self.advised.try_into(), length.try_into()) {
                // SAFETY: the descriptor is open for the call. This is only a hint, so a
                // filesystem that rejects it still serves the reads that follow.
                unsafe {
                    libc::posix_fadvise(
                        self.file.as_raw_fd(),
                        offset,
                        count,
                        libc::POSIX_FADV_WILLNEED,
                    );
                }
            }
            self.advised += length;
        }
    }

    #[cfg(not(target_os = "linux"))]
    fn advise(&mut self) {}
}

/// One worker's hashing state. Keep it across calls to reuse its buffer.
pub struct Hasher {
    buffer: Vec<u8>,
    lanes: usize,
}

impl Hasher {
    /// Read up to `lanes` ranges in turn, at most [`LANES`].
    pub fn new(lanes: usize) -> Self {
        let lanes = lanes.clamp(1, LANES);
        Self {
            buffer: vec![0; lanes * STRIDE],
            lanes,
        }
    }

    /// Hash every range from `next` until it returns `None`. Each digest goes to `done`,
    /// in completion order, or `None` if the file is shorter than the range.
    pub fn run<T>(
        &mut self,
        mut next: impl FnMut() -> Result<Option<(T, Range)>>,
        mut done: impl FnMut(T, Option<Md5>) -> Result<()>,
    ) -> Result<()> {
        let mut state: State = array::from_fn(|word| [INIT[word]; LANES]);
        let mut lanes: [Option<Lane<T>>; LANES] = array::from_fn(|_| None);
        let mut exhausted = false;
        loop {
            for (index, slot) in lanes.iter_mut().enumerate().take(self.lanes) {
                let buffer = &mut self.buffer[index * STRIDE..][..STRIDE];
                while slot.as_ref().is_none_or(|lane| lane.ready.is_empty()) {
                    if let Some(mut lane) = slot.take() {
                        if lane.padded {
                            done(lane.tag, Some(digest(&state, index)))?;
                        } else if lane.refill(buffer)? {
                            *slot = Some(lane);
                        } else {
                            done(lane.tag, None)?;
                        }
                    } else if exhausted {
                        break;
                    } else if let Some((tag, range)) = next()? {
                        for (row, word) in state.iter_mut().zip(INIT) {
                            row[index] = word;
                        }
                        *slot = Some(Lane::new(tag, range)?);
                    } else {
                        exhausted = true;
                    }
                }
            }
            let mut active = lanes.iter().enumerate().filter_map(|(index, lane)| {
                let ready = &lane.as_ref()?.ready;
                Some((index, index * STRIDE + ready.start, ready.len() / BLOCK))
            });
            let Some((first, start, mut blocks)) = active.next() else {
                return Ok(());
            };
            // Idle lanes hash another lane's bytes; `next` resets them before reuse.
            let mut data: [&[u8]; LANES] = [&self.buffer[start..]; LANES];
            let mut alone = true;
            for (index, start, available) in active {
                data[index] = &self.buffer[start..];
                blocks = blocks.min(available);
                alone = false;
            }
            if alone {
                md5x16::compress_one(&mut state, first, data[first], blocks);
            } else {
                md5x16::compress(&mut state, &data, blocks);
            }
            for lane in lanes.iter_mut().flatten() {
                lane.ready.start += blocks * BLOCK;
            }
        }
    }
}

fn digest(state: &State, lane: usize) -> Md5 {
    let mut bytes = [0u8; 16];
    for (bytes, row) in bytes.as_chunks_mut::<4>().0.iter_mut().zip(state) {
        *bytes = row[lane].to_le_bytes();
    }
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Cancellation, context::RunContext};
    use std::fs;

    fn scratch(name: &str, bytes: &[u8]) -> Arc<File> {
        let path = std::env::temp_dir().join(format!("zenless-hash-{}-{name}", std::process::id()));
        fs::write(&path, bytes).unwrap();
        let file = File::open(&path).unwrap();
        fs::remove_file(path).unwrap();
        Arc::new(file)
    }

    fn sample(length: usize) -> Vec<u8> {
        let mut seed = 0x9e37_79b9_u32;
        (0..length)
            .map(|_| {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                seed.to_be_bytes()[0]
            })
            .collect()
    }

    fn digests(file: &Arc<File>, ranges: &[(usize, usize)]) -> Vec<Option<Md5>> {
        let found = digests_in(LANES, file, ranges);
        for lanes in [1, 3] {
            assert_eq!(digests_in(lanes, file, ranges), found, "{lanes} lanes");
        }
        found
    }

    fn digests_in(lanes: usize, file: &Arc<File>, ranges: &[(usize, usize)]) -> Vec<Option<Md5>> {
        let mut found = vec![None; ranges.len()];
        let mut pending = ranges.iter().enumerate();
        RunContext::new(Cancellation::default(), false).enter(|| {
            Hasher::new(lanes)
                .run(
                    || {
                        Ok(pending.next().map(|(index, (offset, length))| {
                            let range = Range {
                                file: Arc::clone(file),
                                offset: *offset as u64,
                                length: *length as u64,
                            };
                            (index, range)
                        }))
                    },
                    |index, digest| {
                        found[index] = digest;
                        Ok(())
                    },
                )
                .unwrap();
        });
        found
    }

    #[test]
    fn lanes_match_plain_md5_for_every_padding_and_refill_boundary() {
        let bytes = sample(4 * READ + 200);
        let file = scratch("lengths", &bytes);
        let mut lengths: Vec<usize> = (0..=260).collect();
        for edge in [READ, 2 * READ, 3 * READ] {
            lengths.extend(edge - 70..=edge + 70);
        }
        let ranges: Vec<_> = lengths
            .iter()
            .enumerate()
            .map(|(index, length)| (index % 97, *length))
            .collect();
        for (found, (offset, length)) in digests(&file, &ranges).into_iter().zip(&ranges) {
            let expected = md5::compute(&bytes[*offset..offset + length]).0;
            assert_eq!(found, Some(expected), "offset {offset} length {length}");
        }
    }

    #[test]
    fn a_lone_stream_and_a_partly_filled_group_match_plain_md5() {
        let bytes = sample(3 * READ + 17);
        let file = scratch("few", &bytes);
        for count in [1, 2, 9, LANES, LANES + 1] {
            let ranges: Vec<_> = (0..count)
                .map(|i| (i, bytes.len() - i * 1000 - i))
                .collect();
            for (found, (offset, length)) in digests(&file, &ranges).into_iter().zip(&ranges) {
                let expected = md5::compute(&bytes[*offset..offset + length]).0;
                assert_eq!(found, Some(expected), "{count} streams");
            }
        }
    }

    #[test]
    fn a_range_past_the_end_has_no_digest_and_leaves_other_lanes_intact() {
        let bytes = sample(READ + 5);
        let file = scratch("short", &bytes);
        let found = digests(&file, &[(0, bytes.len()), (0, bytes.len() + 1), (9, 20)]);
        assert_eq!(found[0], Some(md5::compute(&bytes).0));
        assert_eq!(found[1], None);
        assert_eq!(found[2], Some(md5::compute(&bytes[9..29]).0));
    }

    #[test]
    fn every_backend_matches_plain_md5() {
        let bytes = sample(LANES * 192);
        let lanes: [&[u8]; LANES] = array::from_fn(|lane| &bytes[lane * 192..][..192]);
        let mut together: State = array::from_fn(|word| [INIT[word]; LANES]);
        let mut alone = together;
        md5x16::compress(&mut together, &lanes, 3);
        for (lane, data) in lanes.iter().enumerate() {
            md5x16::compress_one(&mut alone, lane, data, 3);
        }
        assert_eq!(together, alone);
        md5x16::check_portable(&lanes, 3, &alone);
    }

    #[test]
    fn hex_digests_parse_in_either_case_and_reject_other_text() {
        let digest = md5::compute(b"abc").0;
        assert_eq!(parse(&hex(&digest)), Some(digest));
        assert_eq!(parse(&hex(&digest).to_uppercase()), Some(digest));
        assert_eq!(parse("900150983cd24fb0d6963f7d28e17f7"), None);
        assert_eq!(parse("900150983cd24fb0d6963f7d28e17f7g"), None);
        assert_eq!(parse("+0150983cd24fb0d6963f7d28e17f720"), None);
    }
}
