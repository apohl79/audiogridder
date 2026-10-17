//! Bit set of active input/output channels.
//!
//! Bits `0..output_offset` are inputs, bits `output_offset..64` are outputs.
//! For effects the offset is 32 (half of the 64 channels), for instruments 0.

use crate::defaults::PLUGIN_CHANNELS_MAX;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChannelSet {
    bits: u64,
    output_offset: usize,
    num_inputs: Option<usize>,
    num_outputs: Option<usize>,
}

impl Default for ChannelSet {
    fn default() -> Self {
        Self::new(0, false)
    }
}

impl ChannelSet {
    pub fn new(bits: u64, with_input: bool) -> Self {
        Self {
            bits,
            output_offset: if with_input { PLUGIN_CHANNELS_MAX / 2 } else { 0 },
            num_inputs: None,
            num_outputs: None,
        }
    }

    /// A channel set where the outputs start right after `num_inputs`.
    pub fn with_counts(bits: u64, num_inputs: usize, num_outputs: usize) -> Self {
        let ni = num_inputs.min(PLUGIN_CHANNELS_MAX);
        Self {
            bits,
            output_offset: ni,
            num_inputs: Some(ni),
            num_outputs: Some(num_outputs.min(PLUGIN_CHANNELS_MAX)),
        }
    }

    pub fn to_bits(&self) -> u64 {
        self.bits
    }

    pub fn set_bits(&mut self, bits: u64) {
        self.bits = bits;
    }

    pub fn set_num_channels(&mut self, inputs: usize, outputs: usize) {
        self.num_inputs = Some(inputs.min(PLUGIN_CHANNELS_MAX));
        self.num_outputs = Some(outputs.min(PLUGIN_CHANNELS_MAX));
    }

    pub fn set_with_input(&mut self, with_input: bool) {
        self.output_offset = if with_input { PLUGIN_CHANNELS_MAX / 2 } else { 0 };
    }

    fn index(&self, ch: usize, input: bool) -> usize {
        ch + if input { 0 } else { self.output_offset }
    }

    fn set_bit(&mut self, i: usize, active: bool) {
        if i < PLUGIN_CHANNELS_MAX {
            if active {
                self.bits |= 1 << i;
            } else {
                self.bits &= !(1 << i);
            }
        }
    }

    fn is_set(&self, i: usize) -> bool {
        i < PLUGIN_CHANNELS_MAX && self.bits & (1 << i) != 0
    }

    fn start(&self, input: bool) -> usize {
        if input { 0 } else { self.output_offset }
    }

    fn end(&self, input: bool) -> usize {
        let e = if input {
            self.num_inputs.unwrap_or(self.output_offset)
        } else {
            self.num_outputs.map(|n| n + self.output_offset).unwrap_or(PLUGIN_CHANNELS_MAX)
        };
        e.min(PLUGIN_CHANNELS_MAX)
    }

    pub fn set_active(&mut self, ch: usize, input: bool, active: bool) {
        let i = self.index(ch, input);
        self.set_bit(i, active);
    }

    pub fn set_input_active(&mut self, ch: usize, active: bool) {
        self.set_active(ch, true, active)
    }

    pub fn set_output_active(&mut self, ch: usize, active: bool) {
        self.set_active(ch, false, active)
    }

    pub fn is_active(&self, ch: usize, input: bool) -> bool {
        self.is_set(self.index(ch, input))
    }

    pub fn is_input_active(&self, ch: usize) -> bool {
        self.is_active(ch, true)
    }

    pub fn is_output_active(&self, ch: usize) -> bool {
        self.is_active(ch, false)
    }

    pub fn set_range_active(&mut self, start: usize, end: usize, active: bool) {
        for i in start..end.min(PLUGIN_CHANNELS_MAX) {
            self.set_bit(i, active);
        }
    }

    pub fn is_range_active(&self, start: usize, end: usize) -> bool {
        (start..end.min(PLUGIN_CHANNELS_MAX)).all(|i| self.is_set(i))
    }

    pub fn set_input_range_active(&mut self, active: bool) {
        self.set_range_active(self.start(true), self.end(true), active)
    }

    pub fn set_output_range_active(&mut self, active: bool) {
        self.set_range_active(self.start(false), self.end(false), active)
    }

    pub fn is_input_range_active(&self) -> bool {
        self.is_range_active(self.start(true), self.end(true))
    }

    pub fn is_output_range_active(&self) -> bool {
        self.is_range_active(self.start(false), self.end(false))
    }

    pub fn num_channels(&self, input: bool) -> usize {
        if input { self.num_inputs.unwrap_or(0) } else { self.num_outputs.unwrap_or(0) }
    }

    pub fn num_channels_combined(&self) -> usize {
        self.num_channels(true).max(self.num_channels(false))
    }

    pub fn num_active_channels(&self, input: bool) -> usize {
        (self.start(input)..self.end(input)).filter(|i| self.is_set(*i)).count()
    }

    pub fn num_active_channels_combined(&self) -> usize {
        self.num_active_channels(true).max(self.num_active_channels(false))
    }

    /// Active channel numbers (relative to the input/output section).
    pub fn active_channels(&self, input: bool) -> Vec<usize> {
        (self.start(input)..self.end(input))
            .filter(|i| self.is_set(*i))
            .map(|i| if input { i } else { i - self.output_offset })
            .collect()
    }

    pub fn describe(&self) -> String {
        let join = |v: Vec<usize>| v.iter().map(|c| c.to_string()).collect::<Vec<_>>().join(",");
        let mut out = String::new();
        if self.num_channels(true) > 0 {
            out.push_str("inputs: ");
            out.push_str(&if self.is_input_range_active() { "all".into() } else { join(self.active_channels(true)) });
            out.push_str(", ");
        }
        out.push_str("outputs: ");
        out.push_str(&if self.is_output_range_active() { "all".into() } else { join(self.active_channels(false)) });
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fx_layout() {
        let mut cs = ChannelSet::new(0, true);
        cs.set_num_channels(4, 4);
        cs.set_input_active(0, true);
        cs.set_input_active(2, true);
        cs.set_output_active(1, true);
        assert!(cs.is_input_active(2));
        assert!(!cs.is_input_active(1));
        assert!(cs.is_output_active(1));
        assert_eq!(cs.active_channels(true), vec![0, 2]);
        assert_eq!(cs.active_channels(false), vec![1]);
        assert_eq!(cs.num_active_channels(true), 2);
        assert_eq!(cs.to_bits(), 0b101 | (0b10 << 32));
        cs.set_input_range_active(true);
        assert!(cs.is_input_range_active());
        assert_eq!(cs.describe(), "inputs: all, outputs: 1");
    }

    #[test]
    fn instrument_layout() {
        let mut cs = ChannelSet::new(0, false);
        cs.set_num_channels(0, 8);
        cs.set_output_range_active(true);
        assert_eq!(cs.num_active_channels(false), 8);
        assert_eq!(cs.num_active_channels(true), 0);
        assert_eq!(cs.describe(), "outputs: all");
    }

    #[test]
    fn with_counts() {
        let cs = ChannelSet::with_counts(u64::MAX, 2, 2);
        assert_eq!(cs.active_channels(false), vec![0, 1]);
        assert_eq!(cs.num_channels_combined(), 2);
    }
}
