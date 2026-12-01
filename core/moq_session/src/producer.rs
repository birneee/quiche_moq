//! A local producer into a cache.

use alloc::vec::Vec;

use moq_core::Timestamp;
use moq_core::wire::{KeyValuePairs, Location, DEFAULT_PUBLISHER_PRIORITY};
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
#[derive(Debug)]
pub struct Producer {
    next: Location,
    /// The last object of each Subgroup's stream in the current Group, by Subgroup ID: datagrams have none.
    last: Vec<(u64, Location)>,
}

impl Default for Producer {
    fn default() -> Self {
        Self { next: Location { group: 0, object: 0 }, last: Vec::new() }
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
    /// `ObjectCache::begin`.
    pub fn push(&mut self, cache: &mut ObjectCache, payload: &[u8], produced: Produced) -> Result<Location, BeginError> {
        let Produced { subgroup_id, publisher_priority, properties, received_at, datagram } = produced;
        let location = self.next;
        cache.begin(NewObject { location, subgroup_id, publisher_priority, end_of_subgroup: false, properties, payload_len: payload.len(), received_at })?;
        let mut object = cache.find_mut(location).expect("the object begun");
        object.unfilled().copy_from_slice(payload);
        object.advance_write_pos(payload.len());
        object.note_completed(received_at);
        if datagram {
            object.set_datagram();
        } else {
            match self.last.iter_mut().find(|(subgroup, _)| *subgroup == subgroup_id) {
                Some((_, last)) => *last = location,
                None => self.last.push((subgroup_id, location)),
            }
        }
        self.next.object += 1;
        Ok(location)
    }

    /// Ends the current Group: its Subgroups' streams end with their last objects, its largest object, the last
    /// one produced, ends the Group: on its Subgroup's stream, or as a datagram. The next object starts a Group,
    /// where a new subscriber joins.
    pub fn end_group(&mut self, cache: &mut ObjectCache) {
        let Some(object) = self.next.object.checked_sub(1) else { return };
        for (_, last) in self.last.drain(..) {
            cache.mark_end_of_subgroup(last);
        }
        cache.mark_end_of_group(Location { group: self.next.group, object });
        self.next = Location { group: self.next.group + 1, object: 0 };
    }
}

#[cfg(test)]
mod tests {
    use std::vec::Vec;

    use super::*;

    fn loc(group: u64, object: u64) -> Location {
        Location { group, object }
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

        let ends: Vec<(bool, bool)> = cache.objects_after(None).map(|object| (object.end_of_subgroup(), object.end_of_group())).collect();
        assert_eq!(ends, [(false, false), (true, false), (true, true), (false, false)]);
        let object = cache.find(loc(0, 1)).unwrap();
        assert_eq!((object.readable_from(0), object.subgroup_id(), object.received_at(), object.completed_at()), (&b"b"[..], 1, at, Some(at)));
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
        let ends: Vec<(bool, bool)> = cache.objects_after(None).map(|object| (object.end_of_subgroup(), object.end_of_group())).collect();
        assert_eq!(ends, [(true, false), (false, true)]);
        assert_eq!(cache.first_possible(loc(0, 2)), loc(1, 0));
    }
}
