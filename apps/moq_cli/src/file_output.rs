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

use std::fs::File;
use std::io::Write;
use std::time::{Duration, Instant};

use moq_loc::{LocProperties, Timescale, Timestamp};
use moq_object_cache::{count_after, CachedObjectRef, ObjectCache, ObjectState};
use moq_playback::{Arrival, JitterBuffer};
use moq_wire::object::ObjectStatus;
use crate::fmp4_write;
use crate::local_track::SAMPLE_DURATION_HEADER_ID;
use moq_wire::Location;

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
    /// Reconstruct an fMP4 container (ftyp + moov + mdat) from LoC headers.
    FMp4 {
        timescale: u32,
        seq: u32,
        prev_sample: Option<(Location, u64)>,
        sample_duration: u32,
        output_decode_time: u64,
        moov_written: bool,
    },
    /// Append `delimiter` after each object payload.
    Lines { delimiter: u8 },
}

impl OutputKind {
    pub fn auto(delimiter: u8) -> Self { Self::Auto { delimiter } }
    pub fn raw() -> Self { Self::Raw }
    pub fn fmp4() -> Self {
        Self::FMp4 {
            timescale: 1_000_000, seq: 0, prev_sample: None, sample_duration: 0,
            output_decode_time: 0, moov_written: false,
        }
    }
    pub fn lines(delimiter: u8) -> Self { Self::Lines { delimiter } }
}

pub struct FileOutputState {
    file: File,
    kind: OutputKind,
    pace_fmp4: bool,
    /// Cursor: location of the last object successfully written to `file`.
    last_written: Option<Location>,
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
    /// Without `max_jitter` an object is written once it is the next one cached.
    pub fn new(file: File, kind: OutputKind, max_jitter: Option<Duration>) -> Self {
        let jitter = max_jitter.map(|max| JitterBuffer::new(Duration::ZERO, max));
        Self { file, kind, pace_fmp4: false, last_written: None, buf: Vec::new(), buf_offset: 0, jitter, head: None, due: None }
    }

    pub(crate) fn with_fmp4_pacing(mut self, pace: bool) -> Self {
        self.pace_fmp4 = pace;
        self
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
    pub fn drain(&mut self, cache: &ObjectCache, start: Option<Location>) {
        self.due = None;
        drain_pending(&self.file, &mut self.buf, &mut self.buf_offset);
        if !self.buf.is_empty() { return; }

        loop {
            let obj = match cache.next_after(self.last_written) {
                Some(o) if o.state() != ObjectState::Progressing => o,
                _ => break,
            };
            let loc = obj.location();
            if let Some(due) = self.wait(cache, &obj, start) {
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
                self.stage_object(obj, cache);
            }
            self.last_written = Some(loc);

            drain_pending(&self.file, &mut self.buf, &mut self.buf_offset);
            if !self.buf.is_empty() { return; }
        }
    }

    /// When `obj`, the next cached object, is due while an object before it may still arrive, `None` to write it
    /// now: without a maximum jitter, if it is the first one expected, or once the jitter buffer plays it.
    fn wait(&mut self, cache: &ObjectCache, obj: &CachedObjectRef<'_>, start: Option<Location>) -> Option<Instant> {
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
                let arrived = obj.completed_at().map_or_else(Instant::now, moq_wire::Timestamp::instant);
                *self.head.insert((loc, jitter.arrived(obj.properties(), arrived), arrived))
            }
        };
        let now = Instant::now();
        let due = match arrival {
            Arrival::Sent(sent) => now + jitter.wait(sent, now),
            Arrival::Late => now,
            Arrival::Untimed => arrived + jitter.max_delay(),
        };
        (due > now).then_some(due)
    }

    /// Copies `obj`'s payload out of `cache` (which may evict it before a
    /// blocking sink finishes draining `buf`) and encodes it into `buf`.
    fn stage_object(&mut self, obj: CachedObjectRef<'_>, cache: &ObjectCache) {
        let loc = obj.location();
        let payload = obj.readable_from(0);
        let props = LocProperties::from_kvps(obj.properties());

        if let OutputKind::Auto { delimiter } = self.kind {
            self.kind = if props.codec_config().is_some() {
                OutputKind::fmp4()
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
            OutputKind::FMp4 { timescale, seq, prev_sample, sample_duration, output_decode_time, moov_written } => {
                if let Some(Timescale(ts)) = props.timescale() { *timescale = ts as u32; }
                if let Some(cfg) = props.codec_config()
                    && !*moov_written {
                        self.buf.extend_from_slice(&fmp4_write::ftyp());
                        self.buf.extend_from_slice(&fmp4_write::moov(&[(*timescale, cfg)]));
                        *moov_written = true;
                    }
                if *moov_written {
                    let decode_time = props.timestamp().map(|Timestamp(t)| t).unwrap_or(0);
                    let step = prev_sample.map_or(0, |(_, previous)| decode_time.saturating_sub(previous));
                    let declared = obj.properties().get_varint(SAMPLE_DURATION_HEADER_ID)
                        .and_then(|duration| u32::try_from(duration).ok())
                        .filter(|&duration| duration != 0);
                    let duration = declared.or_else(|| {
                        // Without source durations, only learn the cadence from consecutive samples.
                        let (previous, _) = (*prev_sample)?;
                        let next_group = previous.group.checked_add(1) == Some(loc.group) && loc.object == 0;
                        let ends_group = next_group && cache.find(previous).is_some_and(|object|
                            object.end_of_group() && (object.end_of_subgroup() || object.datagram()));
                        if previous.next() == loc || ends_group {
                            u32::try_from(step).ok()
                        } else {
                            None
                        }
                    });
                    if let Some(duration) = duration.filter(|&duration| duration != 0) {
                        *sample_duration = duration;
                    }
                    // Nudge the declared fragment duration by how many complete
                    // objects are already cached ahead of this one, waiting to be
                    // written: if the sink is falling behind, play the container's
                    // timeline a touch faster to drain the backlog before it
                    // becomes unbounded latency; if we're fully caught up (or the
                    // sink just ran dry), play it a touch slower so the next
                    // arrival doesn't immediately stutter.
                    let backlog = if self.pace_fmp4 { count_after(cache, Some(loc)) } else { 0 };
                    let factor = self.pace_fmp4.then(|| moq_playback::pacing::PacingThresholds::FRAGMENT_BACKLOG.factor_for(backlog as f32));
                    let (tfdt, duration) = if let Some(factor) = factor {
                        let duration = (*sample_duration as f64 * f64::from(factor)) as u32;
                        if prev_sample.is_some() {
                            let paced_step = (step as f64 * f64::from(factor)) as u64;
                            *output_decode_time = output_decode_time.saturating_add(paced_step);
                        } else {
                            *output_decode_time = decode_time;
                        }
                        (*output_decode_time, duration)
                    } else {
                        (decode_time, *sample_duration)
                    };
                    *prev_sample = Some((loc, decode_time));
                    *seq += 1;
                    let is_sync = props.video_frame_marking()
                        .map(|m| m.is_independent())
                        .unwrap_or_else(|| props.codec_config().is_some());
                    self.buf.extend_from_slice(&fmp4_write::fragment(*seq, 1, tfdt, duration, is_sync, payload));
                }
            }
        }
    }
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
    use moq_object_cache::NewObject;

    fn loc(group: u64, object: u64) -> Location {
        Location { group, object }
    }

    /// A complete single-object group, its end known.
    fn put_group(cache: &mut ObjectCache, group: u64, payload: &[u8]) {
        let location = loc(group, 0);
        cache.begin(NewObject::new(location, payload.len(), moq_wire::Timestamp::now())).unwrap();
        let mut object = cache.find_mut(location).unwrap();
        object.unfilled().copy_from_slice(payload);
        object.advance_write_pos(payload.len());
        object.note_completed(moq_wire::Timestamp::now());
        cache.mark_end_of_subgroup(location);
        cache.mark_end_of_group(location);
    }

    fn output(max_jitter: Option<Duration>) -> (FileOutputState, tempfile::NamedTempFile) {
        let file = tempfile::NamedTempFile::new().unwrap();
        (FileOutputState::new(file.reopen().unwrap(), OutputKind::lines(b'\n'), max_jitter), file)
    }

    fn written(file: &tempfile::NamedTempFile) -> String {
        String::from_utf8(std::fs::read(file.path()).unwrap()).unwrap()
    }

    /// Without a maximum jitter, an object arriving after a later one was written is dropped.
    #[test]
    fn without_jitter_a_late_object_is_dropped() {
        let mut cache = ObjectCache::new(8, 64, 64);
        let (mut out, file) = output(None);
        put_group(&mut cache, 0, b"a");
        put_group(&mut cache, 2, b"c");
        out.drain(&cache, Some(loc(0, 0)));
        put_group(&mut cache, 1, b"b");
        out.drain(&cache, Some(loc(0, 0)));
        assert_eq!(written(&file), "a\nc\n");
    }

    /// With one, an object waits while an earlier one may still arrive, the next ones expected don't.
    #[test]
    fn with_jitter_an_object_waits_for_earlier_ones() {
        let mut cache = ObjectCache::new(8, 64, 64);
        let (mut out, file) = output(Some(Duration::from_secs(10)));
        put_group(&mut cache, 0, b"a");
        put_group(&mut cache, 2, b"c");
        out.drain(&cache, Some(loc(0, 0)));
        assert_eq!(written(&file), "a\n");
        assert!(out.due().is_some_and(|due| due > Instant::now()));
        put_group(&mut cache, 1, b"b");
        out.drain(&cache, Some(loc(0, 0)));
        assert_eq!(written(&file), "a\nb\nc\n");
        assert_eq!(out.due(), None);
    }

    /// The first object expected is where the subscription starts: a later one cached first waits for it.
    #[test]
    fn the_first_object_expected_is_the_start() {
        let mut cache = ObjectCache::new(8, 64, 64);
        let (mut out, file) = output(Some(Duration::from_secs(10)));
        put_group(&mut cache, 1, b"b");
        out.drain(&cache, Some(loc(0, 0)));
        assert_eq!(written(&file), "");
        put_group(&mut cache, 0, b"a");
        out.drain(&cache, Some(loc(0, 0)));
        assert_eq!(written(&file), "a\nb\n");
    }

    /// Once due, the gap is passed over.
    #[test]
    fn a_waiting_object_is_written_once_due() {
        let mut cache = ObjectCache::new(8, 64, 64);
        let (mut out, file) = output(Some(Duration::from_millis(20)));
        put_group(&mut cache, 0, b"a");
        put_group(&mut cache, 2, b"c");
        out.drain(&cache, Some(loc(0, 0)));
        std::thread::sleep(Duration::from_millis(30));
        out.drain(&cache, Some(loc(0, 0)));
        assert_eq!(written(&file), "a\nc\n");
    }

    /// An Object Status without payload has no content to write.
    #[test]
    fn a_status_is_not_written() {
        let mut cache = ObjectCache::new(8, 64, 64);
        let (mut out, file) = output(None);
        put_group(&mut cache, 0, b"a");
        put_group(&mut cache, 1, b"");
        cache.find_mut(loc(1, 0)).unwrap().set_status(ObjectStatus::EndOfGroup);
        out.drain(&cache, None);
        assert_eq!(written(&file), "a\n");
    }

    #[test]
    fn fmp4_preserves_timestamps_unless_pacing_is_enabled() {
        for (pace, expected) in [(false, 43_333), (true, 44_999)] {
            let file = tempfile::NamedTempFile::new().unwrap();
            let mut out = FileOutputState::new(file.reopen().unwrap(), OutputKind::fmp4(), None)
                .with_fmp4_pacing(pace);
            let mut track = crate::local_track::LocalTrack::new(
                crate::args::CacheArgs { depth: 8, max_obj: 1024, avg_obj: 64, reserve: 0 }, None,
            );
            track.codec_config = Some(b"avc1".to_vec());
            track.push_sample(b"first", true, 10_000, 0, false);
            out.drain(&track.cache, None);
            track.push_sample(b"second", false, 43_333, 0, false);
            out.drain(&track.cache, None);

            let mut demux = crate::fmp4_demux::FMp4Demuxer::new();
            demux.push(&std::fs::read(file.path()).unwrap());
            assert_eq!(demux.next_sample().unwrap().decode_time, 10_000);
            assert_eq!(demux.next_sample().unwrap().decode_time, expected);
        }
    }

    #[test]
    fn fmp4_keeps_source_durations_across_a_timestamp_gap() {
        let mut input = tempfile::tempfile().unwrap();
        input.write_all(&fmp4_write::ftyp()).unwrap();
        input.write_all(&fmp4_write::moov(&[(90_000, b"avc1")])).unwrap();
        for (index, dts, duration) in [(1, 0, 1500), (2, 720_000, 2250), (3, 722_250, 1500)] {
            input.write_all(&fmp4_write::fragment(index, 1, dts, duration, true, b"frame")).unwrap();
        }
        std::io::Seek::rewind(&mut input).unwrap();
        let mut input = crate::local_track::FileInputState::new(input, "test--video".parse().unwrap(), b'\n');
        let mut track = crate::local_track::LocalTrack::new(
            crate::args::CacheArgs { depth: 8, max_obj: 1024, avg_obj: 64, reserve: 0 }, None,
        );
        assert!(input.drain_into(&mut track, false));

        let file = tempfile::NamedTempFile::new().unwrap();
        let mut out = FileOutputState::new(file.reopen().unwrap(), OutputKind::fmp4(), None);
        out.drain(&track.cache, None);
        let mut demux = crate::fmp4_demux::FMp4Demuxer::new();
        demux.push(&std::fs::read(file.path()).unwrap());
        for (dts, duration) in [(0, 16_666), (8_000_000, 25_000), (8_025_000, 16_666)] {
            let sample = demux.next_sample().unwrap();
            assert_eq!((sample.decode_time, sample.duration), (dts, duration));
        }
        assert!(demux.next_sample().is_none());
    }

    #[test]
    fn fmp4_reuses_the_last_duration_across_a_legacy_object_gap() {
        use moq_loc::{LocProperty, VideoConfig};

        let mut cache = ObjectCache::new(8, 64, 64);
        for (location, dts) in [(loc(0, 0), 0), (loc(0, 1), 16_666), (loc(8, 0), 8_000_000)] {
            let now = moq_wire::Timestamp::now();
            let mut props = LocProperties::new();
            props.push(LocProperty::Timestamp(Timestamp(dts)));
            if location.object == 0 {
                props.push(LocProperty::VideoConfig(VideoConfig(b"avc1".to_vec())));
            }
            let mut new = NewObject::new(location, 1, now);
            new.properties = props.to_kvps();
            cache.begin(new).unwrap();
            let mut object = cache.find_mut(location).unwrap();
            object.unfilled().copy_from_slice(b"x");
            object.advance_write_pos(1);
            object.note_completed(now);
        }

        let file = tempfile::NamedTempFile::new().unwrap();
        let mut out = FileOutputState::new(file.reopen().unwrap(), OutputKind::fmp4(), None);
        out.drain(&cache, None);
        let mut demux = crate::fmp4_demux::FMp4Demuxer::new();
        demux.push(&std::fs::read(file.path()).unwrap());
        assert_eq!(demux.next_sample().unwrap().duration, 0);
        assert_eq!(demux.next_sample().unwrap().duration, 16_666);
        let recovery = demux.next_sample().unwrap();
        assert_eq!((recovery.decode_time, recovery.duration), (8_000_000, 16_666));
    }

}
