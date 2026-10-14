//! Audio/MIDI block streaming.
//!
//! A request (client → server) is:
//! `RequestHeader | channels × samples × T | midi events | PositionInfo`.
//! A response (server → client) is:
//! `ResponseHeader | channels × samples × T | midi events`.

use std::time::Duration;

use crate::wire::{Reader, Writer};
use crate::{Error, Result, Stream};

/// Sample formats that can be streamed.
pub trait Sample: Copy + Default + Send + Sync + 'static + std::fmt::Debug + PartialEq {
    const SIZE: usize;
    const IS_DOUBLE: bool;
    fn write_le(self, out: &mut Vec<u8>);
    fn read_le(b: &[u8]) -> Self;
    fn to_f64(self) -> f64;
    fn from_f64(v: f64) -> Self;
}

impl Sample for f32 {
    const SIZE: usize = 4;
    const IS_DOUBLE: bool = false;
    fn write_le(self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.to_le_bytes());
    }
    fn read_le(b: &[u8]) -> Self {
        f32::from_le_bytes(b.try_into().unwrap())
    }
    fn to_f64(self) -> f64 {
        self as f64
    }
    fn from_f64(v: f64) -> Self {
        v as f32
    }
}

impl Sample for f64 {
    const SIZE: usize = 8;
    const IS_DOUBLE: bool = true;
    fn write_le(self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.to_le_bytes());
    }
    fn read_le(b: &[u8]) -> Self {
        f64::from_le_bytes(b.try_into().unwrap())
    }
    fn to_f64(self) -> f64 {
        self
    }
    fn from_f64(v: f64) -> Self {
        v
    }
}

/// A non-interleaved multi channel audio buffer.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AudioBuffer<T: Sample> {
    channels: Vec<Vec<T>>,
    samples: usize,
}

impl<T: Sample> AudioBuffer<T> {
    pub fn new(channels: usize, samples: usize) -> Self {
        Self { channels: vec![vec![T::default(); samples]; channels], samples }
    }

    pub fn num_channels(&self) -> usize {
        self.channels.len()
    }

    pub fn num_samples(&self) -> usize {
        self.samples
    }

    /// Resizes the buffer. Existing content is kept where it fits, new space
    /// is zeroed.
    pub fn set_size(&mut self, channels: usize, samples: usize) {
        self.channels.resize_with(channels, Vec::new);
        for ch in &mut self.channels {
            ch.resize(samples, T::default());
        }
        self.samples = samples;
    }

    pub fn clear(&mut self) {
        for ch in &mut self.channels {
            ch.fill(T::default());
        }
    }

    pub fn clear_channel(&mut self, ch: usize) {
        if let Some(c) = self.channels.get_mut(ch) {
            c.fill(T::default());
        }
    }

    pub fn channel(&self, ch: usize) -> &[T] {
        &self.channels[ch]
    }

    pub fn channel_mut(&mut self, ch: usize) -> &mut [T] {
        &mut self.channels[ch]
    }

    pub fn channels(&self) -> &[Vec<T>] {
        &self.channels
    }

    pub fn channels_mut(&mut self) -> &mut [Vec<T>] {
        &mut self.channels
    }

    /// Copies `len` samples from `src[src_ch][src_off..]` to
    /// `self[dst_ch][dst_off..]`.
    pub fn copy_from(&mut self, dst_ch: usize, dst_off: usize, src: &AudioBuffer<T>, src_ch: usize, src_off: usize, len: usize) {
        let s = &src.channels[src_ch][src_off..src_off + len];
        self.channels[dst_ch][dst_off..dst_off + len].copy_from_slice(s);
    }

    /// Converts between sample formats.
    pub fn convert_from<U: Sample>(&mut self, src: &AudioBuffer<U>) {
        self.set_size(src.num_channels(), src.num_samples());
        for (d, s) in self.channels.iter_mut().zip(src.channels.iter()) {
            for (dv, sv) in d.iter_mut().zip(s.iter()) {
                *dv = T::from_f64(sv.to_f64());
            }
        }
    }

    /// Drops the first `n` samples of every channel.
    pub fn shift_left(&mut self, n: usize) {
        let n = n.min(self.samples);
        for ch in &mut self.channels {
            ch.drain(..n);
        }
        self.samples -= n;
    }

    pub fn magnitude(&self) -> f64 {
        self.channels
            .iter()
            .flat_map(|c| c.iter())
            .fold(0.0f64, |m, v| m.max(v.to_f64().abs()))
    }
}

/// A MIDI event with its sample offset inside the block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MidiEvent {
    pub sample: i32,
    pub data: Vec<u8>,
}

/// Transport information forwarded from the host to the server side plugins.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PositionInfo {
    pub bpm: Option<f64>,
    pub time_sig_numerator: i32,
    pub time_sig_denominator: i32,
    pub time_in_samples: Option<i64>,
    pub time_in_seconds: Option<f64>,
    pub ppq_position: Option<f64>,
    pub ppq_position_of_last_bar_start: Option<f64>,
    pub loop_start_ppq: Option<f64>,
    pub loop_end_ppq: Option<f64>,
    pub is_playing: bool,
    pub is_recording: bool,
    pub is_looping: bool,
}

impl PositionInfo {
    fn encode(&self, w: &mut Writer) {
        w.opt_f64(self.bpm)
            .i32(self.time_sig_numerator)
            .i32(self.time_sig_denominator)
            .opt_i64(self.time_in_samples)
            .opt_f64(self.time_in_seconds)
            .opt_f64(self.ppq_position)
            .opt_f64(self.ppq_position_of_last_bar_start)
            .opt_f64(self.loop_start_ppq)
            .opt_f64(self.loop_end_ppq)
            .bool(self.is_playing)
            .bool(self.is_recording)
            .bool(self.is_looping);
    }

    const SIZE: usize = 9 + 4 + 4 + 9 * 6 + 3;

    fn decode(r: &mut Reader) -> Result<Self> {
        Ok(Self {
            bpm: r.opt_f64()?,
            time_sig_numerator: r.i32()?,
            time_sig_denominator: r.i32()?,
            time_in_samples: r.opt_i64()?,
            time_in_seconds: r.opt_f64()?,
            ppq_position: r.opt_f64()?,
            ppq_position_of_last_bar_start: r.opt_f64()?,
            loop_start_ppq: r.opt_f64()?,
            loop_end_ppq: r.opt_f64()?,
            is_playing: r.bool()?,
            is_recording: r.bool()?,
            is_looping: r.bool()?,
        })
    }

    /// Advances the transport by `samples` (used when a block is split).
    pub fn advance(&mut self, samples: i64, sample_rate: f64) {
        if let Some(t) = self.time_in_samples.as_mut() {
            *t += samples;
        }
        let secs = samples as f64 / sample_rate;
        if let Some(t) = self.time_in_seconds.as_mut() {
            *t += secs;
        }
        if let (Some(ppq), Some(bpm)) = (self.ppq_position.as_mut(), self.bpm) {
            *ppq += secs * bpm / 60.0;
        }
    }
}

const REQ_HDR_SIZE: usize = 4 * 5 + 1 + 16;
const RES_HDR_SIZE: usize = 4 * 4;
const MAX_CHANNELS: i32 = 256;
const MAX_SAMPLES: i32 = 1 << 20;
const MAX_MIDI_EVENTS: i32 = 1 << 16;
const MAX_MIDI_SIZE: i32 = 1 << 16;

fn write_midi(w: &mut Writer, midi: &[MidiEvent]) {
    for ev in midi {
        w.i32(ev.sample).i32(ev.data.len() as i32).bytes(&ev.data);
    }
}

fn read_midi(s: &mut Stream, n: i32, timeout: Option<Duration>, out: &mut Vec<MidiEvent>) -> Result<()> {
    out.clear();
    let mut hdr = [0u8; 8];
    for _ in 0..n {
        s.read_exact_timeout(&mut hdr, timeout).map_err(|e| e.context("midi header"))?;
        let sample = i32::from_le_bytes(hdr[..4].try_into().unwrap());
        let size = i32::from_le_bytes(hdr[4..].try_into().unwrap());
        if !(0..=MAX_MIDI_SIZE).contains(&size) {
            return Err(Error::data(format!("invalid midi event size {size}")));
        }
        let mut data = vec![0u8; size as usize];
        s.read_exact_timeout(&mut data, timeout).map_err(|e| e.context("midi data"))?;
        if size > 0 {
            out.push(MidiEvent { sample, data });
        }
    }
    Ok(())
}

fn write_audio<T: Sample>(w: &mut Writer, buf: &AudioBuffer<T>, channels: usize) {
    w.buf.reserve(channels * buf.num_samples() * T::SIZE);
    for ch in 0..channels {
        for v in buf.channel(ch) {
            v.write_le(&mut w.buf);
        }
    }
}

fn read_audio<T: Sample>(
    s: &mut Stream,
    buf: &mut AudioBuffer<T>,
    channels: usize,
    samples: usize,
    timeout: Option<Duration>,
    scratch: &mut Vec<u8>,
) -> Result<()> {
    scratch.resize(samples * T::SIZE, 0);
    for ch in 0..channels {
        s.read_exact_timeout(scratch, timeout).map_err(|e| e.context("audio data"))?;
        let dst = buf.channel_mut(ch);
        for (i, chunk) in scratch.chunks_exact(T::SIZE).enumerate() {
            dst[i] = T::read_le(chunk);
        }
    }
    Ok(())
}

/// Client → server audio block.
#[derive(Debug, Default)]
pub struct AudioRequest {
    pub channels_requested: i32,
    pub samples_requested: i32,
    pub trace_id: [u8; 16],
}

impl AudioRequest {
    /// Sends a block. For instruments `buf` may have no channels; in that case
    /// `channels_requested`/`samples_requested` tell the server the size of the
    /// block to render.
    pub fn send<T: Sample>(
        s: &mut Stream,
        buf: &AudioBuffer<T>,
        midi: &[MidiEvent],
        pos: &PositionInfo,
        channels_requested: Option<usize>,
        samples_requested: Option<usize>,
    ) -> Result<usize> {
        let mut w = Writer::with_capacity(REQ_HDR_SIZE + buf.num_channels() * buf.num_samples() * T::SIZE + 128);
        w.i32(buf.num_channels() as i32)
            .i32(buf.num_samples() as i32)
            .i32(channels_requested.unwrap_or(buf.num_channels()) as i32)
            .i32(samples_requested.unwrap_or(buf.num_samples()) as i32)
            .i32(midi.len() as i32)
            .bool(T::IS_DOUBLE)
            .bytes(&[0u8; 16]);
        write_audio(&mut w, buf, buf.num_channels());
        write_midi(&mut w, midi);
        pos.encode(&mut w);
        let n = w.buf.len();
        s.write_all_timeout(&w.buf, Duration::from_secs(2))?;
        Ok(n)
    }
}

/// What the server received in an [`AudioRequest`].
#[derive(Debug, Default)]
pub struct ReceivedRequest {
    pub is_double: bool,
    pub channels: usize,
    pub samples: usize,
    pub channels_requested: usize,
    pub samples_requested: usize,
    pub bytes: usize,
}

/// Server side reader that keeps its scratch buffers between blocks.
#[derive(Default)]
pub struct AudioReader {
    scratch: Vec<u8>,
}

impl AudioReader {
    /// Reads one request. The block is stored in `buf_f` or `buf_d` depending
    /// on the client's precision; the target buffer is resized to
    /// `max(channels, channels_requested) × max(samples, samples_requested)`.
    pub fn read_request(
        &mut self,
        s: &mut Stream,
        buf_f: &mut AudioBuffer<f32>,
        buf_d: &mut AudioBuffer<f64>,
        midi: &mut Vec<MidiEvent>,
        pos: &mut PositionInfo,
        timeout: Option<Duration>,
    ) -> Result<ReceivedRequest> {
        let mut hdr = [0u8; REQ_HDR_SIZE];
        s.read_exact_timeout(&mut hdr, timeout).map_err(|e| e.context("request header"))?;
        let mut r = Reader::new(&hdr);
        let channels = r.i32()?;
        let samples = r.i32()?;
        let channels_requested = r.i32()?;
        let samples_requested = r.i32()?;
        let num_midi = r.i32()?;
        let is_double = r.bool()?;
        for v in [channels, channels_requested] {
            if !(0..=MAX_CHANNELS).contains(&v) {
                return Err(Error::data(format!("invalid channel count {v}")));
            }
        }
        for v in [samples, samples_requested] {
            if !(0..=MAX_SAMPLES).contains(&v) {
                return Err(Error::data(format!("invalid sample count {v}")));
            }
        }
        if !(0..=MAX_MIDI_EVENTS).contains(&num_midi) {
            return Err(Error::data(format!("invalid midi event count {num_midi}")));
        }
        let (c, n) = (channels as usize, samples as usize);
        let total_ch = c.max(channels_requested as usize);
        let total_smp = n.max(samples_requested as usize);
        let tmo = Some(timeout.unwrap_or(Duration::from_secs(2)));
        if is_double {
            buf_d.set_size(total_ch, total_smp);
            buf_d.clear();
            read_audio(s, buf_d, c, n, tmo, &mut self.scratch)?;
        } else {
            buf_f.set_size(total_ch, total_smp);
            buf_f.clear();
            read_audio(s, buf_f, c, n, tmo, &mut self.scratch)?;
        }
        read_midi(s, num_midi, tmo, midi)?;
        let mut pbuf = [0u8; PositionInfo::SIZE];
        s.read_exact_timeout(&mut pbuf, tmo).map_err(|e| e.context("pos info"))?;
        *pos = PositionInfo::decode(&mut Reader::new(&pbuf))?;
        let bytes = REQ_HDR_SIZE + c * n * if is_double { 8 } else { 4 } + PositionInfo::SIZE;
        Ok(ReceivedRequest {
            is_double,
            channels: c,
            samples: n,
            channels_requested: channels_requested as usize,
            samples_requested: samples_requested as usize,
            bytes,
        })
    }

    /// Client side: reads a response into `buf`. Channels/samples that do not
    /// fit are discarded, missing ones are left untouched.
    pub fn read_response<T: Sample>(
        &mut self,
        s: &mut Stream,
        buf: &mut AudioBuffer<T>,
        midi: &mut Vec<MidiEvent>,
        timeout: Duration,
    ) -> Result<AudioResponse> {
        let mut hdr = [0u8; RES_HDR_SIZE];
        s.read_exact_timeout(&mut hdr, Some(timeout)).map_err(|e| e.context("response header"))?;
        let mut r = Reader::new(&hdr);
        let channels = r.i32()?;
        let samples = r.i32()?;
        let num_midi = r.i32()?;
        let latency = r.i32()?;
        if !(0..=MAX_CHANNELS).contains(&channels) || !(0..=MAX_SAMPLES).contains(&samples) {
            return Err(Error::data(format!("invalid response size {channels}x{samples}")));
        }
        if !(0..=MAX_MIDI_EVENTS).contains(&num_midi) {
            return Err(Error::data(format!("invalid midi event count {num_midi}")));
        }
        let (c, n) = (channels as usize, samples as usize);
        if c <= buf.num_channels() && n == buf.num_samples() {
            read_audio(s, buf, c, n, Some(timeout), &mut self.scratch)?;
        } else {
            log::debug!(
                "response size {c}x{n} does not match target buffer {}x{}",
                buf.num_channels(),
                buf.num_samples()
            );
            let mut tmp = AudioBuffer::<T>::new(c, n);
            read_audio(s, &mut tmp, c, n, Some(timeout), &mut self.scratch)?;
            let cc = c.min(buf.num_channels());
            let nn = n.min(buf.num_samples());
            for ch in 0..cc {
                buf.copy_from(ch, 0, &tmp, ch, 0, nn);
            }
        }
        read_midi(s, num_midi, Some(timeout), midi)?;
        Ok(AudioResponse { channels: c, samples: n, latency_samples: latency })
    }
}

/// Server → client audio block header values.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct AudioResponse {
    pub channels: usize,
    pub samples: usize,
    pub latency_samples: i32,
}

impl AudioResponse {
    pub fn send<T: Sample>(
        s: &mut Stream,
        buf: &AudioBuffer<T>,
        channels: usize,
        midi: &[MidiEvent],
        latency_samples: i32,
    ) -> Result<usize> {
        let channels = channels.min(buf.num_channels());
        let mut w = Writer::with_capacity(RES_HDR_SIZE + channels * buf.num_samples() * T::SIZE + 64);
        w.i32(channels as i32).i32(buf.num_samples() as i32).i32(midi.len() as i32).i32(latency_samples);
        write_audio(&mut w, buf, channels);
        write_midi(&mut w, midi);
        let n = w.buf.len();
        s.write_all_timeout(&w.buf, Duration::from_secs(2))?;
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stream::Listener;

    fn pair() -> (Stream, Stream) {
        let l = Listener::bind_tcp("127.0.0.1", 0).unwrap();
        let port = l.local_port().unwrap();
        let c = Stream::connect_tcp(("127.0.0.1", port), Duration::from_secs(1)).unwrap();
        let s = l.accept(Duration::from_secs(1), || false).unwrap();
        (c, s)
    }

    #[test]
    fn request_response_roundtrip_f32() {
        let (mut c, mut s) = pair();
        let mut buf = AudioBuffer::<f32>::new(2, 64);
        for (i, v) in buf.channel_mut(1).iter_mut().enumerate() {
            *v = i as f32 / 64.0;
        }
        let midi = vec![MidiEvent { sample: 3, data: vec![0x90, 60, 100] }];
        let pos = PositionInfo { bpm: Some(128.0), is_playing: true, time_in_samples: Some(4800), ..Default::default() };
        AudioRequest::send(&mut c, &buf, &midi, &pos, None, None).unwrap();

        let mut rd = AudioReader::default();
        let (mut bf, mut bd) = (AudioBuffer::default(), AudioBuffer::default());
        let (mut m, mut p) = (Vec::new(), PositionInfo::default());
        let req = rd.read_request(&mut s, &mut bf, &mut bd, &mut m, &mut p, Some(Duration::from_secs(1))).unwrap();
        assert!(!req.is_double);
        assert_eq!(bf, buf);
        assert_eq!(m, midi);
        assert_eq!(p, pos);

        AudioResponse::send(&mut s, &bf, 2, &m, 128).unwrap();
        let mut out = AudioBuffer::<f32>::new(2, 64);
        let mut mo = Vec::new();
        let res = rd.read_response(&mut c, &mut out, &mut mo, Duration::from_secs(1)).unwrap();
        assert_eq!(res.latency_samples, 128);
        assert_eq!(out, buf);
        assert_eq!(mo, midi);
    }

    #[test]
    fn instrument_request_and_double() {
        let (mut c, mut s) = pair();
        let buf = AudioBuffer::<f64>::new(0, 0);
        AudioRequest::send(&mut c, &buf, &[], &PositionInfo::default(), Some(2), Some(128)).unwrap();
        let mut rd = AudioReader::default();
        let (mut bf, mut bd) = (AudioBuffer::default(), AudioBuffer::default());
        let (mut m, mut p) = (Vec::new(), PositionInfo::default());
        let req = rd.read_request(&mut s, &mut bf, &mut bd, &mut m, &mut p, None).unwrap();
        assert!(req.is_double);
        assert_eq!((bd.num_channels(), bd.num_samples()), (2, 128));
    }

    #[test]
    fn response_into_smaller_buffer() {
        let (mut c, mut s) = pair();
        let mut src = AudioBuffer::<f32>::new(4, 32);
        src.channel_mut(0).fill(0.5);
        AudioResponse::send(&mut s, &src, 4, &[], 0).unwrap();
        let mut dst = AudioBuffer::<f32>::new(2, 32);
        let mut rd = AudioReader::default();
        rd.read_response(&mut c, &mut dst, &mut Vec::new(), Duration::from_secs(1)).unwrap();
        assert!(dst.channel(0).iter().all(|v| *v == 0.5));
    }

    #[test]
    fn buffer_ops() {
        let mut b = AudioBuffer::<f32>::new(1, 4);
        b.channel_mut(0).copy_from_slice(&[1.0, 2.0, 3.0, 4.0]);
        b.shift_left(1);
        assert_eq!(b.channel(0), &[2.0, 3.0, 4.0]);
        let mut d = AudioBuffer::<f64>::default();
        d.convert_from(&b);
        assert_eq!(d.channel(0), &[2.0, 3.0, 4.0]);
        assert_eq!(d.magnitude(), 4.0);
    }

    #[test]
    fn position_advance() {
        let mut p = PositionInfo { bpm: Some(120.0), ppq_position: Some(0.0), time_in_samples: Some(0), ..Default::default() };
        p.advance(48000, 48000.0);
        assert_eq!(p.time_in_samples, Some(48000));
        assert!((p.ppq_position.unwrap() - 2.0).abs() < 1e-9);
    }
}
