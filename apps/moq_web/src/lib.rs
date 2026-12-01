//! Browser MoQ subscriber on WebTransport and WebCodecs.
#![cfg(target_family = "wasm")]

mod audio;
mod decode;
mod mp4;
mod session;
mod video;

pub use session::{MoqSession, MoqTrack};
