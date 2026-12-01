//! [`web_transport_trait::poll`] over a raw QUIC connection of compio-quic.
//! Neither MoQ nor WebTransport specific, a candidate for upstream as `web-transport-compio`.
// TODO WebTransport over HTTP/3 on top, by web-transport-proto

use std::future::Future;
use std::pin::{pin, Pin};
use std::task::{Context, Poll};

use bytes::Bytes;
use compio_quic::{ConnectionError, ReadError, VarInt, WriteError};
use web_transport_trait::{poll, StatsUnavailable};

type LocalFuture<T> = Pin<Box<dyn Future<Output = T>>>;

/// Polls the future in `slot`, made by `start` if there is none, and empties `slot` once it is ready.
fn poll_slot<T>(slot: &mut Option<LocalFuture<T>>, cx: &mut Context, start: impl FnOnce() -> LocalFuture<T>) -> Poll<T> {
    let output = slot.get_or_insert_with(start).as_mut().poll(cx);
    if output.is_ready() {
        *slot = None;
    }
    output
}

#[derive(Debug, Clone)]
pub enum Error {
    Connection(ConnectionError),
    Stopped(u32),
    Reset(u32),
    ClosedStream,
    /// e.g. 0-RTT rejected, a datagram too large
    Other(String),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Connection(e) => write!(f, "connection: {e}"),
            Self::Stopped(code) => write!(f, "stream stopped by peer: {code}"),
            Self::Reset(code) => write!(f, "stream reset by peer: {code}"),
            Self::ClosedStream => write!(f, "closed stream"),
            Self::Other(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for Error {}

impl web_transport_trait::Error for Error {
    fn session_error(&self) -> Option<(u32, String)> {
        let Self::Connection(ConnectionError::ApplicationClosed(close)) = self else { return None };
        Some((code(close.error_code), String::from_utf8_lossy(&close.reason).into()))
    }

    fn stream_error(&self) -> Option<u32> {
        match self {
            Self::Stopped(code) | Self::Reset(code) => Some(*code),
            _ => None,
        }
    }
}

impl From<ConnectionError> for Error {
    fn from(e: ConnectionError) -> Self {
        Self::Connection(e)
    }
}

impl From<WriteError> for Error {
    fn from(e: WriteError) -> Self {
        match e {
            WriteError::Stopped(c) => Self::Stopped(code(c)),
            WriteError::ConnectionLost(e) => Self::Connection(e),
            WriteError::ClosedStream => Self::ClosedStream,
            e => Self::Other(e.to_string()),
        }
    }
}

impl From<ReadError> for Error {
    fn from(e: ReadError) -> Self {
        match e {
            ReadError::Reset(c) => Self::Reset(code(c)),
            ReadError::ConnectionLost(e) => Self::Connection(e),
            ReadError::ClosedStream => Self::ClosedStream,
            e => Self::Other(e.to_string()),
        }
    }
}

/// QUIC codes are 62 bit, WebTransport's 32 bit: larger ones saturate.
fn code(code: VarInt) -> u32 {
    u32::try_from(code.into_inner()).unwrap_or(u32::MAX)
}

/// A raw QUIC connection as a session, the ALPN is its protocol.
pub struct Session {
    conn: compio_quic::Connection,
    protocol: Option<String>,
    accept_uni: Option<LocalFuture<Result<compio_quic::RecvStream, ConnectionError>>>,
    accept_bi: Option<LocalFuture<Result<(compio_quic::SendStream, compio_quic::RecvStream), ConnectionError>>>,
    open_uni: Option<LocalFuture<Result<compio_quic::SendStream, ConnectionError>>>,
    open_bi: Option<LocalFuture<Result<(compio_quic::SendStream, compio_quic::RecvStream), ConnectionError>>>,
    recv_datagram: Option<LocalFuture<Result<Bytes, ConnectionError>>>,
    closed: Option<LocalFuture<ConnectionError>>,
}

impl Session {
    pub fn new(mut conn: compio_quic::Connection) -> Self {
        let protocol = conn.handshake_data().ok().and_then(|data| data.protocol).and_then(|alpn| String::from_utf8(alpn).ok());
        Self { conn, protocol, accept_uni: None, accept_bi: None, open_uni: None, open_bi: None, recv_datagram: None, closed: None }
    }

    /// An `async fn` of the connection as a future that owns a clone of it.
    fn start<T: 'static, F: Future<Output = T> + 'static, A: FnOnce(compio_quic::Connection) -> F>(
        &self,
        f: A,
    ) -> impl FnOnce() -> LocalFuture<T> + use<T, F, A> {
        let conn = self.conn.clone();
        move || Box::pin(f(conn))
    }
}

fn bi_streams((send, recv): (compio_quic::SendStream, compio_quic::RecvStream)) -> (SendStream, RecvStream) {
    (SendStream::new(send), RecvStream(recv))
}

impl poll::Session for Session {
    type SendStream = SendStream;
    type RecvStream = RecvStream;
    type Error = Error;

    fn poll_accept_uni(&mut self, cx: &mut Context<'_>) -> Poll<Result<RecvStream, Error>> {
        let start = self.start(|conn| async move { conn.accept_uni().await });
        poll_slot(&mut self.accept_uni, cx, start).map(|r| Ok(RecvStream(r?)))
    }

    fn poll_accept_bi(&mut self, cx: &mut Context<'_>) -> Poll<Result<(SendStream, RecvStream), Error>> {
        let start = self.start(|conn| async move { conn.accept_bi().await });
        poll_slot(&mut self.accept_bi, cx, start).map(|r| Ok(bi_streams(r?)))
    }

    fn poll_open_uni(&mut self, cx: &mut Context<'_>) -> Poll<Result<SendStream, Error>> {
        let start = self.start(|conn| async move { conn.open_uni_wait().await });
        poll_slot(&mut self.open_uni, cx, start).map(|r| Ok(SendStream::new(r?)))
    }

    fn poll_open_bi(&mut self, cx: &mut Context<'_>) -> Poll<Result<(SendStream, RecvStream), Error>> {
        let start = self.start(|conn| async move { conn.open_bi_wait().await });
        poll_slot(&mut self.open_bi, cx, start).map(|r| Ok(bi_streams(r?)))
    }

    /// Never pending, dropped if there is no room.
    fn poll_send_datagram(&mut self, _cx: &mut Context<'_>, payload: &[u8]) -> Poll<Result<(), Error>> {
        Poll::Ready(self.conn.send_datagram(Bytes::copy_from_slice(payload)).map_err(|e| Error::Other(e.to_string())))
    }

    fn poll_recv_datagram(&mut self, cx: &mut Context<'_>) -> Poll<Result<Bytes, Error>> {
        let start = self.start(|conn| async move { conn.recv_datagram().await });
        poll_slot(&mut self.recv_datagram, cx, start).map_err(Error::from)
    }

    fn max_datagram_size(&self) -> usize {
        self.conn.max_datagram_size().unwrap_or(0)
    }

    fn protocol(&self) -> Option<&str> {
        self.protocol.as_deref()
    }

    fn close(&mut self, code: u32, reason: &str) {
        self.conn.close(code.into(), reason.as_bytes());
    }

    fn poll_closed(&mut self, cx: &mut Context<'_>) -> Poll<Error> {
        let start = self.start(|conn| async move { conn.closed().await });
        poll_slot(&mut self.closed, cx, start).map(Error::from)
    }

    fn stats(&self) -> impl web_transport_trait::Stats {
        StatsUnavailable
    }
}

/// Polls the `async fn` once, those used here are cancel-safe.
// TODO poll compio-quic directly, once it exports `CompatSendStream`/`CompatRecvStream` or its `poll_*` functions
fn poll_once<F: Future>(future: F, cx: &mut Context) -> Poll<F::Output> {
    pin!(future).poll(cx)
}

/// Resets when dropped unfinished, compio-quic would finish it.
pub struct SendStream {
    stream: compio_quic::SendStream,
    ended: bool,
}

impl SendStream {
    fn new(stream: compio_quic::SendStream) -> Self {
        Self { stream, ended: false }
    }
}

impl Drop for SendStream {
    fn drop(&mut self) {
        if !self.ended {
            let _ = self.stream.reset(VarInt::from_u32(0));
        }
    }
}

impl poll::SendStream for SendStream {
    type Error = Error;

    /// Copies `buf`, compio-quic takes `Bytes`.
    fn poll_write(&mut self, cx: &mut Context<'_>, buf: &[u8]) -> Poll<Result<usize, Error>> {
        let chunks = &mut [Bytes::copy_from_slice(buf)];
        poll_once(self.stream.write_chunks(chunks), cx).map(|written| Ok(written?.bytes))
    }

    fn set_priority(&mut self, order: i32) {
        let _ = self.stream.set_priority(order);
    }

    fn finish(&mut self) -> Result<(), Error> {
        self.ended = true;
        self.stream.finish().map_err(|_| Error::ClosedStream)
    }

    fn reset(&mut self, code: u32) {
        self.ended = true;
        let _ = self.stream.reset(code.into());
    }

    /// `stopped()` resolves on STOP_SENDING, or once everything is acknowledged.
    fn poll_closed(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Error>> {
        match poll_once(self.stream.stopped(), cx) {
            Poll::Ready(Ok(None)) => Poll::Ready(Ok(())),
            Poll::Ready(Ok(Some(c))) => Poll::Ready(Err(Error::Stopped(code(c)))),
            Poll::Ready(Err(e)) => Poll::Ready(Err(WriteError::from(e).into())),
            Poll::Pending => Poll::Pending,
        }
    }
}

pub struct RecvStream(compio_quic::RecvStream);

impl poll::RecvStream for RecvStream {
    type Error = Error;

    fn poll_read(&mut self, cx: &mut Context<'_>, dst: &mut [u8]) -> Poll<Result<Option<usize>, Error>> {
        self.poll_read_chunk(cx, dst.len()).map_ok(|chunk| {
            chunk.map(|chunk| {
                dst[..chunk.len()].copy_from_slice(&chunk);
                chunk.len()
            })
        })
    }

    fn poll_read_chunk(&mut self, cx: &mut Context<'_>, max: usize) -> Poll<Result<Option<Bytes>, Error>> {
        if max == 0 {
            return Poll::Ready(Ok(Some(Bytes::new())));
        }
        poll_once(self.0.read_chunk(max, true), cx).map(|chunk| Ok(chunk?.map(|chunk| chunk.bytes)))
    }

    fn stop(&mut self, code: u32) {
        let _ = self.0.stop(code.into());
    }

    /// `received_reset()` resolves on RESET_STREAM, or once everything is read.
    fn poll_closed(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Error>> {
        match poll_once(self.0.received_reset(), cx) {
            Poll::Ready(Ok(None)) => Poll::Ready(Ok(())),
            Poll::Ready(Ok(Some(c))) => Poll::Ready(Err(Error::Reset(code(c)))),
            Poll::Ready(Err(e)) => Poll::Ready(Err(Error::Other(e.to_string()))),
            Poll::Pending => Poll::Pending,
        }
    }
}
