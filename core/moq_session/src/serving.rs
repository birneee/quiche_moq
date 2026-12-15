//! A cache to a subscription of a session.

use alloc::{collections::BTreeSet, vec::Vec};

use log::{debug, error};
use moq_core::wire::{GroupOrder, Location, ResetCode, TrackAlias};
use moq_core::{DropQueue, Error, MoqTransportSession, OutgoingDatagram, OutgoingObject, StreamError, Transport};
use moq_object_cache::{CachedObjectRef, ObjectCache, ObjectState};

use crate::FilterRange;

/// Sends the objects of a cache to one subscription, as far as its filter passes them and flow control allows.
/// - several objects are in flight at once: independent Subgroups have no ordering in MoQT, each has a stream
/// - Subgroup ID, priority, status and how a Subgroup ends come from the cache, set by whoever knows: a local
///   producer, or an intake observing the upstream stream
/// - which stream an object goes on and how much of it is sent is `moq_core`'s, state here is by `Location`
/// - where it is in the cache is one arrival number: an object costs it once, however many the cache holds
/// - of the objects ready at once, the one of the highest publisher priority starts first, then the first group
///   in the subscription's Group Order, then the lowest subgroup, a datagram before those
///   (draft-ietf-moq-transport-19 §7.2). None waits for an earlier object that has not arrived
#[derive(Default)]
pub struct Serving {
    /// Group Order Descending: of the groups ready at once, the highest goes first.
    descending: bool,
    /// Only Locations within the SUBSCRIPTION_FILTER are sent, set at subscribe time or by `refilter`.
    /// - an `AbsoluteRange` ends once delivered, see `range_delivered`
    range: FilterRange,
    /// Objects begun before this arrival number were looked at: sent, in `waiting`, or outside the range.
    /// `None` until the first look, which starts at the oldest object.
    seen: Option<u64>,
    /// Header sent, payload not all out yet, each with its Subgroup ID. How much is out is `moq_core`'s
    /// (`obj_pld_remaining`).
    in_flight: Vec<(Location, u64)>,
    /// Looked at, to be started, in the order to start them: the stream of its Subgroup is busy, the transport took
    /// no more, a datagram is still arriving, or it is canceled and may be restarted.
    waiting: Vec<Candidate>,
    /// All sent while its Subgroup's end was not known, each with its Subgroup ID: its stream is ended once the
    /// cache knows, or left to a later object of the Subgroup.
    awaiting_fin: Vec<(Location, u64)>,
    /// Objects in flight to reset with the given RESET_STREAM code.
    needs_reset: Vec<(Location, ResetCode)>,
    /// Reset every stream not fully delivered at the next `drain_resets`, e.g. Forward State 0.
    /// - wider than `needs_reset`: covers objects still in the send buffer
    cancel_unfinished: bool,
    /// Subgroups the subscriber stopped, by Group and Subgroup ID: nothing more of them is sent
    /// (draft-ietf-moq-transport-19 §11.4.3). Forgotten once their Group is behind what the cache holds.
    stopped: Vec<(u64, u64)>,
    /// Objects begun from this arrival number on came while it was served: the ones before are what it found.
    live_from: Option<u64>,
    /// Objects that came while it was served and were lost to it, see [`Self::missed`].
    missed: u64,
}

/// An object to start, ordered as objects of one subscription are scheduled (draft-ietf-moq-transport-19 §7.2).
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Candidate {
    publisher_priority: u8,
    group_rank: u64,
    /// a datagram goes first
    on_stream: bool,
    /// 0 for a datagram
    subgroup_id: u64,
    location: Location,
    arrival: u64,
}

/// Where `group` comes among the groups ready at once, lowest first.
fn group_rank(group: u64, descending: bool) -> u64 {
    if descending { u64::MAX - group } else { group }
}

impl Candidate {
    fn of(arrival: u64, object: &CachedObjectRef, descending: bool) -> Self {
        let location = object.location();
        let on_stream = !object.datagram();
        let subgroup_id = if on_stream { object.subgroup_id() } else { 0 };
        Self { publisher_priority: object.publisher_priority(), group_rank: group_rank(location.group, descending), on_stream, subgroup_id, location, arrival }
    }

    /// Group, Subgroup and Object ID: in the order of its Subgroup's stream.
    fn in_subgroup(&self) -> (u64, u64, u64) {
        (self.location.group, self.subgroup_id, self.location.object)
    }
}

/// How a sent object's Subgroup ends, as far as the cache knows.
#[derive(Clone, Copy)]
enum SubgroupEnd {
    Open,
    Finished,
    /// upstream reset: a FIN would claim the Subgroup is complete
    Reset,
}

impl SubgroupEnd {
    fn of(object: &CachedObjectRef) -> Self {
        if object.subgroup_reset() {
            Self::Reset
        } else if object.end_of_subgroup() {
            Self::Finished
        } else {
            Self::Open
        }
    }

    /// Ends the Subgroup's stream if known, returns whether it did.
    fn apply<Q: DropQueue>(self, session: &mut MoqTransportSession<Q>, t: &mut impl Transport, alias: TrackAlias, group: u64, subgroup_id: u64) -> bool {
        match self {
            Self::Open => return false,
            Self::Finished => session.fin_send_subgroup(alias, group, subgroup_id, t),
            Self::Reset => session.reset_send_subgroup(alias, group, subgroup_id, ResetCode::Canceled, t),
        }
        true
    }
}

/// Objects in a row the transport may refuse before a round gives up on starting more: a stream out of credit
/// holds back no other, a connection out of credit holds back all.
const BLOCKED_STARTS: usize = 4;

/// What became of an object to start.
enum Start {
    /// Sent, or never to be: filtered, outside the range.
    Done,
    /// Too old to be sent, by the delivery timeout or the cache duration.
    Expired,
    /// Not now, see `Serving::waiting`.
    Wait,
    /// The transport did not take it now.
    Blocked,
    /// The subscription is over.
    Ended,
}

impl Serving {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn filtered(range: FilterRange) -> Self {
        Self { range, ..Self::default() }
    }

    /// In the Group Order of the subscription: the subscriber's, else the publisher's, Ascending by default
    /// (draft-ietf-moq-transport-19 §7.1).
    pub fn in_group_order(mut self, group_order: GroupOrder) -> Self {
        self.set_group_order(group_order);
        self
    }

    /// The Group Order a PUBLISH_OK asked for, until draft 18.
    pub fn set_group_order(&mut self, group_order: GroupOrder) {
        self.descending = group_order == GroupOrder::Descending;
        for candidate in &mut self.waiting {
            candidate.group_rank = group_rank(candidate.location.group, self.descending);
        }
        self.waiting.sort_unstable();
    }

    pub fn range(&self) -> FilterRange {
        self.range
    }

    /// Objects that came while it was served and were lost to it: evicted before they were all sent, or older than
    /// the delivery timeout or the cache duration by the time their turn came. With a delivery timeout that is
    /// expected; a subscription without one is to get every object, it is ended as TOO_FAR_BEHIND instead
    /// (draft-ietf-moq-transport-19 §8). What the cache held when the serving started does not count.
    pub fn missed(&self) -> u64 {
        self.missed
    }

    /// Whether everything the cache holds is dealt with: sent, or never to be. With a track that ended, time for
    /// PUBLISH_DONE.
    /// - a canceled object waits only for a restart, none comes once the track ended
    pub fn idle(&self, cache: &ObjectCache) -> bool {
        let canceled = |candidate: &Candidate| cache.find(candidate.location).is_none_or(|object| object.state() == ObjectState::Canceled);
        self.in_flight.is_empty() && self.waiting.iter().all(canceled) && self.seen.is_some_and(|seen| seen >= cache.next_arrival())
    }

    /// Whether an object is on its way: its header is sent, its payload is not all out.
    pub fn is_sending(&self, location: Location) -> bool {
        self.in_flight.iter().any(|&(sending, _)| sending == location)
    }

    /// The `AbsoluteRange`'s end group is over and every cached object in range is sent, its streams ended: time
    /// for PUBLISH_DONE.
    /// - the end group is over once every object of it that may exist is cached: none unknown before its known end
    pub fn range_delivered(&self, cache: &ObjectCache) -> bool {
        let Some(end_group) = self.range.end_group else { return false };
        let pending = !self.in_flight.is_empty() || !self.waiting.is_empty() || !self.awaiting_fin.is_empty();
        if pending || self.seen.is_none_or(|seen| seen < cache.next_arrival()) {
            return false;
        }
        let mut location = Location { group: end_group, object: 0 };
        loop {
            let possible = cache.first_possible(location);
            if possible.group > end_group {
                return true;
            }
            if cache.find(possible).is_none() {
                return false;
            }
            location = possible.next();
        }
    }

    /// REQUEST_UPDATE filter change (draft-ietf-moq-transport-16 §9.11.1): applies to objects not sent yet, resets
    /// those in flight outside the new range, keeps what was already delivered.
    pub fn refilter(&mut self, range: FilterRange, cache: &ObjectCache) {
        let outside = self.in_flight.iter().filter(|(location, _)| !range.contains(*location));
        self.needs_reset.extend(outside.map(|&(location, _)| (location, ResetCode::Canceled)));
        // looked at and passed over, now in range
        let seen = self.seen.unwrap_or(cache.first_arrival());
        let passed_over = cache.arrived_since(0).take_while(|&(arrival, _)| arrival < seen);
        let newly_in_range = passed_over.filter(|(_, object)| range.contains(object.location()) && !self.range.contains(object.location()));
        let descending = self.descending;
        self.waiting.extend(newly_in_range.map(|(arrival, object)| Candidate::of(arrival, &object, descending)));
        self.waiting.sort_unstable();
        self.range = range;
    }

    /// Resets the streams not fully delivered at the next `drain_resets`, e.g. as the Forward State becomes 0:
    /// stopping mid-Subgroup for anything but the subscription's own end resets the stream, a FIN would claim
    /// every object was delivered (draft-ietf-moq-transport-19 §11.4.3).
    pub fn cancel_unfinished(&mut self) {
        self.cancel_unfinished = true;
    }

    /// Forgets the resets not sent yet, e.g. as the session is gone.
    pub fn discard_resets(&mut self) {
        self.needs_reset.clear();
    }

    /// In Forward State 0 (draft-ietf-moq-transport-19 §10.2.17): resets what is queued, see `drain_resets`, and
    /// nothing arriving meanwhile is lost to it, an update to Forward 1 joins anew (§5.1). Whether it did anything.
    pub fn pause<Q: DropQueue>(&mut self, cache: &ObjectCache, session: &mut MoqTransportSession<Q>, t: &mut impl Transport, alias: TrackAlias) -> bool {
        self.live_from = Some(cache.next_arrival());
        self.drain_resets(session, t, alias)
    }

    /// Resets the streams queued for it. Split out from `forward`: runs even while nothing is forwarded, e.g. in
    /// Forward State 0. Whether it did anything.
    pub fn drain_resets<Q: DropQueue>(&mut self, session: &mut MoqTransportSession<Q>, t: &mut impl Transport, alias: TrackAlias) -> bool {
        let cancel = core::mem::take(&mut self.cancel_unfinished);
        if cancel {
            session.cancel_unfinished_streams(alias, ResetCode::Canceled, t);
            self.in_flight.clear();
            self.awaiting_fin.clear();
        }
        let had_resets = !self.needs_reset.is_empty();
        for (location, code) in core::mem::take(&mut self.needs_reset) {
            session.cancel_send_obj(alias, location, code, t);
            self.sent(location);
        }
        cancel || had_resets
    }

    /// One round: resets, ends of Subgroups the cache learned of, payload of the objects in flight, headers of
    /// objects not started. Whether anything happened: the caller repeats rounds until nothing does, so a
    /// backlog drains as fast as capacity allows.
    pub fn forward<Q: DropQueue>(&mut self, cache: &ObjectCache, session: &mut MoqTransportSession<Q>, t: &mut impl Transport, alias: TrackAlias) -> bool {
        let mut progress = self.drain_resets(session, t, alias);
        self.awaiting_fin.retain(|&(location, subgroup_id)| {
            // evicted: left to a later object of the Subgroup, or to the delivery timeout
            let Some(object) = cache.find(location) else { return false };
            !SubgroupEnd::of(&object).apply(session, t, alias, location.group, subgroup_id)
        });
        progress |= self.send_payloads(cache, session, t, alias);
        progress |= self.start_objects(cache, session, t, alias);
        progress
    }

    /// The subscriber stopped the stream of a Subgroup (STOP_SENDING): it is reset, and its further Objects are not
    /// sent.
    fn stop<Q: DropQueue>(&mut self, session: &mut MoqTransportSession<Q>, t: &mut impl Transport, alias: TrackAlias, group: u64, subgroup_id: u64) {
        debug!("track {alias}: the subscriber stopped subgroup {subgroup_id} of group {group}, nothing more of it is sent");
        session.reset_send_subgroup(alias, group, subgroup_id, ResetCode::Canceled, t);
        self.in_flight.retain(|&(location, subgroup)| (location.group, subgroup) != (group, subgroup_id));
        self.awaiting_fin.retain(|&(location, subgroup)| (location.group, subgroup) != (group, subgroup_id));
        self.stopped.push((group, subgroup_id));
    }

    /// No longer in flight.
    fn sent(&mut self, location: Location) {
        self.in_flight.retain(|&(sending, _)| sending != location);
    }

    /// `location` is all sent: ends its Subgroup's stream if that is known to end with it, else keeps checking.
    fn complete<Q: DropQueue>(&mut self, object: &CachedObjectRef, session: &mut MoqTransportSession<Q>, t: &mut impl Transport, alias: TrackAlias) {
        let (location, subgroup_id) = (object.location(), object.subgroup_id());
        if !SubgroupEnd::of(object).apply(session, t, alias, location.group, subgroup_id) {
            self.awaiting_fin.push((location, subgroup_id));
        }
    }

    /// Payload for every object in flight, as much as arrived and the transport takes.
    /// - the first group in the Group Order first (draft-ietf-moq-transport-19 §7.2): the first writer takes the
    ///   capacity
    fn send_payloads<Q: DropQueue>(&mut self, cache: &ObjectCache, session: &mut MoqTransportSession<Q>, t: &mut impl Transport, alias: TrackAlias) -> bool {
        let mut progress = false;
        let descending = self.descending;
        self.in_flight.sort_unstable_by_key(|&(location, _)| (group_rank(location.group, descending), location.object));
        let mut i = 0;
        while let Some(&(location, _)) = self.in_flight.get(i) {
            // evicted or its source reset after its header went out: its payload never completes, the stream is
            // abandoned
            let cached = cache.find(location);
            self.missed += u64::from(cached.is_none());
            let Some(object) = cached.filter(|object| object.state() != ObjectState::Canceled) else {
                debug!("track {alias}: {location:?} was evicted or canceled while it was sent, its stream is reset");
                session.cancel_send_obj(alias, location, ResetCode::DeliveryTimeout, t);
                self.in_flight.remove(i);
                progress = true;
                continue;
            };
            i += 1;
            let Some(remaining) = session.obj_pld_remaining(alias, location) else { continue };
            let available = object.readable_from(object.payload_len() - remaining);
            if available.is_empty() {
                continue;
            }
            match session.send_obj_pld(alias, location, available, t) {
                Ok(0) | Err(Error::Done | Error::InsufficientCapacity) => continue,
                Ok(n) if n < remaining => {
                    progress = true;
                    continue;
                }
                Ok(_) => self.complete(&object, session, t, alias),
                // moq_core tore the stream down already, e.g. expired
                Err(Error::SubgroupNotOpen) => {}
                // STOP_SENDING from the subscriber
                Err(Error::Transport(StreamError::StreamStopped(_))) => {
                    self.stop(session, t, alias, location.group, object.subgroup_id());
                    i -= 1;
                    progress = true;
                    continue;
                }
                // given up, else its subgroup stays busy
                Err(e) => {
                    error!("track {alias} payload of {location:?}: {e:?}");
                    session.cancel_send_obj(alias, location, ResetCode::Canceled, t);
                }
            }
            i -= 1;
            self.in_flight.remove(i);
            progress = true;
        }
        progress
    }

    /// Headers for the objects waiting and the ones that arrived since the last look, in the order they are
    /// scheduled, until the transport takes no more.
    fn start_objects<Q: DropQueue>(&mut self, cache: &ObjectCache, session: &mut MoqTransportSession<Q>, t: &mut impl Transport, alias: TrackAlias) -> bool {
        let oldest_group = cache.next_after(None).map_or(u64::MAX, |object| object.location().group);
        self.stopped.retain(|&(group, _)| group >= oldest_group);
        let first = cache.first_arrival();
        let seen = self.seen.unwrap_or(first);
        let live_from = *self.live_from.get_or_insert(cache.next_arrival());
        // evicted before it was looked at: lost if it came while served and was in range
        self.missed += cache.evicted_between(seen.max(live_from), first, |location| self.range.contains(location));
        let known = self.waiting.len();
        let arrived = cache.arrived_since(seen).filter(|(_, object)| self.range.contains(object.location()));
        let descending = self.descending;
        self.waiting.extend(arrived.map(|(arrival, object)| Candidate::of(arrival, &object, descending)));
        self.seen = Some(cache.next_arrival());
        if self.waiting.len() > known {
            self.waiting.sort_unstable();
        }
        let mut progress = false;
        let mut blocked = 0;
        // Objects on streams yet to start, by Group, Subgroup and Object ID: a later one of a Subgroup waits for them
        // whatever its priority, the stream carries them in order (draft-ietf-moq-transport-19 §2.2). A canceled one
        // holds back none, its stream was reset before it went out (the exception of §2.2).
        let mut unstarted: BTreeSet<_> = self.waiting.iter()
            .filter(|candidate| candidate.on_stream && cache.find(candidate.location).is_some_and(|object| object.state() != ObjectState::Canceled))
            .map(Candidate::in_subgroup)
            .collect();
        for candidate in core::mem::take(&mut self.waiting) {
            let live = candidate.arrival >= live_from;
            let key = candidate.in_subgroup();
            let Some(object) = cache.find(candidate.location) else {
                debug!("track {alias}: {:?} was evicted before it was sent", candidate.location);
                self.missed += u64::from(live);
                unstarted.remove(&key);
                continue;
            };
            let held = candidate.on_stream && unstarted.range((key.0, key.1, 0)..key).next().is_some();
            let start = if blocked < BLOCKED_STARTS && !held { self.start(&object, session, t, alias) } else { Start::Wait };
            if matches!(start, Start::Done | Start::Expired) {
                unstarted.remove(&key);
            }
            match start {
                Start::Expired => {
                    debug!("track {alias}: {:?} of subgroup {} is older than the delivery timeout or cache duration, not sent", candidate.location, candidate.subgroup_id);
                    self.missed += u64::from(live);
                    progress = true;
                }
                Start::Done => (progress, blocked) = (true, 0),
                Start::Wait => self.waiting.push(candidate),
                Start::Blocked => {
                    self.waiting.push(candidate);
                    blocked += 1;
                }
                Start::Ended => {
                    self.waiting.push(candidate);
                    blocked = BLOCKED_STARTS;
                }
            }
        }
        progress
    }

    fn start<Q: DropQueue>(&mut self, object: &CachedObjectRef, session: &mut MoqTransportSession<Q>, t: &mut impl Transport, alias: TrackAlias) -> Start {
        let location = object.location();
        if !self.range.contains(location) {
            return Start::Done;
        }
        // its source was reset mid-object: nothing to send unless it is restarted
        if object.state() == ObjectState::Canceled {
            return Start::Wait;
        }
        let (subgroup_id, publisher_priority, status, end_of_group) = (object.subgroup_id(), object.publisher_priority(), object.status(), object.end_of_group());
        let (properties, received_at) = (object.properties(), Some(object.received_at()));
        // e.g. Object Does Not Exist of a publisher before draft 16: later drafts say it by the gap
        if session.version().is_some_and(|version| status.encode(version).is_err()) {
            return Start::Done;
        }
        if object.datagram() {
            // e.g. relayed from a fetch stream, sent once whole
            if object.state() != ObjectState::Completed {
                return Start::Wait;
            }
            let datagram = OutgoingDatagram { location, publisher_priority, end_of_group, status, properties, received_at, payload: object.readable_from(0) };
            return match session.send_datagram_obj(alias, datagram, t) {
                Ok(()) => Start::Done,
                // draft-ietf-moq-transport-18 §11.3: a datagram that doesn't fit is dropped
                Err(Error::ObjectExpired) => Start::Expired,
                Err(e @ (Error::Done | Error::ObjectFiltered)) => {
                    debug!("track {alias} datagram at {location:?} dropped: {e:?}");
                    Start::Done
                }
                Err(Error::TrackEnded) => Start::Ended,
                Err(e) => {
                    error!("track {alias} datagram at {location:?} not sent: {e:?}");
                    Start::Done
                }
            };
        }
        if self.stopped.contains(&(location.group, subgroup_id)) {
            return Start::Done;
        }
        // an earlier object of its Subgroup must finish its payload first, the stream carries one at a time
        if self.in_flight.iter().any(|&(sending, subgroup)| sending.group == location.group && subgroup == subgroup_id) {
            return Start::Wait;
        }
        let header = OutgoingObject { publisher_priority, status, end_of_group, properties: Some(properties), received_at, ..OutgoingObject::new(location, subgroup_id, object.payload_len()) };
        match session.send_obj_hdr(alias, header, t) {
            Ok(()) => {
                // the stream went on: its end is this object's
                self.awaiting_fin.retain(|&(earlier, subgroup)| earlier.group != location.group || subgroup != subgroup_id);
                if object.payload_len() == 0 {
                    self.complete(object, session, t, alias);
                } else {
                    self.in_flight.push((location, subgroup_id));
                }
                Start::Done
            }
            Err(Error::ObjectExpired) => Start::Expired,
            // its subgroup already ended downstream: can't be sent any more
            Err(Error::ObjectFiltered | Error::SubgroupFinished) => Start::Done,
            // also `Done`: the transport itself can't write now, e.g. mid path migration
            // TODO a header is written whole: one larger than the transport ever takes at once is never sent, and
            // holds back the later objects of its Subgroup until it expires
            Err(Error::Done | Error::InsufficientCapacity) => {
                debug!("track {alias} backpressure on stream open, retrying");
                Start::Blocked
            }
            // the busy check should prevent this; if wrong, only this object waits
            Err(Error::UnfinishedPayload) => Start::Wait,
            // unsubscribed or ended, the caller drops this serving
            Err(Error::TrackEnded) => Start::Ended,
            // STOP_SENDING from the subscriber on the stream its Subgroup goes on
            Err(Error::Transport(StreamError::StreamStopped(_))) => {
                self.stop(session, t, alias, location.group, subgroup_id);
                Start::Done
            }
            // not to be retried forever
            // TODO `Error::Unsupported`, e.g. object properties on a draft-7 session: end the subscription with a
            // clear reason instead of leaving out every such object, the track contradicts the session's draft
            Err(e) => {
                error!("track {alias} header of {location:?} not sent: {e:?}");
                Start::Done
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::vec::Vec;

    use moq_core::test_utils::{init_mock_pipe, subscribed_track, MockPipe};
    use moq_core::wire::{BytesKey, KeyValuePair, Version, MOQ_VERSION_DRAFT_16, MOQ_VERSION_DRAFT_19};
    use moq_core::{Config, Timestamp};
    use moq_object_cache::{begin_or_join, fold, NewObject};

    use crate::Intake;

    use super::*;

    fn loc(group: u64, object: u64) -> Location {
        Location { group, object }
    }

    /// A served track: the publisher's cache, and what the subscriber reads into its own.
    struct Served {
        p: MockPipe,
        alias: TrackAlias,
        cache: ObjectCache,
        intake: Intake,
        received: ObjectCache,
        /// the order in which the subscriber received object headers or datagrams
        order: Vec<Location>,
    }

    impl Served {
        fn new(max_objects: usize) -> Self {
            Self::with_version(max_objects, MOQ_VERSION_DRAFT_16)
        }

        fn with_version(max_objects: usize, version: Version) -> Self {
            let mut p = init_mock_pipe(Config::pinned(version));
            let alias = subscribed_track(&mut p);
            Self { p, alias, cache: ObjectCache::new(max_objects, 64, 64), intake: Intake::new(), received: ObjectCache::new(64, 64, 64), order: Vec::new() }
        }

        /// A whole object in the cache, the last of its subgroup if `end`.
        fn put(&mut self, location: Location, subgroup_id: u64, payload: &[u8], end: bool) {
            self.put_at_priority(location, subgroup_id, 128, payload, end);
        }

        fn put_at_priority(&mut self, location: Location, subgroup_id: u64, publisher_priority: u8, payload: &[u8], end: bool) {
            let object = NewObject { subgroup_id, publisher_priority, end_of_subgroup: end, ..NewObject::new(location, payload.len(), Timestamp::default()) };
            begin_or_join(&mut self.cache, object).unwrap();
            fold(&mut self.cache, location, payload.len(), payload);
        }

        /// Rounds until nothing happens, then delivers: whether anything happened.
        fn forward(&mut self, serving: &mut Serving) -> bool {
            let mut progress = false;
            while serving.forward(&self.cache, &mut self.p.server, &mut self.p.server_t, self.alias) {
                progress = true;
            }
            self.p.advance();
            let order = &mut self.order;
            self.intake.read(&mut self.p.client, &mut self.p.client_t, self.alias, &mut self.received, self.p.now, &mut |received| {
                if let crate::Received::Object { location, .. } = received {
                    order.push(location);
                }
            });
            progress
        }

        /// The complete objects the subscriber has.
        fn arrived(&self) -> Vec<(Location, Vec<u8>)> {
            let complete = self.received.objects_after(None).filter(|object| object.state() == ObjectState::Completed);
            complete.map(|object| (object.location(), object.readable_from(0).to_vec())).collect()
        }
    }

    #[test]
    fn objects_arrive_with_their_subgroup_and_how_it_ends() {
        let mut served = Served::new(8);
        let mut serving = Serving::new();
        served.put(loc(0, 0), 0, b"a", false);
        served.put(loc(0, 1), 3, b"b", true);
        assert!(served.forward(&mut serving));
        assert_eq!(served.arrived(), [(loc(0, 0), b"a".to_vec()), (loc(0, 1), b"b".to_vec())]);
        let received = |served: &Served, location| served.received.find(location).map(|object| (object.subgroup_id(), object.end_of_subgroup()));
        assert_eq!(received(&served, loc(0, 0)), Some((0, false)));
        assert_eq!(received(&served, loc(0, 1)), Some((3, true)));

        // the end of a subgroup learned after its last object was sent
        served.cache.mark_end_of_subgroup(loc(0, 0));
        served.forward(&mut serving);
        assert_eq!(received(&served, loc(0, 0)), Some((0, true)));
    }

    /// Objects ready together, e.g. a backlog or what a new subscriber finds cached, start as
    /// draft-ietf-moq-transport-19 §7.2 schedules them, not as they arrived.
    #[test]
    fn objects_ready_together_start_by_priority_then_group_then_subgroup() {
        let mut served = Served::new(8);
        served.put(loc(1, 0), 0, b"d", true);
        served.put(loc(0, 1), 1, b"c", true);
        served.put(loc(0, 0), 0, b"b", true);
        served.put_at_priority(loc(1, 1), 1, 7, b"a", true);
        served.forward(&mut Serving::new());
        assert_eq!(served.order, [loc(1, 1), loc(0, 0), loc(0, 1), loc(1, 0)]);
    }

    /// An object is not held back by an earlier one that has not arrived.
    #[test]
    fn group_order_descending_starts_the_highest_group_first() {
        let mut served = Served::new(8);
        served.put(loc(0, 0), 0, b"a", false);
        served.put(loc(0, 1), 0, b"b", true);
        served.put(loc(1, 0), 0, b"c", true);
        served.put_at_priority(loc(0, 2), 1, 7, b"d", true);
        served.forward(&mut Serving::new().in_group_order(GroupOrder::Descending));
        assert_eq!(served.order, [loc(0, 2), loc(1, 0), loc(0, 0), loc(0, 1)]);
    }

    #[test]
    fn a_later_object_does_not_wait_for_an_earlier_one() {
        let mut served = Served::new(8);
        let mut serving = Serving::new();
        served.put(loc(0, 1), 1, b"b", true);
        served.forward(&mut serving);
        served.put(loc(0, 0), 0, b"a", true);
        served.forward(&mut serving);
        assert_eq!(served.order, [loc(0, 1), loc(0, 0)]);
    }

    /// Where it is in the cache is one number: nothing is sent twice, a new object is found.
    #[test]
    fn each_object_is_sent_once() {
        let mut served = Served::new(8);
        let mut serving = Serving::new();
        served.put(loc(0, 0), 0, b"a", true);
        assert!(served.forward(&mut serving));
        assert!(!served.forward(&mut serving));
        // an earlier location that arrives later, e.g. a subgroup that was slower
        served.put(loc(1, 1), 1, b"c", true);
        served.put(loc(1, 0), 0, b"b", true);
        assert!(served.forward(&mut serving));
        assert!(!served.forward(&mut serving));
        assert_eq!(served.arrived().len(), 3);
    }

    #[test]
    fn an_object_is_sent_as_its_payload_arrives() {
        let mut served = Served::new(8);
        let mut serving = Serving::new();
        begin_or_join(&mut served.cache, NewObject::new(loc(0, 0), 4, Timestamp::default())).unwrap();
        fold(&mut served.cache, loc(0, 0), 2, b"ab");
        // the next object of its subgroup waits for it
        served.put(loc(0, 1), 0, b"x", true);
        served.forward(&mut serving);
        assert!(serving.is_sending(loc(0, 0)));
        assert_eq!(served.received.find(loc(0, 0)).unwrap().readable_from(0), b"ab");
        assert!(served.received.find(loc(0, 1)).is_none());

        fold(&mut served.cache, loc(0, 0), 4, b"cd");
        served.forward(&mut serving);
        assert_eq!(served.arrived(), [(loc(0, 0), b"abcd".to_vec()), (loc(0, 1), b"x".to_vec())]);
    }

    #[test]
    fn a_blocked_header_holds_only_later_objects_of_its_subgroup() {
        // a later object of a higher priority, as the cache allows, waits as well
        for later_priority in [128, 7] {
            let mut served = Served::with_version(8, MOQ_VERSION_DRAFT_19);
            let mut serving = Serving::new();
            let (first, later, independent, datagram) = (loc(0, 0), loc(0, 1), loc(0, 2), loc(0, 3));
            let properties = [KeyValuePair::Bytes(BytesKey::new(0x3f), std::vec![0; 32])].into_iter().collect();
            let object = NewObject { properties, publisher_priority: 128, ..NewObject::new(first, 1, Timestamp::default()) };
            begin_or_join(&mut served.cache, object).unwrap();
            fold(&mut served.cache, first, 1, b"a");

            let streams_before = served.p.server_t.priorities.len();
            served.p.server_t.stream_capacity = 16;
            assert!(!served.forward(&mut serving));
            // the subgroup stream opened, its first object header did not fit
            assert_eq!(served.p.server_t.priorities.len(), streams_before + 1);
            assert!(served.order.is_empty());

            served.put_at_priority(later, 0, later_priority, b"b", true);
            served.put(independent, 1, b"c", true);
            moq_object_cache::put_datagram(&mut served.cache, datagram, 255, false, Default::default(), Default::default(), b"d", Timestamp::default()).unwrap();
            assert!(served.forward(&mut serving));
            assert_eq!(served.order, [datagram, independent]);
            assert_eq!(served.arrived(), [(independent, b"c".to_vec()), (datagram, b"d".to_vec())]);
            assert!(!served.forward(&mut serving));

            served.p.server_t.stream_capacity = usize::MAX;
            while served.forward(&mut serving) {}
            assert_eq!(served.order, [datagram, independent, first, later]);
            assert_eq!(served.arrived(), [(first, b"a".to_vec()), (later, b"b".to_vec()), (independent, b"c".to_vec()), (datagram, b"d".to_vec())]);
            assert_eq!(served.p.server_t.priorities.len(), streams_before + 2, "one stream per subgroup");
        }
    }

    #[test]
    fn a_later_object_does_not_wait_for_a_canceled_one() {
        let mut served = Served::with_version(8, MOQ_VERSION_DRAFT_19);
        let mut serving = Serving::new();
        let (first, later) = (loc(0, 0), loc(0, 1));
        let properties = [KeyValuePair::Bytes(BytesKey::new(0x3f), std::vec![0; 32])].into_iter().collect();
        let object = NewObject { properties, ..NewObject::new(first, 2, Timestamp::default()) };
        begin_or_join(&mut served.cache, object).unwrap();
        fold(&mut served.cache, first, 1, b"a");
        served.p.server_t.stream_capacity = 16;
        assert!(!served.forward(&mut serving));

        served.cache.find_mut(first).unwrap().cancel();
        served.put(later, 0, b"b", true);
        served.p.server_t.stream_capacity = usize::MAX;
        assert!(served.forward(&mut serving));
        assert_eq!(served.order, [later]);
    }

    #[test]
    fn an_earlier_object_arriving_after_a_later_header_uses_another_stream() {
        let mut served = Served::with_version(8, MOQ_VERSION_DRAFT_19);
        let mut serving = Serving::new();
        let streams_before = served.p.server_t.priorities.len();
        served.put(loc(0, 1), 0, b"b", false);
        assert!(served.forward(&mut serving));
        served.put(loc(0, 0), 0, b"a", false);
        assert!(served.forward(&mut serving));
        assert_eq!(served.order, [loc(0, 1), loc(0, 0)]);
        assert_eq!(served.p.server_t.priorities.len(), streams_before + 2);
    }

    #[test]
    fn only_objects_in_the_range_are_sent_and_the_range_ends() {
        let mut served = Served::new(8);
        let mut serving = Serving::filtered(FilterRange { start: Some(loc(1, 0)), end_group: Some(1) });
        served.put(loc(0, 0), 0, b"before", true);
        served.put(loc(1, 0), 0, b"a", false);
        served.forward(&mut serving);
        assert!(!serving.range_delivered(&served.cache), "group 1 may continue");
        served.put(loc(1, 1), 0, b"b", true);
        served.cache.mark_end_of_group(loc(1, 1));
        assert!(!serving.range_delivered(&served.cache), "its last object isn't sent");
        served.put(loc(2, 0), 0, b"beyond", true);
        served.forward(&mut serving);
        assert_eq!(served.arrived(), [(loc(1, 0), b"a".to_vec()), (loc(1, 1), b"b".to_vec())]);
        assert!(serving.range_delivered(&served.cache));
    }

    /// The end group isn't over at the end of one of its subgroups: another may still bring objects.
    #[test]
    fn the_range_waits_for_every_subgroup_of_its_end_group() {
        let mut served = Served::new(8);
        let mut serving = Serving::filtered(FilterRange { start: Some(loc(1, 0)), end_group: Some(1) });
        served.put(loc(1, 0), 0, b"a", true);
        served.put(loc(2, 0), 0, b"beyond", true);
        served.forward(&mut serving);
        assert!(!serving.range_delivered(&served.cache), "(1, 1) of another subgroup may come");
        served.put(loc(1, 1), 1, b"b", true);
        served.cache.mark_end_of_group(loc(1, 1));
        served.forward(&mut serving);
        assert!(serving.range_delivered(&served.cache));
    }

    /// REQUEST_UPDATE: objects passed over come into range, objects sent are not sent again.
    #[test]
    fn a_new_range_applies_to_what_was_not_sent() {
        let mut served = Served::new(8);
        let mut serving = Serving::filtered(FilterRange { start: Some(loc(1, 0)), end_group: None });
        served.put(loc(0, 0), 0, b"a", true);
        served.put(loc(1, 0), 0, b"b", true);
        served.forward(&mut serving);
        assert_eq!(served.arrived(), [(loc(1, 0), b"b".to_vec())]);

        serving.refilter(FilterRange::default(), &served.cache);
        assert!(served.forward(&mut serving));
        assert_eq!(served.arrived(), [(loc(0, 0), b"a".to_vec()), (loc(1, 0), b"b".to_vec())]);
        assert!(!served.forward(&mut serving));
    }

    /// A canceled object is passed over, not forgotten: restarted by a resend it is sent.
    #[test]
    fn a_restarted_object_is_sent() {
        let mut served = Served::new(8);
        let mut serving = Serving::new();
        begin_or_join(&mut served.cache, NewObject::new(loc(0, 0), 1, Timestamp::default())).unwrap();
        served.cache.find_mut(loc(0, 0)).unwrap().cancel();
        assert!(!served.forward(&mut serving));

        served.put(loc(0, 0), 0, b"x", true);
        assert!(served.forward(&mut serving));
        assert_eq!(served.arrived(), [(loc(0, 0), b"x".to_vec())]);
    }

    /// A canceled object holds nothing back: with nothing else to send the serving is idle, e.g. for PUBLISH_DONE.
    #[test]
    fn a_canceled_object_leaves_the_serving_idle() {
        let mut served = Served::new(8);
        let mut serving = Serving::new();
        served.put(loc(0, 0), 0, b"a", true);
        begin_or_join(&mut served.cache, NewObject::new(loc(0, 1), 1, Timestamp::default())).unwrap();
        served.cache.find_mut(loc(0, 1)).unwrap().cancel();
        served.forward(&mut serving);
        assert!(serving.idle(&served.cache));
    }

    /// An object evicted or canceled while it is sent can never complete: its stream is reset.
    #[test]
    fn an_object_evicted_while_it_is_sent_is_reset() {
        let mut served = Served::new(1);
        let mut serving = Serving::new();
        begin_or_join(&mut served.cache, NewObject::new(loc(0, 0), 4, Timestamp::default())).unwrap();
        fold(&mut served.cache, loc(0, 0), 2, b"ab");
        served.forward(&mut serving);
        assert!(served.intake.is_filling(loc(0, 0)));

        served.put(loc(1, 0), 0, b"x", true);
        served.forward(&mut serving);
        assert!(!serving.is_sending(loc(0, 0)));
        assert_eq!(served.intake.take_abandoned(), [loc(0, 0)]);
        assert_eq!(served.arrived(), [(loc(1, 0), b"x".to_vec())]);
    }

    /// What was evicted outside the filter range was never to be sent: it isn't lost.
    #[test]
    fn evictions_outside_the_range_are_not_lost() {
        // the cache logs as many evictions as it holds objects, those before count as lost
        let mut served = Served::new(3);
        let mut serving = Serving::filtered(FilterRange { start: Some(loc(100, 0)), end_group: None });
        served.forward(&mut serving);
        for group in 0..5 {
            served.put(loc(group, 0), 0, b"x", true);
        }
        served.forward(&mut serving);
        assert_eq!(serving.missed(), 0);
    }

    /// In Forward State 0 nothing is lost: what is evicted meanwhile was not owed, Forward 1 joins anew.
    #[test]
    fn evictions_while_paused_are_not_lost() {
        let mut served = Served::new(2);
        let mut serving = Serving::new();
        served.put(loc(0, 0), 0, b"a", true);
        served.forward(&mut serving);
        serving.pause(&served.cache, &mut served.p.server, &mut served.p.server_t, served.alias);
        for group in 1..5 {
            served.put(loc(group, 0), 0, b"x", true);
            serving.pause(&served.cache, &mut served.p.server, &mut served.p.server_t, served.alias);
        }
        served.forward(&mut serving);
        assert_eq!(serving.missed(), 0);
    }

    /// A serving slower than the cache: what was evicted before it looked is counted.
    #[test]
    fn objects_evicted_before_they_were_looked_at_are_counted() {
        let mut served = Served::new(2);
        let mut serving = Serving::new();
        served.put(loc(0, 0), 0, b"a", true);
        served.forward(&mut serving);
        for group in 1..5 {
            served.put(loc(group, 0), 0, b"x", true);
        }
        served.forward(&mut serving);
        assert_eq!(serving.missed(), 2);
        assert_eq!(served.arrived().len(), 3);
        // what was gone before a serving started is not lost to it
        let mut joining = Serving::new();
        served.forward(&mut joining);
        assert_eq!(joining.missed(), 0);
    }

    /// The subscriber stopped a subgroup's stream, e.g. its jitter buffer skipped an object of it: nothing more of
    /// that subgroup is sent, and it holds back nothing else (draft-ietf-moq-transport-19 §11.4.3).
    #[test]
    fn a_subgroup_the_subscriber_stopped_is_not_sent_on() {
        let mut served = Served::new(8);
        let mut serving = Serving::new();
        served.put(loc(0, 0), 0, b"a", false);
        served.forward(&mut serving);
        // STOP_SENDING for the streams open so far
        served.p.server_t.stopped.extend(0..64);
        served.put(loc(0, 1), 0, b"stopped", false);
        served.forward(&mut serving);
        served.p.server_t.stopped.clear();
        served.put(loc(0, 2), 0, b"of the stopped subgroup", false);
        served.put(loc(0, 3), 1, b"b", true);
        served.put(loc(1, 0), 0, b"c", true);
        assert!(served.forward(&mut serving));
        assert!(!served.forward(&mut serving) && serving.idle(&served.cache), "nothing is retried");
        assert_eq!(served.arrived(), [(loc(0, 0), b"a".to_vec()), (loc(0, 3), b"b".to_vec()), (loc(1, 0), b"c".to_vec())]);
    }

    /// Forward State 0: what is in flight is reset, not ended.
    #[test]
    fn unfinished_streams_are_reset_on_request() {
        let mut served = Served::new(8);
        let mut serving = Serving::new();
        begin_or_join(&mut served.cache, NewObject::new(loc(0, 0), 4, Timestamp::default())).unwrap();
        fold(&mut served.cache, loc(0, 0), 2, b"ab");
        served.forward(&mut serving);
        serving.cancel_unfinished();
        assert!(serving.drain_resets(&mut served.p.server, &mut served.p.server_t, served.alias));
        assert!(!serving.is_sending(loc(0, 0)));
        served.forward(&mut Serving::filtered(FilterRange { start: Some(loc(9, 0)), end_group: None }));
        assert_eq!(served.intake.take_abandoned(), [loc(0, 0)]);
    }
}
