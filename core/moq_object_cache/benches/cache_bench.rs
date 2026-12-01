use criterion::{Criterion, criterion_group, criterion_main};
use moq_object_cache::{NewObject, ObjectCache};
use moq_wire::{Location, Timestamp};

const MAX_CACHED: usize = 64;

fn write_object(cache: &mut ObjectCache, number: u64, payload_len: usize) {
    let location = Location { group: number / 256, object: number % 256 };
    cache.begin(NewObject::new(location, payload_len, Timestamp::default())).unwrap();
    let mut object = cache.find_mut(location).unwrap();
    object.unfilled().fill(0xAB);
    object.advance_write_pos(payload_len);
}

/// A cache that is full: each object written from now on evicts the oldest.
fn full_cache(sizes: &[usize]) -> (ObjectCache, u64) {
    let largest = *sizes.iter().max().unwrap();
    let mut cache = ObjectCache::new(MAX_CACHED, largest, largest);
    for number in 0..MAX_CACHED {
        write_object(&mut cache, number as u64, sizes[number % sizes.len()]);
    }
    (cache, MAX_CACHED as u64)
}

/// Each iteration writes one object and a reader takes the next one by location.
fn bench_steady_state(c: &mut Criterion) {
    // 1 KiB audio frames, and video: mostly ~1 KiB delta frames, a 64 KiB keyframe now and then
    for (name, sizes) in [("equal_size", &[1024][..]), ("mixed_size", &[1024, 1024, 1024, 1024, 1024, 1024, 1024, 65536][..])] {
        c.bench_function(&format!("steady_state_{name}"), |b| {
            let (mut cache, mut number) = full_cache(sizes);
            let mut read = None;
            b.iter(|| {
                write_object(&mut cache, number, sizes[number as usize % sizes.len()]);
                number += 1;
                read = cache.next_after(read).map(|object| {
                    std::hint::black_box(object.readable_from(0).last());
                    object.location()
                });
            });
        });
    }
}

/// Each iteration writes one object and every reader, e.g. a subscriber a relay forwards to, takes what arrived
/// since it last looked.
fn bench_many_readers(c: &mut Criterion) {
    for readers in [1, 1000, 10_000] {
        c.bench_function(&format!("arrived_since_{readers}_readers"), |b| {
            let (mut cache, mut number) = full_cache(&[1024]);
            let mut seen = vec![cache.next_arrival(); readers];
            b.iter(|| {
                write_object(&mut cache, number, 1024);
                number += 1;
                for seen in &mut seen {
                    for (_, object) in cache.arrived_since(*seen) {
                        std::hint::black_box(object.readable_from(0).last());
                    }
                    *seen = cache.next_arrival();
                }
            });
        });
    }
}

criterion_group!(benches, bench_steady_state, bench_many_readers);
criterion_main!(benches);
