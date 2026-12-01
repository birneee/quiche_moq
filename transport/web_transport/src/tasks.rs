//! [`poll::Session`] over an async [`web_transport_trait::Session`], for backends without the poll traits,
//! e.g. noq, iroh, qmux: a task per stream moves data between the async stream and channels the poll side uses.
//! Runtime-agnostic, tasks start by [`Spawn`].
// TODO upstream to web-transport-trait, it is not MoQ specific

use std::future::Future;
use std::pin::{pin, Pin};
use std::sync::{Arc, Mutex};
use std::task::{ready, Context, Poll};

use bytes::Bytes;
use futures::channel::{mpsc, oneshot};
use futures::future::{select, Either};
use futures::task::AtomicWaker;
use futures::{FutureExt, SinkExt, StreamExt};
use web_transport_trait::poll;

pub type Task = Pin<Box<dyn Future<Output = ()> + Send>>;

/// Starts a task, e.g. `|task| drop(tokio::spawn(task))`.
pub trait Spawn: Clone + Send + Sync + 'static {
    fn spawn(&self, task: Task);
}

impl<F: Fn(Task) + Clone + Send + Sync + 'static> Spawn for F {
    fn spawn(&self, task: Task) {
        self(task)
    }
}

/// Bytes a send stream queues for its task at most.
const SEND_QUEUE: usize = 64 * 1024;
/// Chunks a receive stream's task reads ahead at most.
const RECV_AHEAD: usize = 4;
const RECV_CHUNK: usize = 64 * 1024;

/// The backend's error, its codes kept.
#[derive(Debug, Clone)]
pub enum Error {
    Session { code: u32, reason: String },
    Stream(u32),
    Other(String),
}

impl Error {
    fn from(e: impl web_transport_trait::Error) -> Self {
        match (e.session_error(), e.stream_error()) {
            (Some((code, reason)), _) => Self::Session { code, reason },
            (None, Some(code)) => Self::Stream(code),
            (None, None) => Self::Other(e.to_string()),
        }
    }

    fn task_ended() -> Self {
        Self::Other("task ended".into())
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Session { code, reason } => write!(f, "session closed: {code} {reason}"),
            Self::Stream(code) => write!(f, "stream closed: {code}"),
            Self::Other(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for Error {}

impl web_transport_trait::Error for Error {
    fn session_error(&self) -> Option<(u32, String)> {
        match self {
            Self::Session { code, reason } => Some((*code, reason.clone())),
            _ => None,
        }
    }

    fn stream_error(&self) -> Option<u32> {
        match self {
            Self::Stream(code) => Some(*code),
            _ => None,
        }
    }
}

/// The result of a task's one-off operation.
type Pending<T> = Option<oneshot::Receiver<Result<T, Error>>>;

/// Polls the operation in `slot`, started by `start` if there is none, and empties `slot` once it is ready.
fn poll_slot<T>(slot: &mut Pending<T>, cx: &mut Context, start: impl FnOnce() -> oneshot::Receiver<Result<T, Error>>) -> Poll<Result<T, Error>> {
    let result = ready!(slot.get_or_insert_with(start).poll_unpin(cx));
    *slot = None;
    Poll::Ready(result.unwrap_or_else(|_| Err(Error::task_ended())))
}

/// Starts one `async fn` of the session as a task, for [`poll_slot`].
fn start<'a, S: Clone, T: Send + 'static, F: Future<Output = Result<T, Error>> + Send + 'static>(
    session: &'a S,
    spawn: &'a impl Spawn,
    f: impl FnOnce(S) -> F + 'a,
) -> impl FnOnce() -> oneshot::Receiver<Result<T, Error>> + 'a {
    move || {
        let (tx, rx) = oneshot::channel();
        let future = f(session.clone());
        spawn.spawn(Box::pin(async move { drop(tx.send(future.await)) }));
        rx
    }
}

/// The results of a task's loop.
type Received<T> = mpsc::UnboundedReceiver<Result<T, Error>>;

type BiStreams<S> = (<S as web_transport_trait::Session>::SendStream, <S as web_transport_trait::Session>::RecvStream);

pub struct TaskSession<S: web_transport_trait::Session, P: Spawn> {
    session: S,
    spawn: P,
    accepted_uni: Received<S::RecvStream>,
    accepted_bi: Received<BiStreams<S>>,
    open_uni: Pending<S::SendStream>,
    open_bi: Pending<BiStreams<S>>,
    /// started by the first `poll_recv_datagram`
    datagrams: Option<Received<Bytes>>,
    closed: Pending<Error>,
}

impl<S, P> TaskSession<S, P>
where
    S: web_transport_trait::Session,
    S::SendStream: 'static,
    S::RecvStream: 'static,
    P: Spawn,
{
    /// Starts accepting streams.
    pub fn new(session: S, spawn: P) -> Self {
        let accepted_uni = spawn_loop(&spawn, session.clone(), |s| async move { s.accept_uni().await });
        let accepted_bi = spawn_loop(&spawn, session.clone(), |s| async move { s.accept_bi().await });
        Self { session, spawn, accepted_uni, accepted_bi, open_uni: None, open_bi: None, datagrams: None, closed: None }
    }

    fn bi_streams(&self, (send, recv): BiStreams<S>) -> (SendStream, RecvStream) {
        (SendStream::spawn(send, &self.spawn), RecvStream::spawn(recv, &self.spawn))
    }
}

/// Calls `next` until it fails or nobody receives anymore.
fn spawn_loop<S, T, F>(spawn: &impl Spawn, session: S, next: impl Fn(S) -> F + Send + 'static) -> Received<T>
where
    S: web_transport_trait::Session,
    T: Send + 'static,
    F: Future<Output = Result<T, S::Error>> + Send + 'static,
{
    let (tx, rx) = mpsc::unbounded();
    spawn.spawn(Box::pin(async move {
        loop {
            let result = next(session.clone()).await.map_err(Error::from);
            let failed = result.is_err();
            if tx.unbounded_send(result).is_err() || failed {
                return;
            }
        }
    }));
    rx
}

/// A closed channel means the task ended.
fn received<T>(next: Option<Result<T, Error>>) -> Result<T, Error> {
    next.unwrap_or_else(|| Err(Error::task_ended()))
}

impl<S, P> poll::Session for TaskSession<S, P>
where
    S: web_transport_trait::Session,
    S::SendStream: 'static,
    S::RecvStream: 'static,
    P: Spawn,
{
    type SendStream = SendStream;
    type RecvStream = RecvStream;
    type Error = Error;

    fn poll_accept_uni(&mut self, cx: &mut Context<'_>) -> Poll<Result<RecvStream, Error>> {
        let recv = received(ready!(self.accepted_uni.poll_next_unpin(cx)))?;
        Poll::Ready(Ok(RecvStream::spawn(recv, &self.spawn)))
    }

    fn poll_accept_bi(&mut self, cx: &mut Context<'_>) -> Poll<Result<(SendStream, RecvStream), Error>> {
        let streams = received(ready!(self.accepted_bi.poll_next_unpin(cx)))?;
        Poll::Ready(Ok(self.bi_streams(streams)))
    }

    fn poll_open_uni(&mut self, cx: &mut Context<'_>) -> Poll<Result<SendStream, Error>> {
        let start = start(&self.session, &self.spawn, |s| async move { s.open_uni().await.map_err(Error::from) });
        let send = ready!(poll_slot(&mut self.open_uni, cx, start))?;
        Poll::Ready(Ok(SendStream::spawn(send, &self.spawn)))
    }

    fn poll_open_bi(&mut self, cx: &mut Context<'_>) -> Poll<Result<(SendStream, RecvStream), Error>> {
        let start = start(&self.session, &self.spawn, |s| async move { s.open_bi().await.map_err(Error::from) });
        let streams = ready!(poll_slot(&mut self.open_bi, cx, start))?;
        Poll::Ready(Ok(self.bi_streams(streams)))
    }

    fn poll_send_datagram(&mut self, _cx: &mut Context<'_>, payload: &[u8]) -> Poll<Result<(), Error>> {
        Poll::Ready(self.session.send_datagram(Bytes::copy_from_slice(payload)).map_err(Error::from))
    }

    fn poll_recv_datagram(&mut self, cx: &mut Context<'_>) -> Poll<Result<Bytes, Error>> {
        let (session, spawn) = (&self.session, &self.spawn);
        let datagrams = self.datagrams.get_or_insert_with(|| spawn_loop(spawn, session.clone(), |s| async move { s.recv_datagram().await }));
        Poll::Ready(received(ready!(datagrams.poll_next_unpin(cx))))
    }

    fn max_datagram_size(&self) -> usize {
        self.session.max_datagram_size()
    }

    fn protocol(&self) -> Option<&str> {
        self.session.protocol()
    }

    fn close(&mut self, code: u32, reason: &str) {
        self.session.close(code, reason);
    }

    fn poll_closed(&mut self, cx: &mut Context<'_>) -> Poll<Error> {
        let start = start(&self.session, &self.spawn, |s| async move { Ok(Error::from(s.closed().await)) });
        Poll::Ready(ready!(poll_slot(&mut self.closed, cx, start)).unwrap_or_else(|e| e))
    }

    fn stats(&self) -> impl web_transport_trait::Stats {
        self.session.stats()
    }
}

/// How a stream's task ended, for `poll_closed`.
#[derive(Default)]
struct Ended {
    result: Mutex<Option<Result<(), Error>>>,
    waker: AtomicWaker,
}

impl Ended {
    fn set(&self, result: Result<(), Error>) {
        *self.result.lock().unwrap() = Some(result);
        self.waker.wake();
    }

    fn poll(&self, cx: &mut Context) -> Poll<Result<(), Error>> {
        self.waker.register(cx.waker());
        self.result.lock().unwrap().clone().map_or(Poll::Pending, Poll::Ready)
    }
}

enum Command {
    Write(Bytes),
    Priority(i32),
    Finish,
    Reset(u32),
}

#[derive(Default)]
struct SendShared {
    /// bytes written by `poll_write`, not yet by the task
    queued: Mutex<usize>,
    waker: AtomicWaker,
    ended: Ended,
}

/// A write is taken whole into the task's queue, or pending while the queue is full.
pub struct SendStream {
    commands: mpsc::UnboundedSender<Command>,
    shared: Arc<SendShared>,
}

impl SendStream {
    fn spawn<W: web_transport_trait::SendStream + 'static>(stream: W, spawn: &impl Spawn) -> Self {
        let (commands, rx) = mpsc::unbounded();
        let shared = Arc::<SendShared>::default();
        spawn.spawn(Box::pin(send_task(stream, rx, shared.clone())));
        Self { commands, shared }
    }

    fn command(&self, command: Command) {
        // the task ended, `poll_closed` tells why
        let _ = self.commands.unbounded_send(command);
    }
}

/// Runs the commands in order until the stream ends; dropped by the poll side, it drops the stream.
async fn send_task<W: web_transport_trait::SendStream>(mut stream: W, mut commands: mpsc::UnboundedReceiver<Command>, shared: Arc<SendShared>) {
    let ended = loop {
        let next = match select(commands.next(), pin!(stream.closed())).await {
            Either::Left((command, _)) => Ok(command),
            // STOP_SENDING, or the FIN acknowledged
            Either::Right((closed, _)) => Err(closed.map_err(Error::from)),
        };
        match next {
            Err(closed) => break closed,
            Ok(None) => return,
            Ok(Some(Command::Write(bytes))) => {
                if let Err(e) = stream.write_all(&bytes).await {
                    break Err(Error::from(e));
                }
                *shared.queued.lock().unwrap() -= bytes.len();
                shared.waker.wake();
            }
            Ok(Some(Command::Priority(order))) => stream.set_priority(order),
            Ok(Some(Command::Finish)) => {
                if let Err(e) = stream.finish() {
                    break Err(Error::from(e));
                }
            }
            Ok(Some(Command::Reset(code))) => {
                stream.reset(code);
                break Ok(());
            }
        }
    };
    shared.ended.set(ended);
}

impl poll::SendStream for SendStream {
    type Error = Error;

    fn poll_write(&mut self, cx: &mut Context<'_>, buf: &[u8]) -> Poll<Result<usize, Error>> {
        if let Poll::Ready(Err(e)) = self.shared.ended.poll(cx) {
            return Poll::Ready(Err(e));
        }
        self.shared.waker.register(cx.waker());
        let mut queued = self.shared.queued.lock().unwrap();
        if *queued >= SEND_QUEUE {
            return Poll::Pending;
        }
        *queued += buf.len();
        self.command(Command::Write(Bytes::copy_from_slice(buf)));
        Poll::Ready(Ok(buf.len()))
    }

    fn set_priority(&mut self, order: i32) {
        self.command(Command::Priority(order));
    }

    /// After the queued writes, a failure ends the stream for `poll_closed`.
    fn finish(&mut self) -> Result<(), Error> {
        self.command(Command::Finish);
        Ok(())
    }

    fn reset(&mut self, code: u32) {
        self.command(Command::Reset(code));
    }

    fn poll_closed(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Error>> {
        self.shared.ended.poll(cx)
    }
}

/// Reads chunks ahead of the poll side, as far as the channel has room.
pub struct RecvStream {
    chunks: mpsc::Receiver<Result<Option<Bytes>, Error>>,
    /// received, not yet read
    pending: Bytes,
    end_received: bool,
    stop: Option<oneshot::Sender<u32>>,
    ended: Arc<Ended>,
}

impl RecvStream {
    fn spawn<R: web_transport_trait::RecvStream + 'static>(stream: R, spawn: &impl Spawn) -> Self {
        let (tx, chunks) = mpsc::channel(RECV_AHEAD);
        let (stop, stop_rx) = oneshot::channel();
        let ended = Arc::<Ended>::default();
        spawn.spawn(Box::pin(recv_task(stream, tx, stop_rx, ended.clone())));
        Self { chunks, pending: Bytes::new(), end_received: false, stop: Some(stop), ended }
    }
}

/// Reads until the stream ends or `stop` asks for STOP_SENDING; dropped by the poll side, it drops the stream.
async fn recv_task<R: web_transport_trait::RecvStream>(
    mut stream: R,
    mut chunks: mpsc::Sender<Result<Option<Bytes>, Error>>,
    mut stop: oneshot::Receiver<u32>,
    ended: Arc<Ended>,
) {
    loop {
        let next = match select(pin!(stream.read_chunk(RECV_CHUNK)), &mut stop).await {
            Either::Left((chunk, _)) => Ok(chunk.map_err(Error::from)),
            Either::Right((code, _)) => Err(code),
        };
        match next {
            Err(Ok(code)) => {
                stream.stop(code);
                return ended.set(Ok(()));
            }
            Err(Err(oneshot::Canceled)) => return,
            Ok(chunk) => {
                let end = match &chunk {
                    Ok(Some(_)) => None,
                    Ok(None) => Some(Ok(())),
                    Err(e) => Some(Err(e.clone())),
                };
                if chunks.send(chunk).await.is_err() {
                    return;
                }
                if let Some(end) = end {
                    return ended.set(end);
                }
            }
        }
    }
}

impl poll::RecvStream for RecvStream {
    type Error = Error;

    fn poll_read(&mut self, cx: &mut Context<'_>, dst: &mut [u8]) -> Poll<Result<Option<usize>, Error>> {
        let chunk = ready!(self.poll_read_chunk(cx, dst.len()))?;
        Poll::Ready(Ok(chunk.map(|chunk| {
            dst[..chunk.len()].copy_from_slice(&chunk);
            chunk.len()
        })))
    }

    fn poll_read_chunk(&mut self, cx: &mut Context<'_>, max: usize) -> Poll<Result<Option<Bytes>, Error>> {
        if max == 0 {
            return Poll::Ready(Ok(Some(Bytes::new())));
        }
        if self.pending.is_empty() && !self.end_received {
            match ready!(self.chunks.poll_next_unpin(cx)) {
                Some(Ok(Some(chunk))) => self.pending = chunk,
                Some(Ok(None)) | None => self.end_received = true,
                Some(Err(e)) => {
                    self.end_received = true;
                    return Poll::Ready(Err(e));
                }
            }
        }
        if self.pending.is_empty() {
            return Poll::Ready(Ok(None));
        }
        let len = max.min(self.pending.len());
        Poll::Ready(Ok(Some(self.pending.split_to(len))))
    }

    fn stop(&mut self, code: u32) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(code);
        }
    }

    fn poll_closed(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Error>> {
        self.ended.poll(cx)
    }
}
