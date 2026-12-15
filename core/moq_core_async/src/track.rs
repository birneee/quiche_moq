//! [`Track`]: the cache of a track, shared by the sessions that fill and serve it and by local producers and
//! consumers.

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use futures::future::select;
use futures_timer::Delay;
use moq_core::Timestamp;
use moq_core::wire::property::{DEFAULT_PUBLISHER_GROUP_ORDER, MAX_CACHE_DURATION};
use moq_core::wire::{GroupOrder, KeyValuePair, KeyValuePairs, Location, PublishDoneStatus};
use moq_object_cache::{BeginError, CachedObjectRef, ObjectCache, ObjectState};
use moq_playback::{Arrival, JitterBuffer};
use moq_session::{Cursor, Produced, Producer};
use web_time::Instant;

use crate::driver::{Error, ObjectOptions};

/// A track: its objects in a cache, whoever they come from and go to.
/// - filled by a [`Publication`] of this process, or by a session subscribed to it (`MoqSession::subscribe`)
/// - served to the subscribers of any number of sessions (`SubscribeRequest::accept_track`), each object stored
///   once
/// - read here by [`TrackObjects`]
///
/// A relay is a track that a session fills and others serve. A clone is the same track.
#[derive(Clone)]
pub struct Track(Arc<Shared>);

struct Shared {
    state: Mutex<TrackState>,
    wakers: Mutex<Wakers>,
}

pub(crate) struct TrackState {
    pub cache: ObjectCache,
    /// No more objects come, with the PUBLISH_DONE status for the subscribers.
    pub ended: Option<PublishDoneStatus>,
    /// Objects the cache could not take.
    pub refused: u64,
    /// Objects a consumer here skipped while they arrived: who fills the track stops receiving them.
    pub cancel: Vec<Location>,
    /// Subscriptions it is served to now.
    pub served: usize,
    /// Subscriptions filling it now, e.g. of the same track on several paths.
    pub filling: usize,
    /// The Track Properties, sent to subscribers and applied to what they are sent, e.g. MAX_CACHE_DURATION. Of a
    /// subscribed track the ones its publisher sent last, passed on as they are
    /// (draft-ietf-moq-transport-19 §2.5).
    pub properties: KeyValuePairs,
    /// The Largest Location the publishers of a subscribed track told: published, though the cache may hold
    /// nothing of it.
    pub told_largest: Option<Location>,
    /// FETCHes filling it now with objects before what its subscription brings: who reads it in order waits for
    /// them.
    pub fetching: usize,
}

impl TrackState {
    /// The Largest Location published as far as known, for SUBSCRIBE_OK.
    pub fn largest(&self) -> Option<Location> {
        self.cache.latest().map(|object| object.location()).max(self.told_largest)
    }

    /// Objects received before it are past the MAX_CACHE_DURATION: not to be served any more
    /// (draft-ietf-moq-transport-19 §12.3).
    pub fn expired_before(&self) -> Option<Timestamp> {
        self.max_cache_duration().map(|duration| Timestamp::now() - duration)
    }

    fn max_cache_duration(&self) -> Option<Duration> {
        self.properties.get_varint(MAX_CACHE_DURATION).map(Duration::from_millis)
    }

    /// The Group Order of a subscription that asked for `requested`: else the publisher's, Ascending by default
    /// (draft-ietf-moq-transport-19 §7.1, §12.5).
    pub fn group_order(&self, requested: Option<GroupOrder>) -> GroupOrder {
        let publishers = || GroupOrder::try_from(self.properties.get_varint(DEFAULT_PUBLISHER_GROUP_ORDER)?).ok();
        requested.or_else(publishers).unwrap_or(GroupOrder::Ascending)
    }
}

#[derive(Default)]
struct Wakers {
    /// Bumped by every change.
    version: u64,
    /// The sessions that fill or serve the track, woken by every change, each with how often it listens.
    listeners: Vec<(Waker, usize)>,
    /// Consumers waiting for the next change.
    waiting: Vec<Waker>,
}

impl Default for Track {
    fn default() -> Self {
        Self::new()
    }
}

impl Track {
    /// A track of 96 objects of up to 4 MiB each and 6 MiB together, e.g. 1.6 s of 60 fps video. Its memory is
    /// allocated as objects arrive, see [`Self::reserve`].
    pub fn new() -> Self {
        Self::with_limits(96, 4 << 20, 64 << 10)
    }

    /// A track of at most `max_objects` objects of at most `max_object_size` bytes each and
    /// `max_objects * average_object_size` bytes together: a new object evicts the oldest ones.
    pub fn with_limits(max_objects: usize, max_object_size: usize, average_object_size: usize) -> Self {
        let state = TrackState { cache: ObjectCache::new(max_objects, max_object_size, average_object_size), ended: None, refused: 0, cancel: Vec::new(), served: 0, filling: 0, properties: KeyValuePairs::new(), told_largest: None, fetching: 0 };
        Self(Arc::new(Shared { state: Mutex::new(state), wakers: Mutex::default() }))
    }

    /// Keeps memory for `bytes` of payload allocated from now on, see `moq_object_cache::ObjectCache::reserve`:
    /// all of it for a track that allocates nothing while it runs.
    pub fn reserve(&self, bytes: usize) -> Result<(), Error> {
        self.state().cache.reserve(bytes).map_err(Error::Object)
    }

    /// Objects are served for at most this long after they were produced, MAX_CACHE_DURATION
    /// (draft-ietf-moq-transport-19 §12.3): subscribers are told, relays pass it on. A subscribed track has what
    /// its publisher set.
    pub fn set_max_cache_duration(&self, duration: Duration) {
        self.set_property(KeyValuePair::Varint(MAX_CACHE_DURATION, duration.as_millis() as u64));
    }

    pub fn max_cache_duration(&self) -> Option<Duration> {
        self.state().max_cache_duration()
    }

    /// Sets a Track Property of a track produced here, replacing its value: sent to subscribers, e.g.
    /// `moq_core::wire::property::OBJECT_DELIVERY_TIMEOUT` in milliseconds, which bounds how late an object is
    /// still sent, or `DEFAULT_PUBLISHER_GROUP_ORDER` (draft-ietf-moq-transport-19 §12).
    pub fn set_property(&self, property: KeyValuePair) {
        let mut state = self.state();
        state.properties.retain(|existing| existing.ty() != property.ty());
        state.properties.insert(property);
    }

    /// The Track Properties, of a subscribed track the ones its publisher sent.
    pub fn properties(&self) -> KeyValuePairs {
        self.state().properties.clone()
    }

    /// Produces the track's objects here.
    pub fn publish(&self) -> Publication {
        Publication { track: self.clone(), producer: Producer::new(), exclusive: false }
    }

    /// Reads the track's objects here, from the oldest one cached on.
    pub fn objects(&self) -> TrackObjects {
        TrackObjects { track: self.clone(), cursor: Cursor::new(), jitter: None, head: None, late: 0, canceled: 0, alive: Arc::new(()) }
    }

    pub(crate) fn state(&self) -> MutexGuard<'_, TrackState> {
        self.0.state.lock().unwrap()
    }

    /// Tells the sessions and consumers of the track that it changed.
    pub(crate) fn notify(&self) {
        let mut wakers = self.0.wakers.lock().unwrap();
        wakers.version += 1;
        wakers.listeners.iter().for_each(|(listener, _)| listener.wake_by_ref());
        wakers.waiting.drain(..).for_each(Waker::wake);
    }

    /// Wakes `listener` on every change from now on, e.g. a session that serves the track.
    pub(crate) fn listen(&self, listener: &Waker) {
        let mut wakers = self.0.wakers.lock().unwrap();
        match wakers.listeners.iter_mut().find(|(known, _)| known.will_wake(listener)) {
            Some((_, uses)) => *uses += 1,
            None => wakers.listeners.push((listener.clone(), 1)),
        }
    }

    /// Undoes one `listen`.
    pub(crate) fn unlisten(&self, listener: &Waker) {
        self.0.wakers.lock().unwrap().listeners.retain_mut(|(known, uses)| {
            *uses -= usize::from(known.will_wake(listener));
            *uses > 0
        });
    }

    fn version(&self) -> u64 {
        self.0.wakers.lock().unwrap().version
    }

    /// Resolves once the track changed since `version`.
    fn changed(&self, version: u64) -> Changed<'_> {
        Changed { track: self, version }
    }

    /// The track ended: no more objects come.
    pub(crate) fn end(&self, status: PublishDoneStatus) {
        self.state().ended.get_or_insert(status);
        self.notify();
    }

    /// How the track ended, e.g. by its publisher's PUBLISH_DONE; `None` while more objects may come.
    pub fn ended(&self) -> Option<PublishDoneStatus> {
        self.state().ended
    }

    /// Waits until the track is served to a subscription.
    pub async fn served(&self) {
        self.until(|state| state.served > 0).await
    }

    /// Waits until the track is served to no subscription, e.g. to stop filling it then.
    pub async fn unserved(&self) {
        self.until(|state| state.served == 0).await
    }

    /// Waits until no FETCH fills the track, see `MoqSession::fetch_into`.
    pub async fn fetched(&self) {
        self.until(|state| state.fetching == 0).await
    }

    async fn until(&self, reached: fn(&TrackState) -> bool) {
        loop {
            let version = self.version();
            if reached(&self.state()) {
                return;
            }
            self.changed(version).await;
        }
    }
}

struct Changed<'a> {
    track: &'a Track,
    version: u64,
}

impl Future for Changed<'_> {
    type Output = ();

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        let mut wakers = self.track.0.wakers.lock().unwrap();
        if wakers.version != self.version {
            return Poll::Ready(());
        }
        wakers.waiting.push(cx.waker().clone());
        Poll::Pending
    }
}

/// Produces the objects of a [`Track`]: numbers them in groups, each stored once for all its subscribers. Nothing
/// here waits for a subscriber: each is sent the objects at its own pace, one that is too slow misses objects, by
/// its delivery timeout or as the track evicts them (draft-ietf-moq-transport-19 §8).
///
/// Dropping it ends the track, as `finish`.
pub struct Publication {
    track: Track,
    producer: Producer,
    /// Made for one subscription, see `SubscribeRequest::accept`: fails once that is over.
    exclusive: bool,
}

impl Publication {
    pub(crate) fn exclusive(track: Track) -> Self {
        Self { track, producer: Producer::new(), exclusive: true }
    }

    /// The track it produces, e.g. to serve it to further subscribers.
    pub fn track(&self) -> &Track {
        &self.track
    }

    /// The next object of the current group. One the cache can't take is left out with [`Error::Object`]: its
    /// location isn't used again, the next object tells the gap, see `moq_session::Producer::push`.
    pub fn send_object(&mut self, payload: &[u8]) -> Result<(), Error> {
        self.send_object_with(payload, ObjectOptions::default())
    }

    /// [`Self::send_object`] in a subgroup, with a priority or properties.
    pub fn send_object_with(&mut self, payload: &[u8], options: ObjectOptions) -> Result<(), Error> {
        let ObjectOptions { subgroup, publisher_priority, properties, received, datagram } = options;
        let now = Timestamp::now();
        let mut produced = Produced { subgroup_id: subgroup, properties: properties.unwrap_or_default(), datagram, ..Produced::at(received.map_or(now, Timestamp::from)) };
        produced.publisher_priority = publisher_priority.unwrap_or(produced.publisher_priority);
        {
            let mut state = self.track.state();
            if self.exclusive && state.served == 0 {
                return Err(Error::SessionEnded);
            }
            self.producer.push(&mut state.cache, payload, produced).map_err(Error::Object)?;
        }
        self.track.notify();
        Ok(())
    }

    /// Ends the current group: the next object starts a new one, where a new subscriber joins.
    pub fn end_group(&mut self) {
        self.producer.end_group(&mut self.track.state().cache);
        self.track.notify();
    }

    /// Ends the current group and goes on with `group`, the groups before it left out: e.g. tracks whose groups
    /// begin together under the same IDs, see `Producer::start_group`.
    pub fn start_group(&mut self, group: u64) {
        self.producer.start_group(&mut self.track.state().cache, group);
        self.track.notify();
    }

    /// Ends the track after the objects sent so far.
    pub fn finish(self) {}
}

impl Drop for Publication {
    fn drop(&mut self) {
        self.end_group();
        self.track.end(PublishDoneStatus::TrackEnded);
    }
}

/// A complete object of a track.
#[derive(Debug, Clone)]
pub struct CompleteObject {
    pub location: Location,
    pub subgroup: u64,
    pub publisher_priority: u8,
    pub properties: KeyValuePairs,
    pub payload: Vec<u8>,
    /// it came in a datagram, not on a stream
    pub datagram: bool,
    /// when its last byte arrived
    pub arrived: Instant,
}

impl CompleteObject {
    fn of(object: CachedObjectRef) -> Self {
        Self {
            location: object.location(),
            subgroup: object.subgroup_id(),
            datagram: object.datagram(),
            publisher_priority: object.publisher_priority(),
            properties: object.properties().clone(),
            payload: object.readable_from(0).to_vec(),
            arrived: arrived(&object),
        }
    }
}

fn arrived(object: &CachedObjectRef) -> Instant {
    object.completed_at().map_or_else(Instant::now, Timestamp::instant)
}

/// What a [`TrackObjects`] took and what its track holds now.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct TrackStats {
    /// Objects and payload bytes taken.
    pub objects: u64,
    pub bytes: u64,
    /// Objects the track could not take, their streams canceled.
    pub discarded: u64,
    /// Objects passed over: reset mid-payload, or not complete when a later one was due.
    pub skipped: u64,
    /// Of them skipped while they arrived: their reception was canceled, with the rest of their subgroup.
    pub canceled: u64,
    pub cached: usize,
    /// Cached objects whose payload is still arriving.
    pub progressing: usize,
    /// Complete objects after the playout position, the buffer ahead of the consumer.
    pub ready: usize,
    /// The last object taken in order and the newest one cached.
    pub played: Option<Location>,
    pub newest: Option<Location>,
}

/// Reads the objects of a [`Track`] here, e.g. to play them. A clone reads on its own from where this one is.
#[derive(Clone)]
pub struct TrackObjects {
    track: Track,
    cursor: Cursor,
    jitter: Option<JitterBuffer>,
    /// the next object to play, as it arrived: it stays in the track until it plays, so that an earlier object
    /// still arriving plays before it
    head: Option<(Location, Arrival)>,
    late: u64,
    canceled: u64,
    /// while it or a clone lives, the session that fills the track for it goes on
    alive: Arc<()>,
}

impl TrackObjects {
    pub(crate) fn buffered(mut self, jitter: Option<JitterBuffer>) -> Self {
        self.jitter = jitter;
        self
    }

    pub(crate) fn alive(&self) -> &Arc<()> {
        &self.alive
    }

    /// The track read, e.g. to serve it on: `SubscribeRequest::accept_track`.
    pub fn track(&self) -> &Track {
        &self.track
    }

    /// The next object `take` takes from the track, waiting while there is none; `None` once the track ended and
    /// nothing is left. In order it waits for a joining FETCH: what that brings comes before.
    async fn next_taken(&mut self, take: for<'a> fn(&mut Cursor, &'a ObjectCache) -> Option<CachedObjectRef<'a>>, in_order: bool) -> Option<CompleteObject> {
        loop {
            let version = self.track.version();
            {
                let state = self.track.state();
                let held = in_order && state.fetching > 0;
                if !held && let Some(object) = take(&mut self.cursor, &state.cache) {
                    return Some(CompleteObject::of(object));
                }
                if state.ended.is_some() {
                    return None;
                }
            }
            self.track.changed(version).await;
        }
    }

    /// Waits for the next object in order of location: for one still arriving, not for one never seen, so it
    /// never goes back and never stalls on a lost object. `None` once the track ended and nothing is left.
    ///
    /// With a jitter buffer it goes by time instead: the next complete object plays when it is due, a late one
    /// is skipped. An earlier object still arriving has until then; after, it is skipped and no longer received,
    /// unless the track is served on. Dropped while it waits, the next call continues: no object is lost.
    pub async fn next_object(&mut self) -> Option<CompleteObject> {
        let Some(jitter) = self.jitter.clone() else { return self.next_taken(Cursor::take_ready, true).await };
        loop {
            let version = self.track.version();
            let next = {
                let state = self.track.state();
                let fetched = (state.fetching == 0).then_some(());
                let next = fetched.and_then(|()| self.cursor.peek_complete(&state.cache)).map(|object| {
                    let location = object.location();
                    // noted once; an earlier object that arrived since plays first
                    let arrival = match self.head {
                        Some((head, arrival)) if head == location => arrival,
                        _ => self.head.insert((location, jitter.arrived(object.properties(), &state.properties, arrived(&object)))).1,
                    };
                    (location, arrival)
                });
                if next.is_none() && state.ended.is_some() {
                    return None;
                }
                next
            };
            let Some((location, arrival)) = next else {
                self.track.changed(version).await;
                continue;
            };
            let wait = match arrival {
                Arrival::Untimed | Arrival::Late => Duration::ZERO,
                // again each time: the delay may have changed by another track of the buffer
                Arrival::Sent(sent) => jitter.wait(sent, Instant::now()),
            };
            if !wait.is_zero() {
                select(Delay::new(wait), Box::pin(self.track.changed(version))).await;
                continue;
            }
            let played = self.play(location);
            if arrival == Arrival::Late {
                self.late += 1;
            } else if played.is_some() {
                return played;
            }
        }
    }

    /// Takes the object at `location`, due now. The ones before it still arriving are no longer wanted.
    fn play(&mut self, location: Location) -> Option<CompleteObject> {
        let mut state = self.track.state();
        let played = self.cursor.take_complete(&state.cache, location).map(CompleteObject::of);
        let skipped = self.cursor.take_skipped();
        if !skipped.is_empty() {
            log::debug!("skipped while they arrived, as {location:?} is due: {skipped:?}");
            self.canceled += skipped.len() as u64;
            state.cancel.extend(skipped);
            drop(state);
            self.track.notify();
        }
        played
    }

    /// Waits for the next object as it completes, in no order, none skipped: for who passes every object on.
    /// Without a jitter buffer; not to mix with [`Self::next_object`].
    pub async fn next_arrived(&mut self) -> Option<CompleteObject> {
        self.next_taken(Cursor::take_arrived, false).await
    }

    pub fn stats(&self) -> TrackStats {
        let state = self.track.state();
        let played = self.cursor.played();
        let mut stats = TrackStats { objects: self.cursor.objects, bytes: self.cursor.bytes, discarded: state.refused, skipped: self.cursor.skipped, canceled: self.canceled, played, ..Default::default() };
        for object in state.cache.objects_after(None) {
            stats.cached += 1;
            stats.newest = Some(object.location());
            match object.state() {
                ObjectState::Progressing => stats.progressing += 1,
                ObjectState::Completed if played.is_none_or(|played| object.location() > played) => stats.ready += 1,
                _ => {}
            }
        }
        stats
    }

    /// Objects the jitter buffer skipped, older than its `max_delay`.
    pub fn late(&self) -> u64 {
        self.late
    }
}

impl From<BeginError> for Error {
    fn from(e: BeginError) -> Self {
        Self::Object(e)
    }
}
