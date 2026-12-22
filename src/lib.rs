//! # ntl
//!
//! A Rust driver for the **NTL WiFi** EEG board, which speaks the OpenBCI WiFi
//! Shield protocol: SSDP discovery, the HTTP control calls, the TCP data link,
//! Cyton package decoding and a fixed row layout (board id 50). `std` networking
//! only: no HTTP or async dependency.
//!
//! The API is the [`core::Board`] trait:
//! `prepare_session`, `start_stream`, `get_board_data` /
//! `get_current_board_data`, `insert_marker`, `stop_stream`,
//! `release_session`. Data comes back as one `Vec<f64>` per row of the board
//! descriptor ([`descr`]).
//!
//! ```no_run
//! use ntl::prelude::*;
//!
//! # fn main() -> ntl::Result<()> {
//! // ip_address empty: found by SSDP. ip_port: where this host listens for data.
//! let params = InputParams { ip_port: 6677, ..Default::default() };
//! let mut board = NtlWifi::new(params);
//! board.prepare_session()?;
//! board.start_stream(DEFAULT_BUFFER_SIZE, "")?;
//! std::thread::sleep(std::time::Duration::from_secs(1));
//! let data = board.get_board_data(None, Preset::Default)?;
//! board.release_session()?;
//! # Ok(())
//! # }
//! ```

pub mod board;
pub mod core;
pub mod descr;
#[cfg(feature = "lsl")]
mod lsl;

pub use crate::core::{Error, Result};

/// The `rlsl` the LSL outlets are built on (feature `rlsl-013`). Use it from
/// here rather than depending on `rlsl` yourself, so both stay one version.
#[cfg(feature = "rlsl-013")]
pub use rlsl;

pub mod prelude {
    pub use crate::board::NtlWifi;
    pub use crate::core::{Board, InputParams, DEFAULT_BUFFER_SIZE};
    pub use crate::descr::{BoardDescr, Preset};
}
