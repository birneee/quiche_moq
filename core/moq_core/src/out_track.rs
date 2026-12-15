use crate::prelude::*;
use hashbrown::HashMap;

use alloc::collections::BTreeMap;
use core::time::Duration;
use moq_wire::property::{MAX_CACHE_DURATION, OBJECT_DELIVERY_TIMEOUT, SUBGROUP_DELIVERY_TIMEOUT};
use moq_wire::{DEFAULT_SUBSCRIBER_PRIORITY, KeyValuePairs, SubgroupLocation, Version};
use moq_wire::range_filter::{ObjectFilter, RangeFilters};

use crate::error::{Error, Result};
use crate::time::Timestamp;
use crate::transport::object_urgency;

/// An OBJECT_DELIVERY_TIMEOUT and a SUBGROUP_DELIVERY_TIMEOUT: the subscriber's, Message Parameters, or the
/// publisher's, Track Properties. Zero is no timeout (draft-ietf-moq-transport-19 §8).
#[derive(Debug, Clone, Copy, Default)]
pub struct DeliveryTimeouts {
    pub object: Option<Duration>,
    pub subgroup: Option<Duration>,
}

impl DeliveryTimeouts {
    /// From the milliseconds of the messages.
    pub fn from_millis(object: Option<u64>, subgroup: Option<u64>) -> Self {
        Self { object: object.map(Duration::from_millis), subgroup: subgroup.map(Duration::from_millis) }
    }

    /// The publisher's: Track Properties, or the Object Properties of a subgroup's first object, which override
    /// the track's for that subgroup.
    pub fn of_properties(properties: &KeyValuePairs) -> Self {
        Self::from_millis(properties.get_varint(OBJECT_DELIVERY_TIMEOUT), properties.get_varint(SUBGROUP_DELIVERY_TIMEOUT))
    }

    /// Each timeout of `self` that is given, else the one of `other`.
    fn or(self, other: Self) -> Self {
        Self { object: self.object.or(other.object), subgroup: self.subgroup.or(other.subgroup) }
    }

    /// Of each timeout the smaller of the two that are set.
    pub fn shorter(self, other: Self) -> Self {
        let shorter = |a: Option<Duration>, b: Option<Duration>| [a, b].into_iter().flatten().filter(|timeout| !timeout.is_zero()).min();
        Self { object: shorter(self.object, other.object), subgroup: shorter(self.subgroup, other.subgroup) }
    }

    /// How long after its first byte arrived an object may still be passed on: a datagram by the smaller of both
    /// timeouts (draft-ietf-moq-transport-19 §8).
    pub fn object_expiry(self, datagram: bool) -> Option<Duration> {
        if datagram { [self.object, self.subgroup].into_iter().flatten().min() } else { self.object }
    }
}

/// Track state for an egress subscription.
pub struct OutTrack {
    /// Open outgoing streams by subgroup. A subgroup can have several: object
    /// ids increase per stream, out-of-order upstream objects need another
    /// one (draft-19 §2.2).
    pub(crate) open_streams: HashMap<SubgroupLocation, Vec<u64>>,
    /// Highest object_id `send_obj_hdr` has actually sent so far, keyed
    /// by `group_id` — kept even after every subgroup for that group has
    /// closed, so a later `prior_object_id_gap` declaration for the same
    /// group can still be checked against it (draft-19 §12.9: a gap must
    /// not retroactively cover an object_id already sent).
    /// - only the newest `SENT_UP_TO_GROUPS` groups, see `may_declare_gap`
    sent_up_to: BTreeMap<u64, u64>,
    /// Subgroup streams opened so far, the stream count of PUBLISH_DONE.
    pub(crate) streams_opened: u64,
    /// PUBLISH_DONE was sent: no new objects, removed once its streams are done.
    pub(crate) ended: bool,
    /// QUIC stream urgency for this track's subgroup streams, see `object_urgency`.
    pub(crate) urgency: u8,
    /// Whether subgroup streams are scheduled incrementally (round-robin) with other
    /// streams at the same urgency level.
    pub(crate) incremental: bool,
    /// The subscriber's timeouts, from SUBSCRIBE, PUBLISH_OK or REQUEST_UPDATE.
    subscriber_timeouts: DeliveryTimeouts,
    /// The publisher's timeouts, Track Properties.
    publisher_timeouts: DeliveryTimeouts,
    /// Draft 18+ times a FIN'd subgroup by the SUBGROUP_DELIVERY_TIMEOUT, before the delivery timeout keeps covering it
    subgroup_timeouts: bool,
    /// MAX_CACHE_DURATION of the SUBSCRIBE_OK this track was accepted with.
    pub(crate) max_cache_duration: Option<Duration>,
    /// The subscriber's Range Filters as it sent them, a REQUEST_UPDATE replaces them by parameter type.
    pub(crate) range_filters: RangeFilters,
    /// What they select: objects not passing aren't sent.
    pub(crate) object_filter: ObjectFilter,
}

impl OutTrack {
    /// The timeouts in effect for a subgroup whose first object gave `subgroup`'s, for a datagram none: of the
    /// subscriber's and the publisher's the smaller, the publisher's being the subgroup's if given, else the
    /// track's (draft-ietf-moq-transport-19 §8).
    pub(crate) fn timeouts(&self, subgroup: DeliveryTimeouts) -> DeliveryTimeouts {
        self.subscriber_timeouts.shorter(subgroup.or(self.publisher_timeouts))
    }

    /// Shortest of the timeouts that expire an object, if any: checked against its receipt.
    // TODO MAX_CACHE_DURATION only forbids starting to forward an object (draft-ietf-moq-transport-19 §12.3), but
    // this also resets a stream mid-object and, before draft 18, after its FIN: keep it out of the stream deadlines
    pub(crate) fn expiry_timeout(&self, subgroup: DeliveryTimeouts) -> Option<Duration> {
        [self.timeouts(subgroup).object, self.max_cache_duration].into_iter().flatten().min()
    }

    /// How long a FIN'd subgroup may take to be acked.
    pub(crate) fn fin_timeout(&self, subgroup: DeliveryTimeouts) -> Option<Duration> {
        if self.subgroup_timeouts { self.timeouts(subgroup).subgroup } else { self.expiry_timeout(subgroup) }
    }

    /// Applies the timeouts a REQUEST_UPDATE or PUBLISH_OK names, the others stay.
    pub(crate) fn update_timeouts(&mut self, timeouts: DeliveryTimeouts) {
        self.subscriber_timeouts.object = timeouts.object.or(self.subscriber_timeouts.object);
        self.subscriber_timeouts.subgroup = timeouts.subgroup.or(self.subscriber_timeouts.subgroup);
    }

    /// When an object received at `received_at` expires.
    pub(crate) fn expiry_deadline(&self, subgroup: DeliveryTimeouts, received_at: Timestamp) -> Option<Timestamp> {
        Some(received_at + self.expiry_timeout(subgroup)?)
    }

    /// `Error::ObjectExpired` if an object received at `received_at` already expired at `now`.
    pub(crate) fn check_sendable(&self, subgroup: DeliveryTimeouts, received_at: Option<Timestamp>, now: Timestamp) -> Result<()> {
        match received_at.and_then(|at| self.expiry_deadline(subgroup, at)) {
            Some(deadline) if now > deadline => Err(Error::ObjectExpired),
            _ => Ok(()),
        }
    }

    /// For a subscriber with `timeouts` to a track of `track_properties`.
    pub(crate) fn new(timeouts: DeliveryTimeouts, track_properties: &KeyValuePairs, version: Version) -> Self {
        Self {
            subscriber_timeouts: timeouts,
            publisher_timeouts: DeliveryTimeouts::of_properties(track_properties),
            open_streams: HashMap::default(),
            sent_up_to: BTreeMap::new(),
            streams_opened: 0,
            ended: false,
            urgency: object_urgency(DEFAULT_SUBSCRIBER_PRIORITY),
            incremental: false,
            subgroup_timeouts: version.draft() >= 18,
            max_cache_duration: track_properties.get_varint(MAX_CACHE_DURATION).map(Duration::from_millis),
            range_filters: RangeFilters::default(),
            object_filter: ObjectFilter::default(),
        }
    }

    pub fn writable(&self) -> bool {
        true
    }

    /// Whether a Prior Object ID Gap ending before `object_id` can be sent
    /// in `group_id` without covering an object_id already sent.
    /// - a group older than the remembered ones can't be checked: refused
    pub(crate) fn may_declare_gap(&self, group_id: u64, gap_start: u64) -> bool {
        let forgotten = self.sent_up_to.len() == SENT_UP_TO_GROUPS
            && self.sent_up_to.first_key_value().is_some_and(|(&oldest, _)| group_id < oldest);
        !forgotten && self.sent_up_to.get(&group_id).is_none_or(|&sent_up_to| gap_start > sent_up_to)
    }

    pub(crate) fn note_sent(&mut self, group_id: u64, object_id: u64) {
        let entry = self.sent_up_to.entry(group_id).or_insert(0);
        *entry = (*entry).max(object_id);
        if self.sent_up_to.len() > SENT_UP_TO_GROUPS {
            self.sent_up_to.pop_first();
        }
    }
}

/// Groups `OutTrack::sent_up_to` remembers.
const SENT_UP_TO_GROUPS: usize = 64;
