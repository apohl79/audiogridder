//! AudioGridder wire protocol.
//!
//! The protocol is made of three parts:
//!
//! * a **handshake** on the server's master port, where the client announces its
//!   audio configuration and the server answers with the port of a dedicated
//!   worker listener,
//! * **command connections** (client → server requests and server → client
//!   notifications) carrying framed [`Message`]s,
//! * an **audio connection** carrying [`audio::AudioRequest`] /
//!   [`audio::AudioResponse`] blocks.
//!
//! Everything is encoded explicitly in little endian, so client and server do
//! not depend on the memory layout of the host they run on (the C++ version sent
//! raw structs over the wire).

pub mod audio;
pub mod error;
pub mod handshake;
pub mod message;
pub mod stream;
pub mod types;
pub mod wire;

pub use error::{Error, ErrorKind, Result};
pub use handshake::{HandshakeRequest, HandshakeResponse};
pub use message::Message;
pub use stream::Stream;

/// Version of the protocol. Clients and servers with different versions refuse
/// to talk to each other.
pub const PROTOCOL_VERSION: i32 = 14;

/// Maximum size of a single command message payload (60 MB, same as the C++
/// implementation).
pub const MAX_MESSAGE_SIZE: usize = 60 * 1024 * 1024;
