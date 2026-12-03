use std::vec::Vec;

use moq_wire::{Location, Timestamp};

use crate::{begin_or_join, fold, BeginError, JoinError, NewObject, ObjectCache, ObjectState};

fn loc(group: u64, object: u64) -> Location {
    Location { group, object }
}

fn new(location: Location, payload_len: usize) -> NewObject {
    NewObject::new(location, payload_len, Timestamp::default())
}

/// Begins an object of `payload` and writes all of it.
fn put(cache: &mut ObjectCache, location: Location, payload: &[u8]) -> Vec<Location> {
    cache.begin(new(location, payload.len())).unwrap();
    let evicted = cache.evicted().to_vec();
    let mut object = cache.find_mut(location).unwrap();
    object.unfilled().copy_from_slice(payload);
    object.advance_write_pos(payload.len());
    evicted
}

fn locations<'a>(objects: impl Iterator<Item = crate::CachedObjectRef<'a>>) -> Vec<Location> {
    objects.map(|object| object.location()).collect()
}

#[test]
fn empty() {
    let cache = ObjectCache::new(4, 64, 64);
    assert!(cache.is_empty());
    assert!(cache.latest().is_none());
    assert!(cache.find(loc(0, 0)).is_none());
    assert!(cache.next_after(None).is_none());
    assert_eq!(cache.allocated_bytes(), 0);
}

#[test]
fn an_object_is_readable_as_far_as_it_is_written() {
    let mut cache = ObjectCache::new(4, 64, 64);
    cache.begin(new(loc(0, 0), 10)).unwrap();
    assert_eq!(cache.latest().unwrap().state(), ObjectState::Progressing);
    assert_eq!(cache.latest().unwrap().readable_from(0), &[] as &[u8]);
    let mut object = cache.latest_mut().unwrap();
    object.unfilled()[..3].copy_from_slice(&[1, 2, 3]);
    object.advance_write_pos(3);
    assert_eq!(cache.latest().unwrap().readable_from(0), &[1, 2, 3]);
    assert_eq!(cache.latest().unwrap().readable_from(2), &[3]);
    let mut object = cache.latest_mut().unwrap();
    object.unfilled().copy_from_slice(&[4, 5, 6, 7, 8, 9, 10]);
    object.advance_write_pos(7);
    assert_eq!(cache.latest().unwrap().state(), ObjectState::Completed);
    assert_eq!(cache.latest().unwrap().readable_from(0), &[1, 2, 3, 4, 5, 6, 7, 8, 9, 10]);
}

#[test]
fn an_object_keeps_what_it_was_begun_with() {
    let mut cache = ObjectCache::new(4, 64, 64);
    let received_at = Timestamp::from_micros(42);
    cache.begin(NewObject { subgroup_id: 3, publisher_priority: 7, ..NewObject::new(loc(1, 2), 0, received_at) }).unwrap();
    let object = cache.find(loc(1, 2)).unwrap();
    assert_eq!((object.subgroup_id(), object.publisher_priority(), object.received_at()), (3, 7, received_at));
    assert_eq!(object.state(), ObjectState::Completed, "without payload");
}

#[test]
fn the_oldest_object_is_evicted_beyond_the_number_of_objects() {
    let mut cache = ObjectCache::new(3, 8, 8);
    let evicted: Vec<Location> = (0..4).flat_map(|i| put(&mut cache, loc(0, i), &[i as u8])).collect();
    assert_eq!(evicted, [loc(0, 0)]);
    assert!(cache.find(loc(0, 0)).is_none());
    assert_eq!(cache.find(loc(0, 3)).unwrap().readable_from(0), &[3]);
    assert_eq!(cache.len(), 3);
}

/// An object larger than average evicts as many old ones as it needs.
#[test]
fn the_oldest_objects_are_evicted_beyond_the_bytes() {
    // 8 bytes together
    let mut cache = ObjectCache::new(2, 6, 4);
    cache.begin(new(loc(0, 0), 4)).unwrap();
    cache.begin(new(loc(0, 1), 4)).unwrap();
    cache.begin(new(loc(0, 2), 6)).unwrap();
    assert_eq!(cache.evicted(), [loc(0, 0), loc(0, 1)]);
    assert!(cache.find(loc(0, 2)).is_some());
    cache.begin(new(loc(0, 3), 2)).unwrap();
    assert!(cache.evicted().is_empty(), "fits next to it");
}

#[test]
fn an_object_larger_than_allowed_is_rejected() {
    let mut cache = ObjectCache::new(3, 10, 10);
    assert_eq!(cache.begin(new(loc(0, 0), 11)), Err(BeginError::TooLarge));
    // larger than all the bytes together
    let mut cache = ObjectCache::new(2, 10, 4);
    assert_eq!(cache.begin(new(loc(0, 0), 9)), Err(BeginError::TooLarge));
    assert!(cache.is_empty());
}

#[test]
fn a_duplicate_is_rejected() {
    let mut cache = ObjectCache::new(4, 8, 8);
    cache.begin(new(loc(0, 5), 4)).unwrap();
    assert_eq!(cache.begin(new(loc(0, 5), 4)), Err(BeginError::Stale));
}

/// Independent subgroups are discovered in any order, e.g. several streams readable at once after a stall.
#[test]
fn lookups_go_by_location_whatever_the_order_of_arrival() {
    let mut cache = ObjectCache::new(4, 8, 8);
    for object in [5, 3, 7] {
        put(&mut cache, loc(0, object), &[object as u8]);
    }
    assert_eq!(locations(cache.objects_after(None)), [loc(0, 3), loc(0, 5), loc(0, 7)]);
    assert_eq!(cache.next_after(Some(loc(0, 3))).unwrap().location(), loc(0, 5));
    assert_eq!(cache.next_after(Some(loc(0, 4))).unwrap().location(), loc(0, 5));
    assert!(cache.next_after(Some(loc(0, 7))).is_none());
    assert_eq!(cache.latest().unwrap().location(), loc(0, 7));
    assert_eq!(cache.find(loc(0, 3)).unwrap().readable_from(0), &[3]);
    assert_eq!(cache.find(loc(0, 5)).unwrap().readable_from(0), &[5]);
}

/// Eviction goes by arrival, not by location.
#[test]
fn lookups_stay_right_once_an_object_between_others_is_evicted() {
    let mut cache = ObjectCache::new(3, 8, 8);
    for object in [3, 1, 9] {
        put(&mut cache, loc(0, object), &[object as u8]);
    }
    assert_eq!(put(&mut cache, loc(0, 10), &[10]), [loc(0, 3)]);
    assert_eq!(locations(cache.objects_after(None)), [loc(0, 1), loc(0, 9), loc(0, 10)]);
    assert_eq!(cache.find(loc(0, 9)).unwrap().readable_from(0), &[9]);
    assert!(cache.find(loc(0, 3)).is_none());
}

#[test]
fn a_reader_finds_what_arrived_since_it_last_looked() {
    let mut cache = ObjectCache::new(3, 8, 8);
    let arrived = |cache: &ObjectCache, from| cache.arrived_since(from).map(|(arrival, object)| (arrival, object.location())).collect::<Vec<_>>();
    put(&mut cache, loc(0, 5), &[5]);
    put(&mut cache, loc(0, 3), &[3]);
    assert_eq!(arrived(&cache, 0), [(0, loc(0, 5)), (1, loc(0, 3))]);
    let seen = cache.next_arrival();
    assert!(arrived(&cache, seen).is_empty());
    put(&mut cache, loc(0, 7), &[7]);
    assert_eq!(arrived(&cache, seen), [(2, loc(0, 7))]);

    // a reader further back than the oldest object missed what was evicted
    put(&mut cache, loc(0, 8), &[8]);
    assert_eq!(cache.first_arrival(), 1);
    assert_eq!(arrived(&cache, 0), [(1, loc(0, 3)), (2, loc(0, 7)), (3, loc(0, 8))]);
}

#[test]
fn memory_is_allocated_as_objects_arrive() {
    // room for 64 MiB
    let mut cache = ObjectCache::new(1024, 1 << 20, 1 << 16);
    for object in 0..3 {
        put(&mut cache, loc(0, object), &[0; 100]);
    }
    assert!(cache.allocated_bytes() < 1024, "{}", cache.allocated_bytes());
}

#[test]
fn memory_of_evicted_objects_is_freed() {
    // 100 kB together
    let mut cache = ObjectCache::new(1000, 1000, 100);
    for object in 0..10_000 {
        put(&mut cache, loc(0, object), &[object as u8; 1000]);
    }
    assert_eq!(cache.len(), 100);
    assert_eq!(cache.find(loc(0, 9_999)).unwrap().readable_from(0), &[9_999u64 as u8; 1000]);
    assert_eq!(cache.find(loc(0, 9_900)).unwrap().readable_from(0), &[9_900u64 as u8; 1000]);
    // the objects, a segment partly evicted, one filling and a spare
    assert!(cache.allocated_bytes() <= 100_000 + 3 * 65_536, "{}", cache.allocated_bytes());
}

/// A cache with all its memory reserved allocates nothing while it runs: short of a free segment it evicts.
#[test]
fn a_cache_with_all_its_memory_reserved_does_not_allocate() {
    // 256 kB together
    let mut cache = ObjectCache::new(256, 1000, 1000);
    cache.reserve(usize::MAX).unwrap();
    let reserved = cache.allocated_bytes();
    assert_eq!(reserved, 4 * 65_536, "whole segments");
    for object in 0..10_000 {
        put(&mut cache, loc(0, object), &[object as u8; 1000]);
        assert_eq!(cache.allocated_bytes(), reserved);
    }
    // less than its limit of 256: the segment the oldest objects are in is partly evicted
    assert!((128..=256).contains(&cache.len()), "{}", cache.len());
    assert_eq!(cache.find(loc(0, 9_999)).unwrap().readable_from(0), &[9_999u64 as u8; 1000]);
}

/// An object larger than a segment is allocated on its own, also with all memory reserved: it evicts no more than
/// the limits need, and takes no reserved segment.
#[test]
fn an_object_larger_than_a_segment_is_allocated_on_its_own() {
    // 300 kB together
    let mut cache = ObjectCache::new(10, 200_000, 30_000);
    cache.reserve(usize::MAX).unwrap();
    let reserved = cache.allocated_bytes();
    for object in 0..3 {
        put(&mut cache, loc(0, object), &[1; 1000]);
    }
    assert!(put(&mut cache, loc(1, 0), &[2; 100_000]).is_empty());
    assert_eq!(cache.len(), 4);
    assert_eq!(cache.find(loc(1, 0)).unwrap().readable_from(0), &[2; 100_000]);
    assert_eq!(cache.allocated_bytes(), reserved + 100_000);
}

/// What is reserved is kept, more is allocated as needed and freed again.
#[test]
fn memory_beyond_what_is_reserved_comes_and_goes() {
    // 1 MB together
    let mut cache = ObjectCache::new(1000, 1000, 1000);
    cache.reserve(65_536).unwrap();
    assert_eq!(cache.allocated_bytes(), 65_536);
    for object in 0..1000 {
        put(&mut cache, loc(0, object), &[0; 1000]);
    }
    assert!(cache.allocated_bytes() >= 1_000_000);
    // a group of small objects evicts the large ones: what is reserved and a spare remain
    for object in 0..1000 {
        put(&mut cache, loc(1, object), &[0; 10]);
    }
    assert!((65_536..=2 * 65_536).contains(&cache.allocated_bytes()), "{}", cache.allocated_bytes());
}

/// Evictions are told without an allocation per `begin`.
#[test]
fn evictions_are_those_of_the_last_begin() {
    let mut cache = ObjectCache::new(1, 8, 8);
    put(&mut cache, loc(0, 0), &[0]);
    assert_eq!(put(&mut cache, loc(0, 1), &[1]), [loc(0, 0)]);
    // a duplicate evicts nothing, and neither does joining it
    assert_eq!(cache.begin(new(loc(0, 1), 1)), Err(BeginError::Stale));
    assert!(cache.evicted().is_empty());
    put(&mut cache, loc(0, 2), &[2]);
    begin_or_join(&mut cache, new(loc(0, 2), 1)).unwrap();
    assert!(cache.evicted().is_empty());
}

#[test]
fn an_object_larger_than_a_segment_is_stored_in_one_piece() {
    let mut cache = ObjectCache::new(4, 1 << 20, 1 << 20);
    put(&mut cache, loc(0, 0), &[1; 10]);
    put(&mut cache, loc(0, 1), &[2; 200_000]);
    put(&mut cache, loc(0, 2), &[3; 10]);
    assert_eq!(cache.find(loc(0, 1)).unwrap().readable_from(0), &[2; 200_000]);
    assert_eq!(cache.find(loc(0, 2)).unwrap().readable_from(0), &[3; 10]);
}

// ── begin_or_join / fold (multi-source merge) ───────────────────────────────

#[test]
fn single_source_fills_whole_object() {
    let mut cache = ObjectCache::new(4, 64, 64);
    begin_or_join(&mut cache, new(loc(0, 0), 10)).ok().unwrap();
    fold(&mut cache, loc(0, 0), 5, b"hello");
    fold(&mut cache, loc(0, 0), 10, b"world");
    let obj = cache.find(loc(0, 0)).unwrap();
    assert_eq!(obj.state(), ObjectState::Completed);
    assert_eq!(obj.readable_from(0), b"helloworld");
}

#[test]
fn second_source_joins_instead_of_erroring() {
    let mut cache = ObjectCache::new(4, 64, 64);
    begin_or_join(&mut cache, new(loc(0, 0), 10)).ok().unwrap();
    let joined = begin_or_join(&mut cache, new(loc(0, 0), 10));
    assert_eq!(joined, Ok(()));
}

#[test]
fn mismatched_join_is_rejected() {
    let mut cache = ObjectCache::new(4, 64, 64);
    begin_or_join(&mut cache, new(loc(0, 0), 10)).ok().unwrap();
    let joined = begin_or_join(&mut cache, new(loc(0, 0), 5));
    assert!(matches!(joined, Err(JoinError::Mismatch)));
}

/// The same object as a datagram and on a subgroup: a different Forwarding Preference (draft-ietf-moq-transport-19
/// §2.4.2).
#[test]
fn a_different_forwarding_preference_is_rejected() {
    let mut cache = ObjectCache::new(4, 64, 64);
    begin_or_join(&mut cache, new(loc(0, 0), 10)).unwrap();
    let joined = begin_or_join(&mut cache, NewObject { datagram: true, ..new(loc(0, 0), 10) });
    assert_eq!(joined, Err(JoinError::Mismatch));
}

/// Only Immutable Properties must agree, mutable ones may differ between sources (§2.4.2).
#[test]
fn sources_may_differ_in_mutable_properties_only() {
    use moq_wire::property::{IMMUTABLE_PROPERTIES, OBJECT_DELIVERY_TIMEOUT};
    use moq_wire::KeyValuePair;
    let mut cache = ObjectCache::new(4, 64, 64);
    let immutable = |value: &[u8]| KeyValuePair::Bytes(IMMUTABLE_PROPERTIES, value.to_vec());
    let properties = [immutable(b"a"), KeyValuePair::Varint(OBJECT_DELIVERY_TIMEOUT, 1)].into_iter().collect();
    begin_or_join(&mut cache, NewObject { properties, ..new(loc(0, 0), 10) }).unwrap();
    let mutable_differs = [immutable(b"a")].into_iter().collect();
    assert_eq!(begin_or_join(&mut cache, NewObject { properties: mutable_differs, ..new(loc(0, 0), 10) }), Ok(()));
    let immutable_differs = [immutable(b"b")].into_iter().collect();
    let joined = begin_or_join(&mut cache, NewObject { properties: immutable_differs, ..new(loc(0, 0), 10) });
    assert_eq!(joined, Err(JoinError::Mismatch));
}

#[test]
fn slower_source_bytes_already_covered_are_discarded_not_duplicated() {
    let mut cache = ObjectCache::new(4, 64, 64);
    begin_or_join(&mut cache, new(loc(0, 0), 10)).ok().unwrap();
    // Fast source delivers everything first.
    fold(&mut cache, loc(0, 0), 10, b"helloworld");
    assert_eq!(cache.find(loc(0, 0)).unwrap().state(), ObjectState::Completed);
    // Slow source's (identical, now-redundant) bytes arrive after — must not
    // double-write or corrupt the already-complete object.
    fold(&mut cache, loc(0, 0), 10, b"helloworld");
    let obj = cache.find(loc(0, 0)).unwrap();
    assert_eq!(obj.readable_from(0), b"helloworld");
}

#[test]
fn partial_overlap_writes_only_the_new_tail() {
    let mut cache = ObjectCache::new(4, 64, 64);
    begin_or_join(&mut cache, new(loc(0, 0), 10)).ok().unwrap();
    fold(&mut cache, loc(0, 0), 5, b"hello"); // a: write_pos now 5
    // b's own read cursor starts from 0 too, delivering the same 10-byte
    // object in one chunk — first 5 bytes already covered by a, only the
    // last 5 ("world") are genuinely new.
    fold(&mut cache, loc(0, 0), 10, b"helloworld");
    let obj = cache.find(loc(0, 0)).unwrap();
    assert_eq!(obj.state(), ObjectState::Completed);
    assert_eq!(obj.readable_from(0), b"helloworld");
}

#[test]
fn join_order_independent() {
    // B begins first, A joins — symmetric with the more common "A begins, B
    // joins" case exercised elsewhere.
    let mut cache = ObjectCache::new(4, 64, 64);
    begin_or_join(&mut cache, new(loc(0, 0), 4)).ok().unwrap();
    let joined = begin_or_join(&mut cache, new(loc(0, 0), 4));
    assert_eq!(joined, Ok(()));
    fold(&mut cache, loc(0, 0), 4, b"data");
    assert_eq!(cache.find(loc(0, 0)).unwrap().state(), ObjectState::Completed);
}

#[test]
fn fold_after_eviction_is_a_harmless_no_op() {
    let mut cache = ObjectCache::new(1, 64, 64); // capacity 1: next begin() evicts
    begin_or_join(&mut cache, new(loc(0, 0), 10)).ok().unwrap();
    // Someone else's object evicts loc(0,0) before this source finishes it.
    begin_or_join(&mut cache, new(loc(0, 1), 10)).ok().unwrap();
    assert!(cache.find(loc(0, 0)).is_none());
    fold(&mut cache, loc(0, 0), 10, b"helloworld"); // must not panic
}

/// A chunk starting past the write position, e.g. from a source still
/// delivering a `loc` that was evicted and begun again, is not written.
#[test]
fn fold_ignores_chunk_after_gap() {
    let mut cache = ObjectCache::new(2, 8, 8);
    begin_or_join(&mut cache, new(loc(0, 0), 6)).ok().unwrap();
    fold(&mut cache, loc(0, 0), 6, b"def");
    assert_eq!(cache.find(loc(0, 0)).unwrap().write_pos(), 0);
    fold(&mut cache, loc(0, 0), 3, b"abc");
    fold(&mut cache, loc(0, 0), 6, b"def");
    assert_eq!(cache.find(loc(0, 0)).unwrap().readable_from(0), b"abcdef");
}

/// `generation()` must bump on every successful `begin()`, and only that: not on a rejected `begin()`, nor on
/// writes to an object already begun, those add no object for a reader to be told about.
#[test]
fn generation_bumps_only_on_successful_begin() {
    let mut cache = ObjectCache::new(4, 64, 64);
    assert_eq!(cache.generation(), 0);
    cache.begin(new(loc(0, 0), 4)).unwrap();
    assert_eq!(cache.generation(), 1);
    cache.begin(new(loc(0, 1), 4)).unwrap();
    assert_eq!(cache.generation(), 2);

    // a duplicate
    assert!(cache.begin(new(loc(0, 0), 4)).is_err());
    assert_eq!(cache.generation(), 2);

    {
        let mut o = cache.find_mut(loc(0, 1)).unwrap();
        o.unfilled()[0] = 1;
        o.advance_write_pos(1);
    }
    cache.mark_end_of_subgroup(loc(0, 1));
    assert_eq!(cache.generation(), 2);
}

#[test]
fn join_restarts_canceled_object() {
    let mut cache = ObjectCache::new(4, 64, 64);
    begin_or_join(&mut cache, new(loc(0, 0), 4)).unwrap();
    fold(&mut cache, loc(0, 0), 2, b"ab");
    let mut obj = cache.find_mut(loc(0, 0)).unwrap();
    obj.set_subgroup_reset();
    obj.cancel();

    assert_eq!(begin_or_join(&mut cache, new(loc(0, 0), 4)), Ok(()));
    let obj = cache.find(loc(0, 0)).unwrap();
    assert_eq!(obj.state(), ObjectState::Progressing);
    assert_eq!(obj.write_pos(), 0);
    assert!(!obj.subgroup_reset());
    fold(&mut cache, loc(0, 0), 4, b"abcd");
    assert_eq!(cache.find(loc(0, 0)).unwrap().state(), ObjectState::Completed);
}

/// The same track from two sources: an object is canceled once both gave it up, not when one did.
#[test]
fn an_object_is_canceled_once_its_last_source_abandons_it() {
    let mut cache = ObjectCache::new(4, 64, 64);
    begin_or_join(&mut cache, new(loc(0, 0), 4)).unwrap();
    begin_or_join(&mut cache, new(loc(0, 0), 4)).unwrap();
    fold(&mut cache, loc(0, 0), 2, b"ab");
    assert!(!crate::abandon(&mut cache, loc(0, 0)));
    assert_eq!(cache.find(loc(0, 0)).unwrap().state(), ObjectState::Progressing);
    assert!(crate::abandon(&mut cache, loc(0, 0)));
    assert_eq!(cache.find(loc(0, 0)).unwrap().state(), ObjectState::Canceled);

    // a complete object stays, whoever abandons it
    begin_or_join(&mut cache, new(loc(0, 1), 1)).unwrap();
    fold(&mut cache, loc(0, 1), 1, b"x");
    assert!(!crate::abandon(&mut cache, loc(0, 1)));
    assert_eq!(cache.find(loc(0, 1)).unwrap().state(), ObjectState::Completed);
    assert!(!crate::abandon(&mut cache, loc(9, 9)), "not cached");
}

/// What is known not to exist is passed over, nothing else (draft-ietf-moq-transport-19 §2.1).
mod first_possible {
    use super::*;
    use moq_wire::object::ObjectStatus;
    use moq_wire::property::{PRIOR_GROUP_ID_GAP, PRIOR_OBJECT_ID_GAP};
    use moq_wire::{KeyValuePair, KeyValuePairs};

    fn with(key: moq_wire::VarintKey, gap: u64) -> KeyValuePairs {
        [KeyValuePair::Varint(key, gap)].into_iter().collect()
    }

    #[test]
    fn an_unknown_location_stays() {
        let mut cache = ObjectCache::new(10, 10, 10);
        put(&mut cache, loc(0, 0), b"a");
        put(&mut cache, loc(0, 2), b"c");
        assert_eq!(cache.first_possible(loc(0, 1)), loc(0, 1));
        assert_eq!(cache.first_possible(loc(0, 2)), loc(0, 2));
    }

    #[test]
    fn the_rest_of_an_ended_group_is_passed_over() {
        let mut cache = ObjectCache::new(10, 10, 10);
        put(&mut cache, loc(0, 0), b"a");
        cache.mark_end_of_group(loc(0, 0));
        // END_OF_GROUP alone: the Subgroup may have more objects
        assert_eq!(cache.first_possible(loc(0, 1)), loc(0, 1));
        cache.mark_end_of_subgroup(loc(0, 0));
        assert_eq!(cache.first_possible(loc(0, 1)), loc(1, 0));
    }

    #[test]
    fn statuses_end_the_group_and_the_track() {
        let mut cache = ObjectCache::new(10, 10, 10);
        put(&mut cache, loc(0, 1), b"");
        cache.find_mut(loc(0, 1)).unwrap().set_status(ObjectStatus::EndOfGroup);
        assert_eq!(cache.first_possible(loc(0, 2)), loc(1, 0));
        put(&mut cache, loc(1, 0), b"");
        cache.find_mut(loc(1, 0)).unwrap().set_status(ObjectStatus::EndOfTrack);
        assert_eq!(cache.first_possible(loc(1, 1)), Location { group: u64::MAX, object: u64::MAX });
    }

    #[test]
    fn prior_gaps_pass_over_objects_and_groups() {
        let mut cache = ObjectCache::new(10, 10, 10);
        cache.begin(NewObject { properties: with(PRIOR_OBJECT_ID_GAP, 2), ..new(loc(0, 3), 0) }).unwrap();
        assert_eq!(cache.first_possible(loc(0, 0)), loc(0, 0));
        assert_eq!(cache.first_possible(loc(0, 1)), loc(0, 3));
        cache.begin(NewObject { properties: with(PRIOR_GROUP_ID_GAP, 2), ..new(loc(4, 0), 0) }).unwrap();
        assert_eq!(cache.first_possible(loc(1, 0)), loc(1, 0));
        assert_eq!(cache.first_possible(loc(2, 5)), loc(4, 0));
    }

    #[test]
    fn a_range_marked_absent_is_passed_over_until_older_than_the_cache() {
        let mut cache = ObjectCache::new(2, 10, 10);
        put(&mut cache, loc(0, 0), b"a");
        cache.mark_absent(loc(0, 1), loc(2, 0));
        assert_eq!(cache.first_possible(loc(1, 3)), loc(2, 0));
        put(&mut cache, loc(2, 0), b"b");
        put(&mut cache, loc(3, 0), b"c");
        assert_eq!(cache.first_possible(loc(1, 3)), loc(1, 3), "forgotten with the evicted object");
    }
}
