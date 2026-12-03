//! FETCH (draft-ietf-moq-transport-19 §10.12): a range of a track on one stream, served from a cache and read
//! into one.

use alloc::collections::VecDeque;
use alloc::vec::Vec;

use moq_core::wire::control_message::FetchRange;
use moq_core::wire::fetch::{FetchEntry, FetchObject};
use moq_core::wire::object::ObjectStatus;
use moq_core::wire::{GroupOrder, Location, RequestErrorCode, Version};
use moq_core::{DropQueue, Error, FetchOk, FetchResponse, Fetching, MoqTransportSession, Timestamp, Transport};
use moq_object_cache::{begin_or_join, fold, CachedObjectRef, JoinError, NewObject, ObjectCache, ObjectState};

/// Largest payload read per `recv_fetch_pld` call.
const RECV_CHUNK: usize = 16 * 1024;

/// What a FETCH served from a cache sends next.
#[derive(Clone, Copy)]
enum Served {
    Object(Location),
    /// The Objects up to this Location, inclusive, are of unknown status
    /// (draft-ietf-moq-transport-18 §11.4.4.2).
    Unknown(Location),
}

impl Served {
    /// Where the unknown status it stands for ends: an object that `servable` no longer finds is unknown too.
    fn unknown_until<'a>(self, servable: impl Fn(Location) -> Option<CachedObjectRef<'a>>) -> Option<Location> {
        match self {
            Self::Unknown(location) => Some(location),
            Self::Object(location) => servable(location).is_none().then_some(location),
        }
    }
}

/// Answers a FETCH from a cache: the objects of its range that the cache holds, in its order, on its stream.
/// - an object still arriving is sent as it arrives
/// - of unknown status is what the cache no longer or not yet holds of the range, an object whose reception was
///   canceled, and one past the track's MAX_CACHE_DURATION, which MUST NOT be served any more
///   (draft-ietf-moq-transport-19 §12.3)
/// - a gap in the stream says its objects don't exist (§10.12), so unknown ones are never just left out: they
///   are told as a range, or where the stream can't, it is reset as [`FetchProgress::UnknownStatus`]; before
///   draft 16 the FETCH is refused
pub struct FetchServing {
    /// the cached objects of the range, in the fetch's order
    pending: VecDeque<Served>,
    /// the object whose payload is sent, and how much of it was
    sending: Option<(Location, usize)>,
    /// whether unknown ranges can be told: draft 16 on
    unknown_ranges: bool,
}

/// Why a FETCH is not answered from a cache.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FetchRefusal {
    /// Nothing is published from the start of the range on (draft-ietf-moq-transport-19 §10.12.2, §10.13).
    InvalidRange,
    /// Drafts before 16 have no way to tell objects of unknown status in a stream (draft-ietf-moq-transport-15
    /// §9.16, draft-ietf-moq-transport-14 §9.16).
    UnknownStatus,
}

impl FetchRefusal {
    /// What the FETCH is rejected with in `version`: draft 14 has no code for unknown objects.
    pub fn code(self, version: Version) -> RequestErrorCode {
        match self {
            Self::InvalidRange => RequestErrorCode::InvalidRange,
            Self::UnknownStatus if version.draft() == 15 => RequestErrorCode::UNKNOWN_STATUS_IN_RANGE_DRAFT_15,
            Self::UnknownStatus => RequestErrorCode::InternalError,
        }
    }
}

/// The object at `location` if a FETCH may serve it, else its status is unknown.
/// - `expired_before`: objects received before it are past the track's MAX_CACHE_DURATION
fn servable(cache: &ObjectCache, location: Location, expired_before: Option<Timestamp>) -> Option<CachedObjectRef<'_>> {
    cache.find(location).filter(|object| object.state() != ObjectState::Canceled && expired_before.is_none_or(|expired_before| object.received_at() >= expired_before))
}

/// The cached objects of `range` before `until` in ascending order, before each, and before `until`, the run of
/// Locations of unknown status: those that `ObjectCache::first_possible` doesn't rule out (draft-ietf-moq-transport-19
/// §2.1).
fn ascending(cache: &ObjectCache, range: FetchRange, until: Location) -> Vec<Served> {
    let mut served = Vec::new();
    let mut possible = range.start;
    let unknown_before = |served: &mut Vec<Served>, possible: Location, location: Location| {
        if cache.first_possible(possible) < location {
            served.extend(location.prev().map(Served::Unknown));
        }
    };
    for object in cache.objects_after(None).filter(|object| range.contains(object.location()) && object.location() < until) {
        let location = object.location();
        unknown_before(&mut served, possible, location);
        if object.status() == ObjectStatus::Normal {
            served.push(Served::Object(location));
        }
        possible = location.next();
    }
    unknown_before(&mut served, possible, until);
    served
}

/// [`ascending`] in the order of a descending fetch, Groups from the highest, Objects ascending within one. An End of
/// Range covers the Locations between the prior entry and its own (draft-ietf-moq-transport-19 §11.4.4.2), read in
/// that order: before a Group's first object it also covers the rest of the prior entry's Group and the Groups between.
fn descending(cache: &ObjectCache, range: FetchRange, until: Location) -> Vec<Served> {
    let start = |group: u64| Location { group, object: 0 };
    // whether an object may exist from `from` up to before `to`
    let possible = |from: Location, to: Location| from < to && cache.first_possible(from) < to;
    // whether one may exist after `prior` in its Group
    let rest_of_group = |prior: Location| possible(prior.next(), start(prior.group.saturating_add(1)).min(until));
    let cached: Vec<(Location, bool)> = cache.objects_after(None)
        .filter(|object| range.contains(object.location()) && object.location() < until)
        .map(|object| (object.location(), object.status() == ObjectStatus::Normal))
        .collect();
    let mut served = Vec::new();
    let mut prior: Option<Location> = None;
    for group in cached.chunk_by(|a, b| a.0.group == b.0.group).rev() {
        let first = group[0].0;
        // the Groups above it up to the prior entry's, and its Objects before the first
        let groups_above = match prior {
            None => possible(start(first.group.saturating_add(1)), until),
            Some(prior) => rest_of_group(prior) || possible(start(first.group.saturating_add(1)), start(prior.group)),
        };
        if groups_above || possible(start(first.group).max(range.start), first) {
            let before = first.object.checked_sub(1).map(|object| Location { object, ..first });
            served.extend(before.or_else(|| start(first.group.saturating_add(2)).prev()).map(Served::Unknown));
        }
        for (i, &(location, normal)) in group.iter().enumerate() {
            if i > 0 && possible(group[i - 1].0.next(), location) {
                served.extend(location.prev().map(Served::Unknown));
            }
            if normal {
                served.push(Served::Object(location));
            }
        }
        prior = Some(group[group.len() - 1].0);
    }
    let unknown_below = match prior {
        None => possible(range.start, until),
        Some(prior) => rest_of_group(prior) || possible(range.start, start(prior.group)),
    };
    if unknown_below {
        served.extend(start(range.start.group.saturating_add(1)).prev().map(Served::Unknown));
    }
    served
}

/// How far a [`FetchServing::send`] got.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FetchProgress {
    /// The stream takes no more now, or an object is still arriving: to be called again.
    Blocked,
    /// All of it is sent: `MoqTransportSession::finish_fetch` ends the stream.
    Finished,
    /// An object was evicted or canceled mid-payload, or the subscriber canceled: dropping the response resets
    /// the stream.
    Failed,
    /// Objects of unknown status that the stream can't tell as a range: `MoqTransportSession::reset_fetch_as_unknown`
    /// resets the stream.
    /// - from draft 18 those after an object of their group, an End of Range names a later group
    /// - those of drafts before 16
    UnknownStatus,
}

impl FetchServing {
    /// Whether `cache` knows the status of every object of `range`: a relay confirms the others upstream
    /// (draft-ietf-moq-transport-19 §10.12).
    /// - `expired_before`: objects received before it are past the track's MAX_CACHE_DURATION
    pub fn knows(cache: &ObjectCache, range: FetchRange, expired_before: Option<Timestamp>) -> bool {
        ascending(cache, range, range.until()).into_iter().all(|served| matches!(served, Served::Object(location) if servable(cache, location, expired_before).is_some()))
    }

    /// What `cache` has of `range` for a FETCH in `group_order` of a session of `version`, with the FETCH_OK for it.
    /// - `expired_before`: objects received before it are past the track's MAX_CACHE_DURATION
    pub fn new(cache: &ObjectCache, range: FetchRange, group_order: GroupOrder, version: Version, expired_before: Option<Timestamp>) -> Result<(Self, FetchOk), FetchRefusal> {
        let largest = cache.latest().map(|object| object.location()).filter(|&largest| largest >= range.start).ok_or(FetchRefusal::InvalidRange)?;
        if version.draft() < 16 && !Self::knows(cache, range, expired_before) {
            return Err(FetchRefusal::UnknownStatus);
        }
        // after the latest object nothing is published yet
        let until = range.until().min(largest.next());
        let objects = match group_order {
            GroupOrder::Ascending => ascending(cache, range, until),
            GroupOrder::Descending => descending(cache, range, until),
        };
        let ok = FetchOk { end_of_track: false, end_location: range.end_location(largest), group_order };
        Ok((Self { pending: objects.into(), sending: None, unknown_ranges: version.draft() >= 16 }, ok))
    }

    /// Writes to the fetch stream of `response` as far as it takes.
    /// - `expired_before`: objects received before it are past the track's MAX_CACHE_DURATION
    pub fn send<Q: DropQueue>(&mut self, cache: &ObjectCache, expired_before: Option<Timestamp>, session: &mut MoqTransportSession<Q>, t: &mut impl Transport, response: &FetchResponse<Q>) -> FetchProgress {
        let servable = |location| servable(cache, location, expired_before);
        loop {
            if let Some((location, sent)) = self.sending {
                // evicted or canceled mid-payload
                let Some(object) = cache.find(location).filter(|object| object.state() != ObjectState::Canceled) else { return FetchProgress::Failed };
                if sent == object.payload_len() {
                    self.sending = None;
                    continue;
                }
                let readable = object.readable_from(sent);
                if readable.is_empty() {
                    return FetchProgress::Blocked;
                }
                match session.send_fetch_pld(response, readable, t) {
                    Ok(n) => self.sending = Some((location, sent + n)),
                    Err(Error::Done) => return FetchProgress::Blocked,
                    // the subscriber canceled
                    Err(_) => return FetchProgress::Failed,
                }
                continue;
            }
            // evicted, canceled or expired before they were begun: a run of them is told as one range
            let mut unknown_until = None;
            while let Some(until) = self.pending.front().and_then(|next| next.unknown_until(servable)) {
                unknown_until = Some(until);
                self.pending.pop_front();
            }
            if let Some(until) = unknown_until {
                self.pending.push_front(Served::Unknown(until));
            }
            let Some(&next) = self.pending.front() else { return FetchProgress::Finished };
            let (entry, object) = match next {
                Served::Unknown(_) if !self.unknown_ranges => return FetchProgress::UnknownStatus,
                Served::Unknown(location) => (FetchEntry::EndOfRange { location, unknown: true }, None),
                Served::Object(location) => {
                    let Some(object) = servable(location) else { return FetchProgress::Failed };
                    let object = FetchObject {
                        location,
                        subgroup_id: (!object.datagram()).then(|| object.subgroup_id()),
                        publisher_priority: object.publisher_priority(),
                        properties: object.properties().clone(),
                        payload_len: object.payload_len(),
                        status: ObjectStatus::Normal,
                    };
                    (FetchEntry::Object(object), Some(location))
                }
            };
            match session.send_fetch_entry(response, &entry, t) {
                Ok(()) => {
                    self.pending.pop_front();
                    self.sending = object.map(|location| (location, 0));
                }
                Err(Error::Done) => return FetchProgress::Blocked,
                Err(Error::Wire(moq_core::wire::Error::Unencodable(_))) if object.is_none() => return FetchProgress::UnknownStatus,
                Err(_) => return FetchProgress::Failed,
            }
        }
    }
}

/// Reads the objects of a FETCH of ours into a cache, next to what a subscription fills.
pub struct FetchIntake {
    /// Where the fetched range ends, exclusive: its Groups before this one are complete.
    until: Location,
    /// The object whose payload is read: its length, and how much of it was read.
    reading: Option<(Location, usize, usize)>,
    /// The last Object fetched of each Subgroup, by Group and Subgroup ID.
    last_of_subgroup: Vec<((u64, u64), Location)>,
    /// The last entry read, see `absent_after_prior`.
    prior: Option<Location>,
    /// An entry came before the prior one: Groups in descending order.
    descending: bool,
}

/// What one [`FetchIntake::read`] did.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct FetchRead {
    /// Something was read into the cache.
    pub progress: bool,
    /// The fetch stream ended or failed: nothing more comes.
    pub ended: bool,
    /// An object differs from the one cached already: the track is malformed (draft-ietf-moq-transport-19 §9.1), the
    /// fetch is ended, nothing of it written into that object.
    pub malformed: bool,
}

impl FetchIntake {
    /// For a FETCH of the objects before `until`.
    pub fn new(until: Location) -> Self {
        Self { until, reading: None, last_of_subgroup: Vec::new(), prior: None, descending: false }
    }

    /// Nothing exists after the prior entry up to before `end`: a gap in the fetch stream (draft-ietf-moq-transport-19
    /// §10.12). In descending order only within a Group, `mark_absent` ignores what isn't after the prior entry.
    fn absent_after_prior(&self, cache: &mut ObjectCache, end: Location) {
        if let Some(prior) = self.prior {
            cache.mark_absent(prior.next(), end);
        }
    }

    fn note_entry(&mut self, location: Location) {
        self.descending |= self.prior.is_some_and(|prior| location < prior);
        self.prior = Some(location);
    }

    /// Where the fetched range ends, exclusive.
    pub fn until(&self) -> Location {
        self.until
    }

    /// The object whose payload is read now: to give up if the fetch is, see `moq_object_cache::abandon`.
    pub fn take_reading(&mut self) -> Option<Location> {
        self.reading.take().map(|(location, ..)| location)
    }

    /// Reads what arrived on the stream of `fetch`, once it was accepted, into `cache`, objects received at `now`.
    pub fn read<Q: DropQueue>(&mut self, session: &mut MoqTransportSession<Q>, t: &mut impl Transport, fetch: &Fetching<Q>, cache: &mut ObjectCache, now: Timestamp) -> FetchRead {
        let mut progress = false;
        let mut malformed = false;
        let mut scratch = [0u8; RECV_CHUNK];
        let ended = loop {
            if let Some((location, payload_len, received)) = self.reading {
                if received >= payload_len {
                    if let Some(mut object) = cache.find_mut(location) {
                        object.note_completed(now);
                    }
                    self.reading = None;
                    continue;
                }
                let chunk = &mut scratch[..(payload_len - received).min(RECV_CHUNK)];
                match session.recv_fetch_pld(fetch, chunk, t) {
                    Ok(n) => {
                        fold(cache, location, received + n, &chunk[..n]);
                        self.reading = Some((location, payload_len, received + n));
                        progress = true;
                    }
                    Err(Error::Done) => break false,
                    Err(_) => break true,
                }
                continue;
            }
            match session.recv_fetch_entry(fetch, t) {
                Ok(FetchEntry::Object(FetchObject { location, subgroup_id, publisher_priority, properties, payload_len, status })) => {
                    self.absent_after_prior(cache, location);
                    self.note_entry(location);
                    let (datagram, subgroup_id) = (subgroup_id.is_none(), subgroup_id.unwrap_or(0));
                    let object = NewObject { location, subgroup_id, publisher_priority, end_of_subgroup: false, datagram, properties, payload_len, received_at: now };
                    match begin_or_join(cache, object) {
                        Ok(()) => if let Some(mut cached) = cache.find_mut(location).filter(|_| status != ObjectStatus::Normal) {
                            cached.set_status(status);
                        },
                        Err(JoinError::Mismatch) => {
                            malformed = true;
                            break true;
                        }
                        // the cache can't take it: its payload is read and dropped by `fold`
                        Err(_) => {}
                    }
                    match self.last_of_subgroup.iter_mut().find(|(subgroup, _)| *subgroup == (location.group, subgroup_id)) {
                        Some((_, last)) => *last = (*last).max(location),
                        None => self.last_of_subgroup.push(((location.group, subgroup_id), location)),
                    }
                    self.reading = Some((location, payload_len, 0));
                    progress = true;
                }
                // the objects after the prior entry up to `location` don't exist, or are of unknown status
                Ok(FetchEntry::EndOfRange { location, unknown }) => {
                    if !unknown {
                        self.absent_after_prior(cache, location.next());
                    }
                    self.note_entry(location);
                }
                Err(Error::Done) => break false,
                Err(Error::Fin) => {
                    // in ascending order the range is complete: nothing exists after the last entry. Not an END_OF_GROUP:
                    // a Group's final Object stays unknown by a gap in a FETCH (draft-ietf-moq-transport-19 §2.4.2)
                    if !self.descending {
                        self.absent_after_prior(cache, self.until);
                    }
                    // the Subgroups of Groups before `until` end with what was fetched of them, so their streams to
                    // subscribers end
                    // TODO a FIN claims the Subgroup's final Object, which a FETCH doesn't tell (draft-ietf-moq-transport-19
                    //  §2.4.2); reset the streams instead once RESET_STREAM_AT keeps what was sent reliable
                    for &((group, _), location) in &self.last_of_subgroup {
                        if group < self.until.group {
                            cache.mark_end_of_subgroup(location);
                        }
                    }
                    progress = true;
                    break true;
                }
                Err(_) => break true,
            }
        };
        FetchRead { progress, ended, malformed }
    }
}

#[cfg(test)]
mod tests {
    use std::vec::Vec;

    use moq_core::test_utils::{init_mock_pipe, next_request, subscribed_track, MockPipe};
    use moq_core::wire::control_message::FetchKind;
    use moq_core::wire::MOQ_VERSION_DRAFT_16;
    use moq_core::{Config, Event, FetchOptions, IncomingRequest};

    use super::*;

    fn loc(group: u64, object: u64) -> Location {
        Location { group, object }
    }

    fn put(cache: &mut ObjectCache, location: Location, payload: &[u8]) {
        put_at(cache, location, payload, Timestamp::default());
    }

    fn put_at(cache: &mut ObjectCache, location: Location, payload: &[u8], received_at: Timestamp) {
        begin_or_join(cache, NewObject::new(location, payload.len(), received_at)).unwrap();
        fold(cache, location, payload.len(), payload);
    }

    /// The client fetches `range` of the server's `cache`: what arrives in its own, as (location, payload).
    fn fetch(cache: &mut ObjectCache, range: FetchRange) -> Option<Vec<(Location, Vec<u8>)>> {
        fetch_unexpired(cache, range, None)
    }

    fn fetch_unexpired(cache: &mut ObjectCache, range: FetchRange, expired_before: Option<Timestamp>) -> Option<Vec<(Location, Vec<u8>)>> {
        let mut p: MockPipe = init_mock_pipe(Config::pinned(MOQ_VERSION_DRAFT_16));
        subscribed_track(&mut p);
        let kind = FetchKind::Standalone { namespace_trackname: "n1--t1".parse().unwrap(), range };
        let fetching = p.client.fetch(kind, FetchOptions::default(), &mut p.client_t).unwrap();
        p.advance();
        let Some(IncomingRequest::Fetch(request)) = next_request(&mut p.server) else { panic!("a FETCH") };
        let Some((mut serving, ok)) = FetchServing::new(cache, range, GroupOrder::Ascending, MOQ_VERSION_DRAFT_16, expired_before).ok() else {
            p.server.reject_request(request, moq_core::wire::RequestErrorCode::InvalidRange, &mut p.server_t).unwrap();
            return None;
        };
        let response = p.server.accept_request(request, ok, &mut p.server_t).unwrap();
        p.advance();
        let accepted = core::iter::from_fn(|| p.client.next_event()).any(|event| matches!(event, Event::FetchOk { .. }));
        assert!(accepted);

        let mut received = ObjectCache::new(16, 64, 64);
        let mut intake = FetchIntake::new(range.end);
        // an object still arriving at the server is completed while it is fetched
        for round in 0..4 {
            let progress = serving.send(cache, expired_before, &mut p.server, &mut p.server_t, &response);
            if round == 0 {
                for object in cache.objects_after(None).filter(|object| object.state() == ObjectState::Progressing).map(|object| object.location()).collect::<Vec<_>>() {
                    let len = cache.find(object).unwrap().payload_len();
                    fold(cache, object, len, &[b'z'; 8][..len]);
                }
            }
            if progress == FetchProgress::Finished {
                break;
            }
        }
        p.server.finish_fetch(response, &mut p.server_t).unwrap();
        p.advance();
        let read = intake.read(&mut p.client, &mut p.client_t, &fetching, &mut received, p.now);
        assert!(read.progress && read.ended);
        Some(received.objects_after(None).map(|object| (object.location(), object.readable_from(0).to_vec())).collect())
    }

    #[test]
    fn a_fetch_gets_the_objects_of_its_range_from_the_cache() {
        let mut cache = ObjectCache::new(8, 64, 64);
        for (location, payload) in [(loc(0, 0), b"a"), (loc(0, 1), b"b"), (loc(1, 0), b"c"), (loc(2, 0), b"d")] {
            put(&mut cache, location, payload);
        }
        let range = FetchRange { start: loc(0, 1), end: loc(1, 0) };
        assert_eq!(fetch(&mut cache, range), Some(Vec::from([(loc(0, 1), b"b".to_vec()), (loc(1, 0), b"c".to_vec())])));
    }

    #[test]
    fn an_object_still_arriving_is_fetched_as_it_arrives() {
        let mut cache = ObjectCache::new(8, 64, 64);
        put(&mut cache, loc(0, 0), b"a");
        begin_or_join(&mut cache, NewObject::new(loc(0, 1), 4, Timestamp::default())).unwrap();
        fold(&mut cache, loc(0, 1), 2, b"zz");
        let range = FetchRange { start: loc(0, 0), end: loc(0, 0) };
        assert_eq!(fetch(&mut cache, range), Some(Vec::from([(loc(0, 0), b"a".to_vec()), (loc(0, 1), b"zzzz".to_vec())])));
    }

    #[test]
    fn a_fetch_of_nothing_published_is_an_invalid_range() {
        let mut cache = ObjectCache::new(8, 64, 64);
        put(&mut cache, loc(0, 0), b"a");
        assert_eq!(fetch(&mut cache, FetchRange { start: loc(5, 0), end: loc(6, 0) }), None);
    }

    /// draft-ietf-moq-transport-19 §12.3
    #[test]
    fn an_object_past_the_max_cache_duration_is_not_fetched() {
        let mut cache = ObjectCache::new(8, 64, 64);
        let at = Timestamp::from_micros;
        for (location, payload, received_at) in [(loc(0, 0), b"a", at(0)), (loc(0, 1), b"b", at(10)), (loc(0, 2), b"c", at(20)), (loc(1, 0), b"d", at(5)), (loc(1, 1), b"e", at(30))] {
            put_at(&mut cache, location, payload, received_at);
        }
        let range = FetchRange { start: loc(0, 0), end: loc(1, 0) };
        let fetched = fetch_unexpired(&mut cache, range, Some(at(20)));
        assert_eq!(fetched, Some(Vec::from([(loc(0, 2), b"c".to_vec()), (loc(1, 1), b"e".to_vec())])));
    }

    /// Unknown objects the stream can't tell as a range reset it as UNKNOWN_OBJECT_STATUS
    /// (draft-ietf-moq-transport-19 §10.12):
    /// - from draft 18 those after an object of their group, an End of Range names another group
    #[test]
    fn unknown_objects_that_cant_be_told_reset_the_stream_as_unknown() {
        use moq_core::wire::MOQ_VERSION_DRAFT_19;
        let cases = [(MOQ_VERSION_DRAFT_19, GroupOrder::Ascending, [loc(0, 0), loc(0, 1)], 0x6), (MOQ_VERSION_DRAFT_19, GroupOrder::Descending, [loc(1, 0), loc(1, 1)], 0x6)];
        for (version, group_order, [sent, evicted], reset_code) in cases {
            let mut cache = ObjectCache::new(8, 64, 64);
            put(&mut cache, sent.min(evicted), b"a");
            put(&mut cache, sent.max(evicted), b"b");
            let mut p: MockPipe = init_mock_pipe(Config::pinned(version));
            subscribed_track(&mut p);
            let range = FetchRange { start: sent.min(evicted), end: loc(1, 2) };
            let kind = FetchKind::Standalone { namespace_trackname: "n1--t1".parse().unwrap(), range };
            let fetching = p.client.fetch(kind, FetchOptions { group_order, ..Default::default() }, &mut p.client_t).unwrap();
            p.advance();
            let Some(IncomingRequest::Fetch(request)) = next_request(&mut p.server) else { panic!("a FETCH") };
            let (mut serving, ok) = FetchServing::new(&cache, range, group_order, version, None).unwrap();
            let response = p.server.accept_request(request, ok, &mut p.server_t).unwrap();
            // the second object is evicted before it is sent
            let mut left = ObjectCache::new(8, 64, 64);
            put(&mut left, sent, b"a");
            assert_eq!(serving.send(&left, None, &mut p.server, &mut p.server_t, &response), FetchProgress::UnknownStatus, "{version:?}");
            // what was sent arrives first: a reset may discard it
            p.advance();
            p.server.reset_fetch_as_unknown(response, &mut p.server_t);
            p.advance();
            let mut scratch = [0u8; 8];
            let reset = core::iter::repeat_with(|| p.client.recv_fetch_entry(&fetching, &mut p.client_t).and_then(|_| p.client.recv_fetch_pld(&fetching, &mut scratch, &mut p.client_t)))
                .take(4)
                .find_map(|read| read.err().filter(|e| !matches!(e, Error::Done)));
            let as_unknown = matches!(reset, Some(Error::TrackEnded)) || matches!(reset, Some(Error::Transport(moq_core::StreamError::StreamReset(code))) if code == reset_code);
            assert!(as_unknown, "{version:?} not its end: {reset:?}");
        }
    }

    /// Objects not received yet may exist: a relay asks upstream (draft-ietf-moq-transport-19 §10.12).
    #[test]
    fn objects_not_received_yet_are_of_unknown_status() {
        let mut cache = ObjectCache::new(8, 64, 64);
        let range = FetchRange { start: loc(1, 0), end: loc(1, 3) };
        put(&mut cache, loc(1, 0), b"a");
        assert!(!FetchServing::knows(&cache, range, None));
        put(&mut cache, loc(1, 2), b"c");
        assert!(!FetchServing::knows(&cache, range, None));
        put(&mut cache, loc(1, 1), b"b");
        assert!(FetchServing::knows(&cache, range, None));
    }

    /// A gap in the stream would say they don't exist (draft-ietf-moq-transport-19 §10.12).
    #[test]
    fn a_canceled_object_is_of_unknown_status() {
        let mut cache = ObjectCache::new(8, 64, 64);
        for (location, payload) in [(loc(0, 0), b"a"), (loc(1, 0), b"b"), (loc(2, 0), b"c")] {
            put(&mut cache, location, payload);
        }
        for group in [0, 1] {
            cache.mark_end_of_subgroup(loc(group, 0));
            cache.mark_end_of_group(loc(group, 0));
        }
        cache.find_mut(loc(1, 0)).unwrap().cancel();
        let range = FetchRange { start: loc(0, 0), end: loc(2, 0) };
        assert!(!FetchServing::knows(&cache, range, None));
        assert!(FetchServing::knows(&cache, FetchRange { start: loc(2, 0), end: loc(2, 1) }, None));
        assert!(!FetchServing::knows(&cache, FetchRange { start: loc(2, 0), end: loc(2, 0) }, None), "group 2 may go on");
        assert_eq!(fetch(&mut cache, range), Some(Vec::from([(loc(0, 0), b"a".to_vec()), (loc(2, 0), b"c".to_vec())])));

        let draft_15 = FetchServing::new(&cache, range, GroupOrder::Ascending, moq_core::wire::MOQ_VERSION_DRAFT_15, None);
        assert_eq!(draft_15.err().map(|refusal| refusal.code(moq_core::wire::MOQ_VERSION_DRAFT_15)), Some(RequestErrorCode::UNKNOWN_STATUS_IN_RANGE_DRAFT_15));
        let draft_14 = FetchServing::new(&cache, range, GroupOrder::Ascending, moq_core::wire::MOQ_VERSION_DRAFT_14, None);
        assert_eq!(draft_14.err().map(|refusal| refusal.code(moq_core::wire::MOQ_VERSION_DRAFT_14)), Some(RequestErrorCode::InternalError));
    }

    /// In the fetch's order: an End of Range covers the Locations between the prior entry and its own as a descending
    /// fetch delivers them, before a group's first object the rest of the group above too (draft-ietf-moq-transport-19
    /// §11.4.4.2). Where a group's end is known, only what the cache lacks of it is unknown.
    #[test]
    fn a_descending_fetch_tells_unknown_objects_as_ranges() {
        for version in [MOQ_VERSION_DRAFT_16, moq_core::wire::MOQ_VERSION_DRAFT_19] {
            assert_descending_ranges(version, false);
            assert_descending_ranges(version, true);
        }
    }

    /// From draft 18 an End of Range names a group after the prior entry's: unknown objects within a group after one of
    /// its objects can't be told, the stream is reset as unknown status (draft-ietf-moq-transport-19 §11.4.4).
    #[test]
    fn a_gap_within_a_group_of_a_descending_fetch() {
        for (version, progress) in [(MOQ_VERSION_DRAFT_16, FetchProgress::Finished), (moq_core::wire::MOQ_VERSION_DRAFT_19, FetchProgress::UnknownStatus)] {
            let mut cache = ObjectCache::new(8, 64, 64);
            put(&mut cache, loc(2, 0), b"a");
            put(&mut cache, loc(2, 3), b"b");
            cache.mark_end_of_subgroup(loc(2, 3));
            cache.mark_end_of_group(loc(2, 3));
            let mut p: MockPipe = init_mock_pipe(Config::pinned(version));
            subscribed_track(&mut p);
            let range = FetchRange { start: loc(2, 0), end: loc(3, 0) };
            let kind = FetchKind::Standalone { namespace_trackname: "n1--t1".parse().unwrap(), range };
            let _fetching = p.client.fetch(kind, FetchOptions { group_order: GroupOrder::Descending, ..Default::default() }, &mut p.client_t).unwrap();
            p.advance();
            let Some(IncomingRequest::Fetch(request)) = next_request(&mut p.server) else { panic!("a FETCH") };
            let (mut serving, ok) = FetchServing::new(&cache, range, GroupOrder::Descending, version, None).unwrap();
            let response = p.server.accept_request(request, ok, &mut p.server_t).unwrap();
            assert_eq!(serving.send(&cache, None, &mut p.server, &mut p.server_t, &response), progress, "{version:?}");
        }
    }

    fn assert_descending_ranges(version: Version, group_ends_known: bool) {
        let mut cache = ObjectCache::new(8, 64, 64);
        for location in [loc(2, 3), loc(2, 4), loc(3, 0), loc(4, 0), loc(5, 0)] {
            put(&mut cache, location, b"a");
        }
        for last in [loc(2, 4), loc(3, 0), loc(4, 0)].into_iter().filter(|_| group_ends_known) {
            cache.mark_end_of_subgroup(last);
            cache.mark_end_of_group(last);
        }
        cache.find_mut(loc(4, 0)).unwrap().cancel();
        let mut p: MockPipe = init_mock_pipe(Config::pinned(version));
        subscribed_track(&mut p);
        let range = FetchRange { start: loc(1, 0), end: loc(5, 1) };
        let kind = FetchKind::Standalone { namespace_trackname: "n1--t1".parse().unwrap(), range };
        let fetching = p.client.fetch(kind, FetchOptions { group_order: GroupOrder::Descending, ..Default::default() }, &mut p.client_t).unwrap();
        p.advance();
        let Some(IncomingRequest::Fetch(request)) = next_request(&mut p.server) else { panic!("a FETCH") };
        let (mut serving, ok) = FetchServing::new(&cache, range, GroupOrder::Descending, version, None).unwrap();
        let response = p.server.accept_request(request, ok, &mut p.server_t).unwrap();
        assert_eq!(serving.send(&cache, None, &mut p.server, &mut p.server_t, &response), FetchProgress::Finished);
        p.server.finish_fetch(response, &mut p.server_t).unwrap();
        p.advance();

        let mut scratch = [0u8; 8];
        let told: Vec<(Location, bool)> = core::iter::from_fn(|| match p.client.recv_fetch_entry(&fetching, &mut p.client_t).ok()? {
            FetchEntry::Object(object) => p.client.recv_fetch_pld(&fetching, &mut scratch, &mut p.client_t).ok().map(|_| (object.location, false)),
            FetchEntry::EndOfRange { location, unknown } => Some((location, unknown)),
        })
        .collect();
        let end_of_group = |group: u64| loc(group + 1, 0).prev().unwrap();
        let canceled = if group_ends_known { loc(4, 0) } else { end_of_group(4) };
        let told_ok = [(loc(5, 0), false), (canceled, true), (loc(3, 0), false), (loc(2, 2), true), (loc(2, 3), false), (loc(2, 4), false), (end_of_group(1), true)];
        assert_eq!(told, told_ok, "{version:?} {group_ends_known}");
    }

    /// The groups before the end of the range: their subgroups end with what was fetched, the rest of them doesn't exist.
    #[test]
    fn fetched_subgroups_before_the_last_group_are_ended() {
        let mut cache = ObjectCache::new(8, 64, 64);
        put(&mut cache, loc(0, 0), b"a");
        put(&mut cache, loc(1, 0), b"b");
        cache.mark_end_of_subgroup(loc(0, 0));
        cache.mark_end_of_group(loc(0, 0));
        let mut p: MockPipe = init_mock_pipe(Config::pinned(MOQ_VERSION_DRAFT_16));
        subscribed_track(&mut p);
        let range = FetchRange { start: loc(0, 0), end: loc(1, 1) };
        let kind = FetchKind::Standalone { namespace_trackname: "n1--t1".parse().unwrap(), range };
        let fetching = p.client.fetch(kind, FetchOptions::default(), &mut p.client_t).unwrap();
        p.advance();
        let Some(IncomingRequest::Fetch(request)) = next_request(&mut p.server) else { panic!("a FETCH") };
        let (mut serving, ok) = FetchServing::new(&cache, range, GroupOrder::Ascending, MOQ_VERSION_DRAFT_16, None).unwrap();
        let response = p.server.accept_request(request, ok, &mut p.server_t).unwrap();
        assert_eq!(serving.send(&cache, None, &mut p.server, &mut p.server_t, &response), FetchProgress::Finished);
        p.server.finish_fetch(response, &mut p.server_t).unwrap();
        p.advance();
        while p.client.next_event().is_some() {}
        let mut received = ObjectCache::new(8, 64, 64);
        FetchIntake::new(range.end).read(&mut p.client, &mut p.client_t, &fetching, &mut received, p.now);
        assert!(received.find(loc(0, 0)).unwrap().end_of_subgroup());
        assert!(!received.find(loc(1, 0)).unwrap().end_of_subgroup(), "its group may go on");
        // the rest of group 0 doesn't exist, yet its final Object stays unknown (draft-ietf-moq-transport-19 §2.4.2)
        assert_eq!(received.first_possible(loc(0, 1)), loc(1, 0));
        assert!(!received.find(loc(0, 0)).unwrap().end_of_group());
    }

    /// A fetched object that differs from the cached one makes the track malformed: nothing of it is written into the
    /// cached one, the fetch ends (draft-ietf-moq-transport-19 §9.1).
    #[test]
    fn a_fetched_object_differing_from_the_cached_one_ends_the_fetch() {
        let mut p: MockPipe = init_mock_pipe(Config::pinned(MOQ_VERSION_DRAFT_16));
        subscribed_track(&mut p);
        let range = FetchRange { start: loc(0, 0), end: loc(1, 0) };
        let kind = FetchKind::Standalone { namespace_trackname: "n1--t1".parse().unwrap(), range };
        let fetching = p.client.fetch(kind, FetchOptions::default(), &mut p.client_t).unwrap();
        p.advance();
        let Some(IncomingRequest::Fetch(request)) = next_request(&mut p.server) else { panic!("a FETCH") };
        let ok = moq_core::FetchOk { end_of_track: false, end_location: range.end, group_order: GroupOrder::Ascending };
        let response = p.server.accept_request(request, ok, &mut p.server_t).unwrap();
        let object = FetchObject { location: loc(0, 0), subgroup_id: Some(0), publisher_priority: 0, properties: Default::default(), payload_len: 4, status: ObjectStatus::Normal };
        p.server.send_fetch_entry(&response, &FetchEntry::Object(object), &mut p.server_t).unwrap();
        p.server.send_fetch_pld(&response, b"wxyz", &mut p.server_t).unwrap();
        p.advance();
        while p.client.next_event().is_some() {}
        let mut received = ObjectCache::new(8, 64, 64);
        put(&mut received, loc(0, 0), b"ab");
        let read = FetchIntake::new(range.end).read(&mut p.client, &mut p.client_t, &fetching, &mut received, p.now);
        assert!(read.malformed && read.ended);
        assert_eq!(received.find(loc(0, 0)).unwrap().readable_from(0), b"ab");
    }

    /// A gap in the fetch stream and an End of Range of objects that don't exist tell the cache so, an unknown
    /// range doesn't (draft-ietf-moq-transport-19 §10.12).
    #[test]
    fn what_a_fetch_says_does_not_exist_is_known() {
        let mut p: MockPipe = init_mock_pipe(Config::pinned(MOQ_VERSION_DRAFT_16));
        subscribed_track(&mut p);
        let range = FetchRange { start: loc(0, 0), end: loc(3, 0) };
        let kind = FetchKind::Standalone { namespace_trackname: "n1--t1".parse().unwrap(), range };
        let fetching = p.client.fetch(kind, FetchOptions::default(), &mut p.client_t).unwrap();
        p.advance();
        let Some(IncomingRequest::Fetch(request)) = next_request(&mut p.server) else { panic!("a FETCH") };
        let ok = moq_core::FetchOk { end_of_track: false, end_location: range.end, group_order: GroupOrder::Ascending };
        let response = p.server.accept_request(request, ok, &mut p.server_t).unwrap();
        let object = |location| FetchEntry::Object(FetchObject {
            location, subgroup_id: Some(0), publisher_priority: 0, properties: Default::default(), payload_len: 0, status: ObjectStatus::Normal,
        });
        for entry in [object(loc(0, 0)), object(loc(0, 3)), FetchEntry::EndOfRange { location: loc(1, 5), unknown: false }, FetchEntry::EndOfRange { location: loc(2, 0), unknown: true }, object(loc(2, 1))] {
            p.server.send_fetch_entry(&response, &entry, &mut p.server_t).unwrap();
        }
        p.server.finish_fetch(response, &mut p.server_t).unwrap();
        p.advance();
        while p.client.next_event().is_some() {}
        let mut received = ObjectCache::new(8, 64, 64);
        FetchIntake::new(range.end).read(&mut p.client, &mut p.client_t, &fetching, &mut received, p.now);
        assert_eq!(received.first_possible(loc(0, 1)), loc(0, 3), "a gap between objects");
        assert_eq!(received.first_possible(loc(1, 0)), loc(1, 6), "an End of Range");
        assert_eq!(received.first_possible(loc(2, 0)), loc(2, 0), "unknown");
        assert_eq!(received.first_possible(loc(2, 2)), range.end, "after the last entry of a complete range");
    }
}
