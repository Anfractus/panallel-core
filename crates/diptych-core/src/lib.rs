//! diptych-core: terminals that keep running after the window that opened them closes.
//!
//! One binary plays three roles:
//!
//! - the **holder** owns every pseudo-terminal and the programs in them. It does
//!   as little as possible so that it rarely needs to restart;
//! - the **server** (the core) keeps each terminal's screen, serves the API and
//!   starts the holder when it is not running;
//! - the **command line** talks to the server and starts it when needed.

pub mod client;
pub mod commands;
pub mod files;
pub mod frame;
pub mod holder;
pub mod ipc;
pub mod launch;
pub mod logging;
pub mod machines;
pub mod mux;
pub mod paths;
pub mod platform;
pub mod protocol;
pub mod releases;
pub mod restore;
pub mod resume;
pub mod screen;
pub mod server;
pub mod status;
pub mod vtfilter;
pub mod watches;

/// The version of this build.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
