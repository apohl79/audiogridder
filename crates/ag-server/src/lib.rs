//! AudioGridder server library. The binary in `main.rs` is a thin CLI around
//! it; integration tests drive the server through this API.

pub mod chain;
pub mod main_thread;
pub mod processor;
pub mod registry;
