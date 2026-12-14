use alloc::collections::VecDeque;
use alloc::vec::Vec;
use core::ops::ControlFlow;

use moq_wire::object::ObjectStatus;
use moq_wire::property::{IMMUTABLE_PROPERTIES, PRIOR_GROUP_ID_GAP, PRIOR_OBJECT_ID_GAP};
use moq_wire::{KeyValuePairs, Location, Timestamp};

use crate::{CachedObjectMutRef, CachedObjectRef, ObjectState};
use crate::object_ref::ObjectMeta;

/// Payload is stored in segments of at most this size, unless one object is larger: allocated as objects arrive,
/// freed once the objects in them are evicted.
const SEGMENT: usize = 64 * 1024;

/// An Object to `begin` in a cache, its payload written after.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewObject {
    pub location: Location,
    pub subgroup_id: u64,
    pub publisher_priority: u8,
    /// Known to be the last Object of its Subgroup, else `ObjectCache::mark_end_of_subgroup` later.
    pub end_of_subgroup: bool,
    /// Its Forwarding Preference is Datagram: it belongs to no Subgroup.
    pub datagram: bool,
    pub properties: KeyValuePairs,
    pub payload_len: usize,
    /// When its first byte was received or produced, see `CachedObjectRef::received_at`.
    pub received_at: Timestamp,
}

impl NewObject {
    /// In Subgroup 0, with publisher priority 0 and no properties.
    pub fn new(location: Location, payload_len: usize, received_at: Timestamp) -> Self {
        Self { location, subgroup_id: 0, publisher_priority: 0, end_of_subgroup: false, datagram: false, properties: KeyValuePairs::new(), payload_len, received_at }
    }
}

struct Entry {
    meta: ObjectMeta,
    /// the number of its segment, counted from the first one ever allocated
    segment: u64,
    /// where its payload starts in the segment
    start: usize,
}

/// The objects of a track, each stored once with all its metadata, for any number of readers and whoever fills it:
/// a local producer, a subscription, a fetch.
/// - by location: `find`, `next_after`, in any order of arrival, independent Subgroups race
/// - by arrival: `arrived_since`, so that a reader only looks at what is new to it, e.g. each of the subscribers a
///   relay forwards to
/// - bounded by a number of objects and of payload bytes: a new object evicts the oldest ones
/// - memory is allocated as objects arrive, a track of small or few objects takes little; [`Self::reserve`] keeps
///   some or all of it allocated instead, for a cache that does not allocate while it runs
/// - no allocation fails the process: without memory the cache evicts, then refuses the object
// TODO the properties of an object that has some are allocations of their own, as decoded by moq_core: storing
//  them in the segments needs an encoded form of `KeyValuePairs` that moq_core reads and writes
pub struct ObjectCache {
    max_objects: usize,
    max_bytes: usize,
    max_object_size: usize,
    /// in order of arrival, the oldest first
    objects: VecDeque<Entry>,
    /// the arrival number of `objects[0]`
    first_arrival: u64,
    /// each object's arrival number, sorted by location
    by_location: VecDeque<(Location, u64)>,
    segments: VecDeque<Vec<u8>>,
    /// the number of `segments[0]`
    first_segment: u64,
    /// segments without objects, for the next ones needed
    free: Vec<Vec<u8>>,
    /// the memory for payload kept allocated, see `reserve`
    reserved_bytes: usize,
    /// what the last `begin` evicted
    evicted: Vec<Location>,
    /// the latest evictions, at most `max_objects`: arrival number and location, see `evicted_between`
    eviction_log: VecDeque<(u64, Location)>,
    /// payload bytes of the cached objects
    bytes: usize,
    generation: u64,
    /// Locations known not to exist besides what the cached objects tell, see `mark_absent`: half-open ranges
    absent: Vec<(Location, Location)>,
}

impl ObjectCache {
    /// Holds at most `max_objects` objects of at most `max_object_size` bytes each, and
    /// `max_objects * average_object_size` bytes of payload together.
    pub fn new(max_objects: usize, max_object_size: usize, average_object_size: usize) -> Self {
        Self {
            max_objects,
            max_bytes: max_objects.saturating_mul(average_object_size),
            max_object_size,
            objects: VecDeque::new(),
            first_arrival: 0,
            by_location: VecDeque::new(),
            segments: VecDeque::new(),
            first_segment: 0,
            free: Vec::new(),
            reserved_bytes: 0,
            evicted: Vec::new(),
            eviction_log: VecDeque::new(),
            bytes: 0,
            generation: 0,
            absent: Vec::new(),
        }
    }

    /// Keeps memory for `bytes` of payload, at most what the cache may hold, and for its bookkeeping allocated
    /// from now on: up to there the cache allocates nothing while it runs. Reserving all it may hold makes it a
    /// fixed one: short of memory it evicts rather than allocates, so it holds somewhat less than its limit. Only
    /// an object larger than a segment (64 KiB) is still allocated on its own.
    pub fn reserve(&mut self, bytes: usize) -> Result<(), BeginError> {
        let bytes = bytes.min(self.max_bytes);
        let more = self.max_objects.saturating_sub(self.objects.len());
        let bookkeeping = self.objects.try_reserve(more).is_ok() && self.by_location.try_reserve(more).is_ok() && self.evicted.try_reserve(self.max_objects).is_ok()
            && self.eviction_log.try_reserve(self.max_objects.saturating_sub(self.eviction_log.len())).is_ok();
        if !bookkeeping {
            return Err(BeginError::OutOfMemory);
        }
        // whole segments
        while self.allocated_bytes() < bytes {
            let mut segment = Vec::new();
            if segment.try_reserve_exact(SEGMENT).is_err() || self.free.try_reserve(1).is_err() {
                return Err(BeginError::OutOfMemory);
            }
            self.free.push(segment);
        }
        self.reserved_bytes = self.reserved_bytes.max(self.allocated_bytes().min(bytes.next_multiple_of(SEGMENT)));
        Ok(())
    }

    /// Whether all the memory the cache may hold is reserved.
    fn fixed(&self) -> bool {
        self.reserved_bytes > 0 && self.reserved_bytes >= self.max_bytes
    }

    /// Begins a new object. Evicts the oldest objects until it fits, also if memory is short: [`Self::evicted`]
    /// has their locations, so callers can tear down anything still keyed to them (e.g. an in-flight send stream).
    /// A cached or too large object changes nothing.
    pub fn begin(&mut self, object: NewObject) -> Result<(), BeginError> {
        self.evicted.clear();
        let (location, payload_len) = (object.location, object.payload_len);
        if self.position(location).is_ok() {
            return Err(BeginError::Stale);
        }
        if payload_len > self.max_object_size || payload_len > self.max_bytes || self.max_objects == 0 {
            return Err(BeginError::TooLarge);
        }
        while self.objects.len() >= self.max_objects || self.bytes + payload_len > self.max_bytes {
            self.evict_oldest()?;
        }
        if self.objects.try_reserve(1).is_err() || self.by_location.try_reserve(1).is_err() {
            return Err(BeginError::OutOfMemory);
        }
        // evicting frees memory; the last resort is to allocate for it alone
        let (segment, start) = loop {
            let last_resort = self.objects.is_empty();
            match self.reserve_payload(payload_len, last_resort) {
                Some(reserved) => break reserved,
                None if last_resort => return Err(BeginError::OutOfMemory),
                None => self.evict_oldest()?,
            }
        };
        if let Some(&(oldest, _)) = self.by_location.front().filter(|_| !self.evicted.is_empty()) {
            self.absent.retain(|&(_, end)| end > oldest);
        }
        let position = self.position(location).unwrap_or_else(|position| position);
        self.by_location.insert(position, (location, self.next_arrival()));
        self.objects.push_back(Entry { meta: ObjectMeta::new(object), segment, start });
        self.bytes += payload_len;
        self.generation += 1;
        Ok(())
    }

    /// The Objects from `start` up to before `end` don't exist, e.g. by a FETCH (draft-ietf-moq-transport-19
    /// §11.4.4). Forgotten once older than every cached object.
    pub fn mark_absent(&mut self, start: Location, end: Location) {
        if start < end && self.absent.try_reserve(1).is_ok() {
            self.absent.push((start, end));
        }
    }

    /// The first Location from `loc` on whose Object may exist: `loc`, or past what is known not to
    /// (draft-ietf-moq-transport-19 §2.1). Known by what `mark_absent` noted, by the cached objects:
    /// - the rest of a Group after its last Object: END_OF_GROUP at the end of its Subgroup or on a datagram, or an End
    ///   of Group status
    /// - nothing after an End of Track status
    /// - the Objects and Groups a cached Object's Prior Object ID Gap or Prior Group ID Gap names (§12.8, §12.9)
    pub fn first_possible(&self, mut loc: Location) -> Location {
        const END: Location = Location { group: u64::MAX, object: u64::MAX };
        loop {
            let position = match self.position(loc) {
                Ok(_) => return loc,
                Err(position) => position,
            };
            if let Some(&(_, end)) = self.absent.iter().find(|&&(start, end)| start <= loc && loc < end) {
                loc = end;
                continue;
            }
            let cached = |position: usize| self.by_location.get(position).and_then(|&(location, _)| self.find(location));
            if let Some(prior) = position.checked_sub(1).and_then(cached) {
                let ends_group = prior.status() == ObjectStatus::EndOfGroup || (prior.end_of_group() && (prior.end_of_subgroup() || prior.datagram()));
                if prior.status() == ObjectStatus::EndOfTrack {
                    return END;
                }
                if ends_group && prior.location().group == loc.group {
                    loc = Location { group: loc.group.saturating_add(1), object: 0 };
                    continue;
                }
            }
            if let Some(next) = cached(position) {
                let next_loc = next.location();
                let gap = |key| next.properties().get_varint(key).unwrap_or(0);
                if next_loc.group == loc.group && next_loc.object.saturating_sub(gap(PRIOR_OBJECT_ID_GAP)) <= loc.object {
                    loc = next_loc;
                    continue;
                }
                if next_loc.group > loc.group && next_loc.group.saturating_sub(gap(PRIOR_GROUP_ID_GAP)) <= loc.group {
                    loc = Location { group: next_loc.group, object: 0 };
                    continue;
                }
            }
            return loc;
        }
    }

    /// How many objects that arrived from `from` up to before `to` were evicted at a location `counted` accepts. One
    /// evicted too long ago to be logged is counted, its location unknown. E.g. what a reader lost of what it wanted
    /// since it last looked, `to` its [`Self::first_arrival`].
    pub fn evicted_between(&self, from: u64, to: u64, counted: impl Fn(Location) -> bool) -> u64 {
        if from >= to {
            return 0;
        }
        let logged_from = self.eviction_log.front().map_or(to, |&(arrival, _)| arrival).clamp(from, to);
        let logged = self.eviction_log.iter().filter(|&&(arrival, location)| (logged_from..to).contains(&arrival) && counted(location)).count();
        (logged_from - from) + logged as u64
    }

    /// The locations the last [`Self::begin`] evicted, the oldest first.
    pub fn evicted(&self) -> &[Location] {
        &self.evicted
    }

    /// Evicts the oldest object, noted in `evicted`.
    fn evict_oldest(&mut self) -> Result<(), BeginError> {
        if self.evicted.try_reserve(1).is_err() {
            return Err(BeginError::OutOfMemory);
        }
        let Some(Entry { meta: ObjectMeta { location, payload_len, .. }, .. }) = self.objects.pop_front() else { return Ok(()) };
        self.evicted.push(location);
        if self.eviction_log.len() >= self.max_objects {
            self.eviction_log.pop_front();
        }
        match self.eviction_log.try_reserve(1) {
            Ok(()) => self.eviction_log.push_back((self.first_arrival, location)),
            // without memory: every eviction so far counts as one of unknown location
            Err(_) => self.eviction_log.clear(),
        }
        self.first_arrival += 1;
        self.bytes -= payload_len;
        if let Ok(position) = self.position(location) {
            self.by_location.remove(position);
        }
        // the segments before the oldest object's hold nothing cached
        let in_use = self.objects.front().map_or(self.first_segment + self.segments.len() as u64, |entry| entry.segment);
        while self.first_segment < in_use {
            let Some(mut segment) = self.segments.pop_front() else { break };
            self.first_segment += 1;
            segment.clear();
            // kept for the next one needed: what is reserved, and one in any case
            let spare = self.free.is_empty() && segment.capacity() <= SEGMENT;
            let reserved = self.allocated_bytes() + segment.capacity() <= self.reserved_bytes;
            if (spare || reserved) && self.free.try_reserve(1).is_ok() {
                self.free.push(segment);
            }
        }
        Ok(())
    }

    /// Room for `len` bytes of payload: the segment's number and where in it. `None` without memory, or if a fixed
    /// cache would have to allocate and `allocate` does not force it.
    /// - more than a segment gets a segment of its own, allocated also in a fixed cache, see `reserve`
    fn reserve_payload(&mut self, len: usize, allocate: bool) -> Option<(u64, usize)> {
        let oversized = len > SEGMENT;
        let allocate = allocate || oversized || !self.fixed();
        // a segment grows up to its size, a fixed cache's has it
        let fits = |segment: &Vec<u8>| segment.len() + len <= if allocate { SEGMENT.max(segment.capacity()) } else { segment.capacity() };
        if !self.segments.back().is_some_and(fits) {
            // a free one it fits in, else any to grow, else a new one
            let free = match oversized {
                true => None,
                false => self.free.iter().position(|segment| segment.capacity() >= len).or(self.free.len().checked_sub(1)),
            };
            if (free.is_none() && !allocate) || self.segments.try_reserve(1).is_err() {
                return None;
            }
            self.segments.push_back(free.map(|free| self.free.swap_remove(free)).unwrap_or_default());
        }
        let segment = self.segments.back_mut()?;
        let (start, end) = (segment.len(), segment.len() + len);
        if segment.capacity() < end {
            // doubled, but no larger than a segment gets
            let capacity = end.max(2 * start).min(SEGMENT.max(end));
            let grown = allocate && (segment.try_reserve_exact(capacity - start).is_ok() || segment.try_reserve_exact(len).is_ok());
            if !grown {
                return None;
            }
        }
        segment.resize(end, 0);
        Some((self.first_segment + self.segments.len() as u64 - 1, start))
    }

    /// Where `location` is in `by_location`, or would be inserted.
    fn position(&self, location: Location) -> Result<usize, usize> {
        // mostly the largest so far
        match self.by_location.back() {
            Some((largest, _)) if *largest < location => Err(self.by_location.len()),
            _ => self.by_location.binary_search_by(|(cached, _)| cached.cmp(&location)),
        }
    }

    fn object(&self, arrival: u64) -> CachedObjectRef<'_> {
        let entry = &self.objects[(arrival - self.first_arrival) as usize];
        let segment = &self.segments[(entry.segment - self.first_segment) as usize];
        CachedObjectRef { meta: &entry.meta, data: &segment[entry.start..entry.start + entry.meta.payload_len] }
    }

    fn object_mut(&mut self, arrival: u64) -> CachedObjectMutRef<'_> {
        let entry = &mut self.objects[(arrival - self.first_arrival) as usize];
        let segment = &mut self.segments[(entry.segment - self.first_segment) as usize];
        let data = &mut segment[entry.start..entry.start + entry.meta.payload_len];
        CachedObjectMutRef { meta: &mut entry.meta, data }
    }

    pub fn is_empty(&self) -> bool {
        self.objects.is_empty()
    }

    /// The number of cached objects.
    pub fn len(&self) -> usize {
        self.objects.len()
    }

    /// The memory held for payload: what the cached objects take, and what is allocated ahead or not freed yet.
    pub fn allocated_bytes(&self) -> usize {
        self.segments.iter().chain(&self.free).map(Vec::capacity).sum()
    }

    /// The object at the largest location, not the last one begun.
    pub fn latest(&self) -> Option<CachedObjectRef<'_>> {
        self.by_location.back().map(|&(_, arrival)| self.object(arrival))
    }

    pub fn latest_mut(&mut self) -> Option<CachedObjectMutRef<'_>> {
        let &(_, arrival) = self.by_location.back()?;
        Some(self.object_mut(arrival))
    }

    /// The cached object at exactly `loc`, if still present.
    pub fn find(&self, loc: Location) -> Option<CachedObjectRef<'_>> {
        let position = self.position(loc).ok()?;
        Some(self.object(self.by_location[position].1))
    }

    /// Mutable version of `find`, for writing into an object that isn't necessarily the latest: several objects
    /// (of independent subgroups) are filled concurrently.
    pub fn find_mut(&mut self, loc: Location) -> Option<CachedObjectMutRef<'_>> {
        let position = self.position(loc).ok()?;
        Some(self.object_mut(self.by_location[position].1))
    }

    /// The object at the smallest location strictly after `loc`, or at the smallest of all if `loc` is `None`.
    pub fn next_after(&self, loc: Option<Location>) -> Option<CachedObjectRef<'_>> {
        self.objects_after(loc).next()
    }

    /// Objects after `loc` (all if `None`) in location order.
    pub fn objects_after(&self, loc: Option<Location>) -> impl Iterator<Item = CachedObjectRef<'_>> {
        let first = loc.map_or(0, |loc| self.by_location.partition_point(|(cached, _)| *cached <= loc));
        self.by_location.range(first..).map(|&(_, arrival)| self.object(arrival))
    }

    /// The arrival number the next object begun gets. Objects are numbered in the order they are begun, whatever
    /// their location: a reader that remembers this number finds what is new to it by `arrived_since`.
    pub fn next_arrival(&self) -> u64 {
        self.first_arrival + self.objects.len() as u64
    }

    /// The arrival number of the oldest cached object: a reader further back missed the objects evicted since.
    pub fn first_arrival(&self) -> u64 {
        self.first_arrival
    }

    /// The objects begun at arrival number `from` or later, oldest first, each with its number.
    pub fn arrived_since(&self, from: u64) -> impl Iterator<Item = (u64, CachedObjectRef<'_>)> {
        (from.max(self.first_arrival)..self.next_arrival()).map(|arrival| (arrival, self.object(arrival)))
    }

    /// Bumped by every successful `begin()` or `restart()`: a cheap "did a new object appear" signal. Never bumped
    /// by anything else: writes, `mark_end_of_subgroup` and eviction only touch objects a reader has already seen.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Receives the canceled `loc` again from the start, e.g. resent on a new stream after a reset
    /// (`CachedObjectMutRef::restart`). Bumps `generation`, so forwarders pick it up again.
    pub fn restart(&mut self, loc: Location) {
        let Some(mut obj) = self.find_mut(loc) else { return };
        obj.restart();
        self.generation += 1;
    }

    /// Confirms `loc` is the last Object of its Subgroup, see `CachedObjectRef::end_of_subgroup`. A no-op if `loc`
    /// isn't cached.
    pub fn mark_end_of_subgroup(&mut self, loc: Location) {
        if let Some(mut obj) = self.find_mut(loc) {
            obj.set_end_of_subgroup();
        }
    }

    /// Its Subgroup holds the Group's largest Object, see `CachedObjectRef::end_of_group`. A no-op if `loc` isn't
    /// cached.
    pub fn mark_end_of_group(&mut self, loc: Location) {
        if let Some(mut obj) = self.find_mut(loc) {
            obj.set_end_of_group();
        }
    }

    /// The Subgroup of `loc`, its last received Object, was reset upstream.
    pub fn mark_subgroup_reset(&mut self, loc: Location) {
        if let Some(mut obj) = self.find_mut(loc) {
            obj.set_subgroup_reset();
        }
    }
}

/// Scans `cache` in location order, calling `on_incomplete` for every object still `Progressing` (to read more
/// payload into it) and `on_complete` for every `Completed` or `Canceled` one. `on_complete` gets a `Canceled`
/// object same as a `Completed` one; check `CachedObjectRef::state()` inside it if canceled ones need different
/// handling. Stops early if either closure returns `ControlFlow::Break`; otherwise scans the whole cache and
/// returns `None`.
pub fn scan_objects<B>(
    cache: &mut ObjectCache,
    mut on_incomplete: impl FnMut(Location, &mut CachedObjectMutRef) -> ControlFlow<B>,
    mut on_complete: impl FnMut(CachedObjectRef) -> ControlFlow<B>,
) -> Option<B> {
    let mut scan_from = None;
    loop {
        let obj = cache.next_after(scan_from)?;
        let loc = obj.location();
        scan_from = Some(loc);
        if obj.state() != ObjectState::Progressing {
            if let ControlFlow::Break(b) = on_complete(obj) {
                return Some(b);
            }
        } else {
            let mut obj = cache.find_mut(loc).unwrap();
            if let ControlFlow::Break(b) = on_incomplete(loc, &mut obj) {
                return Some(b);
            }
            // `on_incomplete` may have just filled this object's last remaining bytes (or canceled it): handled
            // as complete in this same pass rather than a future scan, nothing guarantees another wake once a
            // stream's available bytes have all been read
            if obj.state() != ObjectState::Progressing
                && let ControlFlow::Break(b) = on_complete(obj.as_ref())
            {
                return Some(b);
            }
        }
    }
}

/// Count of `Completed` objects cached strictly after `loc`: a "how far behind is the sink" backlog signal for a
/// reader pacing its output against arrival. Stops at the first `Progressing` object (nothing past it is known
/// yet); `Canceled` objects are skipped over but not counted, they carry no payload to catch up on.
pub fn count_after(cache: &ObjectCache, loc: Option<Location>) -> usize {
    let mut count = 0;
    for obj in cache.objects_after(loc) {
        match obj.state() {
            ObjectState::Progressing => break,
            ObjectState::Completed => count += 1,
            ObjectState::Canceled => {}
        }
    }
    count
}

/// Why `ObjectCache::begin` refused an object.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BeginError {
    /// Already cached.
    Stale,
    /// Larger than the cache can hold.
    TooLarge,
    /// No memory for it, even with every other object evicted.
    OutOfMemory,
}

/// Error from `begin_or_join`.
#[derive(Debug, PartialEq)]
pub enum JoinError {
    /// `ObjectCache::begin` rejected the object: larger than the cache can hold, or no memory for it.
    CacheFull,
    /// Another source began this Location with a different payload_len, subgroup_id, Forwarding Preference or Immutable
    /// Properties: the track is malformed (draft-ietf-moq-transport-19 §2.4.2). Mutable properties may differ.
    Mismatch,
}

/// Caches an Object received whole in a datagram (draft-ietf-moq-transport-18 §11.3), or joins the copy cached
/// already, see `begin_or_join`. Its Subgroup ID is 0, it belongs to none.
#[allow(clippy::too_many_arguments)]
pub fn put_datagram(
    cache: &mut ObjectCache,
    loc: Location,
    publisher_priority: u8,
    end_of_group: bool,
    status: ObjectStatus,
    properties: KeyValuePairs,
    payload: &[u8],
    received_at: Timestamp,
) -> Result<(), JoinError> {
    let object = NewObject { publisher_priority, end_of_subgroup: true, datagram: true, properties, ..NewObject::new(loc, payload.len(), received_at) };
    begin_or_join(cache, object)?;
    if let Some(mut object) = cache.find_mut(loc) {
        object.set_status(status);
        if end_of_group {
            object.set_end_of_group();
        }
    }
    fold(cache, loc, payload.len(), payload);
    Ok(())
}

/// Starts `object` in `cache`, or, if another source got there first, verifies agreement and joins instead of
/// erroring as a duplicate. With `fold`, lets several sources concurrently fill the same `Location` (e.g. multiple
/// upstream publishers) as long as content matches. A canceled object is restarted
/// (`CachedObjectMutRef::restart`). What it evicted is in `ObjectCache::evicted`, nothing if it joined.
///
/// The object counts its sources: one that can't finish it calls [`abandon`], and the object is canceled once
/// none is left.
pub fn begin_or_join(cache: &mut ObjectCache, object: NewObject) -> Result<(), JoinError> {
    let location = object.location;
    join(cache, object)?;
    if let Some(mut object) = cache.find_mut(location) {
        object.add_source();
    }
    Ok(())
}

fn join(cache: &mut ObjectCache, object: NewObject) -> Result<(), JoinError> {
    // TODO an object of another Publisher Priority than a cached one of its Subgroup is a malformed track as well
    // (draft-ietf-moq-transport-19 §2.4.2 condition 1): `JoinError::Mismatch`, not cached
    if let Some(existing) = cache.find(object.location) {
        let mismatch = existing.payload_len() != object.payload_len
            || existing.subgroup_id() != object.subgroup_id
            || existing.datagram() != object.datagram
            || existing.properties().get_bytes(IMMUTABLE_PROPERTIES) != object.properties.get_bytes(IMMUTABLE_PROPERTIES);
        let canceled = existing.state() == ObjectState::Canceled;
        cache.evicted.clear();
        if mismatch {
            return Err(JoinError::Mismatch);
        }
        if canceled {
            cache.restart(object.location);
        }
        return Ok(());
    }
    cache.begin(object).map_err(|_| JoinError::CacheFull)
}

/// A source of `loc` (see [`begin_or_join`]) can't finish it, e.g. its stream was reset: if no other source fills
/// it and it is not complete, it is canceled, and whoever reads or serves it knows it will not come. Whether it
/// was canceled.
pub fn abandon(cache: &mut ObjectCache, loc: Location) -> bool {
    cache.find_mut(loc).is_some_and(|mut object| object.abandon())
}

/// Folds `chunk` (one source's next bytes for `loc`, ending at cumulative position `received`) into `cache`: bytes
/// already covered by the current write position are discarded (a faster source already wrote them); only the new
/// tail is written. Assumes byte-identical content across sources: never reconciles conflicts, only dedupes.
/// No-op if `loc` was evicted.
pub fn fold(cache: &mut ObjectCache, loc: Location, received: usize, chunk: &[u8]) {
    let chunk_start = received - chunk.len();
    let Some(mut obj) = cache.find_mut(loc) else { return };
    let write_pos = obj.write_pos();
    if received <= write_pos {
        return; // fully covered by an earlier/faster source already
    }
    if chunk_start > write_pos {
        return; // gap before this chunk, e.g. `loc` was evicted and begun again
    }
    let skip = write_pos - chunk_start;
    let new_bytes = &chunk[skip..];
    let buf = obj.unfilled();
    let n = new_bytes.len().min(buf.len());
    buf[..n].copy_from_slice(&new_bytes[..n]);
    obj.advance_write_pos(n);
}
