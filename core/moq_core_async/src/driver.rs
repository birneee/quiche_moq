//! [`MoqSession`]: subscribing and publishing through clonable handles, one driver future owns the session.
//! The common cases are wrapped, [`MoqSession::with`] and [`Requests::next_event`] reach all of `moq_core`.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::sync::{Arc, Mutex, Weak};
use std::task::Waker;
use std::time::Duration;

use futures::channel::{mpsc, oneshot};
use moq_core::request::{Fetch, Subscribe};
use moq_core::wire::control_message::{FetchKind, FetchRange};
use moq_core::wire::{KeyValuePairs, Location, NamespaceTrackname, PublishDoneStatus, RequestErrorCode, RequestId, TrackAlias};
use moq_core::{
    Config, DropQueue, Event, FetchOptions, FetchResponse, Fetching, IncomingRequest, LocationFilter, MoqTransportSession, Request,
    RequestFailure, SessionStats, SharedDropQueue, SubscribeOk, SubscribeOptions, Subscription, Timestamp, Transport,
};
use moq_object_cache::{abandon, BeginError, ObjectState};
use moq_playback::JitterBuffer;
use moq_session::{FetchIntake, FetchProgress, FetchServing, FilterRange, Intake, Received, Serving};
use web_time::Instant;

use crate::notify::Notify;
use crate::session::AsyncMoqSession;
use crate::track::{CompleteObject, Publication, Track, TrackObjects};
use crate::transport::AsyncTransport;

#[derive(Debug)]
pub enum Error {
    Session(moq_core::Error),
    /// The peer rejected the request.
    Rejected(Box<RequestFailure>),
    /// The peer did not answer the request in time.
    Unanswered,
    /// The session ended, by the peer or a transport error.
    SessionEnded,
    /// The track can't take the object: too large for it, or no memory.
    Object(BeginError),
}

type Responder<T> = oneshot::Sender<Result<T, Error>>;

/// What the handles ask the driver to do.
enum Command<Q: DropQueue> {
    /// Subscribes and fills `into`, as long as `alive` is. With `joining`, a FETCH brings what was published
    /// before, from that many groups before the subscription's start on.
    Subscribe { track: NamespaceTrackname, options: SubscribeOptions, joining: Option<u64>, into: Track, alive: Weak<()>, responder: Responder<Subscription<Q>> },
    /// Fetches `range` of `track` into `into`.
    Fetch { track: NamespaceTrackname, range: FetchRange, into: Track, responder: Responder<()> },
    /// Accepts and serves `track`.
    Accept { request: Request<Subscribe, Q>, track: Track, responder: Responder<()> },
    /// Accepts a FETCH and serves it from `track`.
    AcceptFetch { request: Request<Fetch, Q>, track: Track, responder: Responder<()> },
    /// A FETCH handed out was dropped: nothing answers it here.
    RejectFetch(Request<Fetch, Q>),
    /// A SUBSCRIBE handed out was dropped, which rejected it.
    Dropped(RequestId),
    With(SessionFn<Q>),
}

/// Runs on the session, see `MoqSession::with`.
type SessionFn<Q> = Box<dyn FnOnce(&mut MoqTransportSession<Q>, &mut dyn Transport) + Send>;

/// What an object carries beyond its payload.
#[derive(Debug, Default, Clone)]
pub struct ObjectOptions {
    /// The subgroup within its group, a stream of its own: e.g. a layer of scalable video, which the transport
    /// then delivers or drops on its own. 0 unless set.
    pub subgroup: u64,
    /// Of the subgroup, set by its first object: lower is sent first. The track's default if `None`.
    pub publisher_priority: Option<u8>,
    pub properties: Option<KeyValuePairs>,
    /// When the object came to be, e.g. captured: its delivery timeout counts from then. When it is handed over
    /// if `None`.
    pub received: Option<Instant>,
    /// Sent in a datagram, not on the stream of its subgroup: unreliable, and whole or not at all. It has to fit
    /// one, else it is dropped (draft-ietf-moq-transport-19 §11.3).
    pub datagram: bool,
}

/// Queues commands for the driver and wakes it.
struct Commands<Q: DropQueue> {
    queue: mpsc::UnboundedSender<Command<Q>>,
    wake: Notify,
}

impl<Q: DropQueue> Clone for Commands<Q> {
    fn clone(&self) -> Self {
        Self { queue: self.queue.clone(), wake: self.wake.clone() }
    }
}

impl<Q: DropQueue> Commands<Q> {
    fn send(&self, command: Command<Q>) -> Result<(), Error> {
        self.queue.unbounded_send(command).map_err(|_| Error::SessionEnded)?;
        self.wake.notify();
        Ok(())
    }

    /// Sends the command and waits for the driver's answer.
    async fn request<R>(&self, command: impl FnOnce(Responder<R>) -> Command<Q>) -> Result<R, Error> {
        let (responder, response) = oneshot::channel();
        self.send(command(responder))?;
        response.await.unwrap_or(Err(Error::SessionEnded))
    }
}

/// A MoQ session to subscribe on, cheap to clone. The same on every transport and for both roles:
/// - `Q`: [`moq_core::LocalDropQueue`] for a session that stays on one thread, as its transport's `DropQueue`
pub struct MoqSession<Q: DropQueue = SharedDropQueue> {
    commands: Commands<Q>,
    /// as of the last cycle
    stats: Arc<Mutex<SessionStats>>,
}

impl<Q: DropQueue> Clone for MoqSession<Q> {
    fn clone(&self) -> Self {
        Self { commands: self.commands.clone(), stats: self.stats.clone() }
    }
}

impl<Q: DropQueue> MoqSession<Q> {
    /// A client session over the connected transport `t`, once the MoQ setup is done.
    /// Returns the session, the peer's requests and the driver: spawn it with the executor of your platform
    /// (`tokio::spawn`, `wasm_bindgen_futures::spawn_local`, ...), the session lives as long as it runs.
    pub async fn connect<T: AsyncTransport<DropQueue = Q>>(t: T, config: Config) -> Result<(Self, Requests<Q>, impl Future<Output = ()>), Error> {
        let mut session = AsyncMoqSession::connect(t, config).map_err(Error::Session)?;
        while !session.session().initialized() {
            session.run_once().await.map_err(session_ended)?;
        }
        Ok(Driver::start(session))
    }

    /// A server session over the transport `t` of an accepted connection, see [`Self::connect`].
    pub fn accept<T: AsyncTransport<DropQueue = Q>>(t: T, config: Config) -> Result<(Self, Requests<Q>, impl Future<Output = ()>), Error> {
        Ok(Driver::start(AsyncMoqSession::accept(t, config).map_err(Error::Session)?))
    }

    /// Runs `f` on the session and its transport, for the parts of MoQ this API does not wrap: fetch,
    /// namespaces, datagrams, answering other requests. Pass the transport on as `&mut t`.
    /// - what `f` returns crosses to the caller, so it is `Send`: not the handles of a `LocalDropQueue` session
    pub async fn with<R: Send + 'static>(&self, f: impl FnOnce(&mut MoqTransportSession<Q>, &mut dyn Transport) -> R + Send + 'static) -> Result<R, Error> {
        let (result, received) = oneshot::channel();
        self.commands.send(Command::With(Box::new(move |session, t| drop(result.send(f(session, t))))))?;
        received.await.map_err(|_| Error::SessionEnded)
    }

    /// As of the last cycle.
    pub fn stats(&self) -> SessionStats {
        *self.stats.lock().unwrap()
    }

    /// Subscribes to `track` (`namespace--track`) from its next group, once the peer accepts.
    pub async fn subscribe(&self, track: &str) -> Result<MoqTrack<Q>, Error> {
        self.subscribe_with(track, SubscribeOptions { filter: LocationFilter::NextGroupStart, ..Default::default() }, None).await
    }

    /// [`Self::subscribe`] through a jitter buffer: objects play by their LOC timestamp, at the sender's pace, an
    /// object older than its `max_delay` is skipped. The publisher gets that as the delivery timeout. Tracks of
    /// one buffer play in sync.
    pub async fn subscribe_buffered(&self, track: &str, jitter: &JitterBuffer) -> Result<MoqTrack<Q>, Error> {
        let options = SubscribeOptions { filter: LocationFilter::NextGroupStart, ..Default::default() };
        self.subscribe_with(track, options, Some(jitter)).await
    }

    /// [`Self::subscribe`] with a filter, priority or timeouts of the caller, and [`Self::subscribe_buffered`]'s
    /// jitter buffer: its `max_delay` is the delivery timeout unless `options` has one.
    pub async fn subscribe_with(&self, track: &str, options: SubscribeOptions, jitter: Option<&JitterBuffer>) -> Result<MoqTrack<Q>, Error> {
        self.subscribe_into(&Track::new(), track, options, jitter).await
    }

    /// [`Self::subscribe_with`] into a track of the caller: one with other limits, or one that several sessions
    /// fill, e.g. the same track over two paths.
    pub async fn subscribe_into(&self, into: &Track, track: &str, options: SubscribeOptions, jitter: Option<&JitterBuffer>) -> Result<MoqTrack<Q>, Error> {
        self.subscribe_filling(into, track, options, jitter, None).await
    }

    /// Subscribes to `track` and fetches what was published of it before: from `groups_before` groups before
    /// the current one on, 0 for the current group from its start. So a decoder starts at once, with the keyframe
    /// the current group began with. `next_object` returns what was fetched first.
    ///
    /// Without a jitter buffer: what is fetched is old, a jitter buffer would skip it as late. It is to bring a
    /// decoder up to date, not to be played at its time.
    pub async fn subscribe_joining(&self, track: &str, groups_before: u64) -> Result<MoqTrack<Q>, Error> {
        // contiguous with what the FETCH ends at (draft-ietf-moq-transport-19 §10.12.2)
        let options = SubscribeOptions { filter: LocationFilter::LargestObject, ..Default::default() };
        self.subscribe_filling(&Track::new(), track, options, None, Some(groups_before)).await
    }

    /// Fetches `range` of `track` (`namespace--track`) into `into`, next to what a subscription fills: e.g. what
    /// was published before it, or what it lost. Resolves once the peer accepted; the objects then arrive in the
    /// track, [`Track::fetched`] waits for the end of it. An object of unknown status at the publisher is left
    /// out or ends the FETCH early (draft-ietf-moq-transport-19 §10.12).
    pub async fn fetch_into(&self, into: &Track, track: &str, range: FetchRange) -> Result<(), Error> {
        let track: NamespaceTrackname = track.parse().map_err(|e| Error::Session(moq_core::Error::InvalidNamespaceTrackname(e)))?;
        let into = into.clone();
        self.commands.request(|responder| Command::Fetch { track, range, into, responder }).await
    }

    async fn subscribe_filling(&self, into: &Track, track: &str, mut options: SubscribeOptions, jitter: Option<&JitterBuffer>, joining: Option<u64>) -> Result<MoqTrack<Q>, Error> {
        if let Some(jitter) = jitter {
            options.object_delivery_timeout.get_or_insert(jitter.max_delay().as_millis() as u64);
        }
        let track: NamespaceTrackname = track.parse().map_err(|e| Error::Session(moq_core::Error::InvalidNamespaceTrackname(e)))?;
        let objects = into.objects().buffered(jitter.cloned());
        let (into, alive) = (into.clone(), Arc::downgrade(objects.alive()));
        let subscription = self.commands.request(|responder| Command::Subscribe { track, options, joining, into, alive, responder }).await?;
        Ok(MoqTrack { subscription, objects })
    }
}

fn session_ended(e: impl std::fmt::Debug) -> Error {
    log::debug!("session ended: {e:?}");
    Error::SessionEnded
}

/// A subscribed track, dropping `subscription` unsubscribes.
pub struct MoqTrack<Q: DropQueue = SharedDropQueue> {
    pub subscription: Subscription<Q>,
    pub objects: TrackObjects,
}

impl<Q: DropQueue> MoqTrack<Q> {
    /// The track it fills, e.g. to serve it on to the subscribers of other sessions: a relay.
    pub fn track(&self) -> &Track {
        self.objects.track()
    }

    /// See `TrackObjects::next_object`.
    pub async fn next_object(&mut self) -> Option<CompleteObject> {
        self.objects.next_object().await
    }

    /// See `TrackObjects::next_arrived`.
    pub async fn next_arrived(&mut self) -> Option<CompleteObject> {
        self.objects.next_arrived().await
    }
}

/// What the peer sends that no call on the session awaits.
pub enum Incoming<Q: DropQueue = SharedDropQueue> {
    Subscribe(SubscribeRequest<Q>),
    /// A FETCH of a range of a track by name. One joining a subscription is answered from the track that is
    /// served.
    Fetch(FetchRequest<Q>),
    /// Any other request or event of `moq_core`, to answer by [`MoqSession::with`]. A request dropped is rejected.
    Event(Event<Q>),
}

/// The peer's requests. Dropping it rejects them all, as a session that only subscribes wants.
pub struct Requests<Q: DropQueue = SharedDropQueue>(mpsc::UnboundedReceiver<Incoming<Q>>);

impl<Q: DropQueue> Requests<Q> {
    /// The next SUBSCRIBE of the peer, `None` once the session ended. Requests of other kinds are rejected.
    pub async fn next(&mut self) -> Option<SubscribeRequest<Q>> {
        loop {
            if let Incoming::Subscribe(request) = self.next_event().await? {
                return Some(request);
            }
        }
    }

    /// The SUBSCRIBEs of the peer as a stream, see [`Self::next`].
    pub fn subscribes(self) -> impl futures::Stream<Item = SubscribeRequest<Q>> {
        futures::stream::unfold(self, |mut requests| async move { requests.next().await.map(|request| (request, requests)) })
    }

    /// [`Self::next`], or what else arrived: for the parts of MoQ this API does not wrap.
    pub async fn next_event(&mut self) -> Option<Incoming<Q>> {
        futures::StreamExt::next(&mut self.0).await
    }
}

/// A SUBSCRIBE of the peer, dropping it rejects it.
pub struct SubscribeRequest<Q: DropQueue = SharedDropQueue> {
    /// taken when it is accepted
    request: Option<Request<Subscribe, Q>>,
    commands: Commands<Q>,
}

impl<Q: DropQueue> SubscribeRequest<Q> {
    fn message(&self) -> &moq_core::wire::control_message::SubscribeMessage {
        self.request.as_ref().expect("a request not accepted").message()
    }

    /// `namespace--track`
    pub fn track(&self) -> String {
        self.message().namespace_trackname.to_string()
    }

    /// How old an object may get before the subscriber skips it, e.g. the `max_delay` of its jitter buffer.
    pub fn object_delivery_timeout(&self) -> Option<Duration> {
        self.message().object_delivery_timeout.map(Duration::from_millis)
    }

    /// Accepts it with a track of its own: the objects to send go into the [`Publication`], which fails once the
    /// subscription is over.
    pub async fn accept(self) -> Result<Publication, Error> {
        let track = Track::new();
        self.accept_track(&track).await?;
        Ok(Publication::exclusive(track))
    }

    /// Accepts it and serves it `track`, what its filter passes: until the track ends, the subscriber leaves or
    /// its range is delivered. The track may be served to any number of subscribers, and be one a session fills
    /// (`MoqTrack::track`): a relay. A FETCH joining the subscription is answered from the track too.
    pub async fn accept_track(mut self, track: &Track) -> Result<(), Error> {
        let request = self.request.take().expect("a request not accepted");
        let track = track.clone();
        self.commands.request(|responder| Command::Accept { request, track, responder }).await
    }

    /// Same as dropping it.
    pub fn reject(self) {}
}

impl<Q: DropQueue> Drop for SubscribeRequest<Q> {
    fn drop(&mut self) {
        if let Some(request) = self.request.take() {
            let _ = self.commands.send(Command::Dropped(request.request_id()));
        }
    }
}

/// A FETCH of the peer for a range of a track, dropping it rejects it as not supported.
pub struct FetchRequest<Q: DropQueue = SharedDropQueue> {
    request: Option<Request<Fetch, Q>>,
    commands: Commands<Q>,
}

impl<Q: DropQueue> Drop for FetchRequest<Q> {
    fn drop(&mut self) {
        if let Some(request) = self.request.take() {
            let _ = self.commands.send(Command::RejectFetch(request));
        }
    }
}

impl<Q: DropQueue> FetchRequest<Q> {
    /// `namespace--track`
    pub fn track(&self) -> String {
        match self.request.as_ref().map(|request| &request.message().kind) {
            Some(FetchKind::Standalone { namespace_trackname, .. }) => namespace_trackname.to_string(),
            _ => unreachable!("a joining FETCH is answered by the session"),
        }
    }

    /// The Locations it asks for. A relay lacking them fetches them upstream first, see `MoqSession::fetch_into`.
    pub fn range(&self) -> FetchRange {
        match self.request.as_ref().map(|request| &request.message().kind) {
            Some(FetchKind::Standalone { range, .. }) => *range,
            _ => unreachable!("a joining FETCH is answered by the session"),
        }
    }

    /// Answers it with what `track` holds of its range, rejects it if that is nothing.
    pub async fn accept_track(mut self, track: &Track) -> Result<(), Error> {
        let request = self.request.take().expect("taken only here and on drop");
        let track = track.clone();
        self.commands.request(|responder| Command::AcceptFetch { request, track, responder }).await
    }
}

/// A SUBSCRIBE awaiting its response.
struct PendingSubscribe<Q: DropQueue> {
    subscription: Subscription<Q>,
    joining: Option<u64>,
    into: Track,
    alive: Weak<()>,
    responder: Responder<Subscription<Q>>,
}

/// A subscription of ours into a track.
struct Filling {
    intake: Intake,
    track: Track,
    /// its readers
    alive: Weak<()>,
}

impl Filling {
    /// This subscription fills the track no more: what it was receiving is given up, and the track ends with
    /// `status` if no other subscription fills it.
    fn stop(mut self, status: Option<PublishDoneStatus>, waker: &Waker) {
        self.intake.abandon();
        let mut state = self.track.state();
        for location in self.intake.take_abandoned() {
            abandon(&mut state.cache, location);
        }
        state.filling -= 1;
        if state.filling == 0 {
            state.ended = state.ended.or(status);
        }
        drop(state);
        self.track.unlisten(waker);
        self.track.notify();
    }
}

impl<Q: DropQueue> FillingFetch<Q> {
    /// The FETCH is over: what it was reading is given up, who reads the track in order waits no more.
    fn stop(mut self, waker: &Waker) {
        let mut state = self.track.state();
        if let Some(location) = self.intake.take_reading() {
            abandon(&mut state.cache, location);
        }
        state.fetching -= 1;
        drop(state);
        self.track.unlisten(waker);
        self.track.notify();
    }
}

/// A subscription of the peer a track is served to.
struct Served<Q: DropQueue> {
    serving: Serving,
    track: Track,
    publication: moq_core::Publication<Q>,
    /// its Forward State (draft-ietf-moq-transport-19 §10.2.17)
    forward: bool,
    /// The Largest Location reported when it started, a Joining FETCH ends there
    /// (draft-ietf-moq-transport-18 §10.12.2.1).
    joining: Option<Location>,
}

/// A FETCH of the peer served from a track.
struct ServedFetch<Q: DropQueue> {
    response: FetchResponse<Q>,
    serving: FetchServing,
    track: Track,
}

/// A FETCH of ours into a track.
struct FillingFetch<Q: DropQueue> {
    fetch: Fetching<Q>,
    intake: FetchIntake,
    track: Track,
    /// FETCH_OK arrived: its stream can be read
    accepted: bool,
    /// who awaits its acceptance, a FETCH of the caller
    responder: Option<Responder<()>>,
    /// Given up if nothing came of it by then, see `FETCH_IDLE_TIMEOUT`.
    idle_deadline: Timestamp,
}

/// How long a FETCH of ours may bring nothing before it is given up. Before draft 17 nothing tells that the
/// publisher reset its stream before the stream's header arrived, who reads the track in order would wait for it
/// forever.
// TODO RESET_STREAM_AT keeping the fetch header reliable, see `moq_core::Transport`
const FETCH_IDLE_TIMEOUT: Duration = Duration::from_secs(5);

/// Owns the session: runs the commands of the handles, fills and serves the tracks.
struct Driver<T: AsyncTransport> {
    session: AsyncMoqSession<T>,
    commands: mpsc::UnboundedReceiver<Command<T::DropQueue>>,
    /// for the requests handed out
    handle: Commands<T::DropQueue>,
    requests: mpsc::UnboundedSender<Incoming<T::DropQueue>>,
    pending_subscribes: HashMap<RequestId, PendingSubscribe<T::DropQueue>>,
    filling: HashMap<TrackAlias, Filling>,
    serving: HashMap<TrackAlias, Served<T::DropQueue>>,
    fetching: HashMap<RequestId, FillingFetch<T::DropQueue>>,
    serving_fetches: Vec<ServedFetch<T::DropQueue>>,
    /// SUBSCRIBEs handed out and not answered yet: a FETCH joining one waits
    handed_out: HashSet<RequestId>,
    waiting_fetches: Vec<Request<Fetch, T::DropQueue>>,
    /// wakes the session, for the tracks to call on a change
    waker: Waker,
    stats: Arc<Mutex<SessionStats>>,
}

impl<T: AsyncTransport> Driver<T> {
    fn start(session: AsyncMoqSession<T>) -> (MoqSession<T::DropQueue>, Requests<T::DropQueue>, impl Future<Output = ()>) {
        let (queue, commands) = mpsc::unbounded();
        let (requests, incoming) = mpsc::unbounded();
        let handle = Commands { queue, wake: session.notifier() };
        // the first cycle hands out what arrived with the setup
        handle.wake.notify();
        let moq_session = MoqSession { commands: handle.clone(), stats: Arc::default() };
        let driver = Self {
            waker: session.notifier().waker(),
            session,
            commands,
            handle,
            requests,
            pending_subscribes: HashMap::new(),
            filling: HashMap::new(),
            serving: HashMap::new(),
            fetching: HashMap::new(),
            serving_fetches: Vec::new(),
            handed_out: HashSet::new(),
            waiting_fetches: Vec::new(),
            stats: moq_session.stats.clone(),
        };
        (moq_session, Requests(incoming), driver.run())
    }

    /// Until the session ends. Dropping the driver then fails what the handles still wait for.
    async fn run(mut self) {
        while let Ok(()) = self.cycle().await.map_err(session_ended) {}
        for (_, filling) in self.filling.drain() {
            filling.stop(Some(PublishDoneStatus::TrackEnded), &self.waker);
        }
        for (_, served) in self.serving.drain() {
            Self::release(&served.track, &self.waker);
        }
        for (_, fetching) in self.fetching.drain() {
            fetching.stop(&self.waker);
        }
        for fetch in self.serving_fetches.drain(..) {
            fetch.track.unlisten(&self.waker);
        }
    }

    async fn cycle(&mut self) -> Result<(), T::FlushError> {
        let fetch_deadline = self.fetching.values().map(|fetching| fetching.idle_deadline).min();
        self.session.wait_for_wake_or(fetch_deadline).await;
        self.session.begin_handle();
        // a server's session is handed out before the client's SETUP: the commands wait for it, its limits and version
        if self.session.session().initialized() {
            self.run_commands();
        }
        self.handle_events();
        self.answer_joining_fetches();
        self.fill_tracks();
        self.serve_tracks();
        self.session.end_handle().await?;
        self.session.transport_mut().retire_finished_streams();
        Ok(())
    }

    fn run_commands(&mut self) {
        // dropping the subscription unsubscribes in `begin_handle()`
        self.pending_subscribes.retain(|_, pending| !pending.responder.is_canceled());
        while let Ok(command) = self.commands.try_recv() {
            let (session, t) = self.session.parts_mut();
            match command {
                Command::Subscribe { track, options, joining, into, alive, responder } => match session.subscribe(&track, options, t) {
                    Ok(subscription) => {
                        self.pending_subscribes.insert(subscription.request_id(), PendingSubscribe { subscription, joining, into, alive, responder });
                    }
                    Err(e) => drop(responder.send(Err(Error::Session(e)))),
                },
                Command::Dropped(request_id) => drop(self.handed_out.remove(&request_id)),
                Command::RejectFetch(request) => drop(session.reject_request(request, RequestErrorCode::NotSupported, t)),
                Command::Fetch { track, range, into, responder } => {
                    let kind = FetchKind::Standalone { namespace_trackname: track, range };
                    match session.fetch(kind, FetchOptions::default(), t) {
                        Ok(fetch) => {
                            into.listen(&self.waker);
                            into.state().fetching += 1;
                            let filling = FillingFetch { fetch, intake: FetchIntake::new(range.end), track: into, accepted: false, responder: Some(responder), idle_deadline: Timestamp::now() + FETCH_IDLE_TIMEOUT };
                            self.fetching.insert(filling.fetch.request_id(), filling);
                        }
                        Err(e) => drop(responder.send(Err(Error::Session(e)))),
                    }
                }
                Command::AcceptFetch { request, track, responder } => {
                    let FetchKind::Standalone { range, .. } = request.message().kind else { unreachable!("answered by the session") };
                    let _ = responder.send(Self::serve_fetch(session, t, request, track, range, &mut self.serving_fetches, &self.waker));
                }
                Command::Accept { request, track, responder } => {
                    self.handed_out.remove(&request.request_id());
                    let subscribe = request.message();
                    let (filter, forward) = (subscribe.filter, subscribe.forward);
                    let requested_group_order = subscribe.group_order;
                    // the filter resolves against what is reported (draft-ietf-moq-transport-16 §5.1.2)
                    let (largest_location, track_properties, group_order) = {
                        let state = track.state();
                        (state.largest(), state.properties.clone(), state.group_order(requested_group_order))
                    };
                    let accepted = session.accept_request(request, SubscribeOk { largest_location, track_properties }, t).map(|publication| {
                        let serving = Serving::filtered(FilterRange::resolve(filter, largest_location)).in_group_order(group_order);
                        track.state().served += 1;
                        track.listen(&self.waker);
                        let joining = largest_location.filter(|_| forward);
                        self.serving.insert(publication.track_alias(), Served { serving, track, publication, forward, joining });
                    });
                    let _ = responder.send(accepted.map_err(Error::Session));
                }
                Command::With(f) => f(session, t),
            }
        }
    }

    /// Resolves subscribes, follows what the subscribers of served tracks ask and hands out the peer's
    /// SUBSCRIBEs. Other requests are dropped, which rejects them.
    fn handle_events(&mut self) {
        while let Some(event) = self.session.next_event() {
            match event {
                Event::SubscribeOk { request_id, track_alias, message } => {
                    if let Some(PendingSubscribe { subscription, joining, into, alive, responder }) = self.pending_subscribes.remove(&request_id) {
                        into.listen(&self.waker);
                        {
                            let mut state = into.state();
                            state.filling += 1;
                            state.properties = message.track_properties().clone();
                            state.told_largest = state.told_largest.max(message.largest_location());
                        }
                        // what was published before the subscription's start, if anything was
                        if let (Some(groups_before), Some(largest)) = (joining, message.largest_location()) {
                            let (session, t) = self.session.parts_mut();
                            let kind = FetchKind::RelativeJoining { joining_request_id: request_id, groups_before };
                            if let Ok(fetch) = session.fetch(kind, FetchOptions::default(), t) {
                                into.listen(&self.waker);
                                into.state().fetching += 1;
                                self.fetching.insert(fetch.request_id(), FillingFetch { fetch, intake: FetchIntake::new(largest.next()), track: into.clone(), accepted: false, responder: None, idle_deadline: Timestamp::now() + FETCH_IDLE_TIMEOUT });
                            }
                        }
                        self.filling.insert(track_alias, Filling { intake: Intake::new(), track: into, alive });
                        let _ = responder.send(Ok(subscription));
                    }
                }
                Event::FetchOk { request_id, .. } if self.fetching.contains_key(&request_id) => {
                    let fetching = self.fetching.get_mut(&request_id).expect("a fetch of ours");
                    fetching.accepted = true;
                    if let Some(responder) = fetching.responder.take() {
                        let _ = responder.send(Ok(()));
                    }
                }
                Event::RequestFailed { request_id, failure } if self.fetching.contains_key(&request_id) => {
                    // a subscription it joins goes on without what was before
                    if let Some(mut fetching) = self.fetching.remove(&request_id) {
                        if let Some(responder) = fetching.responder.take() {
                            let _ = responder.send(Err(Error::Rejected(Box::new(failure))));
                        }
                        fetching.stop(&self.waker);
                    }
                }
                Event::RequestFailed { request_id, failure } => {
                    if let Some(PendingSubscribe { subscription, responder, .. }) = self.pending_subscribes.remove(&request_id) {
                        let (session, t) = self.session.parts_mut();
                        session.unsubscribe(subscription, t);
                        let _ = responder.send(Err(Error::Rejected(Box::new(failure))));
                    }
                }
                // `Requests` dropped: what is sent drops too
                Event::Request(IncomingRequest::Subscribe(request)) => {
                    self.handed_out.insert(request.request_id());
                    let request = SubscribeRequest { request: Some(request), commands: self.handle.clone() };
                    let _ = self.requests.unbounded_send(Incoming::Subscribe(request));
                }
                Event::Request(IncomingRequest::Fetch(request)) => match request.message().kind {
                    FetchKind::Standalone { .. } => drop(self.requests.unbounded_send(Incoming::Fetch(FetchRequest { request: Some(request), commands: self.handle.clone() }))),
                    FetchKind::RelativeJoining { .. } | FetchKind::AbsoluteJoining { .. } => self.waiting_fetches.push(request),
                },
                event => {
                    match &event {
                        Event::Unsubscribed { track_alias, .. } => {
                            if let Some(served) = self.serving.remove(track_alias) {
                                Self::release(&served.track, &self.waker);
                            }
                        }
                        Event::SubscriptionUpdated { request_id, forward, filter } => {
                            if let Some(served) = self.serving.values_mut().find(|served| served.publication.request_id() == *request_id) {
                                served.update(*forward, *filter);
                            }
                        }
                        _ => {}
                    }
                    let _ = self.requests.unbounded_send(Incoming::Event(event));
                }
            }
        }
    }

    /// Answers the FETCHes joining a subscription from the track it is served: once the SUBSCRIBE is accepted,
    /// which a Joining FETCH waits for (draft-ietf-moq-transport-19 §10.12.2).
    fn answer_joining_fetches(&mut self) {
        let (session, t) = self.session.parts_mut();
        for request in std::mem::take(&mut self.waiting_fetches) {
            let (joined, start_group) = match request.message().kind {
                FetchKind::RelativeJoining { joining_request_id, groups_before } => (joining_request_id, Err(groups_before)),
                FetchKind::AbsoluteJoining { joining_request_id, start_group } => (joining_request_id, Ok(start_group)),
                FetchKind::Standalone { .. } => unreachable!("handed out"),
            };
            let Some(served) = self.serving.values().find(|served| served.publication.request_id() == joined) else {
                if self.handed_out.contains(&joined) {
                    self.waiting_fetches.push(request);
                } else {
                    let _ = session.reject_request(request, RequestErrorCode::InvalidJoiningRequestId, t);
                }
                continue;
            };
            // only a forwarding subscription with published objects is joined, up to its Joining Location
            let Some(joining) = served.joining else {
                let _ = session.reject_request(request, RequestErrorCode::InvalidRange, t);
                continue;
            };
            let start_group = start_group.unwrap_or_else(|groups_before| joining.group.saturating_sub(groups_before));
            let range = FetchRange { start: Location { group: start_group, object: 0 }, end: joining.next() };
            let _ = Self::serve_fetch(session, t, request, served.track.clone(), range, &mut self.serving_fetches, &self.waker);
        }
    }

    /// Accepts the FETCH `request` with what `track` holds of `range`, rejects it if that is nothing.
    fn serve_fetch(
        session: &mut MoqTransportSession<T::DropQueue>,
        t: &mut T,
        request: Request<Fetch, T::DropQueue>,
        track: Track,
        range: FetchRange,
        serving_fetches: &mut Vec<ServedFetch<T::DropQueue>>,
        waker: &Waker,
    ) -> Result<(), Error> {
        let version = session.version().ok_or(Error::SessionEnded)?;
        let answer = {
            let state = track.state();
            let group_order = request.message().answered_group_order(state.group_order(None), version);
            FetchServing::new(&state.cache, range, group_order, version, state.expired_before())
        };
        let (serving, ok) = match answer {
            Ok(answer) => answer,
            Err(refusal) => return session.reject_request(request, refusal.code(version), t).map_err(Error::Session),
        };
        let response = session.accept_request(request, ok, t).map_err(Error::Session)?;
        track.listen(waker);
        serving_fetches.push(ServedFetch { response, serving, track });
        Ok(())
    }

    /// The track is served to one subscription less.
    fn release(track: &Track, waker: &Waker) {
        let mut state = track.state();
        state.served -= 1;
        // it may be filled by this session still
        drop(state);
        track.unlisten(waker);
        track.notify();
    }

    /// Reads what arrived for each subscribed track into it, and stops receiving what its readers skipped.
    fn fill_tracks(&mut self) {
        let (session, t) = self.session.parts_mut();
        let readable = session.readable();
        let now = Timestamp::now();
        let mut stopped = Vec::new();
        for (&alias, Filling { intake, track, alive }) in &mut self.filling {
            // dropped by every reader
            if alive.strong_count() == 0 {
                stopped.push((alias, None));
                continue;
            }
            let mut state = track.state();
            let state = &mut *state;
            // what the readers skipped is no longer received, unless the track is served on: others may want it
            if state.served > 0 {
                state.cancel.clear();
            }
            for &location in &state.cancel {
                intake.cancel(session, t, alias, location);
            }
            let mut read = moq_session::Read::default();
            // also once PUBLISH_DONE stopped waiting for streams that never arrived
            if readable.contains(&alias) || session.recv_track_fully_done(alias) {
                read = intake.read(session, t, alias, &mut state.cache, now, &mut |received| {
                    if let Received::Refused(_) = received {
                        state.refused += 1;
                    }
                });
            }
            let abandoned = intake.take_abandoned();
            for &location in &abandoned {
                abandon(&mut state.cache, location);
            }
            // canceled once every session that filled them gave them up
            state.cancel.retain(|&location| state.cache.find(location).is_some_and(|object| object.state() == ObjectState::Progressing));
            if read.progress || !abandoned.is_empty() {
                track.notify();
            }
            if read.ended.is_some() {
                stopped.push((alias, read.ended));
            }
        }
        for (alias, status) in stopped {
            if let Some(filling) = self.filling.remove(&alias) {
                filling.stop(status, &self.waker);
            }
        }
        // our FETCHes, once accepted
        let mut fetched = Vec::new();
        for (&request_id, FillingFetch { fetch, intake, track, accepted, idle_deadline, .. }) in &mut self.fetching {
            let read = if *accepted { intake.read(session, t, fetch, &mut track.state().cache, now) } else { Default::default() };
            if read.progress {
                track.notify();
                *idle_deadline = now + FETCH_IDLE_TIMEOUT;
            }
            if read.malformed {
                log::warn!("fetch {request_id:?}: an object differs from the cached one, the track is malformed");
            }
            if read.ended {
                fetched.push(request_id);
            } else if now > *idle_deadline {
                log::debug!("fetch {request_id:?} brought nothing for {FETCH_IDLE_TIMEOUT:?}, given up");
                fetched.push(request_id);
            }
        }
        for request_id in fetched {
            if let Some(mut fetching) = self.fetching.remove(&request_id) {
                // still waiting for FETCH_OK
                if let Some(responder) = fetching.responder.take() {
                    let _ = responder.send(Err(Error::Unanswered));
                }
                fetching.stop(&self.waker);
            }
        }
        *self.stats.lock().unwrap() = session.stats();
    }

    /// Sends each served track to its subscriber as far as flow control allows, and ends the subscriptions that
    /// are delivered.
    fn serve_tracks(&mut self) {
        let (session, t) = self.session.parts_mut();
        let mut done = Vec::new();
        for (&alias, Served { serving, track, forward, .. }) in &mut self.serving {
            let state = track.state();
            if *forward {
                while serving.forward(&state.cache, session, t, alias) {}
            } else {
                serving.pause(&state.cache, session, t, alias);
            }
            // without a delivery timeout, its own or the publisher's, it is to get every object
            // (draft-ietf-moq-transport-19 §8)
            let lossless = session.subscription_object_delivery_timeout(alias).is_none();
            if lossless && serving.missed() > 0 {
                done.push((alias, PublishDoneStatus::TooFarBehind));
            } else if serving.range_delivered(&state.cache) {
                done.push((alias, PublishDoneStatus::SubscriptionEnded));
            } else if let Some(status) = state.ended.filter(|_| serving.idle(&state.cache)) {
                done.push((alias, status));
            }
        }
        for (alias, status) in done {
            let Some(served) = self.serving.remove(&alias) else { continue };
            log::debug!("track {alias}: the subscription ends as {status:?}, {} objects lost to it", served.serving.missed());
            session.publish_done(served.publication, status, t);
            Self::release(&served.track, &self.waker);
        }
        // the FETCHes served, each as far as its stream takes
        for ServedFetch { response, mut serving, track } in std::mem::take(&mut self.serving_fetches) {
            let progress = {
                let state = track.state();
                serving.send(&state.cache, state.expired_before(), session, t, &response)
            };
            match progress {
                FetchProgress::Blocked => self.serving_fetches.push(ServedFetch { response, serving, track }),
                FetchProgress::Finished => {
                    let _ = session.finish_fetch(response, t);
                    track.unlisten(&self.waker);
                }
                // dropping the response resets its stream
                FetchProgress::Failed => track.unlisten(&self.waker),
                FetchProgress::UnknownStatus => {
                    session.reset_fetch_as_unknown(response, t);
                    track.unlisten(&self.waker);
                }
            }
        }
    }
}

impl<Q: DropQueue> Served<Q> {
    /// A new Forward State and filter from the subscriber.
    fn update(&mut self, forward: Option<bool>, filter: Option<LocationFilter>) {
        let state = self.track.state();
        // as SUBSCRIBE_OK, against the largest the track knows: a relay's may be told by its upstream only
        if let Some(filter) = filter {
            self.serving.refilter(FilterRange::resolve(filter, state.largest()), &state.cache);
        }
        if let Some(forward) = forward {
            if self.forward && !forward {
                self.serving.cancel_unfinished();
            }
            self.forward = forward;
        }
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Session(e) => write!(f, "session: {e:?}"),
            Self::Rejected(failure) => write!(f, "rejected by the peer: {failure:?}"),
            Self::Unanswered => write!(f, "not answered by the peer in time"),
            Self::SessionEnded => write!(f, "session ended"),
            Self::Object(e) => write!(f, "object not taken: {e:?}"),
        }
    }
}

impl std::error::Error for Error {}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};
    use std::collections::HashSet;
    use std::rc::Rc;

    use futures::executor::LocalPool;
    use futures::task::LocalSpawnExt;
    use moq_core::test_utils::{mock_transports, MockTransport};
    use moq_core::wire::{KeyValuePair, Location, ResetCode, SessionCloseCode, VarintKey, Version, MOQ_VERSION_DRAFT_16, MOQ_VERSION_DRAFT_19};
    use moq_core::StreamError;

    use super::*;

    /// One side of an in-memory connection: what it wrote is delivered when its cycle ends, which wakes the peer.
    struct Pipe {
        t: MockTransport,
        wrote: bool,
        wake: Notify,
        peer_wake: Notify,
        network: Rc<Network>,
    }

    /// What the tests change of the connection of both sides.
    #[derive(Default)]
    struct Network {
        /// fails the next flush, as a closed connection
        closed: Cell<bool>,
        /// the next uni stream opened takes nothing, as without flow control credit
        block_next_stream: Cell<bool>,
        blocked: RefCell<HashSet<u64>>,
        /// the next uni stream opened takes headers, no payload: an object that never completes
        stall_next_stream: Cell<bool>,
        stalled: RefCell<HashSet<u64>>,
    }

    impl Pipe {
        fn write<R>(&mut self, f: impl FnOnce(&mut MockTransport) -> R) -> R {
            self.wrote = true;
            f(&mut self.t)
        }

        fn blocked(&self, stream_id: u64) -> bool {
            self.network.blocked.borrow().contains(&stream_id)
        }
    }

    impl Transport for Pipe {
        fn recv_stream(&mut self, stream_id: u64, buf: &mut [u8]) -> Result<usize, StreamError> {
            self.t.recv_stream(stream_id, buf)
        }

        fn send_stream(&mut self, stream_id: u64, data: &[u8], fin: bool) -> Result<usize, StreamError> {
            if self.blocked(stream_id) || self.network.stalled.borrow().contains(&stream_id) {
                return Err(StreamError::Done);
            }
            self.write(|t| t.send_stream(stream_id, data, fin))
        }

        fn send_stream_if_capacity(&mut self, stream_id: u64, data: &[u8], fin: bool) -> Result<usize, StreamError> {
            if self.blocked(stream_id) {
                return Err(StreamError::Done);
            }
            self.write(|t| t.send_stream_if_capacity(stream_id, data, fin))
        }

        fn open_uni_stream(&mut self) -> Result<u64, StreamError> {
            let stream_id = self.write(|t| t.open_uni_stream())?;
            if self.network.block_next_stream.take() {
                self.network.blocked.borrow_mut().insert(stream_id);
            }
            if self.network.stall_next_stream.take() {
                self.network.stalled.borrow_mut().insert(stream_id);
            }
            Ok(stream_id)
        }

        fn open_bidi_stream(&mut self) -> Result<u64, StreamError> {
            self.write(|t| t.open_bidi_stream())
        }

        fn set_stream_priority(&mut self, stream_id: u64, urgency: u8, order: u8, incremental: bool) {
            self.t.set_stream_priority(stream_id, urgency, order, incremental)
        }

        fn send_datagram(&mut self, datagram: &[u8]) -> Result<(), StreamError> {
            self.write(|t| t.send_datagram(datagram))
        }

        fn recv_datagram(&mut self) -> Option<Vec<u8>> {
            self.t.recv_datagram()
        }

        fn reset_stream(&mut self, stream_id: u64, code: ResetCode) {
            self.write(|t| t.reset_stream(stream_id, code))
        }

        fn stop_sending(&mut self, stream_id: u64, code: ResetCode) -> bool {
            self.write(|t| t.stop_sending(stream_id, code))
        }

        fn stream_stopped(&mut self, stream_id: u64) -> bool {
            self.t.stream_stopped(stream_id)
        }

        fn stream_finished(&mut self, stream_id: u64) -> bool {
            self.t.stream_finished(stream_id)
        }

        fn close_session(&mut self, code: SessionCloseCode, reason: &str) {
            self.write(|t| t.close_session(code, reason))
        }
    }

    impl AsyncTransport for Pipe {
        type FlushError = &'static str;
        type DropQueue = SharedDropQueue;

        fn notifier(&self) -> Notify {
            self.wake.clone()
        }

        fn readable_stream_ids(&mut self) -> Vec<u64> {
            self.t.readable_streams()
        }

        async fn flush_sends(&mut self) -> Result<(), &'static str> {
            if self.network.closed.get() {
                return Err("closed");
            }
            if std::mem::take(&mut self.wrote) {
                self.t.deliver();
                self.peer_wake.notify();
            }
            Ok(())
        }
    }

    type Session = MoqSession;
    /// A session and the requests of its peer.
    type Side = (Session, Requests);

    /// The client's and the server's side of a connection, and the connection.
    fn pipes() -> (Pipe, Pipe, Rc<Network>) {
        let (client_t, server_t) = mock_transports();
        let (client_wake, server_wake) = (Notify::new(), Notify::new());
        let network = Rc::new(Network::default());
        let pipe = |t, wake: &Notify, peer_wake: &Notify| Pipe { t, wrote: false, wake: wake.clone(), peer_wake: peer_wake.clone(), network: network.clone() };
        (pipe(client_t, &client_wake, &server_wake), pipe(server_t, &server_wake, &client_wake), network)
    }

    /// The server's session on `pool`, its driver spawned.
    fn accepted_server(pool: &mut LocalPool, pipe: Pipe, version: Version) -> Side {
        let (server, requests, driver) = MoqSession::accept(pipe, Config::pinned(version)).unwrap();
        pool.spawner().spawn_local(driver).unwrap();
        (server, requests)
    }

    /// The client's session on `pool` once set up, its driver spawned.
    fn connected_client(pool: &mut LocalPool, pipe: Pipe, version: Version) -> Side {
        let (client, requests, driver) = pool.run_until(MoqSession::connect(pipe, Config::pinned(version))).unwrap();
        pool.spawner().spawn_local(driver).unwrap();
        (client, requests)
    }

    /// A connected client and server on `pool`, and their connection.
    fn connected(pool: &mut LocalPool) -> (Side, Side, Rc<Network>) {
        let (client_pipe, server_pipe, network) = pipes();
        let server = accepted_server(pool, server_pipe, MOQ_VERSION_DRAFT_19);
        (connected_client(pool, client_pipe, MOQ_VERSION_DRAFT_19), server, network)
    }

    /// A server's session is handed out before the client's SETUP: a request waits for it. Up to draft 16 the
    /// server's control stream is the client's.
    #[rstest::rstest]
    fn a_server_requests_before_the_setup(#[values(MOQ_VERSION_DRAFT_16, MOQ_VERSION_DRAFT_19)] version: Version) {
        let mut pool = LocalPool::new();
        let (client_pipe, server_pipe, _) = pipes();
        let (server, _) = accepted_server(&mut pool, server_pipe, version);
        let subscribed = pool.spawner().spawn_local_with_handle(async move { server.subscribe("namespace--track").await.map(drop) }).unwrap();
        pool.run_until_stalled();
        let (_client, mut requests) = connected_client(&mut pool, client_pipe, version);
        let published = pool.spawner().spawn_local_with_handle(async move { requests.next().await.unwrap().accept().await.map(drop) }).unwrap();
        pool.run_until(subscribed).unwrap();
        pool.run_until(published).unwrap();
    }

    /// The client subscribed to a track the server publishes.
    fn subscribed(pool: &mut LocalPool, client: &Session, requests: &mut Requests) -> (MoqTrack, Publication) {
        pool.run_until(async {
            let (track, publication) = futures::future::join(client.subscribe_with("namespace--track", SubscribeOptions::default(), None), async {
                let request = requests.next().await.unwrap();
                assert_eq!(request.track(), "namespace--track");
                request.accept().await
            })
            .await;
            (track.unwrap(), publication.unwrap())
        })
    }

    #[test]
    fn objects_arrive_in_order_across_groups() {
        let mut pool = LocalPool::new();
        let ((client, _), (_server, mut requests), _) = connected(&mut pool);
        let (mut track, mut publication) = subscribed(&mut pool, &client, &mut requests);
        pool.run_until(async {
            publication.send_object(b"a").unwrap();
            publication.send_object(b"b").unwrap();
            publication.end_group();
            publication.send_object(b"c").unwrap();
            for (group, object, payload) in [(0, 0, b"a"), (0, 1, b"b"), (1, 0, b"c")] {
                let received = track.next_object().await.unwrap();
                assert_eq!((received.location.group, received.location.object, &received.payload[..]), (group, object, &payload[..]));
            }
        });
        assert_eq!(client.stats().received_tracks, 1);
    }

    #[test]
    fn object_options_are_sent() {
        let mut pool = LocalPool::new();
        let ((client, _), (_server, mut requests), _) = connected(&mut pool);
        let (mut track, mut publication) = subscribed(&mut pool, &client, &mut requests);
        let properties = KeyValuePairs::new().with(KeyValuePair::Varint(VarintKey::new(0x10), 7));
        pool.run_until(async {
            let options = ObjectOptions { publisher_priority: Some(3), properties: Some(properties.clone()), ..Default::default() };
            publication.send_object_with(b"a", options).unwrap();
            assert_eq!(track.next_object().await.unwrap().properties, properties);
            // in a datagram
            publication.send_object_with(b"b", ObjectOptions { datagram: true, ..Default::default() }).unwrap();
            let object = track.next_object().await.unwrap();
            assert!(object.datagram && object.payload == b"b");
        });
    }

    #[test]
    fn a_dropped_request_is_rejected() {
        let mut pool = LocalPool::new();
        let ((client, _), (_server, mut requests), _) = connected(&mut pool);
        pool.run_until(async {
            let (subscribed, ()) = futures::future::join(client.subscribe("namespace--track"), async { drop(requests.next().await.unwrap()) }).await;
            assert!(matches!(subscribed, Err(Error::Rejected(_))));
        });
    }

    #[test]
    fn dropped_requests_reject_every_request() {
        let mut pool = LocalPool::new();
        let ((client, _), (_server, requests), _) = connected(&mut pool);
        drop(requests);
        assert!(matches!(pool.run_until(client.subscribe("namespace--track")), Err(Error::Rejected(_))));
    }

    #[test]
    fn with_reaches_the_session_and_other_events_arrive() {
        let mut pool = LocalPool::new();
        let ((client, _), (_server, mut requests), _) = connected(&mut pool);
        pool.run_until(async {
            let namespace: moq_core::wire::Namespace = "namespace".parse().unwrap();
            let announcement = client.with(move |session, mut t| session.publish_namespace(namespace, &mut t)).await.unwrap();
            assert!(announcement.is_ok());
            let event = requests.next_event().await.unwrap();
            assert!(matches!(event, Incoming::Event(Event::Request(IncomingRequest::PublishNamespace(_)))));
        });
    }

    #[test]
    fn a_closed_connection_ends_the_session() {
        let mut pool = LocalPool::new();
        let ((client, _), (_server, mut requests), network) = connected(&mut pool);
        let (mut track, mut publication) = subscribed(&mut pool, &client, &mut requests);
        network.closed.set(true);
        pool.run_until(async {
            // taken by the track, the flush of the transport fails
            publication.send_object(b"a").unwrap();
            assert!(requests.next().await.is_none());
            assert!(matches!(publication.send_object(b"b"), Err(Error::SessionEnded)));
            assert!(matches!(client.subscribe("namespace--other").await, Err(Error::SessionEnded)));
            assert!(track.next_object().await.is_none());
        });
    }

    /// An object with the LOC timestamp `sent_ms`.
    fn timed(sent_ms: u64) -> ObjectOptions {
        let timestamp = KeyValuePair::Varint(moq_loc::TIMESTAMP_ID, sent_ms * 1000);
        ObjectOptions { properties: Some(KeyValuePairs::new().with(timestamp)), ..Default::default() }
    }

    #[test]
    fn a_jitter_buffer_delays_objects_skips_old_ones_and_tells_the_publisher() {
        let jitter = JitterBuffer::new(Duration::from_millis(60), Duration::from_millis(250));
        let mut pool = LocalPool::new();
        let ((client, _), (_server, mut requests), _) = connected(&mut pool);
        pool.run_until(async {
            let (track, publication) = futures::future::join(client.subscribe_buffered("namespace--track", &jitter), async {
                let request = requests.next().await.unwrap();
                assert_eq!(request.object_delivery_timeout(), Some(jitter.max_delay()));
                request.accept().await
            })
            .await;
            let (mut track, mut publication) = (track.unwrap(), publication.unwrap());

            // sent 1 s before the others: older than `max_delay` once those set the sender's clock
            let started = Instant::now();
            publication.send_object_with(b"a", timed(1000)).unwrap();
            assert_eq!(track.next_object().await.unwrap().payload, b"a");
            assert!(started.elapsed() >= Duration::from_millis(60), "played after {:?}", started.elapsed());

            publication.send_object_with(b"old", timed(0)).unwrap();
            publication.send_object_with(b"b", timed(1020)).unwrap();
            assert_eq!(track.next_object().await.unwrap().payload, b"b");
            assert_eq!(track.objects.late(), 1);
        });
    }

    #[test]
    fn objects_that_arrive_together_do_not_raise_the_delay() {
        let jitter = JitterBuffer::new(Duration::from_millis(30), Duration::from_secs(1));
        let mut pool = LocalPool::new();
        let ((client, _), (_server, mut requests), _) = connected(&mut pool);
        pool.run_until(async {
            let (track, publication) = futures::future::join(client.subscribe_buffered("namespace--track", &jitter), async { requests.next().await.unwrap().accept().await }).await;
            let (mut track, mut publication) = (track.unwrap(), publication.unwrap());
            // e.g. the layers of an image: each waits for the one before to play, yet none arrived late
            for _ in 0..4 {
                publication.send_object_with(b"layer", timed(1000)).unwrap();
            }
            for _ in 0..4 {
                track.next_object().await.unwrap();
            }
            assert_eq!(jitter.delay(), Duration::from_millis(30));
        });
    }

    #[test]
    fn an_object_older_than_the_delivery_timeout_is_dropped() {
        let mut pool = LocalPool::new();
        let ((client, _), (_server, mut requests), _) = connected(&mut pool);
        pool.run_until(async {
            let options = SubscribeOptions { object_delivery_timeout: Some(10), ..Default::default() };
            let (track, publication) = futures::future::join(client.subscribe_with("namespace--track", options, None), async { requests.next().await.unwrap().accept().await }).await;
            let (mut track, mut publication) = (track.unwrap(), publication.unwrap());

            // the driver doesn't run until it is older than the delivery timeout
            publication.send_object(b"stale").unwrap();
            std::thread::sleep(Duration::from_millis(20));
            publication.send_object(b"fresh").unwrap();
            assert_eq!(track.next_object().await.unwrap().payload, b"fresh");
        });
    }

    #[test]
    fn a_subgroup_waiting_for_flow_control_holds_back_no_other() {
        let mut pool = LocalPool::new();
        let ((client, _), (_server, mut requests), network) = connected(&mut pool);
        pool.run_until(async {
            let (track, publication) = futures::future::join(client.subscribe_with("namespace--track", SubscribeOptions::default(), None), async { requests.next().await.unwrap().accept().await }).await;
            let (mut track, mut publication) = (track.unwrap(), publication.unwrap());
            let on = |subgroup| ObjectOptions { subgroup, ..Default::default() };
            // the stream of subgroup 0 has no credit: its object waits, the one of subgroup 1 passes
            network.block_next_stream.set(true);
            publication.send_object_with(b"waits", on(0)).unwrap();
            publication.send_object_with(b"passes", on(1)).unwrap();
            assert_eq!(track.next_arrived().await.unwrap().payload, b"passes");
            // with credit it follows
            network.blocked.borrow_mut().clear();
            publication.send_object_with(b"next", on(1)).unwrap();
            let mut rest = [track.next_arrived().await.unwrap().payload, track.next_arrived().await.unwrap().payload];
            rest.sort();
            assert_eq!(rest, [b"next".to_vec(), b"waits".to_vec()]);
        });
    }

    /// A relay: a track one session fills is served on by another, to two subscribers.
    #[test]
    fn a_subscribed_track_is_served_on_with_location_subgroup_and_priority() {
        let mut pool = LocalPool::new();
        let ((relay_up, _), (_publisher, mut publisher_requests), _) = connected(&mut pool);
        let ((first, _), (_relay_down, mut first_requests), _) = connected(&mut pool);
        let ((second, _), (_relay_down_too, mut second_requests), _) = connected(&mut pool);
        let (upstream, mut publication) = subscribed(&mut pool, &relay_up, &mut publisher_requests);
        pool.run_until(async {
            let layer = |subgroup, priority| ObjectOptions { subgroup, publisher_priority: Some(priority), ..Default::default() };
            publication.send_object_with(b"a", layer(0, 1)).unwrap();
            let serve = async |requests: &mut Requests| requests.next().await.unwrap().accept_track(upstream.track()).await.unwrap();
            // from the start, whatever the relay has by then
            let options = || SubscribeOptions { filter: LocationFilter::AbsoluteStart { start: Location { group: 0, object: 0 } }, ..Default::default() };
            let subscribing = futures::future::join(first.subscribe_with("namespace--track", options(), None), second.subscribe_with("namespace--track", options(), None));
            let serving = futures::future::join(serve(&mut first_requests), serve(&mut second_requests));
            let ((first_track, second_track), _) = futures::future::join(subscribing, serving).await;
            publication.send_object_with(b"b", layer(1, 9)).unwrap();
            publication.end_group();
            publication.send_object_with(b"c", layer(0, 1)).unwrap();

            let at = |group, object| Location { group, object };
            let mut tracks = [first_track.unwrap(), second_track.unwrap()];
            for track in &mut tracks {
                let mut arrived = Vec::new();
                while arrived.len() < 3 {
                    let object = track.next_arrived().await.unwrap();
                    arrived.push((object.location, object.subgroup, object.publisher_priority, object.payload));
                }
                arrived.sort();
                assert_eq!(arrived, [(at(0, 0), 0, 1, b"a".to_vec()), (at(0, 1), 1, 9, b"b".to_vec()), (at(1, 0), 0, 1, b"c".to_vec())]);
            }
            // the end of the track is passed on
            drop(publication);
            for track in &mut tracks {
                assert!(track.next_arrived().await.is_none());
            }
            // no subscriber is left: the relay may drop its upstream subscription
            drop(tracks);
            upstream.track().unserved().await;
        });
    }

    /// A new subscriber gets the current group from its start by a FETCH joining its subscription, then what is
    /// published: in order.
    #[test]
    fn a_joining_subscriber_gets_the_current_group_from_its_start() {
        let mut pool = LocalPool::new();
        let ((client, _), (_server, mut requests), _) = connected(&mut pool);
        let track = Track::new();
        let mut publication = track.publish();
        publication.send_object(b"old").unwrap();
        publication.end_group();
        publication.send_object(b"a").unwrap();
        publication.send_object(b"b").unwrap();
        pool.run_until(async {
            let (subscribed, accepted) = futures::future::join(client.subscribe_joining("namespace--track", 0), async { requests.next().await.unwrap().accept_track(&track).await }).await;
            accepted.unwrap();
            let mut subscribed = subscribed.unwrap();
            publication.send_object(b"c").unwrap();
            for (object, payload) in [(0, b"a"), (1, b"b"), (2, b"c")] {
                let received = subscribed.next_object().await.unwrap();
                assert_eq!((received.location, &received.payload[..]), (Location { group: 1, object }, &payload[..]));
            }
        });
    }

    /// A FETCH that brings nothing holds back who reads the track in order: it is given up.
    #[test]
    fn a_fetch_that_brings_nothing_is_given_up() {
        let mut pool = LocalPool::new();
        let ((client, _), (_server, mut requests), _) = connected(&mut pool);
        let track = Track::new();
        // an object that never completes: the FETCH is accepted, nothing of it is sent
        let stuck = moq_object_cache::NewObject::new(Location { group: 0, object: 0 }, 4, Timestamp::now());
        track.state().cache.begin(stuck).unwrap();
        pool.run_until(async {
            let range = FetchRange { start: Location { group: 0, object: 0 }, end: Location { group: 1, object: 0 } };
            let fetched = Track::new();
            let (accepted, _) = futures::future::join(client.fetch_into(&fetched, "namespace--track", range), async {
                let Some(Incoming::Fetch(request)) = requests.next_event().await else { panic!("a FETCH") };
                request.accept_track(&track).await.unwrap();
            })
            .await;
            accepted.unwrap();
            let started = Instant::now();
            fetched.fetched().await;
            assert!(started.elapsed() >= FETCH_IDLE_TIMEOUT - Duration::from_millis(500));
        });
    }

    #[test]
    fn a_fetch_the_peer_leaves_unanswered_fails() {
        let mut pool = LocalPool::new();
        let ((client, _), (_server, mut requests), _) = connected(&mut pool);
        pool.run_until(async {
            let range = FetchRange { start: Location { group: 0, object: 0 }, end: Location { group: 1, object: 0 } };
            let fetched = Track::new();
            let (answer, _held) = futures::future::join(client.fetch_into(&fetched, "namespace--track", range), requests.next_event()).await;
            assert!(matches!(answer, Err(Error::Unanswered)), "{answer:?}");
        });
    }

    /// A FETCH by name goes to the application, which answers it with a track.
    #[test]
    fn a_fetch_of_a_range_is_answered_from_a_track() {
        let mut pool = LocalPool::new();
        let ((client, _), (_server, mut requests), _) = connected(&mut pool);
        let track = Track::new();
        let mut publication = track.publish();
        for payload in [b"a", b"b", b"c"] {
            publication.send_object(payload).unwrap();
            publication.end_group();
        }
        pool.run_until(async {
            let range = FetchRange { start: Location { group: 1, object: 0 }, end: Location { group: 2, object: 0 } };
            let fetched = Track::new();
            let (accepted, _) = futures::future::join(client.fetch_into(&fetched, "namespace--track", range), async {
                let Some(Incoming::Fetch(request)) = requests.next_event().await else { panic!("a FETCH") };
                assert_eq!(request.track(), "namespace--track");
                request.accept_track(&track).await.unwrap();
            })
            .await;
            accepted.unwrap();
            fetched.fetched().await;
            let mut objects = fetched.objects();
            let payloads = [objects.next_object().await.unwrap().payload, objects.next_object().await.unwrap().payload];
            assert_eq!(payloads, [b"b".to_vec(), b"c".to_vec()]);
            // nobody answers it: a clear reason
            let unanswered = futures::future::join(client.fetch_into(&fetched, "namespace--other", range), async { drop(requests.next_event().await) }).await.0;
            assert!(matches!(unanswered, Err(Error::Rejected(_))), "{unanswered:?}");
        });
    }

    /// A relay answers a FETCH its cache can't from upstream: `fetch_into` a track, then `accept_track` it.
    #[test]
    fn a_relay_fetches_upstream_what_it_lacks() {
        let mut pool = LocalPool::new();
        let ((relay_up, _), (_publisher, mut publisher_requests), _) = connected(&mut pool);
        let ((subscriber, _), (_relay_down, mut relay_requests), _) = connected(&mut pool);
        let origin = Track::new();
        let mut publication = origin.publish();
        for payload in [b"a", b"b", b"c"] {
            publication.send_object(payload).unwrap();
            publication.end_group();
        }
        pool.run_until(async {
            let relayed = Track::new();
            let relay = async {
                let Some(Incoming::Fetch(request)) = relay_requests.next_event().await else { panic!("a FETCH") };
                let upstream = async {
                    let Some(Incoming::Fetch(request)) = publisher_requests.next_event().await else { panic!("a FETCH upstream") };
                    request.accept_track(&origin).await.unwrap();
                };
                futures::future::join(relay_up.fetch_into(&relayed, &request.track(), request.range()), upstream).await.0.unwrap();
                relayed.fetched().await;
                request.accept_track(&relayed).await.unwrap();
            };
            let range = FetchRange { start: Location { group: 1, object: 0 }, end: Location { group: 2, object: 0 } };
            let fetched = Track::new();
            futures::future::join(subscriber.fetch_into(&fetched, "namespace--track", range), relay).await.0.unwrap();
            fetched.fetched().await;
            let mut objects = fetched.objects();
            let payloads = [objects.next_object().await.unwrap().payload, objects.next_object().await.unwrap().payload];
            assert_eq!(payloads, [b"b".to_vec(), b"c".to_vec()]);
        });
    }

    /// A subscriber to `track` from its start, with a delivery timeout or without.
    fn subscribed_to(pool: &mut LocalPool, client: &Session, requests: &mut Requests, track: &Track, object_delivery_timeout: Option<u64>) -> MoqTrack {
        pool.run_until(async {
            let options = SubscribeOptions { filter: LocationFilter::AbsoluteStart { start: Location { group: 0, object: 0 } }, object_delivery_timeout, ..Default::default() };
            let (subscribed, accepted) = futures::future::join(client.subscribe_with("namespace--track", options, None), async { requests.next().await.unwrap().accept_track(track).await }).await;
            accepted.unwrap();
            subscribed.unwrap()
        })
    }

    /// A slow subscriber loses an object to eviction: without a delivery timeout it is to get every object and is
    /// told that it did not, with one it goes on.
    #[test]
    fn a_subscriber_too_slow_for_the_track_is_ended_unless_it_has_a_delivery_timeout() {
        for (object_delivery_timeout, ended) in [(None, true), (Some(10_000), false)] {
            let mut pool = LocalPool::new();
            let ((client, _), (_server, mut requests), network) = connected(&mut pool);
            let track = Track::with_limits(2, 64, 64);
            let mut publication = track.publish();
            let mut subscribed = subscribed_to(&mut pool, &client, &mut requests, &track, object_delivery_timeout);
            pool.run_until(async {
                // the first object's stream stalls mid-object, the next ones evict it
                network.stall_next_stream.set(true);
                for payload in [&[0; 64][..], b"b", b"c", b"d"] {
                    publication.send_object(payload).unwrap();
                    publication.end_group();
                    client.with(|_, _| ()).await.unwrap();
                }
                if ended {
                    while subscribed.next_arrived().await.is_some() {}
                    assert_eq!(subscribed.track().ended(), Some(PublishDoneStatus::TooFarBehind));
                } else {
                    assert_eq!(subscribed.track().ended(), None);
                    publication.send_object(b"e").unwrap();
                    while subscribed.next_arrived().await.unwrap().payload != b"e" {}
                }
            });
        }
    }

    /// A relay passes on the Track Properties it received, also ones it does not know
    /// (draft-ietf-moq-transport-19 §2.5).
    #[test]
    fn track_properties_are_passed_on_as_they_are() {
        let mut pool = LocalPool::new();
        let ((relay_up, _), (_publisher, mut publisher_requests), _) = connected(&mut pool);
        let ((subscriber, _), (_relay_down, mut relay_requests), _) = connected(&mut pool);
        let track = Track::new();
        track.set_max_cache_duration(Duration::from_secs(5));
        track.set_property(KeyValuePair::Varint(VarintKey::new(0x1F3C), 7));
        track.set_property(KeyValuePair::Varint(VarintKey::new(0x1F3C), 8));
        let upstream = subscribed_to(&mut pool, &relay_up, &mut publisher_requests, &track, None);
        let downstream = subscribed_to(&mut pool, &subscriber, &mut relay_requests, upstream.track(), None);
        assert_eq!(track.properties().len(), 2, "a property set again replaces its value");
        assert_eq!(downstream.track().properties(), track.properties());
    }

    /// A relay that holds nothing of a track yet tells its subscribers what its publisher told it: they fetch
    /// what was published before.
    #[test]
    fn the_largest_location_is_passed_on_by_a_relay_that_cached_nothing() {
        let mut pool = LocalPool::new();
        let ((relay_up, _), (_publisher, mut publisher_requests), _) = connected(&mut pool);
        let ((subscriber, _), (_relay_down, mut relay_requests), _) = connected(&mut pool);
        let track = Track::new();
        track.publish().send_object(b"before").unwrap();
        // from the next object on
        let upstream = pool.run_until(async {
            let accept = async { publisher_requests.next().await.unwrap().accept_track(&track).await.unwrap() };
            futures::future::join(relay_up.subscribe_with("namespace--track", SubscribeOptions::default(), None), accept).await.0.unwrap()
        });
        let downstream = subscribed_to(&mut pool, &subscriber, &mut relay_requests, upstream.track(), None);
        assert!(upstream.track().state().cache.latest().is_none());
        assert_eq!(downstream.track().state().told_largest, Some(Location { group: 0, object: 0 }));
    }

    /// A relative filter of a REQUEST_UPDATE resolves against the largest the track knows, as SUBSCRIBE_OK does: a
    /// relay that cached nothing knows its upstream's.
    #[test]
    fn an_update_to_a_relative_filter_resolves_against_the_told_largest() {
        let mut pool = LocalPool::new();
        let ((relay_up, _), (_publisher, mut publisher_requests), _) = connected(&mut pool);
        let ((subscriber, _), (_relay_down, mut relay_requests), _) = connected(&mut pool);
        let track = Track::new();
        let mut publication = track.publish();
        publication.send_object(b"before").unwrap();
        let upstream = pool.run_until(async {
            let accept = async { publisher_requests.next().await.unwrap().accept_track(&track).await.unwrap() };
            futures::future::join(relay_up.subscribe_with("namespace--track", SubscribeOptions::default(), None), accept).await.0.unwrap()
        });
        let MoqTrack { subscription, mut objects } = subscribed_to(&mut pool, &subscriber, &mut relay_requests, upstream.track(), None);
        pool.run_until(async {
            // kept: dropping it unsubscribes
            let _subscription = subscriber.with(move |session, mut t| {
                session.request_update_forward(&subscription, true, Some(LocationFilter::NextGroupStart), &mut t).unwrap();
                subscription
            }).await.unwrap();
            // the update reaches the relay before the next objects
            futures_timer::Delay::new(Duration::from_millis(50)).await;
            publication.send_object(b"same group").unwrap();
            publication.end_group();
            publication.send_object(b"next group").unwrap();
            assert_eq!(objects.next_object().await.unwrap().location, Location { group: 1, object: 0 });
        });
    }

    #[test]
    fn an_object_is_not_served_longer_than_the_max_cache_duration() {
        let mut pool = LocalPool::new();
        let ((client, _), (_server, mut requests), _) = connected(&mut pool);
        let track = Track::new();
        track.set_max_cache_duration(Duration::from_millis(10));
        let mut publication = track.publish();
        publication.send_object(b"stale").unwrap();
        std::thread::sleep(Duration::from_millis(20));
        let mut subscribed = subscribed_to(&mut pool, &client, &mut requests, &track, None);
        pool.run_until(async {
            publication.send_object(b"fresh").unwrap();
            assert_eq!(subscribed.next_object().await.unwrap().payload, b"fresh");
            // the subscriber knows, a relay passes it on
            assert_eq!(subscribed.track().max_cache_duration(), Some(Duration::from_millis(10)));
        });
    }

    /// The same track over two paths: an object is canceled when both gave it up, the track ends with its last
    /// source.
    #[test]
    fn a_track_filled_by_two_sessions_survives_the_loss_of_one() {
        let mut pool = LocalPool::new();
        let ((one, _), (_publisher_one, mut requests_one), network_one) = connected(&mut pool);
        let ((two, _), (_publisher_two, mut requests_two), network_two) = connected(&mut pool);
        pool.run_until(async {
            let track = Track::new();
            let into = async |session: &Session, requests: &mut Requests| {
                let (subscribed, publication) = futures::future::join(session.subscribe_into(&track, "namespace--track", SubscribeOptions::default(), None), async { requests.next().await.unwrap().accept().await }).await;
                (subscribed.unwrap(), publication.unwrap())
            };
            let (mut subscribed_one, mut publication_one) = into(&one, &mut requests_one).await;
            let (_subscribed_two, mut publication_two) = into(&two, &mut requests_two).await;
            // the object arrives on both paths, on neither all of it
            network_one.stall_next_stream.set(true);
            network_two.stall_next_stream.set(true);
            publication_one.send_object(&[7; 64]).unwrap();
            publication_two.send_object(&[7; 64]).unwrap();
            // a few cycles of both sessions: both headers are in
            for _ in 0..8 {
                one.with(|_, _| ()).await.unwrap();
                two.with(|_, _| ()).await.unwrap();
            }
            // the first path is lost: the object stays, the second path completes it
            network_one.closed.set(true);
            while one.with(|_, _| ()).await.is_ok() {}
            assert_eq!(subscribed_one.objects.stats().progressing, 1);
            network_two.stalled.borrow_mut().clear();
            publication_two.send_object(b"next").unwrap();
            assert_eq!(subscribed_one.next_object().await.unwrap().payload, [7; 64]);
            assert_eq!(subscribed_one.next_object().await.unwrap().payload, b"next");
            // the track ends with its last source
            drop(publication_two);
            assert!(subscribed_one.next_object().await.is_none());
        });
    }

    /// By time, an object still arriving when a later one is due is skipped, and no longer received.
    #[test]
    fn a_jitter_buffer_stops_receiving_what_it_skipped() {
        let jitter = JitterBuffer::new(Duration::from_millis(20), Duration::from_secs(1));
        let mut pool = LocalPool::new();
        let ((client, _), (_server, mut requests), network) = connected(&mut pool);
        pool.run_until(async {
            let (track, publication) = futures::future::join(client.subscribe_buffered("namespace--track", &jitter), async { requests.next().await.unwrap().accept().await }).await;
            let (mut track, mut publication) = (track.unwrap(), publication.unwrap());
            let on = |subgroup, sent_ms| ObjectOptions { subgroup, ..timed(sent_ms) };
            // the stream of subgroup 0 gets its header through, then stalls
            publication.send_object_with(b"a", on(1, 1000)).unwrap();
            assert_eq!(track.next_object().await.unwrap().payload, b"a");
            network.stall_next_stream.set(true);
            publication.send_object_with(&[0; 64], on(0, 1020)).unwrap();
            publication.send_object_with(b"c", on(1, 1040)).unwrap();
            assert_eq!(track.next_object().await.unwrap().payload, b"c");
            // the session stops receiving it in its next cycle
            client.with(|_, _| ()).await.unwrap();
            let stats = track.objects.stats();
            assert_eq!((stats.skipped, stats.progressing), (1, 0), "skipped and canceled");
        });
    }

    #[test]
    fn subgroups_of_a_group_arrive_as_one_sequence() {
        let mut pool = LocalPool::new();
        let ((client, _), (_server, mut requests), _) = connected(&mut pool);
        let (mut track, mut publication) = subscribed(&mut pool, &client, &mut requests);
        pool.run_until(async {
            // two layers, each a stream of its own: base, enhancement, base
            for (payload, subgroup) in [(b"a", 0), (b"b", 1), (b"c", 0)] {
                let options = ObjectOptions { subgroup, publisher_priority: Some(128 + subgroup as u8), ..Default::default() };
                publication.send_object_with(payload, options).unwrap();
            }
            publication.end_group();
            publication.send_object(b"d").unwrap();
            for (group, object, payload) in [(0, 0, b"a"), (0, 1, b"b"), (0, 2, b"c"), (1, 0, b"d")] {
                let received = track.next_object().await.unwrap();
                assert_eq!((received.location.group, received.location.object, &received.payload[..]), (group, object, &payload[..]));
            }
        });
    }
}
