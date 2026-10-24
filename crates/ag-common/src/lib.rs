//! Shared code of the AudioGridder server, client library, plugin and tray.

pub mod channel_mapper;
pub mod channel_set;
pub mod config;
pub mod defaults;
pub mod discovery;
pub mod logging;
pub mod metrics;
pub mod server_info;

pub use channel_mapper::ChannelMapper;
pub use channel_set::ChannelSet;
pub use server_info::ServerInfo;
