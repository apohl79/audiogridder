//! Streams audio blocks to the server.
//!
//! Two modes:
//!
//! * **synchronous** (`num_buffers == 0`): every host block is sent and the
//!   answer is awaited inside the audio callback. No added latency, but the
//!   network round trip must fit into the block duration.
//! * **buffered** (`num_buffers > 0`): an IO thread does the network work and
//!   the audio callback only exchanges blocks through lock free queues. The
//!   output is delayed by `num_buffers` blocks, which is reported to the host
//!   as latency so it can be compensated.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use ag_common::{ChannelMapper, ChannelSet};
use ag_protocol::Stream;
use ag_protocol::audio::{AudioBuffer, AudioReader, AudioRequest, MidiEvent, PositionInfo, Sample};
use crossbeam_queue::ArrayQueue;

use crate::client::ClientConfig;

/// Counters shared with the UI.
#[derive(Debug, Default)]
pub struct StreamerStats {
    pub blocks: AtomicU64,
    pub underruns: AtomicU64,
    pub queue_full: AtomicU64,
    /// Last network round trip in microseconds.
    pub roundtrip_us: AtomicU64,
    pub server_latency: AtomicI32,
}

struct Block<T: Sample> {
    input: AudioBuffer<T>,
    midi: Vec<MidiEvent>,
    pos: PositionInfo,
    samples: usize,
    output: AudioBuffer<T>,
    out_midi: Vec<MidiEvent>,
    /// silence inserted because the write queue was full
    skip: bool,
}

impl<T: Sample> Block<T> {
    fn new() -> Self {
        Self {
            input: AudioBuffer::default(),
            midi: Vec::with_capacity(64),
            pos: PositionInfo::default(),
            samples: 0,
            output: AudioBuffer::default(),
            out_midi: Vec::with_capacity(64),
            skip: false,
        }
    }
}

struct Shape {
    fx: bool,
    /// channels sent (fx: active inputs)
    reduced_in: usize,
    /// channels received (fx: active inputs, instrument: active outputs)
    reduced_out: usize,
    mapper: ChannelMapper,
}

struct Fifo<T: Sample> {
    audio: AudioBuffer<T>,
    midi: Vec<MidiEvent>,
    drop_samples: usize,
}

enum Mode<T: Sample> {
    Sync {
        stream: Stream,
        reader: AudioReader,
    },
    Buffered {
        write_q: Arc<ArrayQueue<Box<Block<T>>>>,
        read_q: Arc<ArrayQueue<Box<Block<T>>>>,
        free_q: Arc<ArrayQueue<Box<Block<T>>>>,
        io: Option<JoinHandle<()>>,
        fifo: Fifo<T>,
    },
}

pub struct AudioStreamer<T: Sample> {
    mode: Mode<T>,
    shape: Shape,
    num_buffers: usize,
    block_size: usize,
    read_timeout: Duration,
    stats: Arc<StreamerStats>,
    failed: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    reduced: AudioBuffer<T>,
    result: AudioBuffer<T>,
}

impl<T: Sample> AudioStreamer<T> {
    pub(crate) fn new(stream: Stream, cfg: &ClientConfig, num_buffers: usize) -> Self {
        let fx = cfg.channels_in > 0;
        let mut active = ChannelSet::new(cfg.active_channels, fx);
        active.set_num_channels((cfg.channels_in + cfg.channels_sc) as usize, cfg.channels_out as usize);
        let reduced_in = if fx { active.num_active_channels(true) } else { 0 };
        let reduced_out = if fx { reduced_in } else { active.num_active_channels(false) };
        let shape = Shape { fx, reduced_in, reduced_out, mapper: ChannelMapper::plugin(&active) };
        let block_size = cfg.samples_per_block.max(1) as usize;
        let read_timeout = Duration::from_secs_f64((block_size as f64 / cfg.sample_rate).max(0.001));
        let stats = Arc::new(StreamerStats::default());
        let failed = Arc::new(AtomicBool::new(false));
        let stop = Arc::new(AtomicBool::new(false));
        let mode = if num_buffers == 0 {
            Mode::Sync { stream, reader: AudioReader::default() }
        } else {
            let cap = (num_buffers * 8).max(4);
            let write_q = Arc::new(ArrayQueue::new(cap));
            let read_q = Arc::new(ArrayQueue::new(cap));
            let free_q = Arc::new(ArrayQueue::new(cap * 2));
            for _ in 0..cap {
                let _ = free_q.push(Box::new(Block::new()));
            }
            let io = {
                let (w, r, st, f, s) = (write_q.clone(), read_q.clone(), stats.clone(), failed.clone(), stop.clone());
                let reduced_out = shape.reduced_out;
                std::thread::Builder::new()
                    .name("ag-audio-io".into())
                    .spawn(move || io_thread(stream, w, r, st, f, s, reduced_out))
                    .expect("spawn audio io thread")
            };
            // pre-fill the output with silence: this is the added latency
            let mut audio = AudioBuffer::new(reduced_out, num_buffers * block_size);
            audio.clear();
            Mode::Buffered {
                write_q,
                read_q,
                free_q,
                io: Some(io),
                fifo: Fifo { audio, midi: Vec::new(), drop_samples: 0 },
            }
        };
        Self {
            mode,
            shape,
            num_buffers,
            block_size,
            read_timeout,
            stats,
            failed,
            stop,
            reduced: AudioBuffer::default(),
            result: AudioBuffer::default(),
        }
    }

    pub fn stats(&self) -> Arc<StreamerStats> {
        self.stats.clone()
    }

    pub fn is_ok(&self) -> bool {
        !self.failed.load(Ordering::Relaxed)
    }

    /// Total latency in samples to report to the host.
    pub fn latency_samples(&self) -> usize {
        self.num_buffers * self.block_size + self.stats.server_latency.load(Ordering::Relaxed).max(0) as usize
    }

    /// Processes one host block in place. Returns false when the connection
    /// failed (the buffer is then left untouched for fx / cleared for
    /// instruments).
    pub fn process(&mut self, buf: &mut AudioBuffer<T>, midi: &mut Vec<MidiEvent>, pos: &PositionInfo) -> bool {
        if self.failed.load(Ordering::Relaxed) {
            if !self.shape.fx {
                buf.clear();
            }
            return false;
        }
        let n = buf.num_samples();
        if self.shape.fx {
            self.reduced.set_size(self.shape.reduced_in, n);
            self.shape.mapper.map(buf, &mut self.reduced);
        } else {
            self.reduced.set_size(0, 0);
        }
        self.result.set_size(self.shape.reduced_out, n);
        let ok = match &mut self.mode {
            Mode::Sync { stream, reader } => {
                let t = Instant::now();
                let req = if self.shape.fx {
                    AudioRequest::send(stream, &self.reduced, midi, pos, None, None)
                } else {
                    AudioRequest::send(stream, &self.reduced, midi, pos, Some(self.shape.reduced_out), Some(n))
                };
                let mut out_midi = Vec::new();
                let res = req.and_then(|_| reader.read_response(stream, &mut self.result, &mut out_midi, Duration::from_secs(1)));
                match res {
                    Ok(r) => {
                        self.stats.server_latency.store(r.latency_samples, Ordering::Relaxed);
                        self.stats.roundtrip_us.store(t.elapsed().as_micros() as u64, Ordering::Relaxed);
                        *midi = out_midi;
                        true
                    }
                    Err(e) => {
                        log::error!("audio streaming failed: {e}");
                        self.failed.store(true, Ordering::Relaxed);
                        stream.shutdown();
                        false
                    }
                }
            }
            Mode::Buffered { write_q, read_q, free_q, io, fifo } => {
                // hand the block to the io thread
                let mut b = free_q.pop().unwrap_or_else(|| Box::new(Block::new()));
                b.input.set_size(self.reduced.num_channels(), n);
                for ch in 0..self.reduced.num_channels() {
                    b.input.copy_from(ch, 0, &self.reduced, ch, 0, n);
                }
                b.midi.clear();
                b.midi.append(midi);
                b.pos = pos.clone();
                b.samples = n;
                b.skip = false;
                if let Err(mut b) = write_q.push(b) {
                    // network can't keep up: drop the block, keep timing
                    self.stats.queue_full.fetch_add(1, Ordering::Relaxed);
                    b.skip = true;
                    b.output.set_size(self.shape.reduced_out, n);
                    b.output.clear();
                    b.out_midi.clear();
                    let _ = read_q.push(b);
                }
                if let Some(t) = io.as_ref() {
                    t.thread().unpark();
                }
                // collect n samples of output
                let deadline = Instant::now() + self.read_timeout;
                while fifo.audio.num_samples() < n {
                    match read_q.pop() {
                        Some(mut b) => {
                            append_block(fifo, &mut b, self.shape.reduced_out);
                            let _ = free_q.push(b);
                        }
                        None if Instant::now() < deadline && !self.failed.load(Ordering::Relaxed) => {
                            std::thread::yield_now();
                        }
                        None => break,
                    }
                }
                let avail = fifo.audio.num_samples().min(n);
                if avail < n {
                    self.stats.underruns.fetch_add(1, Ordering::Relaxed);
                    fifo.drop_samples += n - avail;
                }
                self.result.clear();
                for ch in 0..self.shape.reduced_out.min(fifo.audio.num_channels()) {
                    self.result.copy_from(ch, 0, &fifo.audio, ch, 0, avail);
                }
                fifo.audio.shift_left(avail);
                midi.clear();
                fifo.midi.retain_mut(|e| {
                    if (e.sample as usize) < avail {
                        midi.push(MidiEvent { sample: e.sample, data: std::mem::take(&mut e.data) });
                        false
                    } else {
                        e.sample -= avail as i32;
                        true
                    }
                });
                !self.failed.load(Ordering::Relaxed)
            }
        };
        self.stats.blocks.fetch_add(1, Ordering::Relaxed);
        if ok {
            self.shape.mapper.map_reverse(&self.result, buf);
        } else if !self.shape.fx {
            buf.clear();
        }
        ok
    }
}

fn append_block<T: Sample>(fifo: &mut Fifo<T>, b: &mut Block<T>, channels: usize) {
    let n = b.output.num_samples().min(b.samples);
    let skip = fifo.drop_samples.min(n);
    fifo.drop_samples -= skip;
    let keep = n - skip;
    let start = fifo.audio.num_samples();
    fifo.audio.set_size(channels, start + keep);
    for ch in 0..channels.min(b.output.num_channels()) {
        fifo.audio.copy_from(ch, start, &b.output, ch, skip, keep);
    }
    for e in b.out_midi.drain(..) {
        let s = e.sample as usize;
        if s >= skip {
            fifo.midi.push(MidiEvent { sample: (start + s - skip) as i32, data: e.data });
        }
    }
}

fn io_thread<T: Sample>(
    mut stream: Stream,
    write_q: Arc<ArrayQueue<Box<Block<T>>>>,
    read_q: Arc<ArrayQueue<Box<Block<T>>>>,
    stats: Arc<StreamerStats>,
    failed: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    reduced_out: usize,
) {
    let mut reader = AudioReader::default();
    while !stop.load(Ordering::Relaxed) {
        let Some(mut b) = write_q.pop() else {
            std::thread::park_timeout(Duration::from_millis(5));
            continue;
        };
        let t = Instant::now();
        let fx = b.input.num_channels() > 0;
        let res = if fx {
            AudioRequest::send(&mut stream, &b.input, &b.midi, &b.pos, None, None)
        } else {
            AudioRequest::send(&mut stream, &b.input, &b.midi, &b.pos, Some(reduced_out), Some(b.samples))
        };
        b.output.set_size(reduced_out, b.samples);
        b.out_midi.clear();
        let blk = &mut *b;
        let res = res.and_then(|_| reader.read_response(&mut stream, &mut blk.output, &mut blk.out_midi, Duration::from_secs(2)));
        match res {
            Ok(r) => {
                stats.server_latency.store(r.latency_samples, Ordering::Relaxed);
                stats.roundtrip_us.store(t.elapsed().as_micros() as u64, Ordering::Relaxed);
                if read_q.push(b).is_err() {
                    log::warn!("read queue full, dropping block");
                }
            }
            Err(e) => {
                log::error!("audio streaming failed: {e}");
                failed.store(true, Ordering::Relaxed);
                break;
            }
        }
    }
    stream.shutdown();
}

impl<T: Sample> Drop for AudioStreamer<T> {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        match &mut self.mode {
            Mode::Sync { stream, .. } => stream.shutdown(),
            Mode::Buffered { io, .. } => {
                if let Some(t) = io.take() {
                    t.thread().unpark();
                    let _ = t.join();
                }
            }
        }
    }
}
