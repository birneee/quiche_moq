//! A cache to a local consumer.

use alloc::vec::Vec;

use moq_core::wire::Location;
use moq_object_cache::{CachedObjectRef, ObjectCache, ObjectState};

/// Where a local consumer of a cache is, e.g. a player. It takes objects in one of three ways, not to mix:
/// - in order, [`Self::take_ready`]: by location, waiting for an object still arriving
/// - by time, [`Self::peek_complete`] and [`Self::take_complete`]: the next complete object once the caller says
///   it is due, e.g. by a jitter buffer; the ones before it are skipped
/// - as they arrive, [`Self::take_arrived`]: each complete object once, in no order, none skipped
///
/// In order is not enforced on the wire, objects of independent Subgroups arrive in any order
/// (draft-ietf-moq-transport-19 §2.2): ordering them, and how long to wait for one, is the consumer's.
#[derive(Debug, Default, Clone)]
pub struct Cursor {
    /// In order and by time: the last object taken, playout only moves forward.
    played: Option<Location>,
    /// As they arrive: objects begun before this arrival number were looked at.
    seen: Option<u64>,
    /// As they arrive: looked at, not complete then.
    pending: Vec<Location>,
    /// By time: objects skipped while they were still arriving, see [`Self::take_skipped`].
    skipped_arriving: Vec<Location>,
    /// Objects and payload bytes taken.
    pub objects: u64,
    pub bytes: u64,
    /// Objects passed over: canceled, or not complete when a later one was due.
    pub skipped: u64,
}

impl Cursor {
    pub fn new() -> Self {
        Self::default()
    }

    /// The last object taken in order or by time.
    pub fn played(&self) -> Option<Location> {
        self.played
    }

    fn taken<'a>(&mut self, object: CachedObjectRef<'a>) -> CachedObjectRef<'a> {
        self.objects += 1;
        self.bytes += object.payload_len() as u64;
        object
    }

    /// The next object by location: waits for one still arriving (`None`), passes over a canceled one and
    /// doesn't wait for one never seen, so it never goes back and never stalls on a lost object.
    pub fn take_ready<'a>(&mut self, cache: &'a ObjectCache) -> Option<CachedObjectRef<'a>> {
        loop {
            let object = cache.next_after(self.played)?;
            match object.state() {
                ObjectState::Progressing => return None,
                ObjectState::Canceled => {
                    self.played = Some(object.location());
                    self.skipped += 1;
                }
                ObjectState::Completed => {
                    self.played = Some(object.location());
                    return Some(self.taken(object));
                }
            }
        }
    }

    /// The first complete object after the last one taken, passing over objects still arriving: the candidate
    /// to play by time.
    pub fn peek_complete<'a>(&self, cache: &'a ObjectCache) -> Option<CachedObjectRef<'a>> {
        cache.objects_after(self.played).find(|object| object.state() == ObjectState::Completed)
    }

    /// Takes the object [`Self::peek_complete`] returned, now that it is due: the ones before it are skipped,
    /// those still arriving are also noted for [`Self::take_skipped`]. `None` if it is gone.
    pub fn take_complete<'a>(&mut self, cache: &'a ObjectCache, location: Location) -> Option<CachedObjectRef<'a>> {
        for skipped in cache.objects_after(self.played).take_while(|object| object.location() < location) {
            self.skipped += 1;
            if skipped.state() == ObjectState::Progressing {
                self.skipped_arriving.push(skipped.location());
            }
        }
        self.played = Some(self.played.map_or(location, |played| played.max(location)));
        let object = cache.find(location).filter(|object| object.state() == ObjectState::Completed)?;
        Some(self.taken(object))
    }

    /// The objects skipped by time while they were still arriving: nobody plays them any more, their reception
    /// can be canceled (`Intake::cancel`) unless another consumer of the cache wants them.
    pub fn take_skipped(&mut self) -> Vec<Location> {
        core::mem::take(&mut self.skipped_arriving)
    }

    /// The next complete object not taken yet, as they arrive: neither waits for an earlier one nor skips one
    /// that completes later. For who passes every object on, e.g. to a file or another protocol.
    pub fn take_arrived<'a>(&mut self, cache: &'a ObjectCache) -> Option<CachedObjectRef<'a>> {
        // evicted ones are gone, a canceled one may be restarted
        self.pending.retain(|&location| cache.find(location).is_some());
        let completed = self.pending.iter().position(|&location| cache.find(location).is_some_and(|object| object.state() == ObjectState::Completed));
        if let Some(completed) = completed {
            let object = cache.find(self.pending.remove(completed))?;
            return Some(self.taken(object));
        }
        for (arrival, object) in cache.arrived_since(self.seen.unwrap_or(0)) {
            self.seen = Some(arrival + 1);
            if object.state() == ObjectState::Completed {
                return Some(self.taken(object));
            }
            self.pending.push(object.location());
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use std::vec::Vec;

    use moq_core::Timestamp;
    use moq_object_cache::{fold, NewObject};

    use super::*;

    fn loc(group: u64, object: u64) -> Location {
        Location { group, object }
    }

    /// An object of `len` bytes, `written` of them.
    fn put(cache: &mut ObjectCache, location: Location, len: usize, written: usize) {
        cache.begin(NewObject::new(location, len, Timestamp::default())).unwrap();
        fold(cache, location, written, &[0; 8][..written]);
    }

    fn complete(cache: &mut ObjectCache, location: Location) {
        let len = cache.find(location).unwrap().payload_len();
        fold(cache, location, len, &[0; 8][..len]);
    }

    #[test]
    fn in_order_waits_for_an_earlier_object_still_arriving() {
        let mut cache = ObjectCache::new(8, 64, 64);
        let mut cursor = Cursor::new();
        put(&mut cache, loc(0, 0), 2, 1);
        put(&mut cache, loc(0, 1), 1, 1);
        assert!(cursor.take_ready(&cache).is_none());
        complete(&mut cache, loc(0, 0));
        assert_eq!(cursor.take_ready(&cache).map(|object| object.location()), Some(loc(0, 0)));
        assert_eq!(cursor.take_ready(&cache).map(|object| object.location()), Some(loc(0, 1)));
        assert_eq!((cursor.objects, cursor.bytes, cursor.skipped), (2, 3, 0));
    }

    #[test]
    fn in_order_does_not_wait_for_an_object_never_seen_and_passes_over_a_canceled_one() {
        let mut cache = ObjectCache::new(8, 64, 64);
        let mut cursor = Cursor::new();
        put(&mut cache, loc(0, 1), 1, 0);
        cache.find_mut(loc(0, 1)).unwrap().cancel();
        put(&mut cache, loc(0, 2), 1, 1);
        assert_eq!(cursor.take_ready(&cache).map(|object| object.location()), Some(loc(0, 2)));
        assert_eq!(cursor.skipped, 1);
        // too late
        put(&mut cache, loc(0, 0), 1, 1);
        assert!(cursor.take_ready(&cache).is_none());
    }

    #[test]
    fn by_time_skips_what_is_not_complete_when_a_later_object_is_due() {
        let mut cache = ObjectCache::new(8, 64, 64);
        let mut cursor = Cursor::new();
        put(&mut cache, loc(0, 0), 2, 1);
        put(&mut cache, loc(0, 1), 1, 1);
        assert_eq!(cursor.peek_complete(&cache).map(|object| object.location()), Some(loc(0, 1)));
        // nothing is skipped until it is due
        assert!(cursor.take_skipped().is_empty());
        assert_eq!(cursor.take_complete(&cache, loc(0, 1)).map(|object| object.location()), Some(loc(0, 1)));
        assert_eq!(cursor.take_skipped(), [loc(0, 0)]);
        // too late once it completes
        complete(&mut cache, loc(0, 0));
        assert!(cursor.peek_complete(&cache).is_none());
        assert_eq!(cursor.skipped, 1);
    }

    #[test]
    fn as_they_arrive_takes_each_object_once_none_skipped() {
        let mut cache = ObjectCache::new(8, 64, 64);
        let mut cursor = Cursor::new();
        put(&mut cache, loc(0, 0), 2, 1);
        put(&mut cache, loc(0, 1), 1, 1);
        let arrived = |cursor: &mut Cursor, cache: &ObjectCache| core::iter::from_fn(|| cursor.take_arrived(cache).map(|object| object.location())).collect::<Vec<_>>();
        assert_eq!(arrived(&mut cursor, &cache), [loc(0, 1)]);
        complete(&mut cache, loc(0, 0));
        put(&mut cache, loc(1, 0), 1, 1);
        assert_eq!(arrived(&mut cursor, &cache), [loc(0, 0), loc(1, 0)]);
        assert!(arrived(&mut cursor, &cache).is_empty());
        assert_eq!(cursor.skipped, 0);
    }
}
