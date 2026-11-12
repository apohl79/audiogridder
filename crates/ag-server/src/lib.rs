//! AudioGridder server library. The binary in `main.rs` is a thin CLI around
//! it; integration tests drive the server through this API.

pub mod audio_worker;
pub mod chain;
pub mod config;
pub mod cpu;
pub mod main_thread;
pub mod processor;
pub mod recents;
pub mod registry;
pub mod scan;
pub mod server;
pub mod worker;
