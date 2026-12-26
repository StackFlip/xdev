//! Raw deflate on several threads whose output never depends on how many threads ran.
//!
//! The caller cuts its input into [`RawChunk`]s of at most [`CHUNK_BYTES`]. Every chunk is compressed
//! on its own and handed back in the order it was produced, so the thread count and the scheduling
//! decide only when bytes are ready, never which bytes they are.

use std::collections::VecDeque;
use std::num::NonZeroUsize;
use std::sync::Mutex;
use std::sync::mpsc::{Receiver, Sender, SyncSender, channel, sync_channel};
use std::thread;

use flate2::{Compress, Compression, Crc, FlushCompress, Status};

use crate::error::{ErrorCode, XdevError};

/// Most uncompressed bytes in one chunk, and so the unit of memory held in flight.
pub const CHUNK_BYTES: usize = 1024 * 1024;

/// Most runs in one chunk. It keeps thousands of tiny or empty files spread over the workers.
pub const CHUNK_RUNS_MAX: usize = 256;

/// Most compression threads, whatever the CPU count, because each one adds chunks in flight.
const WORKERS_MAX: NonZeroUsize = NonZeroUsize::MIN.saturating_add(7);

/// Chunks in flight per worker: one being compressed and one waiting.
const CHUNKS_PER_WORKER: usize = 2;

/// Compressed bytes moved out of the encoder at a time.
const SCRATCH_BYTES: usize = 64 * 1024;

/// Consecutive bytes of one file inside a chunk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RawRun {
    pub bytes: usize,
    /// Whether the file ends here. Otherwise it continues in the next chunk.
    pub ends_file: bool,
}

/// Uncompressed bytes of one or more files, described in order by `runs`.
#[derive(Debug)]
pub struct RawChunk {
    pub bytes: Vec<u8>,
    pub runs: Vec<RawRun>,
}

/// Compressed form of a [`RawRun`]. The runs of one file, joined, are one deflate stream.
#[derive(Debug)]
pub struct DeflatedRun {
    pub raw_bytes: usize,
    pub deflated_bytes: usize,
    pub crc: Crc,
    pub ends_file: bool,
}

/// Compressed form of a [`RawChunk`], with the same number of runs in the same order.
#[derive(Debug)]
pub struct DeflatedChunk {
    pub bytes: Vec<u8>,
    pub runs: Vec<DeflatedRun>,
}

type DeflateResult = Result<DeflatedChunk, XdevError>;

struct Job {
    chunk: RawChunk,
    reply: SyncSender<DeflateResult>,
}

/// Returns how many compression threads suit this machine and its CPU affinity.
pub fn worker_count() -> NonZeroUsize {
    thread::available_parallelism().map_or(NonZeroUsize::MIN, |cpus| cpus.min(WORKERS_MAX))
}

/// Compresses every chunk from `produce` and passes the results to `consume` in the same order.
///
/// Both callbacks run on the calling thread. At most `CHUNKS_PER_WORKER` chunks per worker exist at
/// once. One worker means no extra thread at all.
///
/// # Errors
///
/// Returns the first error from `produce`, compression or `consume`, and stops the workers.
pub fn deflate_in_order(
    workers: NonZeroUsize,
    mut produce: impl FnMut() -> Result<Option<RawChunk>, XdevError>,
    mut consume: impl FnMut(DeflatedChunk) -> Result<(), XdevError>,
) -> Result<(), XdevError> {
    let (jobs, queue) = channel::<Job>();
    let queue = Mutex::new(queue);
    thread::scope(|scope| {
        // Owned by this closure, so returning early closes the queue before the scope joins.
        let jobs = jobs;
        let mut spawned = 0_usize;
        if workers.get() > 1 {
            for _ in 0..workers.get() {
                let worker = thread::Builder::new().name("xdev-deflate".to_owned());
                // Fewer threads than wanted cost time, not correctness.
                if worker.spawn_scoped(scope, || run_worker(&queue)).is_err() {
                    break;
                }
                spawned = spawned.saturating_add(1);
            }
        }
        if spawned == 0 {
            deflate_inline(&mut produce, &mut consume)
        } else {
            let in_flight_max = spawned.saturating_mul(CHUNKS_PER_WORKER);
            deflate_on_workers(&jobs, in_flight_max, &mut produce, &mut consume)
        }
    })
}

fn deflate_inline(
    produce: &mut impl FnMut() -> Result<Option<RawChunk>, XdevError>,
    consume: &mut impl FnMut(DeflatedChunk) -> Result<(), XdevError>,
) -> Result<(), XdevError> {
    let mut encoder = ChunkEncoder::new();
    while let Some(chunk) = produce()? {
        consume(encoder.deflate(&chunk)?)?;
    }
    Ok(())
}

fn deflate_on_workers(
    jobs: &Sender<Job>,
    in_flight_max: usize,
    produce: &mut impl FnMut() -> Result<Option<RawChunk>, XdevError>,
    consume: &mut impl FnMut(DeflatedChunk) -> Result<(), XdevError>,
) -> Result<(), XdevError> {
    assert!(in_flight_max > 0);
    let mut in_flight = VecDeque::with_capacity(in_flight_max);
    let mut exhausted = false;
    loop {
        while !exhausted && in_flight.len() < in_flight_max {
            let Some(chunk) = produce()? else {
                exhausted = true;
                break;
            };
            let (reply, result) = sync_channel(1);
            jobs.send(Job { chunk, reply })
                .map_err(|_| worker_stopped())?;
            in_flight.push_back(result);
        }
        let Some(oldest) = in_flight.pop_front() else {
            return Ok(());
        };
        consume(oldest.recv().map_err(|_| worker_stopped())??)?;
    }
}

fn run_worker(queue: &Mutex<Receiver<Job>>) {
    let mut encoder = ChunkEncoder::new();
    while let Some(Job { chunk, reply }) = next_job(queue) {
        let result = encoder.deflate(&chunk);
        drop(chunk);
        if reply.send(result).is_err() {
            // The caller gave up, so the rest of the queue is not wanted either.
            break;
        }
    }
}

fn next_job(queue: &Mutex<Receiver<Job>>) -> Option<Job> {
    queue.lock().ok()?.recv().ok()
}

fn worker_stopped() -> XdevError {
    XdevError::new(
        ErrorCode::IoError,
        "compression worker thread terminated unexpectedly",
    )
}

fn encoder_failed() -> XdevError {
    XdevError::new(ErrorCode::IoError, "deflate encoder failed")
}

struct ChunkEncoder {
    encoder: Compress,
    scratch: Box<[u8]>,
}

impl ChunkEncoder {
    fn new() -> Self {
        Self {
            encoder: Compress::new(Compression::default(), false),
            scratch: vec![0; SCRATCH_BYTES].into_boxed_slice(),
        }
    }

    fn deflate(&mut self, chunk: &RawChunk) -> DeflateResult {
        let mut bytes = Vec::new();
        let mut runs = Vec::with_capacity(chunk.runs.len());
        let mut rest = chunk.bytes.as_slice();
        for run in &chunk.runs {
            let (raw, tail) = rest
                .split_at_checked(run.bytes)
                .ok_or_else(encoder_failed)?;
            rest = tail;
            let start = bytes.len();
            self.deflate_run(raw, run.ends_file, &mut bytes)?;
            let mut crc = Crc::new();
            crc.update(raw);
            runs.push(DeflatedRun {
                raw_bytes: run.bytes,
                deflated_bytes: bytes.len().saturating_sub(start),
                crc,
                ends_file: run.ends_file,
            });
        }
        assert_eq!(rest.len(), 0);
        Ok(DeflatedChunk { bytes, runs })
    }

    /// Appends `raw` as whole bytes: a final block at the end of a file, a sync flush before that.
    fn deflate_run(
        &mut self,
        raw: &[u8],
        ends_file: bool,
        out: &mut Vec<u8>,
    ) -> Result<(), XdevError> {
        let flush = if ends_file {
            FlushCompress::Finish
        } else {
            FlushCompress::Sync
        };
        self.encoder.reset();
        // Incompressible input grows by far less than half, so this many passes always suffice.
        let passes_max = (raw.len() / SCRATCH_BYTES)
            .saturating_mul(2)
            .saturating_add(4);
        for _ in 0..passes_max {
            let consumed =
                usize::try_from(self.encoder.total_in()).map_err(|_| encoder_failed())?;
            let written_before = self.encoder.total_out();
            let input = raw.get(consumed..).ok_or_else(encoder_failed)?;
            let status = self
                .encoder
                .compress(input, &mut self.scratch, flush)
                .map_err(|_| encoder_failed())?;
            let written = self.encoder.total_out().saturating_sub(written_before);
            let written = usize::try_from(written).map_err(|_| encoder_failed())?;
            out.extend_from_slice(self.scratch.get(..written).ok_or_else(encoder_failed)?);
            // Unused output space means the encoder holds nothing back.
            let flushed = written < self.scratch.len()
                && usize::try_from(self.encoder.total_in()).is_ok_and(|total| total == raw.len());
            if status == Status::StreamEnd || (!ends_file && flushed) {
                return Ok(());
            }
        }
        Err(encoder_failed())
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::io::Read as _;

    use flate2::read::DeflateDecoder;

    use super::*;

    fn workers(count: usize) -> NonZeroUsize {
        NonZeroUsize::new(count).unwrap()
    }

    /// Bytes that deflate cannot shrink, from a fixed xorshift sequence.
    fn incompressible(len: usize) -> Vec<u8> {
        let mut state = 0x9e37_79b9_7f4a_7c15_u64;
        let mut out = Vec::with_capacity(len + 8);
        while out.len() < len {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            out.extend_from_slice(&state.to_le_bytes());
        }
        out.truncate(len);
        out
    }

    fn chunk(bytes: Vec<u8>, ends_file: bool) -> RawChunk {
        let runs = vec![RawRun {
            bytes: bytes.len(),
            ends_file,
        }];
        RawChunk { bytes, runs }
    }

    fn inflate(deflated: &[u8]) -> Vec<u8> {
        let mut raw = Vec::new();
        let mut decoder = DeflateDecoder::new(deflated);
        decoder.read_to_end(&mut raw).unwrap();
        assert_eq!(decoder.total_in(), deflated.len() as u64);
        raw
    }

    #[test]
    fn runs_of_one_file_join_into_one_stream_for_any_worker_count() {
        // Costs differ widely, so with several workers later chunks finish before earlier ones.
        let parts = [
            incompressible(CHUNK_BYTES),
            vec![7; 10],
            incompressible(300_000),
            Vec::new(),
        ];
        let compress = |count: usize| {
            let mut next = 0;
            let mut out = Vec::new();
            let mut crc = Crc::new();
            deflate_in_order(
                workers(count),
                || {
                    let part = parts.get(next).cloned();
                    next += 1;
                    Ok(part.map(|bytes| chunk(bytes, next == parts.len())))
                },
                |done| {
                    out.extend_from_slice(&done.bytes);
                    crc.combine(&done.runs[0].crc);
                    Ok(())
                },
            )
            .unwrap();
            (out, crc.sum())
        };
        let raw = parts.concat();
        let mut whole = Crc::new();
        whole.update(&raw);
        let (serial, crc) = compress(1);
        assert_eq!(inflate(&serial), raw);
        assert_eq!(crc, whole.sum());
        for count in [2, 8] {
            assert!(compress(count) == (serial.clone(), crc), "{count} workers");
        }
    }

    #[test]
    fn runs_decode_when_output_exactly_fills_the_scratch_buffer() {
        // Stored blocks add a few bytes, so one of these lengths ends on the buffer boundary.
        let mut encoder = ChunkEncoder::new();
        let mut boundary_hits = 0;
        for len in SCRATCH_BYTES - 64..=SCRATCH_BYTES {
            let raw = incompressible(len);
            let mut joined = Vec::new();
            encoder.deflate_run(&raw, false, &mut joined).unwrap();
            // A flush that ends on the boundary may repeat its five-byte marker.
            if joined.len() == SCRATCH_BYTES || joined.len() == SCRATCH_BYTES + 5 {
                boundary_hits += 1;
            }
            encoder.deflate_run(b"tail", true, &mut joined).unwrap();
            assert_eq!(inflate(&joined), [raw.as_slice(), b"tail"].concat());
        }
        assert!(boundary_hits > 0);
    }

    #[test]
    fn reads_ahead_only_as_far_as_the_worker_window() {
        for (count, in_flight_max) in [(1, 1), (2, 4), (3, 6)] {
            let produced = Cell::new(0_usize);
            let consumed = Cell::new(0_usize);
            let peak = Cell::new(0_usize);
            deflate_in_order(
                workers(count),
                || {
                    if produced.get() == 40 {
                        return Ok(None);
                    }
                    produced.set(produced.get() + 1);
                    peak.set(peak.get().max(produced.get() - consumed.get()));
                    Ok(Some(chunk(vec![1; 100], true)))
                },
                |_| {
                    consumed.set(consumed.get() + 1);
                    Ok(())
                },
            )
            .unwrap();
            assert_eq!(consumed.get(), 40);
            assert_eq!(peak.get(), in_flight_max, "{count} workers");
        }
    }

    #[test]
    fn first_error_stops_the_pipeline() {
        for count in [1, 4] {
            let produced = Cell::new(0_usize);
            let endless = || {
                produced.set(produced.get() + 1);
                Ok(Some(chunk(vec![1; 100], true)))
            };
            let full = |_| Err(XdevError::new(ErrorCode::IoError, "disk full"));
            let err = deflate_in_order(workers(count), endless, full).unwrap_err();
            assert_eq!(err.message(), "disk full");
            assert!(produced.get() <= count * CHUNKS_PER_WORKER);

            let unreadable = || Err(XdevError::new(ErrorCode::IoError, "unreadable"));
            let err = deflate_in_order(workers(count), unreadable, |_| Ok(())).unwrap_err();
            assert_eq!(err.message(), "unreadable");
        }
    }

    #[test]
    fn rejects_runs_longer_than_their_chunk() {
        let mut bad = chunk(vec![1; 10], true);
        bad.runs[0].bytes = 11;
        assert!(ChunkEncoder::new().deflate(&bad).is_err());
    }
}
