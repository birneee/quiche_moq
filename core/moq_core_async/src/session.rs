use std::collections::VecDeque;

use futures::future::select;
use futures_timer::Delay;

use moq_core::session::MoqTransportSession;
use moq_core::{Event, IncomingRequest, Timestamp};
use moq_core::{Config, Error};

use crate::notify::Notify;
use crate::transport::AsyncTransport;

/// `moq_core::MoqTransportSession` and its transport, one cycle at a time: what the driver of
/// [`crate::MoqSession`] runs.
pub struct AsyncMoqSession<T: AsyncTransport> {
    session: MoqTransportSession<T::DropQueue>,
    t: T,
    wake: Notify,
    /// Events other than REQUEST_UPDATE requests, see `next_event`.
    events: VecDeque<Event<T::DropQueue>>,
}

impl<T: AsyncTransport> AsyncMoqSession<T> {
    pub fn connect(mut t: T, config: Config) -> Result<Self, Error> {
        let session = MoqTransportSession::connect(&mut t, config)?;
        Ok(Self::new(session, t))
    }

    pub fn accept(t: T, config: Config) -> Result<Self, Error> {
        let session = MoqTransportSession::accept(config)?;
        Ok(Self::new(session, t))
    }

    /// Dropped requests and handles wake the session to resolve them.
    fn new(session: MoqTransportSession<T::DropQueue>, t: T) -> Self {
        let wake = t.notifier();
        // the first cycle flushes the setup and polls the transport
        wake.notify();
        session.set_drop_waker(wake.waker());
        Self { session, t, wake, events: VecDeque::new() }
    }

    /// A clonable handle background I/O tasks call `.notify()` on when new
    /// data arrives or a stream becomes writable.
    pub fn notifier(&self) -> Notify {
        self.wake.clone()
    }

    pub fn session(&self) -> &MoqTransportSession<T::DropQueue> {
        &self.session
    }


    /// The next event, REQUEST_UPDATEs are answered by `begin_handle()` already.
    pub fn next_event(&mut self) -> Option<Event<T::DropQueue>> {
        self.events.pop_front()
    }

    pub fn transport_mut(&mut self) -> &mut T {
        &mut self.t
    }

    /// Waits for `notify()`, or until the session acts on a timeout: an expired subgroup, PUBLISH_DONE, padding.
    pub async fn wait_for_wake(&mut self) {
        self.wait_for_wake_or(None).await
    }

    /// [`Self::wait_for_wake`], at most until `deadline`: a timeout of the caller.
    pub async fn wait_for_wake_or(&mut self, deadline: Option<Timestamp>) {
        match self.session.timeout_at().into_iter().chain(deadline).min() {
            Some(at) => drop(select(Box::pin(self.wake.notified()), Delay::new(at.saturating_duration_since(Timestamp::now()))).await),
            None => self.wake.notified().await,
        }
    }

    /// Calls `handle()`; application work follows, then `end_handle()`
    /// flushes it. Prefer `run_once()` if there's nothing to do in between.
    pub fn begin_handle(&mut self) {
        let readable = self.t.readable_stream_ids();
        self.session.handle(&mut self.t, &readable, Timestamp::now());
        while let Some(event) = self.session.next_event() {
            match event {
                // without an object cache, answered without LARGEST_OBJECT
                Event::Request(IncomingRequest::RequestUpdate(update)) => {
                    let _ = self.session.accept_request(update, None, &mut self.t);
                }
                event => self.events.push_back(event),
            }
        }
    }

    /// Sends padding and flushes queued sends.
    pub async fn end_handle(&mut self) -> Result<(), T::FlushError> {
        self.session.send_padding(&mut self.t);
        self.t.flush_sends().await
    }

    /// Waits for `notify()`, then drives one `begin_handle()`/`end_handle()`
    /// cycle with nothing in between.
    /// For anything that needs to run in that window, call
    /// `wait_for_wake()`/`begin_handle()`/`end_handle()` directly instead.
    pub async fn run_once(&mut self) -> Result<(), T::FlushError> {
        self.wait_for_wake().await;
        self.begin_handle();
        self.end_handle().await
    }

    /// Simultaneous mutable access to the session and transport, for
    /// operations `AsyncMoqSession` doesn't wrap directly (e.g. reading
    /// track data via `MoqTransportSession::read_obj_hdr`/`read_obj_pld`,
    /// which need both at once).
    pub fn parts_mut(&mut self) -> (&mut MoqTransportSession<T::DropQueue>, &mut T) {
        (&mut self.session, &mut self.t)
    }
}
