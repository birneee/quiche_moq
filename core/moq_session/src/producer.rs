//! A local producer into a cache.

use alloc::vec::Vec;

use moq_core::Timestamp;
use moq_core::wire::property::{PRIOR_GROUP_ID_GAP, PRIOR_OBJECT_ID_GAP};
use moq_core::wire::{KeyValuePair, KeyValuePairs, Location, DEFAULT_PUBLISHER_PRIORITY};
use moq_object_cache::{BeginError, NewObject, ObjectCache};

/// What an object produced carries beyond its payload.
#[derive(Debug, Clone)]
pub struct Produced {
    /// The Subgroup within its Group, a stream of its own when served: e.g. a layer of scalable video.
    pub subgroup_id: u64,
    /// Of its Subgroup, set by the Subgroup's first object: lower is sent first.
    pub publisher_priority: u8,
    pub properties: KeyValuePairs,
    /// When it came to be, e.g. was captured: delivery timeouts count from then.
    pub received_at: Timestamp,
    /// Sent in a datagram, not on its Subgroup's stream (draft-ietf-moq-transport-18 §11.3).
    pub datagram: bool,
}

impl Produced {
    /// In Subgroup 0 at the default priority, without properties.
    pub fn at(received_at: Timestamp) -> Self {
        Self { subgroup_id: 0, publisher_priority: DEFAULT_PUBLISHER_PRIORITY, properties: KeyValuePairs::new(), received_at, datagram: false }
    }
}

/// Puts the objects of a track's original publisher into its cache: numbers them, and tells where its Subgroups
/// and Groups end, which who serves the cache passes on.
///
/// Locations come from the order of what is produced alone, never from what the cache took: an object it can't take
/// is left out, a gap the next one tells. Locations identify objects (draft-ietf-moq-transport-19 §2.4.2), so two
/// publishers of the same content number it alike, and tracks whose Groups line up stay lined up.
#[derive(Debug)]
pub struct Producer {
    next: Location,
    /// The last object of each Subgroup's stream in the current Group, by Subgroup ID: datagrams have none.
    last: Vec<(u64, Location)>,
    /// The largest object of the current Group in the cache.
    largest: Option<Location>,
    /// Groups left out right before the current one, told by its first object cached
    gap: u64,
}

impl Default for Producer {
    fn default() -> Self {
        Self { next: Location { group: 0, object: 0 }, last: Vec::new(), largest: None, gap: 0 }
    }
}

impl Producer {
    pub fn new() -> Self {
        Self::default()
    }

    /// The Location the next object gets.
    pub fn next(&self) -> Location {
        self.next
    }

    /// The next object of the current Group, complete: where it is. Evicts the oldest objects for it, see
    /// `ObjectCache::begin`. One the cache can't take is left out: its location isn't used again, the next object
    /// cached tells the gap (draft-ietf-moq-transport-19 §12.9).
    pub fn push(&mut self, cache: &mut ObjectCache, payload: &[u8], produced: Produced) -> Result<Location, BeginError> {
        // TODO an object of another Publisher Priority than the earlier ones of its Subgroup is cached silently: a
        // Subgroup has a single one (draft-ietf-moq-transport-19 §7), return an error instead
        let Produced { subgroup_id, publisher_priority, mut properties, received_at, datagram } = produced;
        let location = self.next;
        self.next.object += 1;
        if self.gap > 0 {
            properties.insert(KeyValuePair::Varint(PRIOR_GROUP_ID_GAP, self.gap));
        }
        let object_gap = location.object - self.largest.map_or(0, |largest| largest.object + 1);
        if object_gap > 0 {
            properties.insert(KeyValuePair::Varint(PRIOR_OBJECT_ID_GAP, object_gap));
        }
        cache.begin(NewObject { location, subgroup_id, publisher_priority, end_of_subgroup: false, datagram, properties, payload_len: payload.len(), received_at })?;
        let mut object = cache.find_mut(location).expect("the object begun");
        object.unfilled().copy_from_slice(payload);
        object.advance_write_pos(payload.len());
        object.note_completed(received_at);
        if !datagram {
            match self.last.iter_mut().find(|(subgroup, _)| *subgroup == subgroup_id) {
                Some((_, last)) => *last = location,
                None => self.last.push((subgroup_id, location)),
            }
        }
        self.largest = Some(location);
        self.gap = 0;
        Ok(location)
    }

    /// Ends the current Group: its Subgroups' streams end with their last objects, its largest object cached ends the
    /// Group: on its Subgroup's stream, or as a datagram. A Group whose objects were all left out is left out, told by
    /// the next one (draft-ietf-moq-transport-19 §12.8). The next object starts a Group, where a new subscriber joins.
    // TODO the ends follow what the cache took: of two publishers of the same content, one that left out the last
    //  object of a Group ends the Group and its Subgroups' streams earlier, a merge of both (`begin_or_join`) sees a
    //  malformed track (draft-ietf-moq-transport-19 §2.4.2), which `join` doesn't detect
    pub fn end_group(&mut self, cache: &mut ObjectCache) {
        if self.next.object == 0 {
            return;
        }
        for (_, last) in self.last.drain(..) {
            cache.mark_end_of_subgroup(last);
        }
        match self.largest.take() {
            Some(largest) => cache.mark_end_of_group(largest),
            None => self.gap += 1,
        }
        self.next = Location { group: self.next.group + 1, object: 0 };
    }

    /// Ends the current Group and goes on with `group`, the Groups before it left out, e.g. for tracks whose Groups
    /// begin together under the same IDs, also when one of them has no objects for some. The first object of
    /// `group` cached tells the gap (draft-ietf-moq-transport-19 §12.8). Never goes back: an earlier `group` is the
    /// next one the producer starts anyway.
    pub fn start_group(&mut self, cache: &mut ObjectCache, group: u64) {
        self.end_group(cache);
        if let Some(gap) = group.checked_sub(self.next.group).filter(|&gap| gap > 0) {
            self.gap += gap;
            self.next.group = group;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::vec::Vec;

    use super::*;

    fn loc(group: u64, object: u64) -> Location {
        Location { group, object }
    }

    /// Of each cached object, in location order: whether it ends its Subgroup's stream and its Group.
    fn ends(cache: &ObjectCache) -> Vec<(bool, bool)> {
        cache.objects_after(None).map(|object| (object.end_of_subgroup(), object.end_of_group())).collect()
    }

    fn property(cache: &ObjectCache, location: Location, key: moq_core::wire::VarintKey) -> Option<u64> {
        cache.find(location).unwrap().properties().get_varint(key)
    }

    #[test]
    fn objects_are_numbered_and_the_subgroups_of_a_group_end_with_it() {
        let mut cache = ObjectCache::new(8, 64, 64);
        let mut producer = Producer::new();
        let at = Timestamp::from_micros(5);
        let on = |subgroup_id| Produced { subgroup_id, ..Produced::at(at) };
        assert_eq!(producer.push(&mut cache, b"a", on(0)), Ok(loc(0, 0)));
        assert_eq!(producer.push(&mut cache, b"b", on(1)), Ok(loc(0, 1)));
        assert_eq!(producer.push(&mut cache, b"c", on(0)), Ok(loc(0, 2)));
        producer.end_group(&mut cache);
        producer.end_group(&mut cache);
        assert_eq!(producer.push(&mut cache, b"d", on(0)), Ok(loc(1, 0)));

        assert_eq!(ends(&cache), [(false, false), (true, false), (true, true), (false, false)]);
        let object = cache.find(loc(0, 1)).unwrap();
        assert_eq!((object.readable_from(0), object.subgroup_id(), object.received_at(), object.completed_at()), (&b"b"[..], 1, at, Some(at)));
    }

    /// Groups started at chosen IDs leave out those between, the first object after a gap tells it, never going back.
    #[test]
    fn a_group_started_later_tells_the_gap_before_it() {
        let mut cache = ObjectCache::new(8, 64, 64);
        let mut producer = Producer::new();
        let at = Timestamp::from_micros(5);
        producer.start_group(&mut cache, 0);
        assert_eq!(producer.push(&mut cache, b"a", Produced::at(at)), Ok(loc(0, 0)));
        // nothing in groups 1 to 3
        producer.start_group(&mut cache, 2);
        producer.start_group(&mut cache, 4);
        assert_eq!(producer.push(&mut cache, b"b", Produced::at(at)), Ok(loc(4, 0)));
        assert_eq!(producer.push(&mut cache, b"c", Produced::at(at)), Ok(loc(4, 1)));
        producer.start_group(&mut cache, 3);
        assert_eq!(producer.push(&mut cache, b"d", Produced::at(at)), Ok(loc(5, 0)));
        let gap = |location| property(&cache, location, PRIOR_GROUP_ID_GAP);
        assert_eq!([loc(0, 0), loc(4, 0), loc(4, 1), loc(5, 0)].map(gap), [None, Some(3), None, None]);
        assert!(cache.find(loc(0, 0)).unwrap().end_of_group());
        assert_eq!(cache.first_possible(loc(1, 0)), loc(4, 0));
    }

    /// A cache taking objects of at most 4 bytes, for objects it can't take.
    fn small_cache() -> ObjectCache {
        ObjectCache::new(8, 4, 4)
    }

    /// An object the cache can't take is left out: the next one keeps its own location and tells the gap, several
    /// left out in a row add up, and the Group ends with its largest object cached.
    #[test]
    fn an_object_the_cache_cant_take_is_left_out() {
        let mut cache = small_cache();
        let mut producer = Producer::new();
        let at = || Produced::at(Timestamp::from_micros(5));
        assert_eq!(producer.push(&mut cache, b"a", at()), Ok(loc(0, 0)));
        assert_eq!(producer.push(&mut cache, b"too large", at()), Err(BeginError::TooLarge));
        assert_eq!(producer.push(&mut cache, b"b", at()), Ok(loc(0, 2)));
        assert_eq!(producer.push(&mut cache, b"too large", at()), Err(BeginError::TooLarge));
        assert_eq!(producer.push(&mut cache, b"too large", at()), Err(BeginError::TooLarge));
        assert_eq!(producer.push(&mut cache, b"c", at()), Ok(loc(0, 5)));
        assert_eq!(producer.push(&mut cache, b"too large", at()), Err(BeginError::TooLarge));
        producer.end_group(&mut cache);

        let gaps = [loc(0, 0), loc(0, 2), loc(0, 5)].map(|location| property(&cache, location, PRIOR_OBJECT_ID_GAP));
        assert_eq!(gaps, [None, Some(1), Some(2)]);
        assert_eq!(ends(&cache), [(false, false), (false, false), (true, true)]);
        assert_eq!(producer.next(), loc(1, 0));
    }

    /// A Group whose objects were all left out is left out, told by the first object cached after it, as is one
    /// whose first object was left out.
    #[test]
    fn a_group_left_out_entirely_is_told_by_the_next() {
        let mut cache = small_cache();
        let mut producer = Producer::new();
        let at = || Produced::at(Timestamp::from_micros(5));
        producer.push(&mut cache, b"a", at()).unwrap();
        producer.end_group(&mut cache);
        producer.push(&mut cache, b"too large", at()).unwrap_err();
        producer.end_group(&mut cache);
        producer.start_group(&mut cache, 4);
        producer.push(&mut cache, b"too large", at()).unwrap_err();
        assert_eq!(producer.push(&mut cache, b"b", at()), Ok(loc(4, 1)));

        assert_eq!(property(&cache, loc(4, 1), PRIOR_GROUP_ID_GAP), Some(3));
        assert_eq!(property(&cache, loc(4, 1), PRIOR_OBJECT_ID_GAP), Some(1));
        assert_eq!(cache.first_possible(loc(1, 0)), loc(4, 1));
    }

    /// Two publishers of the same content number it alike, whatever their caches take: the objects both have are
    /// at the same locations, so locations identify objects across publishers and line up across tracks.
    #[test]
    fn publishers_of_the_same_content_number_it_alike() {
        let groups: [&[&[u8]]; 3] = [&[b"a", b"too large", b"b"], &[b"too large"], &[b"too large", b"c"]];
        let produce = |mut cache: ObjectCache| {
            let mut producer = Producer::new();
            let mut produced = Vec::new();
            for group in groups {
                for payload in group {
                    if let Ok(location) = producer.push(&mut cache, payload, Produced::at(Timestamp::from_micros(5))) {
                        produced.push((location, payload.to_vec()));
                    }
                }
                producer.end_group(&mut cache);
            }
            produced
        };
        let all = produce(ObjectCache::new(8, 64, 64));
        let some = produce(small_cache());
        assert_eq!(some.len(), 3);
        assert!(some.iter().all(|object| all.contains(object)), "{some:?} in {all:?}");
    }

    /// A datagram ends no Subgroup's stream: the stream object before it does, the datagram ends the Group.
    #[test]
    fn a_datagram_ends_its_group_not_a_subgroup() {
        let mut cache = ObjectCache::new(8, 64, 64);
        let mut producer = Producer::new();
        let at = Timestamp::from_micros(5);
        producer.push(&mut cache, b"a", Produced::at(at)).unwrap();
        producer.push(&mut cache, b"b", Produced { datagram: true, ..Produced::at(at) }).unwrap();
        producer.end_group(&mut cache);
        assert_eq!(ends(&cache), [(true, false), (false, true)]);
        assert_eq!(cache.first_possible(loc(0, 2)), loc(1, 0));
    }
}
