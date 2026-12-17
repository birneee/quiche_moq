use std::collections::HashMap;
use crate::args::CacheArgs;
use quiche_moq::wire::property::{DEFAULT_PUBLISHER_GROUP_ORDER, MAX_CACHE_DURATION};
use quiche_moq::wire::GroupOrder;
use quiche_moq::SubscribeOptions;
use std::fs::File;
use std::io::Read;
use std::time::Instant;

use log::{error, warn};
use moq_loc::{AudioConfig, LocProperties, LocProperty, Timescale, Timestamp, VideoConfig};
use moq_object_cache::{CachedObjectRef, ObjectCache, ObjectState};
use quiche_mio_runner::quiche_endpoint::ClientId;
use quiche_moq::Request;
use quiche_moq::request::Subscribe;
use quiche_moq::wire::control_message::subscribe::LocationFilter;
use quiche_moq::wire::{PublishDoneStatus, KeyValuePair, KeyValuePairs, VarintKey, Location, NamespaceTrackname, RequestId, TrackAlias};

use crate::file_output::FileOutputState;
use crate::fmp4::is_fmp4;
use crate::fmp4_demux::FMp4Demuxer;
pub(crate) use moq_session::FilterRange;
use moq_session::{FetchIntake, Intake, Produced, Producer, Serving};

/// Codec config bytes are `[FourCC(4)][stsd sample-entry body]` (see
/// `moq_loc::VideoConfig`/`AudioConfig`); this is every video FourCC we
/// recognise, used to decide which of the two properties a track's config
/// belongs under.
pub(crate) fn is_video_fourcc(fourcc: &[u8]) -> bool {
    matches!(fourcc, b"avc1" | b"hev1" | b"hvc1" | b"av01" | b"vp08" | b"vp09")
}

fn unix_now_us() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH).unwrap().as_micros() as u64
}

/// Non-standard object property, for debugging only: the Unix-microsecond publish time of an object from file
/// input (`--debug-timestamp`). Even → varint.
/// - not part of MoQT or LoC: no receiver may rely on it, ignored by unaware ones
/// - read by no code: to be seen in the qlog, whose object events list the properties (`extension_headers`)
/// - not the LOC `Timestamp` of an fMP4 sample, which is its decode time
// TODO 0xA000 is First Come First Served, IANA may allocate it: move to the application-specific range
// 0x3800-0x3FFF (draft-ietf-moq-transport-19 §2.5), like `SAMPLE_DURATION_HEADER_ID`, and the qlog analysis with it
pub(crate) const DEBUG_TIMESTAMP_ID: VarintKey = VarintKey::new(0xA000);

/// Object property: fMP4 sample duration in LoC timestamp units.
/// - application-specific range (draft-ietf-moq-transport-19 §2.5), ignored by unaware receivers
pub(crate) const SAMPLE_DURATION_HEADER_ID: VarintKey = VarintKey::new(0x3800);

pub(crate) struct LocalTrack {
    pub(crate) cache: ObjectCache,
    /// MoQ subscriptions feeding this cache — empty for a purely local
    /// track (`--pub`). Non-empty alongside non-empty `aliases` = relay.
    pub(crate) subscriptions: Vec<TrackSubscription>,
    pub(crate) aliases: Vec<LocalAliasState>,
    /// Downstream SUBSCRIBEs waiting on `subscriptions` to resolve before
    /// they can be answered — see `PendingSubscribe`.
    pub(crate) pending_subscribes: Vec<PendingSubscribe>,
    /// The Track Properties, sent to subscribers and applied to what they are sent: of a relayed track the
    /// ones its publisher sent last, passed on as they are (draft-ietf-moq-transport-19 §2.5), else
    /// the ones of `--pub`, see `PubArg::track_properties`.
    pub(crate) track_properties: KeyValuePairs,
    /// The Largest Location the publishers of a relayed track told in SUBSCRIBE_OK: published, though the
    /// cache may hold nothing of it.
    pub(crate) upstream_largest: Option<Location>,
    pub(crate) file_outputs: Vec<FileOutputState>,
    pub(crate) timescale: u32,
    pub(crate) codec_config: Option<Vec<u8>>,
    /// Whether `codec_config` (once set) is an audio or video config —
    /// decides whether `push_sample` writes it as `AudioConfig` or
    /// `VideoConfig`. Meaningless while `codec_config` is `None`.
    pub(crate) is_audio: bool,
    /// Numbers the objects of a `--pub` track, one Subgroup per Group.
    pub(crate) producer: Producer,
    pub(crate) group_start_time_us: u64,
    pub(crate) group_interval_us: u64,
    /// Present exactly when this track has a `#race` `--sub` template —
    /// probe/leader-switch bookkeeping for `crate::race`.
    pub(crate) race: Option<RaceState>,
    /// Running totals for the shutdown-time summary (`crate::node`).
    /// - counted at object-header arrival, not full-payload completion — a rough
    ///   rate/count summary, not a delivery-verified total
    /// - an object arriving from several sources is counted once per source
    pub(crate) stats: TrackStats,
    /// Created on demand to relay a downstream SUBSCRIBE (no `--pub`/`--sub`
    /// of its own): never resumed after losing its upstream, removed and
    /// unsubscribed upstream once no subscriber is left (`unwanted`).
    pub(crate) relayed: bool,
    /// Its own Objects go out in datagrams (`--pub` with `&datagram`).
    pub(crate) datagram: bool,
    /// Objects before the upstream subscriptions' start, fetched for subscribers starting earlier.
    pub(crate) fill: CacheFill,
}

/// Upstream FETCHes into the cache for what subscribers want before the upstream subscription's
/// start (draft-ietf-moq-transport-19 §2.3.1), driven by `crate::node::fill`.
#[derive(Default)]
pub(crate) struct CacheFill {
    /// The earliest Location a forwarding subscriber starts at.
    pub(crate) wanted_from: Option<Location>,
    /// The earliest Location fetched so far.
    pub(crate) fetched_from: Option<Location>,
    pub(crate) fetches: Vec<UpstreamFill>,
}

impl CacheFill {
    pub(crate) fn want(&mut self, from: Location) {
        self.wanted_from = Some(self.wanted_from.map_or(from, |wanted| wanted.min(from)));
    }

    /// Whether upstream FETCHes are running, PUBLISH_DONE waits for them.
    pub(crate) fn running(&self) -> bool {
        !self.fetches.is_empty()
    }
}

/// An upstream FETCH whose objects go into the cache.
pub(crate) struct UpstreamFill {
    pub(crate) source: ClientId,
    pub(crate) upstream: quiche_moq::Fetching,
    pub(crate) accepted: bool,
    /// When it is given up, its FETCH cancelled (draft-ietf-moq-transport-19 §5.2).
    pub(crate) deadline: Instant,
    /// Reads its objects into the cache.
    pub(crate) intake: FetchIntake,
}

#[derive(Default)]
pub(crate) struct TrackStats {
    pub(crate) objects: u64,
    pub(crate) bytes: u64,
    pub(crate) first_at: Option<Instant>,
    pub(crate) last_at: Option<Instant>,
    /// Subgroup streams canceled rather than completed: upstream reset it
    /// mid-payload, or we declined it via `cancel_recv_obj` (cache full,
    /// Location mismatch). Not counted in `objects`/`bytes`.
    pub(crate) canceled: u64,
}

impl TrackStats {
    /// An object received.
    pub(crate) fn record(&mut self, payload_len: usize) {
        self.objects += 1;
        self.bytes += payload_len as u64;
        let now = Instant::now();
        self.first_at.get_or_insert(now);
        self.last_at = Some(now);
    }
}

impl LocalTrack {
    /// The Group Order of a subscription that asked for `requested`: else the publisher's, Ascending by default
    /// (draft-ietf-moq-transport-19 §7.1, §12.5).
    pub(crate) fn group_order(&self, requested: Option<GroupOrder>) -> GroupOrder {
        let publishers = || GroupOrder::try_from(self.track_properties.get_varint(DEFAULT_PUBLISHER_GROUP_ORDER)?).ok();
        requested.or_else(publishers).unwrap_or(GroupOrder::Ascending)
    }

    fn cache(args: CacheArgs) -> ObjectCache {
        let mut cache = ObjectCache::new(args.depth, args.max_obj, args.avg_obj);
        if args.reserve > 0 && cache.reserve(args.reserve).is_err() {
            warn!("no memory to reserve {} bytes for a track's cache, allocated as needed", args.reserve);
        }
        cache
    }

    /// Objects received before it are past the MAX_CACHE_DURATION: not to be served any more
    /// (draft-ietf-moq-transport-19 §12.3).
    pub(crate) fn expired_before(&self) -> Option<moq_core::Timestamp> {
        let max_cache_duration = self.track_properties.get_varint(MAX_CACHE_DURATION)?;
        Some(moq_core::Timestamp::now() - std::time::Duration::from_millis(max_cache_duration))
    }

    pub(crate) fn new(cache: CacheArgs) -> Self {
        Self {
            cache: Self::cache(cache),
            subscriptions: Vec::new(),
            aliases: Vec::new(),
            pending_subscribes: Vec::new(),
            track_properties: KeyValuePairs::new(),
            upstream_largest: None,
            file_outputs: Vec::new(),
            timescale: 1_000_000,
            codec_config: None,
            is_audio: false,
            producer: Producer::new(),
            group_start_time_us: 0,
            group_interval_us: 0,
            race: None,
            stats: TrackStats::default(),
            relayed: false,
            datagram: false,
            fill: CacheFill::default(),
        }
    }

    pub(crate) fn push_sample(&mut self, payload: &[u8], is_sync: bool, decode_time_us: u64, duration_us: u64, debug_timestamp: bool) {
        let new_group = if self.group_interval_us > 0 {
            decode_time_us >= self.group_start_time_us + self.group_interval_us
        } else {
            is_sync
        };
        if new_group {
            // before the first object produced, ends nothing
            self.producer.end_group(&mut self.cache);
            if let Some(groups) = decode_time_us.checked_div(self.group_interval_us) {
                self.group_start_time_us = groups * self.group_interval_us;
            }
        }

        let mut props = LocProperties::new();
        props.push(LocProperty::Timestamp(Timestamp(decode_time_us)));
        // on every object: without one its Timestamp is wall-clock time (draft-ietf-moq-loc-04 §2.3.1.1), and a
        // subscriber starting later never sees the first object
        props.push(LocProperty::Timescale(Timescale::WALL_CLOCK));
        if self.producer.next().object == 0
            && let Some(ref cfg) = self.codec_config {
                props.push(if self.is_audio {
                    LocProperty::AudioConfig(AudioConfig(cfg.clone()))
                } else {
                    LocProperty::VideoConfig(VideoConfig(cfg.clone()))
                });
            }

        let mut properties = props.to_kvps();
        if duration_us != 0 {
            properties.insert(KeyValuePair::Varint(SAMPLE_DURATION_HEADER_ID, duration_us));
        }
        self.push_object(properties, payload, debug_timestamp);
    }

    /// The subscriber `request_id` on `cid` updated its Forward State or filter, `false` if it isn't one of the track.
    /// A new filter, e.g. an earlier start, is as a new subscription: what the upstream subscription doesn't deliver is
    /// fetched (draft-ietf-moq-transport-19 §10.9.1). Forward 1 alone joins anew (§5.1), it owes nothing before.
    pub(crate) fn update_alias(&mut self, cid: ClientId, request_id: RequestId, forward: Option<bool>, filter: Option<LocationFilter>) -> bool {
        let largest = self.largest();
        let Some(als) = self.aliases.iter_mut().find(|a| a.conn_id == cid && a.request_id == request_id) else { return false };
        als.update(&self.cache, largest, forward, filter);
        if let Some(start) = als.state.range().start.filter(|_| filter.is_some() && als.forward && self.relayed) {
            self.fill.want(start);
        }
        true
    }

    /// Writes what each `--out` of the track can, the first object expected where its subscriptions start.
    pub(crate) fn drain_outputs(&mut self) {
        let start = self.subscriptions.iter().filter_map(|s| s.start).min();
        let now = Instant::now();
        for out in &mut self.file_outputs { out.drain(&self.cache, &self.track_properties, start, now); }
    }

    /// A line: no LOC media, no properties but the debug timestamp.
    pub(crate) fn push_line(&mut self, payload: &[u8], debug_timestamp: bool) {
        // Every line is its own single-object Group/Subgroup, also one left out.
        self.push_object(KeyValuePairs::new(), payload, debug_timestamp);
        self.producer.end_group(&mut self.cache);
    }

    /// The next object of the current Group, in its one Subgroup, with a `DEBUG_TIMESTAMP_ID` if `debug_timestamp`.
    /// One the cache can't take is left out, a gap the next object tells, see `Producer::push`.
    fn push_object(&mut self, mut properties: KeyValuePairs, payload: &[u8], debug_timestamp: bool) {
        if debug_timestamp {
            properties.insert(KeyValuePair::Varint(DEBUG_TIMESTAMP_ID, unix_now_us()));
        }
        let produced = Produced { properties, datagram: self.datagram, ..Produced::at(moq_core::Timestamp::now()) };
        let location = self.producer.next();
        if let Err(refused) = self.producer.push(&mut self.cache, payload, produced) {
            warn!("{location:?} left out, the cache can't take it: {refused:?}");
        }
    }

    /// Marks the last-pushed object as ending its Subgroup — call once the
    /// input is fully drained (EOF), since `push_sample`'s group-boundary
    /// detection only fires retroactively on the *next* sample and so can
    /// never mark the track's final group on its own.
    pub(crate) fn close(&mut self) {
        self.producer.end_group(&mut self.cache);
    }

    /// A relayed track nobody downstream wants anymore.
    pub(crate) fn unwanted(&self) -> bool {
        self.relayed && self.aliases.is_empty() && self.pending_subscribes.is_empty()
    }

    /// Whether relayed upstream subscriptions deliver: while a subscriber, answered, still waiting or
    /// one of the Forward States `more` not here yet, is in Forward State 1, with `prewarm` always
    /// (draft-ietf-moq-transport-19 §9.2); `None` without subscribers.
    pub(crate) fn upstream_forward(&self, prewarm: bool, more: impl IntoIterator<Item = bool>) -> Option<bool> {
        let mut forwards = self.aliases.iter().map(|a| a.forward)
            .chain(self.pending_subscribes.iter().map(|p| p.request.message().forward))
            .chain(more)
            .peekable();
        forwards.peek()?;
        Some(prewarm || forwards.any(|forward| forward))
    }

    /// Nothing feeds it, serves from it or waits on it.
    pub(crate) fn unused(&self) -> bool {
        self.subscriptions.is_empty() && self.aliases.is_empty() && self.pending_subscribes.is_empty()
            && self.file_outputs.is_empty() && self.race.is_none()
    }

    /// A `#race` standby could take over a lost leader.
    pub(crate) fn has_race_standby(&self) -> bool {
        self.race.as_ref().is_some_and(RaceState::has_standby)
    }

    /// Location of the latest cached object, `None` if empty.
    pub(crate) fn largest(&self) -> Option<Location> {
        self.cache.latest().map(|o: CachedObjectRef| o.location())
    }

    /// Location a new source continues at, `None` if the cache is empty.
    /// - first object still `Progressing`, else right after the latest one
    pub(crate) fn resume_location(&self) -> Option<Location> {
        self.cache.objects_after(None)
            .find(|obj| obj.state() == ObjectState::Progressing)
            .map(|obj| obj.location())
            .or_else(|| self.next_location())
    }

    /// Location right after the latest cached object, `None` if empty.
    pub(crate) fn next_location(&self) -> Option<Location> {
        self.largest().map(Location::next)
    }
}

pub(crate) struct LocalAliasState {
    pub(crate) conn_id: ClientId,
    pub(crate) alias: TrackAlias,
    /// For `PUBLISH_DONE` if `subscriptions` all disappear (`publish_done` below).
    pub(crate) request_id: RequestId,
    /// SUBSCRIBER_PRIORITY, egress visit order (see `forward_local_tracks`).
    pub(crate) priority: u8,
    /// PUBLISH_DONE status to end this subscriber with, e.g. once
    /// `subscriptions` emptied having been non-empty — the finalize pass
    /// sends it and drops the alias. Never set for a local-only track.
    pub(crate) publish_done: Option<PublishDoneStatus>,
    /// This subscriber's Forward State (draft-ietf-moq-transport-19 §10.2.17). `false` means the
    /// SUBSCRIBE that created this alias had `forward=0` — a probe from a
    /// `#race` subscriber (see `crate::race`), or any
    /// other peer legitimately using Forward State — so `forward_local_alias`
    /// must not send it any Objects.
    pub(crate) forward: bool,
    /// The Largest Location reported when it started forwarding, a Joining FETCH ends there
    /// (draft-ietf-moq-transport-18 §10.12.2.1).
    pub(crate) joining_location: Option<Location>,
    /// What of the cache it was sent, see `moq_session::Serving`.
    pub(crate) state: Serving,
}

impl LocalAliasState {
    /// A new Forward State and filter from the subscriber, a relative filter against `largest`.
    pub(crate) fn update(&mut self, cache: &ObjectCache, largest: Option<Location>, forward: Option<bool>, filter: Option<LocationFilter>) {
        if let Some(filter) = filter { self.state.refilter(FilterRange::resolve(filter, largest), cache); }
        if let Some(forward) = forward {
            // draft-19 §11.4.3: stopping mid-Subgroup for anything but the
            // subscription's own end resets the stream, a FIN would claim
            // every object was delivered. Done by the next `forward_local_alias`.
            if !forward && self.forward { self.state.cancel_unfinished(); }
            // draft-ietf-moq-transport-18 §5.1: the Largest Location of an update to Forward 1 joins anew
            if forward && !self.forward { self.joining_location = largest; }
            self.forward = forward;
        }
    }
}

/// One MoQ subscription feeding this track's cache — input-side counterpart
/// to `LocalAliasState`. Non-empty alongside non-empty `LocalAliasState`s = relay.
pub(crate) struct TrackSubscription {
    pub(crate) client_id: ClientId,
    pub(crate) request_id: Option<RequestId>,
    pub(crate) track_alias: Option<TrackAlias>,
    /// True for passive --sub-triggered subscriptions: don't send SUBSCRIBE,
    /// wait for the peer's PUBLISH instead.
    pub(crate) passive: bool,
    pub(crate) options: SubscribeOptions,
    /// Reads its objects into the cache.
    pub(crate) intake: Intake,
    /// Whether this is the current leader of a `#race` template — see
    /// `RaceState`. `crate::race::resolve_race` moves it to the winner.
    pub(crate) race: bool,
    /// Made for this node's subscribers, not a `--sub`: its Forward State follows
    /// theirs (`sync_relayed_forward`).
    pub(crate) relayed: bool,
    /// Our REQUEST_UPDATE of its Forward State awaiting an answer.
    pub(crate) forward_update: Option<RequestId>,
    /// Its first Location, its filter resolved by the SUBSCRIBE_OK.
    pub(crate) start: Option<Location>,
}

impl TrackSubscription {
    pub(crate) fn new(client_id: ClientId, passive: bool, options: SubscribeOptions) -> Self {
        Self {
            client_id,
            request_id: None,
            track_alias: None,
            passive,
            options,
            intake: Intake::new(),
            race: false,
            relayed: false,
            forward_update: None,
            start: None,
        }
    }

    /// An upstream subscription for this node's subscribers, see `relayed`.
    pub(crate) fn relayed(client_id: ClientId, options: SubscribeOptions) -> Self {
        Self { relayed: true, ..Self::new(client_id, false, options) }
    }

    /// A relayed subscription for an incoming PUBLISH accepted in Forward State `forward`: the peer
    /// chose the alias, we just need to start reading objects.
    pub(crate) fn from_accepted_publish(client_id: ClientId, request_id: RequestId, alias: TrackAlias, forward: bool) -> Self {
        let options = SubscribeOptions { forward, ..SubscribeOptions::default() };
        Self { request_id: Some(request_id), track_alias: Some(alias), relayed: true, ..Self::new(client_id, true, options) }
    }
}

/// A non-leader `#race` candidate's persistent Forward=0 subscription.
/// - kept established so `crate::race::trigger_race` can flip it to Forward=1
///   immediately, no fresh SUBSCRIBE round trip, when a race fires (`SigAction::RaceProbe`)
pub(crate) struct RaceCandidate {
    pub(crate) request_id: RequestId,
    /// `None` until the initial SUBSCRIBE_OK resolves.
    pub(crate) track_alias: Option<TrackAlias>,
}

/// A `#race` track's in-flight, `SigAction::RaceProbe`-triggered race.
/// - see `crate::race::trigger_race`/`resolve_race`
/// - every candidate flipped to Forward=1 races the incumbent leader (already
///   Forward=1 at `target`; `RaceMode::Data` needs no entry for it) to be
///   first to prove — via `REQUEST_UPDATE_OK`'s `LARGEST_OBJECT` or an actual Object —
///   it has content at or after `target`
pub(crate) struct ActiveRace {
    /// Location every participant was told to start from: the first object
    /// not fully received when the race began.
    pub(crate) target: Location,
    /// Non-leader candidates racing: `client_id` -> the forward=1
    /// `REQUEST_UPDATE`'s Request ID, for `poll_request_update_response`.
    /// `RaceMode::Keep`/`Switch`: includes the probed leader.
    pub(crate) participants: HashMap<ClientId, RequestId>,
    /// `RaceMode::Keep`/`Switch`: the Forward=1 participant, kept if nobody else wins.
    pub(crate) forwarder: Option<ClientId>,
    /// Participants without a result by then leave the race.
    pub(crate) deadline: Option<Instant>,
}

/// Per-track bookkeeping for a `#race` `--sub` template — see `LocalTrack::race`.
/// `sync_sub_track_templates` refreshes `candidates` whenever new
/// announcement/upstream info arrives.
#[derive(Default)]
pub(crate) struct RaceState {
    /// Other known candidates besides the current leader.
    pub(crate) candidates: Vec<ClientId>,
    /// Persistent Forward=0 subscriptions, one per candidate (see `RaceCandidate`).
    /// - never unsubscribed while still a candidate, only Forward/filter-updated in place
    /// - leader excluded: its request_id/track_alias already live on its own
    ///   `TrackSubscription`, which is what actually pulls Objects into `LocalTrack::cache`
    pub(crate) established: HashMap<ClientId, RaceCandidate>,
    /// `Some` from the moment `trigger_race` fires a race until
    /// `resolve_race` decides a winner.
    pub(crate) active: Option<ActiveRace>,
    /// See `crate::args::RaceMode`.
    pub(crate) mode: crate::args::RaceMode,
    /// The template's SUBSCRIBE options, see [`Self::standby_options`].
    pub(crate) options: SubscribeOptions,
}

impl RaceState {
    /// A standby forwards nothing until it takes over, from the largest object then.
    pub(crate) fn standby_options(&self) -> SubscribeOptions {
        SubscribeOptions { filter: LocationFilter::LargestObject, forward: false, ..self.options }
    }

    /// `cid` becomes the leader, no longer a standby candidate.
    pub(crate) fn promote(&mut self, cid: ClientId) {
        self.established.remove(&cid);
        self.candidates.retain(|&c| c != cid);
    }

    /// A standby that could take over now (its SUBSCRIBE was answered).
    pub(crate) fn has_standby(&self) -> bool {
        self.established.values().any(|c| c.track_alias.is_some())
    }
}

/// Cancels the partially received `loc` a subscription stopped filling,
/// unless another one still fills it (`#multi`, `#race`) or it's no longer
/// in progress. The forwarder then resets downstream streams sending it.
pub(crate) fn cancel_abandoned(cache: &mut ObjectCache, subscriptions: &[TrackSubscription], stats: &mut TrackStats, loc: Location) {
    if subscriptions.iter().any(|s| s.intake.is_filling(loc)) { return; }
    if moq_session::cancel_abandoned(cache, loc) {
        stats.canceled += 1;
    }
}

/// A downstream SUBSCRIBE for a relayed track, answered once an upstream
/// subscription resolves: SUBSCRIBE_OK carries the track's Extension Headers
/// (draft-16 §8.6), e.g. MAX_CACHE_DURATION. See `drive_pending_subscribes`.
pub(crate) struct PendingSubscribe {
    pub(crate) client_id: ClientId,
    pub(crate) request: Request<Subscribe>,
    /// Largest Object when deferred: the answer reports it, so nothing that
    /// arrives while waiting is skipped by the subscriber's filter.
    pub(crate) largest: Option<Location>,
}

pub(crate) struct FileInputState {
    pub(crate) file: File,
    pub(crate) track: NamespaceTrackname,
    kind: FileInputKind,
    peek_buf: Vec<u8>,
    delimiter: u8,
}

enum FileInputKind {
    Detecting,
    FMp4 { demuxer: FMp4Demuxer },
    LineDelimited { delimiter: u8, line_buf: Vec<u8> },
}

impl FileInputState {
    pub(crate) fn new(file: File, track: NamespaceTrackname, delimiter: u8) -> Self {
        Self { file, track, kind: FileInputKind::Detecting, peek_buf: Vec::new(), delimiter }
    }

    /// Reads until the fd has nothing left, pushing each sample into
    /// `local`'s cache. Whether the input ended (`read` returned `Ok(0)`).
    /// - all, not one read: mio's epoll is edge-triggered, leftover bytes
    ///   would get no further READABLE and stall the writer
    pub(crate) fn drain_into(&mut self, local: &mut LocalTrack, debug_timestamp: bool) -> bool {
        let mut tmp = [0u8; 16384];
        let eof = loop {
            let n = match self.file.read(&mut tmp) {
                Ok(0) => break true,
                Err(_) => break false,
                Ok(n) => n,
            };
            let data = &tmp[..n];

            if let FileInputKind::Detecting = self.kind {
                self.peek_buf.extend_from_slice(data);
                if self.peek_buf.len() < 8 && !self.peek_buf.contains(&self.delimiter) { continue; }
                if is_fmp4(&self.peek_buf) {
                    let mut demuxer = FMp4Demuxer::new();
                    demuxer.push(&std::mem::take(&mut self.peek_buf));
                    self.kind = FileInputKind::FMp4 { demuxer };
                } else {
                    let buffered = std::mem::take(&mut self.peek_buf);
                    let mut line_buf = Vec::new();
                    line_buf.extend_from_slice(&buffered);
                    self.kind = FileInputKind::LineDelimited { delimiter: self.delimiter, line_buf };
                }
            } else {
                match &mut self.kind {
                    FileInputKind::FMp4 { demuxer } => demuxer.push(data),
                    FileInputKind::LineDelimited { line_buf, .. } => line_buf.extend_from_slice(data),
                    FileInputKind::Detecting => unreachable!(),
                }
            }
            self.push_pending(local, debug_timestamp);
        };
        self.push_pending(local, debug_timestamp);
        if eof { local.close(); }
        eof
    }

    fn push_pending(&mut self, local: &mut LocalTrack, debug_timestamp: bool) {
        match &mut self.kind {
            FileInputKind::FMp4 { demuxer } => {
                if let Some(ref err) = demuxer.error { error!("fMP4 demux error: {err}"); return; }
                if local.codec_config.is_none()
                    && let Some(ti) = demuxer.track.as_ref()
                    && let Some(cfg) = ti.codec_config.as_ref()
                {
                    let is_audio = !is_video_fourcc(&cfg[..4]);
                    local.is_audio = is_audio;
                    local.group_interval_us = if is_audio { 1_000_000 } else { 0 };
                    local.timescale = ti.timescale;
                    local.codec_config = Some(cfg.clone());
                }
                let units = Timescale(local.timescale.max(1).into());
                let to_us = |ticks| units.convert(ticks, Timescale::WALL_CLOCK);
                while let Some(s) = demuxer.next_sample() {
                    let us = to_us(s.decode_time);
                    let duration_us = to_us(s.decode_time.saturating_add(u64::from(s.duration))) - us;
                    local.push_sample(&s.data, s.is_sync, us, duration_us, debug_timestamp);
                }
            }
            FileInputKind::LineDelimited { delimiter, line_buf } => {
                let sep = *delimiter;
                while let Some(pos) = line_buf.iter().position(|&b| b == sep) {
                    let line: Vec<u8> = line_buf.drain(..pos).collect();
                    line_buf.drain(..1);
                    if !line.is_empty() { local.push_line(&line, debug_timestamp); }
                }
            }
            FileInputKind::Detecting => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use quiche_moq::wire::property::{PRIOR_GROUP_ID_GAP, PRIOR_OBJECT_ID_GAP};

    /// Lines the cache can't take leave their Groups out, on streams and in datagrams alike.
    #[rstest::rstest]
    fn dropped_lines_leave_a_group_gap(#[values(false, true)] datagram: bool) {
        let mut track = LocalTrack::new(CacheArgs { depth: 4, max_obj: 2, avg_obj: 2, reserve: 0 });
        track.datagram = datagram;
        track.push_line(b"0", false);
        track.push_line(b"too large", false);
        track.push_line(b"also too large", false);
        track.push_line(b"3", false);

        assert_eq!(track.producer.next(), Location { group: 4, object: 0 });
        assert!(track.cache.find(Location { group: 1, object: 0 }).is_none());
        assert!(track.cache.find(Location { group: 2, object: 0 }).is_none());
        let object = track.cache.find(Location { group: 3, object: 0 }).unwrap();
        assert_eq!(object.readable_from(0), b"3");
        assert_eq!(object.properties().get_varint(PRIOR_GROUP_ID_GAP), Some(2));
    }

    /// A sample the cache can't take is left out: the samples after it in its Group keep their Object IDs.
    #[test]
    fn a_dropped_sample_leaves_an_object_gap() {
        let mut track = LocalTrack::new(CacheArgs { depth: 8, max_obj: 64, avg_obj: 64, reserve: 0 });
        track.push_sample(b"key", true, 0, 0, false);
        track.push_sample(&[0; 65], false, 1000, 0, false);
        track.push_sample(b"delta", false, 2000, 0, false);

        assert!(track.cache.find(Location { group: 0, object: 1 }).is_none());
        let object = track.cache.find(Location { group: 0, object: 2 }).unwrap();
        assert_eq!(object.readable_from(0), b"delta");
        assert_eq!(object.properties().get_varint(PRIOR_OBJECT_ID_GAP), Some(1));
    }

    /// A first sample the cache can't take leaves its Group out: the next sync sample starts the next one, as for a
    /// publisher whose cache took it.
    #[test]
    fn a_dropped_first_sample_leaves_its_group_out() {
        let mut track = LocalTrack::new(CacheArgs { depth: 8, max_obj: 64, avg_obj: 64, reserve: 0 });
        track.push_sample(&[0; 65], true, 0, 0, false);
        track.push_sample(b"key", true, 1000, 0, false);

        let object = track.cache.find(Location { group: 1, object: 0 }).unwrap();
        assert_eq!(object.readable_from(0), b"key");
        assert_eq!(object.properties().get_varint(PRIOR_GROUP_ID_GAP), Some(1));
    }

    fn props(track: &LocalTrack, group: u64, object: u64) -> Vec<LocProperty> {
        let obj = track.cache.find(Location { group, object }).unwrap();
        LocProperties::from_kvps(obj.properties()).iter().cloned().collect()
    }

    fn has_config(track: &LocalTrack, group: u64, object: u64) -> bool {
        props(track, group, object).iter().any(|p| matches!(p, LocProperty::VideoConfig(_) | LocProperty::AudioConfig(_)))
    }

    fn groups(track: &LocalTrack) -> Vec<u64> {
        track.cache.objects_after(None).map(|obj| obj.location().group).collect()
    }

    /// A relayed track fills what a subscriber's earlier start asks for, not what Forward 1 alone does.
    #[test]
    fn an_earlier_start_is_filled_forward_alone_is_not() {
        let mut track = LocalTrack::new(CacheArgs { depth: 16, max_obj: 64, avg_obj: 16, reserve: 0 });
        track.relayed = true;
        let (cid, request_id) = (ClientId::default(), RequestId(0));
        track.aliases.push(LocalAliasState {
            conn_id: cid, alias: TrackAlias(0), request_id, priority: 0, publish_done: None, forward: false, joining_location: None,
            state: Serving::filtered(FilterRange::resolve(LocationFilter::AbsoluteStart { start: Location { group: 5, object: 0 } }, None)),
        });
        assert!(track.update_alias(cid, request_id, Some(true), None));
        assert_eq!(track.fill.wanted_from, None);
        let earlier = LocationFilter::AbsoluteStart { start: Location { group: 2, object: 0 } };
        assert!(track.update_alias(cid, request_id, None, Some(earlier)));
        assert_eq!(track.fill.wanted_from, Some(Location { group: 2, object: 0 }));
        assert!(!track.update_alias(cid, RequestId(2), Some(true), None), "not a subscriber of the track");
    }

    #[test]
    fn every_object_has_timescale() {
        let mut track = LocalTrack::new(CacheArgs { depth: 16, max_obj: 64, avg_obj: 16, reserve: 0 });
        for i in 0..3 {
            track.push_sample(b"frame", i == 0, i * 1000, 0, false);
        }
        for object in 0..3 {
            assert!(props(&track, 0, object).iter().any(|p| matches!(p, LocProperty::Timescale(_))));
        }
    }

    /// A subscriber joining at any group start gets the codec config.
    #[test]
    fn codec_config_only_on_group_start() {
        let mut track = LocalTrack::new(CacheArgs { depth: 16, max_obj: 64, avg_obj: 16, reserve: 0 });
        track.codec_config = Some(b"avc1config".to_vec());
        for i in 0..6 {
            track.push_sample(b"frame", i % 3 == 0, i * 1000, 0, false);
        }
        assert!(has_config(&track, 0, 0));
        assert!(has_config(&track, 1, 0));
        assert!(!has_config(&track, 0, 1));
        assert!(!has_config(&track, 1, 2));
    }

    #[test]
    fn video_group_starts_at_sync_sample() {
        let mut track = LocalTrack::new(CacheArgs { depth: 16, max_obj: 64, avg_obj: 16, reserve: 0 });
        for (i, sync) in [true, false, false, true, false, true].into_iter().enumerate() {
            track.push_sample(b"frame", sync, i as u64 * 1000, 0, false);
        }
        assert_eq!(groups(&track), [0, 0, 0, 1, 1, 2]);
    }

    /// Audio has no sync samples, groups are cut by decode time instead.
    #[test]
    fn audio_group_every_interval() {
        let mut track = LocalTrack::new(CacheArgs { depth: 256, max_obj: 64, avg_obj: 16, reserve: 0 });
        track.group_interval_us = 1_000_000;
        for i in 0..150u64 {
            track.push_sample(b"frame", true, i * 20_000, 0, false);
        }
        let groups = groups(&track);
        assert_eq!(groups.iter().filter(|&&g| g == 0).count(), 50, "1 s of 20 ms frames");
        assert_eq!(groups.iter().filter(|&&g| g == 1).count(), 50);
        assert_eq!(*groups.last().unwrap(), 2);
    }
}
