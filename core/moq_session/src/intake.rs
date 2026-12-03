//! A subscription of a session into a cache.

use alloc::vec::Vec;

use log::{debug, error};
use moq_core::wire::{Location, PublishDoneStatus, TrackAlias};
use moq_core::{DropQueue, Error, MoqTransportSession, RecvObjHdr, Timestamp, Transport};
use moq_object_cache::{begin_or_join, fold, put_datagram, JoinError, NewObject, ObjectCache, ObjectState};

/// Largest payload read per `recv_obj_pld` call.
const RECV_CHUNK: usize = 16 * 1024;

/// Reads the objects of one subscription into a cache.
/// - objects are read side by side, subgroups must not block each other
/// - several intakes fill one cache, e.g. the subscriptions of a track on several paths: an object is begun by
///   the first and joined by the others (`moq_object_cache::{begin_or_join, fold}`)
#[derive(Default)]
pub struct Intake {
    /// Objects with header read and payload pending, as `(location, payload_len)`.
    pub in_progress: Vec<(Location, usize)>,
    /// Objects it stopped filling mid-payload, see [`Self::take_abandoned`].
    abandoned: Vec<Location>,
}

/// What one [`Intake::read`] did.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Read {
    /// Something was read into the cache: who serves from it may have new work.
    pub progress: bool,
    /// The subscription is over, with the PUBLISH_DONE status to pass on.
    pub ended: Option<PublishDoneStatus>,
}

/// An object an [`Intake`] found, for the caller's statistics and decisions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Received {
    /// Its header arrived, or all of it in a datagram: begun in the cache, or joined.
    Object { location: Location, payload_len: usize },
    /// The cache can't take it, its stream is canceled.
    Refused(Location),
}

/// What one pass over headers or payloads did.
#[derive(Default)]
struct Pass {
    /// An object was begun or read further: another pass may find more.
    advanced: bool,
    progress: bool,
}

impl Intake {
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether the payload of `location` is still arriving here.
    pub fn is_filling(&self, location: Location) -> bool {
        self.in_progress.iter().any(|&(filling, _)| filling == location)
    }

    /// The objects this intake can no longer finish: reset mid-payload, or still arriving when the subscription
    /// ended. Unless another intake fills them, they are to be canceled, see [`cancel_abandoned`].
    pub fn take_abandoned(&mut self) -> Vec<Location> {
        core::mem::take(&mut self.abandoned)
    }

    /// Stops receiving `location`, e.g. skipped by the player: its Subgroup's stream is canceled, which also ends
    /// the Objects after it on that stream (draft-ietf-moq-transport-19 §11.4.3). It is abandoned.
    pub fn cancel<Q: DropQueue>(&mut self, session: &mut MoqTransportSession<Q>, t: &mut impl Transport, alias: TrackAlias, location: Location) {
        if let Some(filling) = self.in_progress.iter().position(|&(filling, _)| filling == location) {
            debug!("track {alias}: {location:?} is no longer wanted, its stream is stopped");
            self.in_progress.swap_remove(filling);
            session.cancel_recv_obj(alias, location, t);
            self.abandoned.push(location);
        }
    }

    /// Gives up the objects still arriving, e.g. as the subscription is dropped: they are abandoned.
    pub fn abandon(&mut self) {
        self.abandoned.extend(self.in_progress.drain(..).map(|(location, _)| location));
    }

    /// Reads everything available on the subscription `alias` into `cache`, objects received at `now`.
    /// - passes until nothing changes: a finished object can expose the next header of its stream
    pub fn read<Q: DropQueue>(
        &mut self,
        session: &mut MoqTransportSession<Q>,
        t: &mut impl Transport,
        alias: TrackAlias,
        cache: &mut ObjectCache,
        now: Timestamp,
        on_received: &mut dyn FnMut(Received),
    ) -> Read {
        let mut read = Read::default();
        loop {
            let (headers, ended) = self.read_headers(session, t, alias, cache, now, on_received);
            read.progress |= headers.progress;
            read.ended = ended;
            if read.ended.is_some() {
                break;
            }
            let payloads = self.read_payloads(session, t, alias, cache, now);
            read.progress |= payloads.progress;
            if !(headers.advanced || payloads.advanced) {
                break;
            }
        }
        if read.ended.is_none() && session.recv_track_fully_done(alias) {
            read.ended = Some(PublishDoneStatus::TrackEnded);
        }
        if read.ended.is_some() {
            self.abandon();
        }
        read
    }

    /// Begins every object whose header is available. The PUBLISH_DONE status if the subscription can't go on.
    fn read_headers<Q: DropQueue>(
        &mut self,
        session: &mut MoqTransportSession<Q>,
        t: &mut impl Transport,
        alias: TrackAlias,
        cache: &mut ObjectCache,
        now: Timestamp,
        on_received: &mut dyn FnMut(Received),
    ) -> (Pass, Option<PublishDoneStatus>) {
        let mut pass = Pass::default();
        loop {
            match session.recv_new_obj_hdr(alias, t) {
                Ok(RecvObjHdr::Header { location, subgroup_id, publisher_priority, end_of_group, header }) => {
                    let payload_len = header.payload_len();
                    let object = NewObject { location, subgroup_id, publisher_priority, end_of_subgroup: false, datagram: false, properties: header.properties().clone(), payload_len, received_at: now };
                    match begin_or_join(cache, object) {
                        Ok(()) => {
                            if end_of_group {
                                cache.mark_end_of_group(location);
                            }
                            // cached as received (draft-ietf-moq-transport-18 §11.2.1.1)
                            if let Some(status) = header.status()
                                && let Some(mut object) = cache.find_mut(location)
                            {
                                object.set_status(status);
                            }
                            self.in_progress.push((location, payload_len));
                            pass.advanced = true;
                            on_received(Received::Object { location, payload_len });
                        }
                        // nothing to read it into, its stream is not left hanging
                        Err(JoinError::CacheFull) => {
                            debug!("track {alias}: {location:?} of {payload_len} bytes does not fit the cache, its stream is stopped");
                            session.cancel_recv_obj(alias, location, t);
                            on_received(Received::Refused(location));
                        }
                        Err(JoinError::Mismatch) => return (pass, Some(self.malformed(alias, location))),
                    }
                }
                // the "no more coming" a serving needs to end its own copy of the Subgroup
                Ok(RecvObjHdr::SubgroupFinished { location, .. }) => {
                    cache.mark_end_of_subgroup(location);
                    pass.progress = true;
                }
                Ok(RecvObjHdr::SubgroupReset { location, .. }) => {
                    cache.mark_subgroup_reset(location);
                    pass.progress = true;
                }
                Ok(RecvObjHdr::Datagram { location, publisher_priority, end_of_group, status, properties, payload }) => {
                    match put_datagram(cache, location, publisher_priority, end_of_group, status, properties, &payload, now) {
                        Ok(()) => {
                            note_completed(cache, location, now);
                            pass.progress = true;
                            pass.advanced = true;
                            on_received(Received::Object { location, payload_len: payload.len() });
                        }
                        Err(JoinError::CacheFull) => on_received(Received::Refused(location)),
                        Err(JoinError::Mismatch) => return (pass, Some(self.malformed(alias, location))),
                    }
                }
                // no new objects; open ones are still read
                Err(Error::Done | Error::Fin) => return (pass, None),
                // draft-ietf-moq-transport-19 §9.1/§2.4.2: a relay that detects a malformed track must stop relaying it
                Err(Error::MalformedTrack) => {
                    error!("malformed track {alias}: ending its subscription");
                    return (pass, Some(PublishDoneStatus::MalformedTrack));
                }
                Err(e) => {
                    error!("track {alias}: {e:?}");
                    return (pass, None);
                }
            }
        }
    }

    /// A duplicate of `location` differs from the cached Object: the track is malformed
    /// (draft-ietf-moq-transport-19 §9.1).
    fn malformed(&self, alias: TrackAlias, location: Location) -> PublishDoneStatus {
        error!("malformed track {alias}: {location:?} differs from the object cached, ending its subscription");
        PublishDoneStatus::MalformedTrack
    }

    /// Reads whatever payload arrived for every object begun.
    fn read_payloads<Q: DropQueue>(&mut self, session: &mut MoqTransportSession<Q>, t: &mut impl Transport, alias: TrackAlias, cache: &mut ObjectCache, now: Timestamp) -> Pass {
        let mut pass = Pass::default();
        let mut scratch = [0u8; RECV_CHUNK];
        let mut i = 0;
        while i < self.in_progress.len() {
            let (location, payload_len) = self.in_progress[i];
            let received = session.obj_pld_received(alias, location).unwrap_or(0);
            if received >= payload_len {
                // e.g. without payload
                note_completed(cache, location, now);
                self.in_progress.swap_remove(i);
                continue;
            }
            let chunk = &mut scratch[..(payload_len - received).min(RECV_CHUNK)];
            match session.recv_obj_pld(alias, location, chunk, t) {
                Ok(n) if n > 0 => {
                    fold(cache, location, received + n, &chunk[..n]);
                    pass.progress = true;
                    pass.advanced = true;
                    if received + n >= payload_len {
                        note_completed(cache, location, now);
                        self.in_progress.swap_remove(i);
                        continue;
                    }
                }
                Ok(_) | Err(Error::Done) => {}
                // reset mid-object, nothing left to finish it from this source
                Err(e) => {
                    debug!("track {alias}: {location:?} was reset after {received} of {payload_len} bytes: {e:?}");
                    self.in_progress.swap_remove(i);
                    self.abandoned.push(location);
                    pass.progress = true;
                    pass.advanced = true;
                    continue;
                }
            }
            i += 1;
        }
        pass
    }
}

/// Notes when `location` got complete, for a jitter buffer.
fn note_completed(cache: &mut ObjectCache, location: Location, now: Timestamp) {
    if let Some(mut object) = cache.find_mut(location) {
        object.note_completed(now);
    }
}

/// Cancels the partly received `location` nobody fills any more, whether it did: who serves it then resets the
/// streams sending it. The caller makes sure no other intake of the cache [`Intake::is_filling`] it.
pub fn cancel_abandoned(cache: &mut ObjectCache, location: Location) -> bool {
    let Some(mut object) = cache.find_mut(location) else { return false };
    if object.state() != ObjectState::Progressing {
        return false;
    }
    object.cancel();
    true
}

#[cfg(test)]
mod tests {
    use std::vec::Vec;

    use moq_core::test_utils::{init_mock_pipe, subscribed_track, MockPipe};
    use moq_core::wire::object::ObjectStatus;
    use moq_core::wire::{KeyValuePairs, MOQ_VERSION_DRAFT_16};
    use moq_core::{Config, OutgoingDatagram, OutgoingObject};

    use super::*;

    fn loc(group: u64, object: u64) -> Location {
        Location { group, object }
    }

    fn setup() -> (MockPipe, TrackAlias, ObjectCache) {
        let mut p = init_mock_pipe(Config::pinned(MOQ_VERSION_DRAFT_16));
        let alias = subscribed_track(&mut p);
        (p, alias, ObjectCache::new(4, 64, 64))
    }

    /// An object on the subgroup `subgroup` of its group, `sent` of its `len` bytes.
    fn send(p: &mut MockPipe, alias: TrackAlias, location: Location, subgroup: u64, payload: &[u8], len: usize) {
        p.server.send_obj_hdr(alias, OutgoingObject::new(location, subgroup, len), &mut p.server_t).unwrap();
        p.server.send_obj_pld(alias, location, payload, &mut p.server_t).unwrap();
    }

    /// Delivers what was sent and reads it: what was received.
    fn deliver(p: &mut MockPipe, alias: TrackAlias, intake: &mut Intake, cache: &mut ObjectCache) -> (Read, Vec<Received>) {
        p.advance();
        let mut received = Vec::new();
        let read = intake.read(&mut p.client, &mut p.client_t, alias, cache, p.now, &mut |object| received.push(object));
        (read, received)
    }

    /// A partial object must not keep a complete one on a later stream out of the cache.
    #[test]
    fn a_complete_object_is_not_held_back_by_a_partial_one() {
        let (mut p, alias, mut cache) = setup();
        let mut intake = Intake::new();
        let (partial, complete) = (loc(0, 0), loc(1, 0));
        send(&mut p, alias, partial, 0, b"abcd", 8);
        send(&mut p, alias, complete, 0, b"xyz", 3);

        let (read, received) = deliver(&mut p, alias, &mut intake, &mut cache);
        assert!(read.progress && read.ended.is_none());
        assert_eq!(received, [Received::Object { location: partial, payload_len: 8 }, Received::Object { location: complete, payload_len: 3 }]);
        assert_eq!(cache.find(complete).unwrap().state(), ObjectState::Completed);
        assert_eq!(cache.find(partial).unwrap().state(), ObjectState::Progressing);
        assert_eq!(intake.in_progress, [(partial, 8)]);

        p.server.send_obj_pld(alias, partial, b"efgh", &mut p.server_t).unwrap();
        deliver(&mut p, alias, &mut intake, &mut cache);
        assert_eq!(cache.find(partial).unwrap().readable_from(0), b"abcdefgh");
        assert!(intake.in_progress.is_empty() && intake.take_abandoned().is_empty());
    }

    /// Two objects of one subgroup arrive in one read of the transport: the second header is only found after
    /// the first payload is taken.
    #[test]
    fn every_object_a_stream_has_is_read_at_once() {
        let (mut p, alias, mut cache) = setup();
        send(&mut p, alias, loc(0, 0), 0, b"a", 1);
        send(&mut p, alias, loc(0, 1), 0, b"b", 1);
        deliver(&mut p, alias, &mut Intake::new(), &mut cache);
        assert_eq!(cache.find(loc(0, 0)).unwrap().readable_from(0), b"a");
        assert_eq!(cache.find(loc(0, 1)).unwrap().readable_from(0), b"b");
    }

    /// How a subgroup and its group end is cached as received (draft-ietf-moq-transport-18 §11.4.2): END_OF_GROUP
    /// is the Subgroup header's, not whether an Object ends its Subgroup.
    #[test]
    fn the_ends_of_subgroup_and_group_are_cached_as_received() {
        for end_of_group in [false, true] {
            let (mut p, alias, mut cache) = setup();
            let object = OutgoingObject { end_of_group, ..OutgoingObject::new(loc(0, 0), 0, 1) };
            p.server.send_obj_hdr(alias, object, &mut p.server_t).unwrap();
            p.server.send_obj_pld(alias, loc(0, 0), b"a", &mut p.server_t).unwrap();
            p.server.fin_send_subgroup(alias, 0, 0, &mut p.server_t);
            deliver(&mut p, alias, &mut Intake::new(), &mut cache);
            let object = cache.find(loc(0, 0)).unwrap();
            assert!(object.end_of_subgroup());
            assert_eq!(object.end_of_group(), end_of_group);
        }
    }

    /// An object without payload is cached with its status (draft-ietf-moq-transport-18 §11.2.1.1).
    #[test]
    fn the_status_of_an_object_is_cached() {
        use moq_core::Transport;
        let (mut p, alias, mut cache) = setup();
        assert!(alias.0 < 64, "single byte varint");
        let stream_id = p.server_t.open_uni_stream().unwrap();
        // header | object id, extensions length, payload length 0, status
        p.server_t.send_stream(stream_id, &[0x15, alias.0 as u8, 0, 0, 0, 0, 0, 0, 0x3], false).unwrap();
        deliver(&mut p, alias, &mut Intake::new(), &mut cache);
        assert_eq!(cache.find(loc(0, 0)).map(|object| object.status()), Some(ObjectStatus::EndOfGroup));
    }

    #[test]
    fn a_datagram_is_cached_whole_with_when_it_was_received() {
        let (mut p, alias, mut cache) = setup();
        let properties = KeyValuePairs::new();
        let datagram = OutgoingDatagram { location: loc(0, 0), publisher_priority: 0, end_of_group: false, status: ObjectStatus::Normal, properties: &properties, received_at: None, payload: b"abc" };
        p.server.send_datagram_obj(alias, datagram, &mut p.server_t).unwrap();
        let (_, received) = deliver(&mut p, alias, &mut Intake::new(), &mut cache);
        assert_eq!(received, [Received::Object { location: loc(0, 0), payload_len: 3 }]);
        let object = cache.find(loc(0, 0)).unwrap();
        assert!(object.datagram());
        assert_eq!((object.readable_from(0), object.received_at()), (&b"abc"[..], p.now));
    }

    /// An object larger than the cache allows: its stream is canceled, the subscription goes on.
    #[test]
    fn an_object_the_cache_cannot_take_is_refused() {
        let (mut p, alias, mut cache) = setup();
        let mut intake = Intake::new();
        send(&mut p, alias, loc(0, 0), 0, &[0; 10], 65);
        send(&mut p, alias, loc(1, 0), 0, b"a", 1);
        let (read, received) = deliver(&mut p, alias, &mut intake, &mut cache);
        assert_eq!(received, [Received::Refused(loc(0, 0)), Received::Object { location: loc(1, 0), payload_len: 1 }]);
        assert!(read.ended.is_none() && cache.find(loc(0, 0)).is_none() && intake.in_progress.is_empty());
    }

    /// Two subscriptions of a track fill one cache, e.g. on two paths.
    #[test]
    fn a_second_source_joins_an_object_and_a_differing_one_ends_as_malformed() {
        let (mut p, alias, mut cache) = setup();
        send(&mut p, alias, loc(0, 0), 0, b"ab", 4);
        deliver(&mut p, alias, &mut Intake::new(), &mut cache);

        // the same object from another source, further along
        let (mut other, other_alias, _) = setup();
        let mut joining = Intake::new();
        send(&mut other, other_alias, loc(0, 0), 0, b"abcd", 4);
        let (read, _) = deliver(&mut other, other_alias, &mut joining, &mut cache);
        assert!(read.ended.is_none());
        assert_eq!(cache.find(loc(0, 0)).unwrap().readable_from(0), b"abcd");

        // a source that disagrees on it (draft-ietf-moq-transport-19 §9.1)
        let (mut differing, differing_alias, _) = setup();
        send(&mut differing, differing_alias, loc(0, 0), 0, b"abcde", 5);
        let (read, _) = deliver(&mut differing, differing_alias, &mut Intake::new(), &mut cache);
        assert_eq!(read.ended, Some(PublishDoneStatus::MalformedTrack));
    }

    /// The player skipped an object still arriving: its stream is canceled, the sender stops sending it.
    #[test]
    fn a_canceled_object_is_no_longer_received() {
        let (mut p, alias, mut cache) = setup();
        let mut intake = Intake::new();
        send(&mut p, alias, loc(0, 0), 0, b"ab", 4);
        deliver(&mut p, alias, &mut intake, &mut cache);
        intake.cancel(&mut p.client, &mut p.client_t, alias, loc(0, 0));
        assert_eq!(intake.take_abandoned(), [loc(0, 0)]);
        // its stream is stopped and retired: what still arrives on it is not read
        assert_eq!(p.client.obj_pld_received(alias, loc(0, 0)), None);
        p.server.send_obj_pld(alias, loc(0, 0), b"cd", &mut p.server_t).unwrap();
        deliver(&mut p, alias, &mut intake, &mut cache);
        assert_eq!(cache.find(loc(0, 0)).unwrap().readable_from(0), b"ab");
    }

    #[test]
    fn when_an_object_got_complete_is_noted() {
        let (mut p, alias, mut cache) = setup();
        let mut intake = Intake::new();
        send(&mut p, alias, loc(0, 0), 0, b"ab", 4);
        deliver(&mut p, alias, &mut intake, &mut cache);
        assert_eq!(cache.find(loc(0, 0)).unwrap().completed_at(), None);
        p.now += core::time::Duration::from_millis(30);
        p.server.send_obj_pld(alias, loc(0, 0), b"cd", &mut p.server_t).unwrap();
        deliver(&mut p, alias, &mut intake, &mut cache);
        let object = cache.find(loc(0, 0)).unwrap();
        assert_eq!(object.completed_at().map(|at| at.saturating_duration_since(object.received_at()).as_millis()), Some(30));
    }

    /// A subgroup reset mid-object: the object is abandoned, and canceled unless another source fills it.
    #[test]
    fn an_object_reset_mid_payload_is_abandoned() {
        let (mut p, alias, mut cache) = setup();
        let mut intake = Intake::new();
        send(&mut p, alias, loc(0, 0), 0, b"ab", 4);
        deliver(&mut p, alias, &mut intake, &mut cache);
        p.server.cancel_send_obj(alias, loc(0, 0), moq_core::wire::ResetCode::Canceled, &mut p.server_t);
        deliver(&mut p, alias, &mut intake, &mut cache);
        assert_eq!(intake.take_abandoned(), [loc(0, 0)]);
        assert!(!intake.is_filling(loc(0, 0)));
        assert!(cancel_abandoned(&mut cache, loc(0, 0)));
        assert_eq!(cache.find(loc(0, 0)).unwrap().state(), ObjectState::Canceled);
        assert!(!cancel_abandoned(&mut cache, loc(0, 0)), "once");
    }
}
