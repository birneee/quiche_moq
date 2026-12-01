use std::fmt::Debug;
use std::future::Future;

use moq_core::Transport;

use crate::notify::Notify;

/// What an async driver loop needs beyond `moq_core::Transport` (sync, non-blocking): a wake signal, the
/// streams with data to read, and a flush that may itself be async, e.g. a JS Promise.
pub trait AsyncTransport: Transport {
    /// Ends the session.
    type FlushError: Debug;

    /// `moq_core::SharedDropQueue` if the session moves between threads, see moq_core's README.
    type DropQueue: moq_core::DropQueue;

    /// Notified by the transport whenever there is something to do: data arrived, a stream takes data again.
    fn notifier(&self) -> Notify;

    /// Stream ids with buffered data ready to read right now.
    fn readable_stream_ids(&mut self) -> Vec<u64>;

    /// Flush any queued sends.
    fn flush_sends(&mut self) -> impl Future<Output = Result<(), Self::FlushError>>;

    /// Drops bookkeeping for streams the session has finished with (already reported a `Fin`), called once
    /// per cycle. No-op by default, override if the transport accumulates per-stream state.
    fn retire_finished_streams(&mut self) {}
}
