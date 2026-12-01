//! Our SUBSCRIBE_NAMESPACE and SUBSCRIBE_TRACKS: what the publisher has under a prefix.

use super::*;
use moq_wire::control_message::{ControlStreamSubscribeNamespaceMessage, SubscribeNamespaceMessage, SubscribeOptions, SubscribeTracksMessage, UnsubscribeNamespaceMessage};
use moq_wire::NamespaceTuple;

pub(super) struct PrefixSubscribingState {
    prefix: NamespaceTuple,
    accepted: bool,
}

impl<Q: DropQueue> MoqTransportSession<Q> {
    /// SUBSCRIBE_NAMESPACE: the namespaces under `prefix`, answered by `Event::PrefixSubscriptionOk` or
    /// `Event::RequestFailed`. From draft 16 `Event::Namespace` and `Event::NamespaceDone` name them, before
    /// the publisher sends PUBLISH_NAMESPACE requests (draft-ietf-moq-transport-15 §9.23).
    pub fn subscribe_namespace(&mut self, prefix: NamespaceTuple, t: &mut impl Transport) -> Result<PrefixSubscribing<Q>> {
        let version = self.effective_version();
        self.send_prefix_subscription(prefix, t, |request_id, prefix| match version.draft() {
            16.. => ControlMessageEnum::SubscribeNamespace(SubscribeNamespaceMessage { request_id, prefix, options: SubscribeOptions::Namespace, forward: true, authorization_tokens: Vec::new() }),
            _ => ControlMessageEnum::ControlStreamSubscribeNamespace(ControlStreamSubscribeNamespaceMessage {
                request_id: (version >= MOQ_VERSION_DRAFT_11).then_some(request_id),
                prefix,
                authorization_tokens: Vec::new(),
            }),
        })
    }

    /// SUBSCRIBE_TRACKS (draft-ietf-moq-transport-18 §10.19): a PUBLISH request for every track under `prefix`,
    /// with Forward State `forward`, `Event::PublishBlocked` for one that gets none. Drafts 16 and 17 ask for it
    /// by SUBSCRIBE_NAMESPACE.
    /// - `moq_wire::Error::Unsupported` before draft 16
    pub fn subscribe_tracks(&mut self, prefix: NamespaceTuple, forward: bool, t: &mut impl Transport) -> Result<PrefixSubscribing<Q>> {
        let draft = self.effective_version().draft();
        if draft < 16 {
            return Err(Error::Wire(moq_wire::Error::Unsupported(format!("SUBSCRIBE_TRACKS in draft {draft}"))));
        }
        self.send_prefix_subscription(prefix, t, |request_id, prefix| match draft {
            16 | 17 => ControlMessageEnum::SubscribeNamespace(SubscribeNamespaceMessage { request_id, prefix, options: SubscribeOptions::Publish, forward, authorization_tokens: Vec::new() }),
            _ => ControlMessageEnum::SubscribeTracks(SubscribeTracksMessage { request_id, prefix, forward, group_order: None, defaults: Default::default(), authorization_tokens: Vec::new() }),
        })
    }

    fn send_prefix_subscription(
        &mut self, prefix: NamespaceTuple, t: &mut impl Transport,
        message: impl FnOnce(RequestId, NamespaceTuple) -> ControlMessageEnum,
    ) -> Result<PrefixSubscribing<Q>> {
        // draft 07–10: SUBSCRIBE_ANNOUNCES has no ID on the wire
        let pre_request_ids = self.effective_version() < MOQ_VERSION_DRAFT_11;
        self.ensure_open()?;
        let request_id = if pre_request_ids { self.local_request_id() } else { self.available_request_id()? };
        self.send_request(request_id, &mut message(request_id, prefix.clone()), t)?;
        if !pre_request_ids {
            self.next_request_id = self.next_request_id.next();
        }
        self.prefix_subscribing.insert(request_id, PrefixSubscribingState { prefix, accepted: false });
        Ok(PrefixSubscribing { obligation: self.obligation(DroppedKind::PrefixSubscribing, request_id) })
    }

    /// REQUEST_UPDATE with TRACK_NAMESPACE_PREFIX (draft-ietf-moq-transport-18 §10.2.14): moves our prefix
    /// subscription to `prefix`, answered by `Event::RequestUpdateOk` or `Event::RequestFailed` (PREFIX_OVERLAP).
    /// The suffixes of later events are after the new prefix.
    /// - `moq_wire::Error::Unencodable` before draft 18
    pub fn update_prefix(&mut self, subscribing: &PrefixSubscribing<Q>, prefix: NamespaceTuple, t: &mut impl Transport) -> Result<RequestId> {
        self.assert_created(&subscribing.obligation);
        let existing_request_id = subscribing.request_id();
        if !self.prefix_subscribing.contains_key(&existing_request_id) {
            return Err(Error::TrackEnded);
        }
        let request_id = self.available_request_id()?;
        let update = RequestUpdateMessage { track_namespace_prefix: Some(prefix), ..RequestUpdateMessage::new(Some(request_id), existing_request_id) };
        self.send_update(existing_request_id, request_id, update, t)?;
        self.next_request_id = self.next_request_id.next();
        self.await_request_update_reply(request_id);
        Ok(request_id)
    }

    /// Ends our prefix subscription: from draft 16 by cancelling its stream, before by UNSUBSCRIBE_NAMESPACE.
    pub fn unsubscribe_prefix(&mut self, mut subscribing: PrefixSubscribing<Q>, t: &mut impl Transport) {
        let request_id = self.resolve(&mut subscribing.obligation);
        self.end_prefix_subscribing(request_id, t);
    }

    pub(super) fn end_prefix_subscribing(&mut self, request_id: RequestId, t: &mut impl Transport) {
        let Some(state) = self.prefix_subscribing.remove(&request_id) else { return };
        let draft = self.effective_version().draft();
        if draft >= 16 {
            self.cancel_request_stream(request_id, t);
            return;
        }
        let cm = UnsubscribeNamespaceMessage { request_id: (draft == 15).then_some(request_id), prefix: (draft <= 14).then_some(state.prefix) };
        self.send_control_message(t, &ControlMessageEnum::UnsubscribeNamespace(cm));
    }

    /// Our prefix subscription `request_id` was accepted, `false` if it is none awaiting that.
    pub(super) fn prefix_subscribing_accepted(&mut self, request_id: RequestId) -> bool {
        let Some(state) = self.prefix_subscribing.get_mut(&request_id).filter(|s| !s.accepted) else { return false };
        state.accepted = true;
        self.events.push_back(Event::PrefixSubscriptionOk { request_id });
        true
    }

    /// Our prefix subscription `request_id` failed before it was accepted, `false` if it is none.
    pub(super) fn prefix_subscribing_failed(&mut self, request_id: RequestId) -> bool {
        self.prefix_subscribing.get(&request_id).is_some_and(|s| !s.accepted) && self.prefix_subscribing.remove(&request_id).is_some()
    }

    /// Our accepted prefix subscription `request_id` was ended by the publisher, `false` if it is none.
    pub(super) fn prefix_subscribing_ended(&mut self, request_id: RequestId) -> bool {
        if self.prefix_subscribing.remove(&request_id).is_none() {
            return false;
        }
        self.events.push_back(Event::PrefixSubscriptionEnded { request_id });
        true
    }

    /// Drafts 7 to 14 answer SUBSCRIBE_NAMESPACE by Request ID, before draft 11 by prefix.
    pub(super) fn prefix_subscribing_id(&self, request_id: Option<RequestId>, prefix: &NamespaceTuple) -> Option<RequestId> {
        request_id.or_else(|| self.prefix_subscribing.iter().find(|(_, s)| s.prefix == *prefix).map(|(&id, _)| id))
    }

    /// Reports `event` of NAMESPACE, NAMESPACE_DONE or PUBLISH_BLOCKED, which only the stream of our accepted
    /// prefix subscription carries.
    pub(super) fn on_prefix_subscribing(&mut self, stream_id: u64, t: &mut impl Transport, event: impl FnOnce(RequestId) -> Event<Q>) {
        match self.prefix_subscribing_on(stream_id) {
            Some(request_id) => self.events.push_back(event(request_id)),
            None => {
                let _ = self.close_session(SessionCloseCode::ProtocolViolation, &format!("namespace message on stream {stream_id}"), t);
            }
        }
    }

    /// The prefix subscription of ours NAMESPACE, NAMESPACE_DONE or PUBLISH_BLOCKED on `stream_id` belongs to.
    pub(super) fn prefix_subscribing_on(&self, stream_id: u64) -> Option<RequestId> {
        self.control_channel.request_id_for_stream(stream_id).filter(|id| self.prefix_subscribing.get(id).is_some_and(|s| s.accepted))
    }
}
