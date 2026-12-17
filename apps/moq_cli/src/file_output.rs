//! Writes received LoC objects to a file or stdout.
//!
//! Objects flow through the shared `LocalTrack::cache` (a `ObjectCache`).
//! Each `FileOutputState` keeps a `last_written` cursor into that cache.  On
//! every drain call it pulls the next complete object, encodes it (fMP4 fragment,
//! raw bytes, or line-delimited text), and writes the result non-blocking.  If
//! the fd blocks, encoded bytes are held in `buf` until the next WRITABLE event.
//! If the upstream cache evicts an object before this output has written it, the
//! object is silently skipped — same semantics as the object-cache → subscriber
//! relay path.
//!
//! An object arriving after a later one was written is dropped. With a maximum jitter (`#max_jitter`) an object waits
//! while an earlier one may still arrive: until a jitter buffer of that maximum delay plays it, by its LOC timestamp,
//! else that long after it arrived. What is known not to exist, `ObjectCache::first_possible`, isn't waited for.
//!
//! An output times objects out like a subscription (draft-ietf-moq-transport-19 §8): of its own
//! OBJECT_DELIVERY_TIMEOUT (`#object_delivery_timeout`) and the publisher's, Track Properties, the smaller applies. An
//! object the output gets to longer than that after its first byte arrived isn't written, and neither is the rest of
//! its Subgroup; of a datagram only the object.

use std::fs::File;
use std::io::Write;
use std::str::FromStr;
use std::time::{Duration, Instant};

use log::warn;
use moq_loc::{LocProperties, Timescale, Timestamp};
use moq_object_cache::{CachedObjectRef, ObjectCache, ObjectState};
use moq_playback::{Arrival, JitterBuffer};
use moq_core::DeliveryTimeouts;
use moq_wire::object::ObjectStatus;
use crate::fmp4_write;
use crate::local_track::SAMPLE_DURATION_HEADER_ID;
use moq_wire::{KeyValuePairs, Location};

/// The timescale of an fMP4 output: microseconds.
const MICROS: u32 = Timescale::WALL_CLOCK.0 as u32;

/// Output format for a subscribed track. Used as both the initial constructor
/// argument and the running state — `Auto` resolves to `FMp4` or `Lines` on
/// the first received object; the other variants are set immediately.
#[derive(Debug, Clone)]
pub enum OutputKind {
    /// Auto-detect from the LOC properties of the first object.
    /// Resolves to `FMp4` if VideoConfig is present, `Lines` otherwise.
    Auto { delimiter: u8 },
    /// Raw concatenated payloads — no framing, no delimiter.
    Raw,
    /// Reconstruct an fMP4 container (ftyp + moov + mdat) from LoC headers, its times in µs (`MICROS`).
    FMp4 {
        timestamps: OutputTimestamps,
        seq: u32,
        /// The location and source decode time of the sample written last.
        prev_sample: Option<(Location, u64)>,
        sample_duration: u32,
        moov_written: bool,
        /// When the first sample was written, for `OutputTimestamps::Immediate`.
        first_written: Option<Instant>,
        /// The decode time written last with `OutputTimestamps::Immediate`.
        written_decode_time: u64,
    },
    /// Append `delimiter` after each object payload.
    Lines { delimiter: u8 },
}

impl OutputKind {
    pub fn auto(delimiter: u8) -> Self { Self::Auto { delimiter } }
    pub fn raw() -> Self { Self::Raw }
    pub fn fmp4(timestamps: OutputTimestamps) -> Self {
        Self::FMp4 { timestamps, seq: 0, prev_sample: None, sample_duration: 0, moov_written: false, first_written: None, written_decode_time: 0 }
    }
    pub fn lines(delimiter: u8) -> Self { Self::Lines { delimiter } }
}

/// The decode timestamps of an fMP4 output. None delays a write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputTimestamps {
    /// The source material's, from each object's LoC Timestamp.
    Source,
    /// When each sample is written, so a player plays it immediately.
    Immediate,
}
// TODO a playout buffer smoothing network jitter: an output holding objects for a target delay, releasing each by
//  its source timestamp and a little faster or slower to keep the level of those held, written with Immediate
//  timestamps. Rewriting timestamps by the objects waiting to be written can't: a player reading promptly lets none
//  wait, the buffer is the player's, which moq_cli can't see

impl FromStr for OutputTimestamps {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "source" => Ok(Self::Source),
            "immediate" => Ok(Self::Immediate),
            _ => Err(format!("unknown timestamps {s:?}: expected source, immediate")),
        }
    }
}

pub struct FileOutputState {
    file: File,
    kind: OutputKind,
    /// Cursor: location of the last object written to `file` or passed over.
    last_written: Option<Location>,
    /// This output's delivery timeouts, like a subscriber's.
    delivery_timeouts: DeliveryTimeouts,
    /// The Subgroups an object of timed out, `(group, subgroup)`: the rest of each isn't written.
    timed_out_subgroups: Vec<(u64, u64)>,
    /// The next object to write and since when the output could write it, what its timeout counts.
    next: Option<(Location, Instant)>,
    /// Encoded bytes of the object currently being written to `file` — a
    /// copy taken at `stage_object()` time, since the upstream cache may
    /// evict the object before a blocking sink finishes draining it. Never holds more
    /// than one object's worth: `drain()` won't pull the next object from
    /// the cache while any of this one is still unwritten, so writes are
    /// atomic (a whole object reaches `file`, or none of it does yet).
    buf: Vec<u8>,
    /// Byte offset into `buf` already written to `file`.
    buf_offset: usize,
    /// With a maximum jitter: how long an object waits for earlier ones that may still arrive.
    jitter: Option<JitterBuffer>,
    /// The object waiting for earlier ones, as the jitter buffer noted it, and when it arrived.
    head: Option<(Location, Arrival, Instant)>,
    /// When the object waiting is due.
    due: Option<Instant>,
}

impl FileOutputState {
    /// Without `max_jitter` an object is written once it is the next one cached. `object_delivery_timeout` is this
    /// output's own, 0 none.
    pub fn new(file: File, kind: OutputKind, max_jitter: Option<Duration>, object_delivery_timeout: Option<Duration>) -> Self {
        let jitter = max_jitter.map(|max| JitterBuffer::new(Duration::ZERO, max));
        Self {
            file, kind, last_written: None,
            delivery_timeouts: DeliveryTimeouts { object: object_delivery_timeout, subgroup: None },
            timed_out_subgroups: Vec::new(), next: None,
            buf: Vec::new(), buf_offset: 0, jitter, head: None, due: None,
        }
    }

    /// When an object waiting for earlier ones is due, see `drain`.
    pub fn due(&self) -> Option<Instant> {
        self.due
    }

    /// Pull the next object(s) from `cache`, encode, and write non-blocking.
    /// Stops when the fd blocks (remainder stays in `buf`), the cache is
    /// exhausted, or the next object waits for earlier ones (`due`); `start` is
    /// where the subscriptions begin, the first object expected.
    /// Call on every WRITABLE event, after every cache push, and once due.
    pub fn drain(&mut self, cache: &ObjectCache, track_properties: &KeyValuePairs, start: Option<Location>, now: Instant) {
        self.due = None;
        drain_pending(&self.file, &mut self.buf, &mut self.buf_offset);
        if !self.buf.is_empty() { return; }

        while let Some(obj) = cache.next_after(self.last_written) {
            let loc = obj.location();
            if self.timed_out(&obj, track_properties, now) {
                self.last_written = Some(loc);
                continue;
            }
            if obj.state() == ObjectState::Progressing { break; }
            if let Some(due) = self.wait(cache, track_properties, &obj, start, now) {
                self.due = Some(due);
                return;
            }
            self.head = None;
            // A canceled object (source stream reset/dropped mid-transfer,
            // e.g. expired past max_cache_duration) never actually received
            // its full payload — see `ObjectMeta::cancel`'s docs. Skip
            // writing anything for it rather than emitting a bare
            // delimiter for content that was never actually received.
            // An Object Status without payload, e.g. End of Group, has no content either.
            if obj.state() != ObjectState::Canceled && obj.status() == ObjectStatus::Normal {
                self.stage_object(obj, cache, track_properties, now);
            }
            self.last_written = Some(loc);

            drain_pending(&self.file, &mut self.buf, &mut self.buf_offset);
            if !self.buf.is_empty() { return; }
        }
    }

    /// Whether `obj`, the next one, isn't to be written: its Subgroup timed out, or the output got to it longer than
    /// the delivery timeout after its first byte arrived, which times out the rest of its Subgroup too. An object
    /// still arriving while the output waits for it isn't late, as a relay forwards it from its first byte.
    fn timed_out(&mut self, obj: &CachedObjectRef<'_>, track_properties: &KeyValuePairs, now: Instant) -> bool {
        let loc = obj.location();
        let subgroup = (!obj.datagram()).then_some((loc.group, obj.subgroup_id()));
        self.timed_out_subgroups.retain(|&(group, _)| group >= loc.group);
        if subgroup.is_some_and(|subgroup| self.timed_out_subgroups.contains(&subgroup)) {
            return true;
        }
        let reached = match self.next {
            Some((next, since)) if next == loc => since,
            _ => self.next.insert((loc, now)).1,
        };
        // TODO the publisher's timeouts given on the first object of a Subgroup override the track's for it (§8)
        let timeouts = self.delivery_timeouts.shorter(DeliveryTimeouts::of_properties(track_properties));
        let late = reached.saturating_duration_since(obj.received_at().instant());
        if timeouts.object_expiry(obj.datagram()).is_none_or(|timeout| late <= timeout) {
            return false;
        }
        self.timed_out_subgroups.extend(subgroup);
        true
    }

    /// When `obj`, the next cached object, is due while an object before it may still arrive, `None` to write it
    /// now: without a maximum jitter, if it is the first one expected, or once the jitter buffer plays it.
    fn wait(&mut self, cache: &ObjectCache, track_properties: &KeyValuePairs, obj: &CachedObjectRef<'_>, start: Option<Location>, now: Instant) -> Option<Instant> {
        let jitter = self.jitter.as_ref()?;
        let loc = obj.location();
        let expected = self.last_written.map(Location::next).or(start)?;
        if cache.first_possible(expected) >= loc {
            return None;
        }
        // noted once; an earlier object that arrived since is the head then
        let (_, arrival, arrived) = match self.head {
            Some(head) if head.0 == loc => head,
            _ => {
                let arrived = obj.completed_at().map_or(now, moq_wire::Timestamp::instant);
                *self.head.insert((loc, jitter.arrived(obj.properties(), track_properties, arrived), arrived))
            }
        };
        let due = match arrival {
            Arrival::Sent(sent) => now + jitter.wait(sent, now),
            Arrival::Late => now,
            Arrival::Untimed => arrived + jitter.max_delay(),
        };
        (due > now).then_some(due)
    }

    /// Copies `obj`'s payload out of `cache` (which may evict it before a
    /// blocking sink finishes draining `buf`) and encodes it into `buf`.
    fn stage_object(&mut self, obj: CachedObjectRef<'_>, cache: &ObjectCache, track_properties: &KeyValuePairs, now: Instant) {
        let loc = obj.location();
        let payload = obj.readable_from(0);
        let props = LocProperties::from_kvps(obj.properties());

        if let OutputKind::Auto { delimiter } = self.kind {
            self.kind = if props.codec_config().is_some() {
                OutputKind::fmp4(OutputTimestamps::Source)
            } else {
                OutputKind::Lines { delimiter }
            };
        }

        match &mut self.kind {
            OutputKind::Auto { .. } => unreachable!(),
            OutputKind::Raw => self.buf.extend_from_slice(payload),
            OutputKind::Lines { delimiter } => {
                self.buf.extend_from_slice(payload);
                self.buf.push(*delimiter);
            }
            OutputKind::FMp4 { timestamps, seq, prev_sample, sample_duration, moov_written, first_written, written_decode_time } => {
                // the units of its Timestamp and sample duration (draft-ietf-moq-loc-04 §2.3.1), written in µs
                let Some(units) = Timescale::of(&props, track_properties) else {
                    warn!("{loc:?}: Timescale 0 gives its Timestamp no unit, left out of the fMP4");
                    return;
                };
                let micros = |value| units.convert(value, Timescale::WALL_CLOCK);
                if let Some(cfg) = props.codec_config()
                    && !*moov_written {
                        self.buf.extend_from_slice(&fmp4_write::ftyp());
                        self.buf.extend_from_slice(&fmp4_write::moov(&[(MICROS, cfg)]));
                        *moov_written = true;
                    }
                if *moov_written {
                    let previous_decode_time = prev_sample.map(|(_, decode_time)| decode_time);
                    let decode_time = props.timestamp().map(|Timestamp(t)| micros(t)).unwrap_or_else(|| {
                        let after_previous = previous_decode_time.map_or(0, |previous| previous + u64::from(*sample_duration));
                        warn!("{loc:?}: no LoC Timestamp, decode time {after_previous} µs taken, the previous sample's end");
                        after_previous
                    });
                    let step = previous_decode_time.map_or(0, |previous| decode_time.saturating_sub(previous));
                    // 0 declares none
                    let declared = obj.properties().get_varint(SAMPLE_DURATION_HEADER_ID).map(micros).filter(|&duration| duration != 0);
                    // without the source's duration the cadence, learned from consecutive samples only
                    let learned = prev_sample.filter(|&(previous, _)| follows(cache, previous, loc)).map(|_| step);
                    if let Some(duration) = declared.or(learned).filter(|&duration| duration != 0) {
                        match u32::try_from(duration) {
                            Ok(duration) => *sample_duration = duration,
                            Err(_) => warn!("{loc:?}: sample duration {duration} exceeds fMP4's 32 bits, the previous one kept"),
                        }
                    }
                    let tfdt = match timestamps {
                        OutputTimestamps::Source => decode_time,
                        OutputTimestamps::Immediate => {
                            let since_first = first_written.map_or(0, |first| u64::try_from(now.saturating_duration_since(first).as_micros()).unwrap_or(u64::MAX));
                            first_written.get_or_insert(now);
                            // increasing, though a backlog is written within the same µs
                            *written_decode_time = match previous_decode_time {
                                Some(_) => since_first.max(written_decode_time.saturating_add(1)),
                                None => since_first,
                            };
                            *written_decode_time
                        }
                    };
                    *prev_sample = Some((loc, decode_time));
                    *seq += 1;
                    let is_sync = props.video_frame_marking()
                        .map(|m| m.is_independent())
                        .unwrap_or_else(|| props.codec_config().is_some());
                    self.buf.extend_from_slice(&fmp4_write::fragment(*seq, 1, tfdt, *sample_duration, is_sync, payload));
                }
            }
        }
    }
}

/// Whether `loc` comes right after `previous` in the track: the next object of its group, or the first of the next
/// group once `previous` ended its group, by its flags or an End of Group status right after it. Not across a gap
/// declared by Prior Object ID Gap, whose objects don't exist but whose time passed.
fn follows(cache: &ObjectCache, previous: Location, loc: Location) -> bool {
    let ended_by_flags = || cache.find(previous).is_some_and(|object| object.end_of_group() && (object.end_of_subgroup() || object.datagram()));
    let ended_by_status = || cache.find(previous.next()).is_some_and(|object| object.status() == ObjectStatus::EndOfGroup);
    previous.next() == loc || (loc == Location { group: previous.group + 1, object: 0 } && (ended_by_flags() || ended_by_status()))
}

fn drain_pending(mut file: &File, buf: &mut Vec<u8>, buf_offset: &mut usize) {
    while *buf_offset < buf.len() {
        match file.write(&buf[*buf_offset..]) {
            Ok(n) if n > 0 => *buf_offset += n,
            _ => return,
        }
    }
    buf.clear();
    *buf_offset = 0;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fmp4_demux::{FMp4Demuxer, Sample};
    use crate::local_track::LocalTrack;
    use moq_loc::{LocProperty, VideoConfig};
    use moq_object_cache::NewObject;

    fn loc(group: u64, object: u64) -> Location {
        Location { group, object }
    }

    /// Begins `new` in `cache` with `payload`, complete.
    fn put_object(cache: &mut ObjectCache, new: NewObject, payload: &[u8]) {
        let location = new.location;
        cache.begin(new).unwrap();
        let mut object = cache.find_mut(location).unwrap();
        object.unfilled().copy_from_slice(payload);
        object.advance_write_pos(payload.len());
        object.note_completed(moq_wire::Timestamp::now());
    }

    /// A complete single-object group, its end known.
    fn put_group(cache: &mut ObjectCache, group: u64, payload: &[u8]) {
        let location = loc(group, 0);
        put_object(cache, NewObject::new(location, payload.len(), moq_wire::Timestamp::now()), payload);
        cache.mark_end_of_subgroup(location);
        cache.mark_end_of_group(location);
    }

    /// A complete object of `subgroup` whose first byte arrived `age` ago.
    fn put(cache: &mut ObjectCache, location: Location, subgroup: u64, payload: &[u8], age: Duration) {
        let new = NewObject { subgroup_id: subgroup, ..NewObject::new(location, payload.len(), moq_wire::Timestamp::now() - age) };
        put_object(cache, new, payload);
    }

    /// A LoC video object of one byte, the first of a group with the codec config.
    fn put_video(cache: &mut ObjectCache, location: Location, timestamp: Option<u64>) {
        let mut properties = LocProperties::new();
        if let Some(timestamp) = timestamp {
            properties.push(LocProperty::Timestamp(Timestamp(timestamp)));
        }
        if location.object == 0 {
            properties.push(LocProperty::VideoConfig(VideoConfig(b"avc1".to_vec())));
        }
        let new = NewObject { properties: properties.to_kvps(), ..NewObject::new(location, 1, moq_wire::Timestamp::now()) };
        put_object(cache, new, b"x");
    }

    fn output(kind: OutputKind, max_jitter: Option<Duration>, object_delivery_timeout: Option<Duration>) -> (FileOutputState, tempfile::NamedTempFile) {
        let file = tempfile::NamedTempFile::new().unwrap();
        (FileOutputState::new(file.reopen().unwrap(), kind, max_jitter, object_delivery_timeout), file)
    }

    fn lines(max_jitter: Option<Duration>) -> (FileOutputState, tempfile::NamedTempFile) {
        output(OutputKind::lines(b'\n'), max_jitter, None)
    }

    fn written(file: &tempfile::NamedTempFile) -> String {
        String::from_utf8(std::fs::read(file.path()).unwrap()).unwrap()
    }

    /// A publisher's track of fMP4 samples.
    fn video_track() -> LocalTrack {
        let mut track = LocalTrack::new(crate::args::CacheArgs { depth: 8, max_obj: 1024, avg_obj: 64, reserve: 0 });
        track.codec_config = Some(b"avc1".to_vec());
        track
    }

    /// The samples of the fMP4 written to `file`.
    fn samples(file: &tempfile::NamedTempFile) -> Vec<Sample> {
        let mut demux = FMp4Demuxer::new();
        demux.push(&std::fs::read(file.path()).unwrap());
        std::iter::from_fn(|| demux.next_sample()).collect()
    }

    fn decode_times(file: &tempfile::NamedTempFile) -> Vec<u64> {
        samples(file).iter().map(|sample| sample.decode_time).collect()
    }

    const OLD: Duration = Duration::from_secs(1);
    const TIMEOUT_MILLIS: u64 = 100;
    const TIMEOUT: Duration = Duration::from_millis(TIMEOUT_MILLIS);

    /// An object timed out isn't written, nor the rest of its Subgroup; another Subgroup and the next Group are.
    #[test]
    fn a_timed_out_object_ends_its_subgroup() {
        let now = Instant::now();
        let mut cache = ObjectCache::new(8, 64, 64);
        put(&mut cache, loc(0, 0), 0, b"a0", Duration::ZERO);
        put(&mut cache, loc(0, 1), 0, b"a1", OLD);
        put(&mut cache, loc(0, 2), 0, b"a2", Duration::ZERO);
        put(&mut cache, loc(0, 3), 1, b"b3", Duration::ZERO);
        put(&mut cache, loc(1, 0), 0, b"c0", Duration::ZERO);
        let (mut out, file) = output(OutputKind::lines(b'\n'), None, Some(TIMEOUT));
        out.drain(&cache, &KeyValuePairs::new(), None, now);
        assert_eq!(written(&file), "a0\nb3\nc0\n");
    }

    /// An object still arriving when the output gets to it isn't late, however long it takes.
    #[test]
    fn an_object_arriving_slowly_is_not_late() {
        let now = Instant::now();
        let mut cache = ObjectCache::new(8, 64, 64);
        cache.begin(NewObject::new(loc(0, 0), 2, moq_wire::Timestamp::now())).unwrap();
        let (mut out, file) = output(OutputKind::lines(b'\n'), None, Some(TIMEOUT));
        out.drain(&cache, &KeyValuePairs::new(), None, now);
        let mut object = cache.find_mut(loc(0, 0)).unwrap();
        object.unfilled().copy_from_slice(b"a0");
        object.advance_write_pos(2);
        object.note_completed(moq_wire::Timestamp::now());
        out.drain(&cache, &KeyValuePairs::new(), None, now + TIMEOUT * 2);
        assert_eq!(written(&file), "a0\n");
    }

    /// Like a subscription's: of the output's and the publisher's, a Track Property, the smaller applies, 0 is none.
    #[test]
    fn the_smaller_of_the_outputs_and_the_publishers_timeout_applies() {
        let now = Instant::now();
        use moq_wire::property::OBJECT_DELIVERY_TIMEOUT;
        let publisher = |millis| [moq_wire::KeyValuePair::Varint(OBJECT_DELIVERY_TIMEOUT, millis)].into_iter().collect::<KeyValuePairs>();
        for (own, track, written_out) in [
            (None, KeyValuePairs::new(), "a\n"),
            (Some(TIMEOUT), KeyValuePairs::new(), ""),
            (None, publisher(TIMEOUT_MILLIS), ""),
            (Some(Duration::from_secs(10)), publisher(TIMEOUT_MILLIS), ""),
            (Some(Duration::ZERO), publisher(0), "a\n"),
        ] {
            let mut cache = ObjectCache::new(8, 64, 64);
            put(&mut cache, loc(0, 0), 0, b"a", OLD);
            let (mut out, file) = output(OutputKind::lines(b'\n'), None, own);
            out.drain(&cache, &track, None, now);
            assert_eq!(written(&file), written_out, "own {own:?}, publisher's {track:?}");
        }
    }

    /// A datagram belongs to no Subgroup: only itself times out, also by the publisher's SUBGROUP_DELIVERY_TIMEOUT.
    #[test]
    fn a_timed_out_datagram_is_dropped_alone() {
        let now = Instant::now();
        use moq_wire::property::SUBGROUP_DELIVERY_TIMEOUT;
        let publisher: KeyValuePairs = [moq_wire::KeyValuePair::Varint(SUBGROUP_DELIVERY_TIMEOUT, TIMEOUT_MILLIS)].into_iter().collect();
        for (own, track) in [(Some(TIMEOUT), KeyValuePairs::new()), (None, publisher)] {
            let mut cache = ObjectCache::new(8, 64, 64);
            for (object, age, payload) in [(0, OLD, b"0"), (1, Duration::ZERO, b"1")] {
                put_object(&mut cache, NewObject { datagram: true, ..NewObject::new(loc(0, object), 1, moq_wire::Timestamp::now() - age) }, payload);
            }
            let (mut out, file) = output(OutputKind::lines(b'\n'), None, own);
            out.drain(&cache, &track, None, now);
            assert_eq!(written(&file), "1\n", "own {own:?}, publisher's {track:?}");
        }
    }

    /// Without a maximum jitter, an object arriving after a later one was written is dropped.
    #[test]
    fn without_jitter_a_late_object_is_dropped() {
        let now = Instant::now();
        let mut cache = ObjectCache::new(8, 64, 64);
        let (mut out, file) = lines(None);
        put_group(&mut cache, 0, b"a");
        put_group(&mut cache, 2, b"c");
        out.drain(&cache, &KeyValuePairs::new(), Some(loc(0, 0)), now);
        put_group(&mut cache, 1, b"b");
        out.drain(&cache, &KeyValuePairs::new(), Some(loc(0, 0)), now);
        assert_eq!(written(&file), "a\nc\n");
    }

    /// With one, an object waits while an earlier one may still arrive, the next ones expected don't.
    #[test]
    fn with_jitter_an_object_waits_for_earlier_ones() {
        let now = Instant::now();
        let mut cache = ObjectCache::new(8, 64, 64);
        let (mut out, file) = lines(Some(Duration::from_secs(10)));
        put_group(&mut cache, 0, b"a");
        put_group(&mut cache, 2, b"c");
        out.drain(&cache, &KeyValuePairs::new(), Some(loc(0, 0)), now);
        assert_eq!(written(&file), "a\n");
        assert!(out.due().is_some_and(|due| due > now));
        put_group(&mut cache, 1, b"b");
        out.drain(&cache, &KeyValuePairs::new(), Some(loc(0, 0)), now);
        assert_eq!(written(&file), "a\nb\nc\n");
        assert_eq!(out.due(), None);
    }

    /// The first object expected is where the subscription starts: a later one cached first waits for it.
    #[test]
    fn the_first_object_expected_is_the_start() {
        let now = Instant::now();
        let mut cache = ObjectCache::new(8, 64, 64);
        let (mut out, file) = lines(Some(Duration::from_secs(10)));
        put_group(&mut cache, 1, b"b");
        out.drain(&cache, &KeyValuePairs::new(), Some(loc(0, 0)), now);
        assert_eq!(written(&file), "");
        put_group(&mut cache, 0, b"a");
        out.drain(&cache, &KeyValuePairs::new(), Some(loc(0, 0)), now);
        assert_eq!(written(&file), "a\nb\n");
    }

    /// Once due, the gap is passed over.
    #[test]
    fn a_waiting_object_is_written_once_due() {
        let now = Instant::now();
        let mut cache = ObjectCache::new(8, 64, 64);
        let (mut out, file) = lines(Some(Duration::from_millis(20)));
        put_group(&mut cache, 0, b"a");
        put_group(&mut cache, 2, b"c");
        out.drain(&cache, &KeyValuePairs::new(), Some(loc(0, 0)), now);
        out.drain(&cache, &KeyValuePairs::new(), Some(loc(0, 0)), out.due().unwrap());
        assert_eq!(written(&file), "a\nc\n");
    }

    /// An Object Status without payload has no content to write.
    #[test]
    fn a_status_is_not_written() {
        let now = Instant::now();
        let mut cache = ObjectCache::new(8, 64, 64);
        let (mut out, file) = lines(None);
        put_group(&mut cache, 0, b"a");
        put_group(&mut cache, 1, b"");
        cache.find_mut(loc(1, 0)).unwrap().set_status(ObjectStatus::EndOfGroup);
        out.drain(&cache, &KeyValuePairs::new(), None, now);
        assert_eq!(written(&file), "a\n");
    }

    #[test]
    fn fmp4_timestamps_are_the_sources_by_default() {
        let now = Instant::now();
        let (mut out, file) = output(OutputKind::fmp4(OutputTimestamps::Source), None, None);
        let mut track = video_track();
        track.push_sample(b"first", true, 10_000, 0, false);
        out.drain(&track.cache, &KeyValuePairs::new(), None, now);
        track.push_sample(b"second", false, 43_333, 0, false);
        out.drain(&track.cache, &KeyValuePairs::new(), None, now);
        assert_eq!(decode_times(&file), [10_000, 43_333]);
    }

    #[test]
    fn fmp4_immediate_timestamps_are_the_time_since_the_first_written() {
        let now = Instant::now();
        let (mut out, file) = output(OutputKind::fmp4(OutputTimestamps::Immediate), None, None);
        let mut track = video_track();
        track.push_sample(b"first", true, 10_000, 0, false);
        out.drain(&track.cache, &KeyValuePairs::new(), None, now);
        track.push_sample(b"second", false, 5_000_000, 0, false);
        out.drain(&track.cache, &KeyValuePairs::new(), None, now + Duration::from_millis(20));
        let decode_times = decode_times(&file);
        assert_eq!(decode_times[0], 0);
        assert_eq!(decode_times[1], 20_000);
    }

    #[test]
    fn fmp4_immediate_timestamps_increase_through_a_backlog() {
        let now = Instant::now();
        let (mut out, file) = output(OutputKind::fmp4(OutputTimestamps::Immediate), None, None);
        let mut track = video_track();
        for index in 0..5 {
            track.push_sample(b"frame", index == 0, index * 33_333, 0, false);
        }
        out.drain(&track.cache, &KeyValuePairs::new(), None, now);
        let decode_times = decode_times(&file);
        assert_eq!(decode_times.len(), 5);
        assert!(decode_times.windows(2).all(|pair| pair[0] < pair[1]), "{decode_times:?}");
    }

    #[test]
    fn fmp4_without_timestamp_continues_after_the_previous_sample() {
        let now = Instant::now();
        let mut cache = ObjectCache::new(8, 64, 64);
        for (object, timestamp) in [(0, Some(1_000)), (1, Some(2_000)), (2, None)] {
            put_video(&mut cache, loc(0, object), timestamp);
        }
        let (mut out, file) = output(OutputKind::fmp4(OutputTimestamps::Source), None, None);
        out.drain(&cache, &KeyValuePairs::new(), None, now);
        assert_eq!(decode_times(&file), [1_000, 2_000, 3_000]);
    }

    #[test]
    fn fmp4_keeps_source_durations_across_a_timestamp_gap() {
        let now = Instant::now();
        let mut input = tempfile::tempfile().unwrap();
        input.write_all(&fmp4_write::ftyp()).unwrap();
        input.write_all(&fmp4_write::moov(&[(90_000, b"avc1")])).unwrap();
        for (index, dts, duration) in [(1, 0, 1500), (2, 720_000, 2250), (3, 722_250, 1500)] {
            input.write_all(&fmp4_write::fragment(index, 1, dts, duration, true, b"frame")).unwrap();
        }
        std::io::Seek::rewind(&mut input).unwrap();
        let mut input = crate::local_track::FileInputState::new(input, "test--video".parse().unwrap(), b'\n');
        let mut track = LocalTrack::new(crate::args::CacheArgs { depth: 8, max_obj: 1024, avg_obj: 64, reserve: 0 });
        assert!(input.drain_into(&mut track, false));

        let (mut out, file) = output(OutputKind::fmp4(OutputTimestamps::Source), None, None);
        out.drain(&track.cache, &KeyValuePairs::new(), None, now);
        let samples: Vec<(u64, u32)> = samples(&file).iter().map(|sample| (sample.decode_time, sample.duration)).collect();
        assert_eq!(samples, [(0, 16_666), (8_000_000, 25_000), (8_025_000, 16_666)]);
    }

    #[test]
    fn fmp4_reuses_the_last_duration_across_a_legacy_object_gap() {
        let now = Instant::now();
        let mut cache = ObjectCache::new(8, 64, 64);
        for (location, dts) in [(loc(0, 0), 0), (loc(0, 1), 16_666), (loc(8, 0), 8_000_000)] {
            put_video(&mut cache, location, Some(dts));
        }
        let (mut out, file) = output(OutputKind::fmp4(OutputTimestamps::Source), None, None);
        out.drain(&cache, &KeyValuePairs::new(), None, now);
        let samples: Vec<(u64, u32)> = samples(&file).iter().map(|sample| (sample.decode_time, sample.duration)).collect();
        assert_eq!(samples, [(0, 0), (16_666, 16_666), (8_000_000, 16_666)]);
    }

    /// A legacy cadence is learned across a group ended by an End of Group status.
    #[test]
    fn fmp4_learns_the_cadence_across_an_end_of_group_status() {
        let now = Instant::now();
        let mut cache = ObjectCache::new(8, 64, 64);
        put_video(&mut cache, loc(0, 0), Some(0));
        put_object(&mut cache, NewObject::new(loc(0, 1), 0, moq_wire::Timestamp::now()), b"");
        cache.find_mut(loc(0, 1)).unwrap().set_status(ObjectStatus::EndOfGroup);
        put_video(&mut cache, loc(1, 0), Some(20_000));
        put_video(&mut cache, loc(1, 1), Some(40_000));
        let (mut out, file) = output(OutputKind::fmp4(OutputTimestamps::Source), None, None);
        out.drain(&cache, &KeyValuePairs::new(), None, now);
        let durations: Vec<u32> = samples(&file).iter().map(|sample| sample.duration).collect();
        assert_eq!(durations, [0, 20_000, 20_000]);
    }

    #[test]
    fn reset_after_out_of_order_fin_unblocks_next_keyframe() {
        let now = Instant::now();
        use crate::local_track::{TrackStats, cancel_abandoned};
        use moq_core::test_utils::{next_subscribe, subscribe_response};
        use moq_loc::{LocProperty, VideoConfig};
        use quiche_moq::test_utils::{MoqPipe, init_moq_pipe};
        use quiche_moq::{Config, OutgoingObject, SubscribeOk, SubscribeOptions};

        let mut pipe = init_moq_pipe(Config::pinned(moq_wire::MOQ_VERSION_DRAFT_16));
        let mut client = pipe.client();
        let subscription = client
            .session
            .subscribe(
                &"test--video".parse().unwrap(),
                SubscribeOptions::default(),
                &mut client.t,
            )
            .unwrap();
        pipe.advance().unwrap();
        let mut server = pipe.server();
        let request = next_subscribe(server.session);
        let publication = server
            .session
            .accept_request(request, SubscribeOk::default(), &mut server.t)
            .unwrap();
        let alias = publication.track_alias();
        pipe.advance().unwrap();
        subscribe_response(pipe.client().session, subscription.request_id())
            .unwrap()
            .unwrap();

        let (first, partial, next) = (loc(0, 0), loc(0, 1), loc(1, 0));
        let mut props = LocProperties::new();
        props.push(LocProperty::VideoConfig(VideoConfig(b"avc1".to_vec())));
        let props = props.to_kvps();
        let send = |pipe: &mut MoqPipe, location, size, bytes: &[u8], keyframe| {
            let mut server = pipe.server();
            let object = OutgoingObject {
                properties: if keyframe { Some(&props) } else { None },
                ..OutgoingObject::new(location, 0, size)
            };
            server
                .session
                .send_obj_hdr(alias, object, &mut server.t)
                .unwrap();
            assert_eq!(
                server
                    .session
                    .send_obj_pld(alias, location, bytes, &mut server.t)
                    .unwrap(),
                bytes.len()
            );
        };
        send(&mut pipe, first, 5, b"first", true);
        send(&mut pipe, partial, 4, b"ab", false);

        let mut cache = ObjectCache::new(8, 64, 64);
        let mut intake = moq_session::Intake::new();
        let mut stats = TrackStats::default();
        let mut tick = |pipe: &mut MoqPipe, cache: &mut ObjectCache, both_ways: bool| {
            if both_ways { pipe.advance() } else { pipe.deliver_to_client() }.unwrap();
            let mut client = pipe.client();
            intake.read(
                client.session,
                &mut client.t,
                alias,
                cache,
                moq_wire::Timestamp::now(),
                &mut |_| {},
            );
            for loc in intake.take_abandoned() {
                cancel_abandoned(cache, &[], &mut stats, loc);
            }
        };
        let (mut out, file) = output(OutputKind::fmp4(OutputTimestamps::Source), None, None);
        tick(&mut pipe, &mut cache, true);
        out.drain(&cache, &KeyValuePairs::new(), None, now);
        assert_eq!(out.last_written, Some(first));
        assert_eq!(cache.find(partial).unwrap().readable_from(0), b"ab");

        // Lose the remaining payload packet, then deliver the FIN separately.
        let mut server = pipe.server();
        assert_eq!(
            server
                .session
                .send_obj_pld(alias, partial, b"cd", &mut server.t)
                .unwrap(),
            2
        );
        pipe.pipe.server.send(&mut [0u8; 1500]).unwrap();
        let mut server = pipe.server();
        server
            .session
            .fin_send_subgroup(alias, partial.group, 0, &mut server.t);
        send(&mut pipe, next, 4, b"next", true);
        tick(&mut pipe, &mut cache, false);
        assert_eq!(
            cache.find(partial).unwrap().state(),
            ObjectState::Progressing
        );
        assert_eq!(cache.find(next).unwrap().state(), ObjectState::Completed);
        out.drain(&cache, &KeyValuePairs::new(), None, now);
        assert_eq!(out.last_written, Some(first));

        let reset_count = pipe.pipe.client.stats().reset_stream_count_remote;
        let mut server = pipe.server();
        server.session.reset_send_subgroup(
            alias,
            partial.group,
            0,
            moq_wire::ResetCode::DeliveryTimeout,
            &mut server.t,
        );
        tick(&mut pipe, &mut cache, true);
        assert_eq!(
            pipe.pipe.client.stats().reset_stream_count_remote,
            reset_count + 1
        );
        assert_eq!(cache.find(partial).unwrap().state(), ObjectState::Canceled);
        out.drain(&cache, &KeyValuePairs::new(), None, now);
        let mut demux = crate::fmp4_demux::FMp4Demuxer::new();
        demux.push(&std::fs::read(file.path()).unwrap());
        for expected in [b"first".as_slice(), b"next"] {
            let sample = demux.next_sample().unwrap();
            assert_eq!(sample.data, expected);
            assert!(sample.is_sync);
        }
        assert!(demux.next_sample().is_none());
    }
}
