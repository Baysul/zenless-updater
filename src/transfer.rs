//! Bounded streaming and resource admission shared by all chunk workers.
use crate::{cancelled, files::CHUNK_BUFFER, manifest::Chunk};
use anyhow::{Context, Result, ensure};
use std::{
    fs::File,
    io::{self, Read},
    os::unix::fs::FileExt,
    sync::{Condvar, Mutex},
    time::Duration,
};
use zstd::stream::raw::{DParameter, Decoder, Operation};

const MEMORY_LIMIT: usize = 128 * 1024 * 1024;
/// Zstandard produces at most this much from one block, so larger writes cost no copies.
const OUTPUT_BUFFER: usize = 128 * 1024;

struct Budget {
    available: Mutex<usize>,
    changed: Condvar,
    capacity: usize,
}

impl Budget {
    fn new(capacity: usize) -> Self {
        Self {
            available: Mutex::new(capacity),
            changed: Condvar::new(),
            capacity,
        }
    }

    fn acquire(&self, amount: usize) -> Result<Permit<'_>> {
        ensure!(amount <= self.capacity, "Chunk exceeds resource budget");
        let mut available = self
            .available
            .lock()
            .map_err(|_| anyhow::anyhow!("Resource budget poisoned"))?;
        while *available < amount {
            cancelled()?;
            // The condition variable signals released capacity. A bounded wait also
            // observes Ctrl-C without depending on a stalled transfer to finish.
            (available, _) = self
                .changed
                .wait_timeout(available, Duration::from_millis(100))
                .map_err(|_| anyhow::anyhow!("Resource budget poisoned"))?;
        }
        cancelled()?;
        *available -= amount;
        Ok(Permit {
            budget: self,
            amount,
        })
    }
}

pub struct Permit<'a> {
    budget: &'a Budget,
    amount: usize,
}

impl Drop for Permit<'_> {
    fn drop(&mut self) {
        let mut available = self
            .budget
            .available
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *available += self.amount;
        self.budget.changed.notify_all();
    }
}

/// Transfers mostly wait for the network, so more of them run than there are jobs.
/// Decoding, hashing and disk access stay limited to the number of jobs.
pub struct Resources {
    processing: Budget,
    memory: Budget,
}

impl Resources {
    pub fn new(jobs: usize) -> Self {
        Self {
            processing: Budget::new(jobs.max(1)),
            memory: Budget::new(MEMORY_LIMIT),
        }
    }

    pub fn processing(&self) -> Result<Permit<'_>> {
        self.processing.acquire(1)
    }

    pub fn transfer_memory(&self, chunk: &Chunk, compressed: bool) -> Result<Permit<'_>> {
        let window = if compressed {
            1usize << window_log(chunk)
        } else {
            0
        };
        // The worker's buffers plus the maximum permitted Zstandard history window. This
        // is an application transfer budget, not a cap on TLS/kernel/allocator RSS.
        self.memory.acquire(window + CHUNK_BUFFER + OUTPUT_BUFFER)
    }
}

fn window_log(chunk: &Chunk) -> u32 {
    chunk.decoded_size.saturating_sub(1).bit_width().max(10)
}

/// One worker's reusable buffers. Decoders are not kept: each holds on to the largest
/// history window it has used, which the memory budget only covers during a transfer.
pub struct Buffers {
    input: Vec<u8>,
    pub output: Vec<u8>,
}

impl Buffers {
    pub fn new() -> Self {
        Self {
            input: vec![0; CHUNK_BUFFER],
            output: vec![0; OUTPUT_BUFFER],
        }
    }
}

/// Copy and verify simultaneously. A failed copy is speculative unpublished
/// stage data; the caller must overwrite it from another source or abort.
pub fn copy_local(
    source: &File,
    target: &File,
    chunk: &Chunk,
    source_offset: u64,
    buffer: &mut [u8],
) -> Result<bool> {
    let size = u64::from(chunk.decoded_size);
    if source.metadata()?.len()
        < source_offset
            .checked_add(size)
            .context("Source offset overflow")?
    {
        return Ok(false);
    }
    let mut position = 0u64;
    let mut hash = md5::Context::new();
    while position < size {
        cancelled()?;
        let count = usize::try_from((size - position).min(buffer.len() as u64))?;
        match source.read_exact_at(&mut buffer[..count], source_offset + position) {
            Ok(()) => (),
            Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(false),
            Err(error) => return Err(error).context("Reading source chunk"),
        }
        hash.consume(&buffer[..count]);
        target
            .write_all_at(&buffer[..count], chunk.offset + position)
            .context("Writing staged chunk")?;
        position += count as u64;
    }
    Ok(hash.finalize().0 == chunk.hash)
}

/// Decode, verify and write a download as it arrives. The kernel's socket buffer keeps
/// receiving while this thread decodes, so no separate network thread is needed.
pub fn stream(
    mut response: impl Read,
    chunk: &Chunk,
    compression: u8,
    target: &File,
    resources: &Resources,
    buffers: &mut Buffers,
) -> Result<()> {
    let Buffers { input, output } = buffers;
    let mut decoder = match compression {
        0 => None,
        1 => {
            let mut decoder = Decoder::new()?;
            decoder.set_parameter(DParameter::WindowLogMax(window_log(chunk)))?;
            Some(decoder)
        }
        _ => anyhow::bail!("Unknown Sophon compression {compression}"),
    };
    let mut written = Decoded {
        chunk,
        target,
        position: 0,
        hash: md5::Context::new(),
    };
    let mut received = 0u64;
    let mut complete = decoder.is_none();
    loop {
        let count = fill(&mut response, input)?;
        if count == 0 {
            break;
        }
        received += count as u64;
        ensure!(
            received <= u64::from(chunk.size),
            "Download exceeds declared size"
        );
        let _processing = resources.processing()?;
        let Some(decoder) = &mut decoder else {
            written.write(&input[..count])?;
            continue;
        };
        let mut pending = &input[..count];
        loop {
            let status = decoder.run_on_buffers(pending, output)?;
            pending = &pending[status.bytes_read..];
            written.write(&output[..status.bytes_written])?;
            complete = status.remaining == 0;
            // A full output buffer means the decoder may still be holding data back.
            if pending.is_empty() && (complete || status.bytes_written < output.len()) {
                break;
            }
        }
    }
    ensure!(
        received == u64::from(chunk.size) && complete,
        "Compressed download size mismatch"
    );
    written.finish()
}

/// Read until the buffer is full or the response ends.
pub fn fill(response: &mut impl Read, buffer: &mut [u8]) -> Result<usize> {
    let mut filled = 0;
    while filled < buffer.len() {
        cancelled()?;
        match response.read(&mut buffer[filled..]) {
            Ok(0) => break,
            Ok(count) => filled += count,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => (),
            Err(error) => return Err(error).context("Reading download"),
        }
    }
    Ok(filled)
}

struct Decoded<'a> {
    chunk: &'a Chunk,
    target: &'a File,
    position: u64,
    hash: md5::Context,
}

impl Decoded<'_> {
    fn write(&mut self, bytes: &[u8]) -> Result<()> {
        ensure!(
            self.position + bytes.len() as u64 <= u64::from(self.chunk.decoded_size),
            "Download exceeds declared decoded size"
        );
        self.hash.consume(bytes);
        self.target
            .write_all_at(bytes, self.chunk.offset + self.position)
            .context("Writing staged chunk")?;
        self.position += bytes.len() as u64;
        Ok(())
    }

    fn finish(self) -> Result<()> {
        ensure!(
            self.position == u64::from(self.chunk.decoded_size),
            "Decompressed download size mismatch"
        );
        ensure!(self.hash.finalize().0 == self.chunk.hash, "MD5 mismatch");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Cancellation, context::RunContext};

    /// Returns a few bytes per read, as a slow connection would.
    struct Trickle<'a>(&'a [u8]);

    impl Read for Trickle<'_> {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            let count = self.0.len().min(buffer.len()).min(1777);
            self.0.read(&mut buffer[..count])
        }
    }

    fn target() -> File {
        let path = std::env::temp_dir().join(format!(
            "zenless-stream-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let file = File::options()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)
            .unwrap();
        std::fs::remove_file(path).unwrap();
        file
    }

    fn chunk(decoded: &[u8], wire: &[u8]) -> Chunk {
        Chunk {
            name: "chunk".into(),
            hash: md5::compute(decoded).0,
            offset: 5,
            size: u32::try_from(wire.len()).unwrap(),
            decoded_size: u32::try_from(decoded.len()).unwrap(),
        }
    }

    #[test]
    fn downloads_are_accepted_only_when_complete_and_intact() {
        let mut data: Vec<u8> = (0..700_000u32)
            .flat_map(|i| (i.wrapping_mul(2_654_435_761) >> 13).to_le_bytes())
            .collect();
        data.extend(vec![7; 900_000]);
        let packed = zstd::encode_all(data.as_slice(), 3).unwrap();
        let file = target();
        let resources = Resources::new(1);
        let mut buffers = Buffers::new();
        let mut receive = |wire: &[u8], chunk: &Chunk, compression| {
            stream(
                Trickle(wire),
                chunk,
                compression,
                &file,
                &resources,
                &mut buffers,
            )
        };
        RunContext::new(Cancellation::default(), false).enter(|| {
            let good = chunk(&data, &packed);
            let stored = chunk(&data, &data);
            receive(&packed, &good, 1).unwrap();
            let mut written = vec![0; data.len()];
            file.read_exact_at(&mut written, 5).unwrap();
            assert_eq!(md5::compute(&written), md5::compute(&data));
            receive(&data, &stored, 0).unwrap();

            // No failure may affect the next chunk of the same worker.
            assert!(receive(&packed[..packed.len() - 1], &good, 1).is_err());
            receive(&packed, &good, 1).unwrap();
            let half = chunk(&data, &packed[..packed.len() / 2]);
            assert!(receive(&packed[..packed.len() / 2], &half, 1).is_err());
            receive(&packed, &good, 1).unwrap();

            let surplus = [&packed[..], b"x"].concat();
            assert!(receive(&surplus, &good, 1).is_err());
            assert!(receive(&surplus, &chunk(&data, &surplus), 1).is_err());
            assert!(receive(&data[1..], &stored, 0).is_err());
            assert!(receive(&packed, &chunk(&data[1..], &packed), 1).is_err());
            assert!(receive(b"", &good, 1).is_err());
            let mut other = data.clone();
            other[1_000_000] ^= 1;
            assert!(receive(&packed, &chunk(&other, &packed), 1).is_err());
            assert!(receive(&other, &stored, 0).is_err());
            assert!(receive(&packed, &good, 2).is_err());
        });
    }
}
