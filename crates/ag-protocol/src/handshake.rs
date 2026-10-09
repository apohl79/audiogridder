//! Client/server handshake on the master port.

use std::time::Duration;

use crate::wire::{Reader, Writer};
use crate::{Error, PROTOCOL_VERSION, Result, Stream};

/// Sent by the client right after connecting to the master port.
#[derive(Debug, Clone, PartialEq)]
pub struct HandshakeRequest {
    pub version: i32,
    pub channels_in: i32,
    pub channels_out: i32,
    pub channels_sc: i32,
    pub sample_rate: f64,
    pub samples_per_block: i32,
    pub double_precision: bool,
    pub client_id: u64,
    pub flags: u8,
    /// Bit mask of active channels, see `ag_common::ChannelSet`.
    pub active_channels: u64,
}

impl HandshakeRequest {
    /// Do not filter the plugin list by channel configuration.
    pub const NO_PLUGINLIST_FILTER: u8 = 1;
    const SIZE: usize = 4 * 4 + 8 + 4 + 1 + 8 + 1 + 8;

    pub fn new(channels_in: i32, channels_out: i32, channels_sc: i32, sample_rate: f64, samples_per_block: i32) -> Self {
        Self {
            version: PROTOCOL_VERSION,
            channels_in,
            channels_out,
            channels_sc,
            sample_rate,
            samples_per_block,
            double_precision: false,
            client_id: 0,
            flags: 0,
            active_channels: u64::MAX,
        }
    }

    pub fn is_flag(&self, f: u8) -> bool {
        self.flags & f == f
    }

    pub fn is_fx(&self) -> bool {
        self.channels_in > 0
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut w = Writer::with_capacity(Self::SIZE);
        w.i32(self.version)
            .i32(self.channels_in)
            .i32(self.channels_out)
            .i32(self.channels_sc)
            .f64(self.sample_rate)
            .i32(self.samples_per_block)
            .bool(self.double_precision)
            .u64(self.client_id)
            .u8(self.flags)
            .u64(self.active_channels);
        w.into_inner()
    }

    pub fn decode(buf: &[u8]) -> Result<Self> {
        let mut r = Reader::new(buf);
        Ok(Self {
            version: r.i32()?,
            channels_in: r.i32()?,
            channels_out: r.i32()?,
            channels_sc: r.i32()?,
            sample_rate: r.f64()?,
            samples_per_block: r.i32()?,
            double_precision: r.bool()?,
            client_id: r.u64()?,
            flags: r.u8()?,
            active_channels: r.u64()?,
        })
    }

    pub fn send(&self, s: &mut Stream) -> Result<()> {
        s.write_all_timeout(&self.encode(), Duration::from_secs(2))
    }

    pub fn read(s: &mut Stream, timeout: Duration) -> Result<Self> {
        let mut buf = [0u8; Self::SIZE];
        // read the version first, so that we can reject old clients cleanly
        s.read_exact_timeout(&mut buf[..4], Some(timeout))?;
        let version = i32::from_le_bytes(buf[..4].try_into().unwrap());
        if version != PROTOCOL_VERSION {
            return Err(Error::data(format!(
                "protocol version mismatch: client {version}, server {PROTOCOL_VERSION}"
            )));
        }
        s.read_exact_timeout(&mut buf[4..], Some(timeout))?;
        Self::decode(&buf)
    }

    /// Validates the values sent by a client.
    pub fn validate(&self) -> Result<()> {
        const MAX: i32 = 64;
        let ok = (0..=MAX).contains(&self.channels_in)
            && (0..=MAX).contains(&self.channels_out)
            && (0..=MAX).contains(&self.channels_sc)
            && self.sample_rate > 0.0
            && self.sample_rate <= 768_000.0
            && self.samples_per_block > 0
            && self.samples_per_block <= 1 << 16;
        if ok { Ok(()) } else { Err(Error::data(format!("invalid handshake values: {self:?}"))) }
    }
}

/// Server answer to a [`HandshakeRequest`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HandshakeResponse {
    pub version: i32,
    pub flags: u32,
    /// Port of the worker listener (TCP) or worker number (local sockets).
    pub port: i32,
}

impl HandshakeResponse {
    pub const SANDBOX_ENABLED: u32 = 1;
    pub const LOCAL_MODE: u32 = 2;
    const SIZE: usize = 12;

    pub fn new(port: i32) -> Self {
        Self { version: PROTOCOL_VERSION, flags: 0, port }
    }

    pub fn is_flag(&self, f: u32) -> bool {
        self.flags & f == f
    }

    pub fn send(&self, s: &mut Stream) -> Result<()> {
        let mut w = Writer::with_capacity(Self::SIZE);
        w.i32(self.version).u32(self.flags).i32(self.port);
        s.write_all_timeout(&w.into_inner(), Duration::from_secs(2))
    }

    pub fn read(s: &mut Stream, timeout: Duration) -> Result<Self> {
        let mut buf = [0u8; Self::SIZE];
        s.read_exact_timeout(&mut buf, Some(timeout))?;
        let mut r = Reader::new(&buf);
        let resp = Self { version: r.i32()?, flags: r.u32()?, port: r.i32()? };
        if resp.version != PROTOCOL_VERSION {
            return Err(Error::data(format!(
                "protocol version mismatch: server {}, client {PROTOCOL_VERSION}",
                resp.version
            )));
        }
        Ok(resp)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_roundtrip() {
        let mut r = HandshakeRequest::new(2, 2, 2, 48000.0, 512);
        r.client_id = 0xdead_beef;
        r.flags = HandshakeRequest::NO_PLUGINLIST_FILTER;
        r.double_precision = true;
        let enc = r.encode();
        assert_eq!(enc.len(), HandshakeRequest::SIZE);
        let d = HandshakeRequest::decode(&enc).unwrap();
        assert_eq!(d, r);
        assert!(d.is_flag(HandshakeRequest::NO_PLUGINLIST_FILTER));
        assert!(d.validate().is_ok());
    }

    #[test]
    fn invalid_values_rejected() {
        let r = HandshakeRequest::new(2, 2, 0, 0.0, 512);
        assert!(r.validate().is_err());
        let r = HandshakeRequest::new(200, 2, 0, 44100.0, 512);
        assert!(r.validate().is_err());
    }
}
