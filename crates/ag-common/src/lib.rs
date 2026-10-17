//! Shared code of the AudioGridder server, client library, plugin and tray.

pub mod channel_mapper;
pub mod channel_set;
pub mod defaults;

pub use channel_mapper::ChannelMapper;
pub use channel_set::ChannelSet;
