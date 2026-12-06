//! Client side of AudioGridder: used by the DAW plugin (and by tests) to
//! connect to a server, manage the remote plugin chain and stream audio.

mod client;
mod streamer;

pub use client::{Client, ClientConfig, ClientError, Event, LoadedPlugin};
pub use streamer::{AudioStreamer, StreamerStats};
