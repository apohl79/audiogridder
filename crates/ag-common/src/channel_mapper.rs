//! Maps the channels of a full buffer to a reduced buffer that only contains
//! the active channels (plugin side) and back (server side).

use std::collections::HashMap;

use ag_protocol::audio::{AudioBuffer, Sample};

use crate::channel_set::ChannelSet;
use crate::defaults::PLUGIN_CHANNELS_MAX;

#[derive(Debug, Default, Clone)]
pub struct ChannelMapper {
    fwd: HashMap<usize, usize>,
    rev: HashMap<usize, usize>,
}

impl ChannelMapper {
    pub fn plugin(active: &ChannelSet) -> Self {
        let mut m = Self::default();
        m.create(active, true);
        m
    }

    pub fn server(active: &ChannelSet) -> Self {
        let mut m = Self::default();
        m.create(active, false);
        m
    }

    fn create(&mut self, active: &ChannelSet, plugin_mode: bool) {
        self.fwd.clear();
        self.rev.clear();
        let mut dst = 0;
        if active.num_channels(true) > 0 {
            // effect: the plugin maps from the large buffer to the reduced one
            // and back, the server does the inverse (reduced -> full for all
            // active inputs, full -> reduced for active outputs)
            for src in 0..active.num_channels_combined() {
                if active.is_input_active(src) {
                    if plugin_mode {
                        self.fwd.insert(src, dst);
                        if active.is_output_active(src) {
                            self.rev.insert(dst, src);
                        }
                    } else {
                        self.fwd.insert(dst, src);
                        if active.is_output_active(src) {
                            self.rev.insert(src, dst);
                        }
                    }
                    dst += 1;
                }
            }
        } else {
            // instrument: only outputs
            for src in 0..active.num_channels_combined() {
                if active.is_output_active(src) {
                    if plugin_mode {
                        self.rev.insert(dst, src);
                    } else {
                        self.rev.insert(src, dst);
                    }
                    dst += 1;
                }
            }
        }
    }

    pub fn mapped(&self, ch: usize) -> Option<usize> {
        self.fwd.get(&ch).copied()
    }

    pub fn mapped_reverse(&self, ch: usize) -> Option<usize> {
        self.rev.get(&ch).copied()
    }

    pub fn map<T: Sample>(&self, src: &AudioBuffer<T>, dst: &mut AudioBuffer<T>) {
        self.map_internal(src, dst, false)
    }

    pub fn map_reverse<T: Sample>(&self, src: &AudioBuffer<T>, dst: &mut AudioBuffer<T>) {
        self.map_internal(src, dst, true)
    }

    fn map_internal<T: Sample>(&self, src: &AudioBuffer<T>, dst: &mut AudioBuffer<T>, reverse: bool) {
        let mut mapped = [false; PLUGIN_CHANNELS_MAX * 4];
        let n = src.num_samples().min(dst.num_samples());
        for ch in 0..src.num_channels() {
            let target = if reverse { self.mapped_reverse(ch) } else { self.mapped(ch) };
            if let Some(t) = target {
                if t < dst.num_channels() {
                    dst.copy_from(t, 0, src, ch, 0, n);
                    if t < mapped.len() {
                        mapped[t] = true;
                    }
                }
            }
        }
        for ch in 0..dst.num_channels() {
            if ch >= mapped.len() || !mapped[ch] {
                dst.clear_channel(ch);
            }
        }
    }

    pub fn describe(&self) -> Vec<String> {
        let mut keys: Vec<_> = self.fwd.keys().chain(self.rev.values()).copied().collect();
        keys.sort_unstable();
        keys.dedup();
        keys.into_iter()
            .map(|ch| {
                let f = self.mapped(ch);
                let b = self.rev.iter().find(|(_, v)| **v == ch).map(|(k, _)| *k);
                match (f, b) {
                    (Some(t), Some(_)) => format!("{ch:02} <-> {t:02}"),
                    (Some(t), None) => format!("{ch:02} --> {t:02}"),
                    (None, Some(t)) => format!("{ch:02} <-- {t:02}"),
                    _ => String::new(),
                }
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fx_set() -> ChannelSet {
        let mut cs = ChannelSet::new(0, true);
        cs.set_num_channels(4, 4);
        cs.set_input_active(1, true);
        cs.set_input_active(3, true);
        cs.set_output_active(1, true);
        cs.set_output_active(3, true);
        cs
    }

    #[test]
    fn fx_roundtrip() {
        let cs = fx_set();
        let plug = ChannelMapper::plugin(&cs);
        let srv = ChannelMapper::server(&cs);
        let mut full = AudioBuffer::<f32>::new(4, 8);
        for ch in 0..4 {
            full.channel_mut(ch).fill(ch as f32 + 1.0);
        }
        // plugin: full -> reduced
        let mut reduced = AudioBuffer::<f32>::new(2, 8);
        plug.map(&full, &mut reduced);
        assert_eq!(reduced.channel(0)[0], 2.0);
        assert_eq!(reduced.channel(1)[0], 4.0);
        // server: reduced -> full
        let mut srv_full = AudioBuffer::<f32>::new(4, 8);
        srv.map(&reduced, &mut srv_full);
        assert_eq!(srv_full.channel(1)[0], 2.0);
        assert_eq!(srv_full.channel(3)[0], 4.0);
        assert_eq!(srv_full.channel(0)[0], 0.0);
        // server: full -> reduced on the way back
        let mut back = AudioBuffer::<f32>::new(2, 8);
        srv.map_reverse(&srv_full, &mut back);
        assert_eq!(back, reduced);
        // plugin: reduced -> full
        let mut out = AudioBuffer::<f32>::new(4, 8);
        plug.map_reverse(&back, &mut out);
        assert_eq!(out.channel(1)[0], 2.0);
        assert_eq!(out.channel(3)[0], 4.0);
        assert_eq!(out.channel(0)[0], 0.0);
    }

    #[test]
    fn server_keeps_input_only_channels() {
        let mut cs = ChannelSet::new(0, true);
        cs.set_num_channels(4, 2);
        cs.set_input_active(0, true);
        cs.set_input_active(1, true);
        cs.set_input_active(2, true); // sidechain, no output
        cs.set_output_active(0, true);
        cs.set_output_active(1, true);
        let srv = ChannelMapper::server(&cs);
        assert_eq!(srv.mapped(2), Some(2));
        assert_eq!(srv.mapped_reverse(2), None);
        assert_eq!(srv.mapped_reverse(1), Some(1));
    }

    #[test]
    fn instrument_mapping() {
        let mut cs = ChannelSet::new(0, false);
        cs.set_num_channels(0, 4);
        cs.set_output_active(2, true);
        cs.set_output_active(3, true);
        let plug = ChannelMapper::plugin(&cs);
        assert_eq!(plug.mapped_reverse(0), Some(2));
        assert_eq!(plug.mapped_reverse(1), Some(3));
        let srv = ChannelMapper::server(&cs);
        assert_eq!(srv.mapped_reverse(2), Some(0));
        assert!(!plug.describe().is_empty());
    }
}
