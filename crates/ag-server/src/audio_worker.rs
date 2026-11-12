//! The audio thread of a client: reads blocks, runs the chain, sends the
//! result back.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use ag_common::metrics::Registry;
use ag_common::{ChannelMapper, ChannelSet};
use ag_protocol::Stream;
use ag_protocol::audio::{AudioBuffer, AudioReader, AudioResponse, MidiEvent, PositionInfo};

use crate::chain::ProcessorChain;

pub struct AudioWorker {
    stop: Arc<AtomicBool>,
    failed: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl AudioWorker {
    pub fn start(mut stream: Stream, chain: Arc<ProcessorChain>, trace_threshold_ms: f64) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let failed = Arc::new(AtomicBool::new(false));
        let (s, f) = (stop.clone(), failed.clone());
        let thread = std::thread::Builder::new()
            .name("audio-worker".into())
            .spawn(move || {
                if let Err(e) = run(&mut stream, &chain, &s, trace_threshold_ms) {
                    if !s.load(Ordering::Relaxed) {
                        log::info!("audio worker stopped: {e}");
                        f.store(true, Ordering::Relaxed);
                    }
                }
                stream.shutdown();
                chain.release();
            })
            .expect("spawn audio worker");
        Self { stop, failed, thread: Some(thread) }
    }

    /// False once the audio connection broke.
    pub fn is_ok(&self) -> bool {
        !self.failed.load(Ordering::Relaxed) && self.thread.as_ref().is_some_and(|t| !t.is_finished())
    }

    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Drop for AudioWorker {
    fn drop(&mut self) {
        self.stop();
    }
}

fn run(stream: &mut Stream, chain: &ProcessorChain, stop: &AtomicBool, threshold_ms: f64) -> ag_protocol::Result<()> {
    let cfg = chain.config().clone();
    let mut active = ChannelSet::new(cfg.active_channels, cfg.channels_in > 0);
    active.set_num_channels((cfg.channels_in + cfg.channels_sc) as usize, cfg.channels_out as usize);
    let mapper = ChannelMapper::server(&active);
    let full_width = ((cfg.channels_in + cfg.channels_sc).max(cfg.channels_out)).max(1) as usize;
    let reduced_out = if cfg.is_fx() { active.num_active_channels(true) } else { active.num_active_channels(false) };
    log::info!(
        "audio worker: {} | full width {full_width}, reduced out {reduced_out}",
        active.describe()
    );

    let block_ms = cfg.samples_per_block as f64 / cfg.sample_rate * 1000.0;
    let threshold = if threshold_ms > 0.0 { threshold_ms } else { (block_ms - 1.0).max(0.5) };
    let stat = Registry::global().time("audio");
    let bytes_in = Registry::global().meter("NetBytesIn");
    let bytes_out = Registry::global().meter("NetBytesOut");

    chain.prepare(cfg.sample_rate, cfg.samples_per_block as usize);
    let mut reader = AudioReader::default();
    let (mut rf, mut rd) = (AudioBuffer::<f32>::default(), AudioBuffer::<f64>::default());
    let (mut ff, mut fd) = (AudioBuffer::<f32>::default(), AudioBuffer::<f64>::default());
    let (mut of, mut od) = (AudioBuffer::<f32>::default(), AudioBuffer::<f64>::default());
    let mut midi: Vec<MidiEvent> = Vec::new();
    let mut pos = PositionInfo::default();

    while !stop.load(Ordering::Relaxed) {
        if !stream.wait_readable(Duration::from_millis(100))? {
            continue;
        }
        let req = reader.read_request(stream, &mut rf, &mut rd, &mut midi, &mut pos, Some(Duration::from_secs(2)))?;
        bytes_in.increment(req.bytes as u64);
        let t = Instant::now();
        let n = req.samples.max(req.samples_requested);
        let latency = chain.latency_samples() as i32;
        let sent = if req.is_double {
            fd.set_size(full_width, n);
            mapper.map(&rd, &mut fd);
            if chain.supports_double() {
                chain.process_f64(&mut fd, &mut midi, &pos);
            } else {
                ff.convert_from(&fd);
                chain.process_f32(&mut ff, &mut midi, &pos);
                fd.convert_from(&ff);
            }
            od.set_size(reduced_out, n);
            mapper.map_reverse(&fd, &mut od);
            AudioResponse::send(stream, &od, reduced_out, &midi, latency)?
        } else {
            ff.set_size(full_width, n);
            mapper.map(&rf, &mut ff);
            chain.process_f32(&mut ff, &mut midi, &pos);
            of.set_size(reduced_out, n);
            mapper.map_reverse(&ff, &mut of);
            AudioResponse::send(stream, &of, reduced_out, &midi, latency)?
        };
        bytes_out.increment(sent as u64);
        let el = t.elapsed();
        stat.record(el);
        let ms = el.as_secs_f64() * 1000.0;
        if ms > threshold {
            log::warn!("processing took {ms:.2}ms (threshold {threshold:.2}ms): {}", chain.describe());
        }
    }
    Ok(())
}
