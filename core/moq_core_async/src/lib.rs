//! Portable async building blocks for driving `moq_core`'s synchronous, sans-IO `MoqTransportSession` from an
//! async caller. No platform dependencies (no tokio, no wasm-bindgen/web-sys): callers implement
//! [`AsyncTransport`] for their transport and get [`MoqSession`] in return, to subscribe and publish. Tracks are
//! caches that sessions fill and serve, see [`Track`] and `moq_session`.

mod driver;
mod notify;
mod session;
mod track;
mod transport;

pub use moq_playback::JitterBuffer;
pub use driver::{Error, FetchRequest, Incoming, MoqSession, MoqTrack, ObjectOptions, Requests, SubscribeRequest};
pub use notify::{Notified, Notify};
pub use track::{CompleteObject, Publication, Track, TrackObjects, TrackStats};
pub use transport::AsyncTransport;
