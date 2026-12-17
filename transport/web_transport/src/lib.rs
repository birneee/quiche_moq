//! `moq_core::Transport` over any [`web_transport_trait::poll::Session`]: quinn, quiche, the browser, ...
//!
//! Every call polls the session synchronously with a waker that notifies the `moq_core_async` session, so a
//! stream that is not ready yet wakes the next receive cycle once it is. No background tasks.
//! - opening a stream never blocks: it gets its ID right away and opens with the next cycles, a backend may
//!   take a while, e.g. web-transport-quiche writes the stream header through its driver task
//! - a stream buffers writes the backend does not take yet, as QUIC's send buffer, see [`SEND_BUFFER`]

mod connect;
#[cfg(feature = "quinn_api")]
mod quinn_api;
/// Backends with only the async traits.
#[cfg(not(target_family = "wasm"))]
pub mod tasks;
/// Backends on tokio.
#[cfg(feature = "tokio")]
pub mod tokio;

pub use connect::{ConnectError, Trust};

use std::collections::{HashMap, VecDeque};
use std::future::{ready, Future};
use std::marker::PhantomData;
use std::task::{Context, Poll, Waker};

use bytes::{Buf, Bytes};
use moq_core::wire::{ResetCode, SessionCloseCode, Version, SUPPORTED_MOQ_VERSIONS};
use moq_core::{Config, DropQueue, SharedDropQueue, StreamError, StreamIds, Transport};
use moq_core_async::{AsyncTransport, MoqSession, Notify, Requests};
use web_transport_trait::poll::{RecvStream, SendStream, Session};
use web_transport_trait::Error;

/// Bytes `readable_stream_ids` buffers per stream at most.
const RECV_CHUNK: usize = 64 * 1024;
/// Bytes a stream buffers at most that the backend does not take yet, e.g. while it opens.
const SEND_BUFFER: usize = 64 * 1024;

/// The session closed, ends the `moq_core_async` driver.
#[derive(Debug)]
pub struct SessionClosed;

/// Bridges `moq_core::Transport` over a web-transport-trait session: a WebTransport session or a raw QUIC connection.
/// - `Q`: [`moq_core::LocalDropQueue`] for a session that stays on one thread, e.g. on compio
pub struct SessionTransport<S: Session, Q = SharedDropQueue> {
    session: S,
    waker: Waker,
    notify: Notify,
    local_ids: StreamIds,
    peer_ids: StreamIds,
    send: HashMap<u64, Send<S::SendStream>>,
    recv: HashMap<u64, Recv<S::RecvStream>>,
    /// streams handed out but not open yet, in order, `true` if bidi
    opening: VecDeque<(u64, bool)>,
    closed: bool,
    drop_queue: PhantomData<Q>,
}

impl<S: Session, Q> SessionTransport<S, Q> {
    /// Over the session of a connection this side opened.
    pub fn client(session: S) -> Self {
        Self::new(session, false)
    }

    /// Over the session of an accepted connection.
    pub fn server(session: S) -> Self {
        Self::new(session, true)
    }

    fn new(session: S, is_server: bool) -> Self {
        let notify = Notify::new();
        Self {
            session,
            waker: notify.waker(),
            notify,
            local_ids: StreamIds::new(is_server),
            peer_ids: StreamIds::new(!is_server),
            send: HashMap::new(),
            recv: HashMap::new(),
            opening: VecDeque::new(),
            closed: false,
            drop_queue: PhantomData,
        }
    }

    fn accept_streams(&mut self) {
        let cx = &mut Context::from_waker(&self.waker);
        while let Poll::Ready(accepted) = self.session.poll_accept_uni(cx) {
            let Ok(recv) = accepted else { self.closed = true; return };
            self.recv.insert(self.peer_ids.next(false), Recv::new(Some(recv)));
        }
        while let Poll::Ready(accepted) = self.session.poll_accept_bi(cx) {
            let Ok((send, recv)) = accepted else { self.closed = true; return };
            let id = self.peer_ids.next(true);
            self.send.insert(id, Send::new(Some(send)));
            self.recv.insert(id, Recv::new(Some(recv)));
        }
    }

    /// Opens the handed out streams in order, as far as the session allows.
    fn open_streams(&mut self) {
        let cx = &mut Context::from_waker(&self.waker);
        while let Some(&(id, bidi)) = self.opening.front() {
            let opened = if bidi {
                self.session.poll_open_bi(cx).map_ok(|(send, recv)| (send, Some(recv)))
            } else {
                self.session.poll_open_uni(cx).map_ok(|send| (send, None))
            };
            let (mut send, recv) = match opened {
                Poll::Ready(Ok(streams)) => streams,
                Poll::Ready(Err(_)) => { self.closed = true; return }
                Poll::Pending => return,
            };
            self.opening.pop_front();
            // reset or stopped while opening
            match self.send.get_mut(&id) {
                Some(entry) => entry.attach(send),
                None => send.reset(ResetCode::Canceled.to_u32()),
            }
            if let Some(mut recv) = recv {
                match self.recv.get_mut(&id) {
                    Some(entry) => entry.attach(recv),
                    None => recv.stop(ResetCode::Canceled.to_u32()),
                }
            }
        }
    }

    fn write(&mut self, stream_id: u64, data: &[u8], fin: bool, all_or_nothing: bool) -> Result<usize, StreamError> {
        let cx = &mut Context::from_waker(&self.waker);
        let send = self.send.get_mut(&stream_id).filter(|send| send.fin == Fin::None);
        let send = send.ok_or(StreamError::InvalidStreamState(stream_id))?;
        send.write(cx, data, fin, all_or_nothing)
    }

    fn open(&mut self, bidi: bool) -> Result<u64, StreamError> {
        if self.closed {
            return Err(StreamError::Failed);
        }
        let id = self.local_ids.next(bidi);
        self.send.insert(id, Send::new(None));
        if bidi {
            self.recv.insert(id, Recv::new(None));
        }
        self.opening.push_back((id, bidi));
        self.open_streams();
        Ok(id)
    }
}

impl<S: Session, Q> Transport for SessionTransport<S, Q> {
    /// A stream no longer known ended already.
    fn recv_stream(&mut self, stream_id: u64, buf: &mut [u8]) -> Result<usize, StreamError> {
        let cx = &mut Context::from_waker(&self.waker);
        let recv = self.recv.get_mut(&stream_id).ok_or(StreamError::Fin)?;
        recv.read(cx, buf)
    }

    fn send_stream(&mut self, stream_id: u64, data: &[u8], fin: bool) -> Result<usize, StreamError> {
        self.write(stream_id, data, fin, false)
    }

    /// All or nothing, see [`SEND_BUFFER`].
    fn send_stream_if_capacity(&mut self, stream_id: u64, data: &[u8], fin: bool) -> Result<usize, StreamError> {
        self.write(stream_id, data, fin, true)
    }

    /// Never blocks, see the crate docs.
    fn open_uni_stream(&mut self) -> Result<u64, StreamError> {
        self.open(false)
    }

    /// Never blocks, see the crate docs.
    fn open_bidi_stream(&mut self) -> Result<u64, StreamError> {
        self.open(true)
    }

    /// Lower urgency first, as the higher send order (W3C WebTransport `sendOrder`), `incremental` is not supported.
    fn set_stream_priority(&mut self, stream_id: u64, urgency: u8, order: u8, _incremental: bool) {
        if let Some(send) = self.send.get_mut(&stream_id) {
            // the highest first
            send.set_priority(-(i32::from(urgency) << 8 | i32::from(order)));
        }
    }

    fn reset_stream(&mut self, stream_id: u64, code: ResetCode) {
        if let Some(mut stream) = self.send.remove(&stream_id).and_then(|send| send.stream) {
            stream.reset(code.to_u32());
        }
    }

    fn stop_sending(&mut self, stream_id: u64, code: ResetCode) -> bool {
        if let Some(mut stream) = self.recv.remove(&stream_id).and_then(|recv| recv.stream) {
            stream.stop(code.to_u32());
        }
        true
    }

    fn stream_stopped(&mut self, stream_id: u64) -> bool {
        let cx = &mut Context::from_waker(&self.waker);
        self.send.get_mut(&stream_id).is_some_and(|send| send.stopped(cx))
    }

    /// Drops the stream once its FIN is acknowledged, a backend may report it once sent instead.
    fn stream_finished(&mut self, stream_id: u64) -> bool {
        let cx = &mut Context::from_waker(&self.waker);
        let Some(send) = self.send.get_mut(&stream_id) else { return true };
        if !send.finished(cx) {
            return false;
        }
        self.send.remove(&stream_id);
        true
    }

    fn send_datagram(&mut self, datagram: &[u8]) -> Result<(), StreamError> {
        let cx = &mut Context::from_waker(&self.waker);
        match self.session.poll_send_datagram(cx, datagram) {
            Poll::Ready(Ok(())) => Ok(()),
            Poll::Ready(Err(_)) => Err(StreamError::Failed),
            Poll::Pending => Err(StreamError::Done),
        }
    }

    fn recv_datagram(&mut self) -> Option<Vec<u8>> {
        let cx = &mut Context::from_waker(&self.waker);
        match self.session.poll_recv_datagram(cx) {
            Poll::Ready(Ok(datagram)) => Some(datagram.to_vec()),
            Poll::Ready(Err(_)) | Poll::Pending => None,
        }
    }

    /// Its streams end with it by a reset, not by the FIN a dropped stream may send (draft-ietf-webtrans-http3 §6).
    fn close_session(&mut self, code: SessionCloseCode, reason: &str) {
        let code_gone = ResetCode::SessionClosed.to_u32();
        self.send.drain().filter_map(|(_, send)| send.stream).for_each(|mut stream| stream.reset(code_gone));
        self.recv.drain().filter_map(|(_, recv)| recv.stream).for_each(|mut stream| stream.stop(code_gone));
        self.session.close(code.into(), reason);
        self.closed = true;
    }
}

impl<S: Session, Q: DropQueue> AsyncTransport for SessionTransport<S, Q> {
    type FlushError = SessionClosed;
    type DropQueue = Q;

    fn notifier(&self) -> Notify {
        self.notify.clone()
    }

    /// Accepts new streams first.
    fn readable_stream_ids(&mut self) -> Vec<u64> {
        self.accept_streams();
        self.open_streams();
        let cx = &mut Context::from_waker(&self.waker);
        self.recv.iter_mut().filter_map(|(&id, recv)| recv.poll_ready(cx).then_some(id)).collect()
    }

    /// Opens handed out streams and writes what they buffered.
    /// - a new stream or one the session read from is polled again: it wakes the next cycle once it has more, or right
    ///   away if it has; a stream left unread does not, its reader wakes the session
    fn flush_sends(&mut self) -> impl Future<Output = Result<(), SessionClosed>> {
        self.open_streams();
        let cx = &mut Context::from_waker(&self.waker);
        let mut has_more = |recv: &mut Recv<S::RecvStream>| std::mem::take(&mut recv.repoll) && recv.poll_ready(cx);
        if self.recv.values_mut().fold(false, |more, recv| has_more(recv) | more) {
            self.notify.notify();
        }
        for send in self.send.values_mut() {
            // reported by the next write on the stream
            let _ = send.flush(cx);
        }
        ready(if self.closed { Err(SessionClosed) } else { Ok(()) })
    }

    fn retire_finished_streams(&mut self) {
        self.recv.retain(|_, recv| !recv.end_read);
    }

}

fn stream_error(e: impl Error, coded: fn(u64) -> StreamError) -> StreamError {
    e.stream_error().map_or(StreamError::Failed, |code| coded(code.into()))
}

struct Recv<R> {
    /// `None` while opening
    stream: Option<R>,
    /// read, not yet taken by `read`
    chunk: Bytes,
    /// after `chunk`
    end: Option<StreamError>,
    /// `read` returned `end`
    end_read: bool,
    /// polled again when the cycle ends: new, or `read` took data since the last cycle ended
    repoll: bool,
}

impl<R: RecvStream> Recv<R> {
    fn new(stream: Option<R>) -> Self {
        Self { stream, chunk: Bytes::new(), end: None, end_read: false, repoll: true }
    }

    fn attach(&mut self, stream: R) {
        self.stream = Some(stream);
        self.repoll = true;
    }

    /// Polls unless something is buffered, true if `read` returns something.
    fn poll_ready(&mut self, cx: &mut Context) -> bool {
        if let Some(stream) = &mut self.stream
            && self.chunk.is_empty()
            && self.end.is_none()
        {
            match stream.poll_read_chunk(cx, RECV_CHUNK) {
                Poll::Ready(Ok(Some(chunk))) => self.chunk = chunk,
                Poll::Ready(Ok(None)) => self.end = Some(StreamError::Fin),
                Poll::Ready(Err(e)) => self.end = Some(stream_error(e, StreamError::StreamReset)),
                Poll::Pending => {}
            }
        }
        !self.chunk.is_empty() || self.end.is_some()
    }

    fn read(&mut self, cx: &mut Context, buf: &mut [u8]) -> Result<usize, StreamError> {
        if !self.poll_ready(cx) {
            return Err(StreamError::Done);
        }
        if self.chunk.is_empty() {
            self.end_read = true;
            return Err(self.end.unwrap());
        }
        let n = self.chunk.len().min(buf.len());
        self.chunk.copy_to_slice(&mut buf[..n]);
        self.repoll = true;
        Ok(n)
    }
}

struct Send<W> {
    /// `None` while opening
    stream: Option<W>,
    /// set while opening
    priority: Option<i32>,
    /// taken by a write, not yet by the stream, at most [`SEND_BUFFER`] unless all or nothing
    buffer: Vec<u8>,
    fin: Fin,
}

#[derive(PartialEq)]
enum Fin {
    None,
    /// after the buffer
    Queued,
    Sent,
}

impl<W: SendStream> Send<W> {
    fn new(stream: Option<W>) -> Self {
        Self { stream, priority: None, buffer: Vec::new(), fin: Fin::None }
    }

    fn attach(&mut self, mut stream: W) {
        if let Some(order) = self.priority {
            stream.set_priority(order);
        }
        self.stream = Some(stream);
    }

    fn set_priority(&mut self, order: i32) {
        match &mut self.stream {
            Some(stream) => stream.set_priority(order),
            None => self.priority = Some(order),
        }
    }

    /// Writes the buffer and a queued FIN, true once done.
    fn flush(&mut self, cx: &mut Context) -> Result<bool, StreamError> {
        let Some(stream) = &mut self.stream else { return Ok(false) };
        while !self.buffer.is_empty() {
            match stream.poll_write(cx, &self.buffer) {
                Poll::Ready(Ok(n)) => drop(self.buffer.drain(..n)),
                Poll::Ready(Err(e)) => return Err(stream_error(e, StreamError::StreamStopped)),
                Poll::Pending => return Ok(false),
            }
        }
        if self.fin == Fin::Queued {
            stream.finish().map_err(|e| stream_error(e, StreamError::StreamStopped))?;
            self.fin = Fin::Sent;
        }
        Ok(true)
    }

    /// Writes to the stream once the buffer is empty, buffers what it does not take, as far as there is room.
    /// - `all_or_nothing`: takes all of `data` or nothing
    fn write(&mut self, cx: &mut Context, data: &[u8], fin: bool, all_or_nothing: bool) -> Result<usize, StreamError> {
        let flushed = self.flush(cx)?;
        let mut written = match &mut self.stream {
            Some(stream) if flushed && !data.is_empty() => match stream.poll_write(cx, data) {
                Poll::Ready(Ok(n)) => n,
                Poll::Ready(Err(e)) => return Err(stream_error(e, StreamError::StreamStopped)),
                Poll::Pending => 0,
            },
            _ => 0,
        };
        let room = SEND_BUFFER.saturating_sub(self.buffer.len());
        let buffered = match all_or_nothing {
            // once part is written, the rest must be taken
            true if written == 0 && data.len() > room => return Err(StreamError::InsufficientCapacity),
            true => data.len() - written,
            false => (data.len() - written).min(room),
        };
        self.buffer.extend_from_slice(&data[written..written + buffered]);
        written += buffered;
        if written == 0 && !data.is_empty() {
            return Err(StreamError::Done);
        }
        if fin && written == data.len() {
            self.fin = Fin::Queued;
            self.flush(cx)?;
        }
        Ok(written)
    }

    fn stopped(&mut self, cx: &mut Context) -> bool {
        let Some(stream) = &mut self.stream else { return false };
        matches!(stream.poll_closed(cx), Poll::Ready(Err(e)) if e.stream_error().is_some())
    }

    /// The FIN is acknowledged, or the stream ended otherwise.
    fn finished(&mut self, cx: &mut Context) -> bool {
        let Some(stream) = &mut self.stream else { return false };
        self.fin == Fin::Sent && stream.poll_closed(cx).is_ready()
    }
}

/// The MoQ versions to offer as ALPN or WebTransport protocols, newest first (draft 15 on).
pub fn protocols() -> Vec<String> {
    SUPPORTED_MOQ_VERSIONS.iter().rev().filter_map(|version| version.alpn_protocol()).collect()
}

/// The newest of the `offered` protocols this implementation speaks, for a server to select.
pub fn select_protocol<'a>(offered: impl IntoIterator<Item = &'a str>) -> Option<&'a str> {
    offered.into_iter().filter_map(|protocol| Some((Version::from_alpn_protocol(protocol)?, protocol))).max_by_key(|(version, _)| *version).map(|(_, protocol)| protocol)
}

/// The MoQ version the session negotiated as its protocol; without one, a draft below 15 negotiated in band.
pub fn config(session: &impl Session) -> Config {
    session.protocol().and_then(Version::from_alpn_protocol).map_or_else(Config::default, Config::pinned)
}

/// A client MoQ session over the connected `session`, see [`MoqSession::connect`] for what it returns.
pub async fn connect<S: Session, Q: DropQueue>(session: S) -> Result<(MoqSession<Q>, Requests<Q>, impl Future<Output = ()>), moq_core_async::Error> {
    let config = config(&session);
    MoqSession::connect(SessionTransport::client(session), config).await
}

/// A server MoQ session over the accepted `session`, see [`MoqSession::connect`] for what it returns.
pub fn accept<S: Session, Q: DropQueue>(session: S) -> Result<(MoqSession<Q>, Requests<Q>, impl Future<Output = ()>), moq_core_async::Error> {
    let config = config(&session);
    MoqSession::accept(SessionTransport::server(session), config)
}

/// [`accept`] on what a backend accepted, `None` for a connection that failed to set up: logged, to skip.
pub fn accepted<S: Session, Q: DropQueue, E: std::fmt::Display>(attempt: Result<S, E>) -> Option<(MoqSession<Q>, Requests<Q>, impl Future<Output = ()>)> {
    let accepted = match attempt {
        Ok(session) => accept(session).map_err(ConnectError::from),
        Err(e) => Err(ConnectError::transport(e)),
    };
    accepted.inspect_err(|e| log::debug!("connection not accepted: {e}")).ok()
}

/// What [`quinn_api!`] names, so that its caller needs no dependencies for it.
#[cfg(feature = "quinn_api")]
#[doc(hidden)]
pub mod __private {
    pub use {moq_core_async, rustls_pki_types, url};
}
