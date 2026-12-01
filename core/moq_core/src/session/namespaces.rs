//! Namespaces we announce: PUBLISH_NAMESPACE and its end, and NAMESPACE on a peer's SUBSCRIBE_NAMESPACE.

use super::*;
use moq_wire::control_message::{NamespaceDoneMessage, NamespaceMessage, PublishBlockedMessage, SubscribeNamespaceMessage, SubscribeNamespaceOkMessage, UnsubscribeNamespaceMessage};
use moq_wire::NamespaceTuple;

/// Drafts 7 to 15: a namespace subscription is answered by PUBLISH_NAMESPACE requests of ours
/// (draft-ietf-moq-transport-15 §9.23).
pub(super) struct AnnouncingSubscription {
    prefix: NamespaceTuple,
    /// the namespaces named, by our PUBLISH_NAMESPACE unless one was already sent to the subscriber
    named: HashMap<Namespace, Option<RequestId>>,
}

impl<Q: DropQueue> MoqTransportSession<Q> {
    /// - takes over the PUBLISH_NAMESPACE a namespace subscription sent for `namespace`, one is sent per namespace
    pub fn publish_namespace(
        &mut self,
        namespace: Namespace,
        t: &mut impl Transport,
    ) -> Result<Announcement<Q>> {
        let request_id = match self.take_subscription_announcement(&namespace) {
            Some(request_id) => request_id,
            None => self.send_publish_namespace(namespace, t)?,
        };
        Ok(Announcement { obligation: self.obligation(DroppedKind::Announcement, request_id) })
    }

    fn send_publish_namespace(&mut self, namespace: Namespace, t: &mut impl Transport) -> Result<RequestId> {
        // draft 07–10: ANNOUNCE has no ID on the wire, isn't limited by
        // MAX_SUBSCRIBE_ID and mustn't make SUBSCRIBE IDs skip
        let pre_request_ids = self.effective_version() < MOQ_VERSION_DRAFT_11;
        self.ensure_open()?;
        let request_id = if pre_request_ids { self.local_request_id() } else { self.available_request_id()? };
        let mut cm = ControlMessageEnum::PublishNamespace(PublishNamespaceMessage::new(Some(request_id), namespace));
        self.send_request(request_id, &mut cm, t)?;
        let ControlMessageEnum::PublishNamespace(cm) = cm else { unreachable!() };
        self.pending_sent_publish_namespace.insert(request_id, cm);
        if !pre_request_ids {
            self.next_request_id = self.next_request_id.next();
        }
        Ok(request_id)
    }

    fn take_subscription_announcement(&mut self, namespace: &Namespace) -> Option<RequestId> {
        self.announcing_subscriptions.values_mut().find_map(|s| s.named.get_mut(namespace).and_then(Option::take))
    }

    /// The entry of our PUBLISH_NAMESPACE `request_id` in the namespace subscription that sent it.
    pub(super) fn subscription_announcement(&mut self, request_id: RequestId) -> Option<&mut Option<RequestId>> {
        self.announcing_subscriptions.values_mut().flat_map(|s| s.named.values_mut()).find(|named| **named == Some(request_id))
    }

    fn announced(&self, namespace: &Namespace) -> bool {
        self.pending_sent_publish_namespace_id(namespace).is_some() || self.sent_namespaces.values().any(|ns| ns == namespace)
    }

    /// A local ID for a request without one on the wire: ANNOUNCE before draft 11, SUBSCRIBE_UPDATE before draft 14.
    /// - from the top of the ID space, apart from the wire's
    pub(super) fn local_request_id(&mut self) -> RequestId {
        self.local_request_ids += 1;
        RequestId(u64::MAX - self.local_request_ids)
    }

    pub fn publish_namespace_done(&mut self, mut announcement: Announcement<Q>, t: &mut impl Transport) {
        let request_id = self.resolve(&mut announcement.obligation);
        self.end_announcement(request_id, t);
    }

    /// Accepted or still pending.
    pub(super) fn end_announcement(&mut self, request_id: RequestId, t: &mut impl Transport) {
        let namespace = match self.sent_namespaces.remove(&request_id) {
            Some(namespace) => namespace,
            None => match self.pending_sent_publish_namespace.remove(&request_id) {
                Some(cm) => cm.take_track_namespace(),
                None => return,
            },
        };
        if self.control_channel.uses_per_request_streams() {
            // withdrawn by cancelling the request (draft-ietf-moq-transport-19 §6.2)
            self.cancel_request_stream(request_id, t);
        } else {
            self.send_control_message(t, &ControlMessageEnum::PublishNamespaceDone(PublishNamespaceDoneMessage::new(request_id, namespace)));
        }
    }

    /// REQUEST_OK to a SUBSCRIBE_NAMESPACE or SUBSCRIBE_TRACKS: NAMESPACE, NAMESPACE_DONE or PUBLISH_BLOCKED
    /// follow on its stream (draft-ietf-moq-transport-18 §10.18, §10.19).
    fn accept_prefix_subscription(&mut self, request_id: RequestId, t: &mut impl Transport) -> Obligation<Q> {
        self.send_response(request_id, &ControlMessageEnum::RequestOk(RequestOkMessage::new(request_id)), t);
        self.prefix_subscriptions.insert(request_id);
        self.obligation(DroppedKind::PrefixSubscription, request_id)
    }

    pub(crate) fn accept_subscribe_namespace(&mut self, request_id: RequestId, cm: SubscribeNamespaceMessage, t: &mut impl Transport) -> NamespaceSubscription<Q> {
        let version = self.effective_version();
        if version.draft() >= 16 {
            return NamespaceSubscription { obligation: self.accept_prefix_subscription(request_id, t) };
        }
        let reply = match version.has_generic_replies() {
            true => ControlMessageEnum::RequestOk(RequestOkMessage::new(request_id)),
            false => ControlMessageEnum::SubscribeNamespaceOk(SubscribeNamespaceOkMessage {
                request_id: (version >= MOQ_VERSION_DRAFT_11).then_some(request_id),
                prefix: cm.prefix.clone(),
            }),
        };
        self.send_response(request_id, &reply, t);
        self.announcing_subscriptions.insert(request_id, AnnouncingSubscription { prefix: cm.prefix, named: HashMap::new() });
        NamespaceSubscription { obligation: self.obligation(DroppedKind::PrefixSubscription, request_id) }
    }

    pub(crate) fn accept_subscribe_tracks(&mut self, request_id: RequestId, t: &mut impl Transport) -> TracksSubscription<Q> {
        TracksSubscription { obligation: self.accept_prefix_subscription(request_id, t) }
    }

    /// NAMESPACE: the namespace under the subscription's prefix with fields `suffix` after it is published.
    /// Drafts 7 to 15: a PUBLISH_NAMESPACE, unless one was sent for it.
    pub fn send_namespace(&mut self, subscription: &NamespaceSubscription<Q>, suffix: NamespaceTuple, t: &mut impl Transport) -> Result<()> {
        let request_id = subscription.request_id();
        if let Some(announcing) = self.announcing_subscriptions.get(&request_id) {
            self.ensure_open()?;
            let namespace = announcing.prefix.join(&suffix)?;
            if announcing.named.contains_key(&namespace) {
                return Ok(());
            }
            let announcement = if self.announced(&namespace) { None } else { Some(self.send_publish_namespace(namespace.clone(), t)?) };
            self.announcing_subscriptions.get_mut(&request_id).expect("looked up above").named.insert(namespace, announcement);
            return Ok(());
        }
        self.send_on_prefix_subscription(subscription.request_id(), &ControlMessageEnum::Namespace(NamespaceMessage { suffix }), t)
    }

    /// NAMESPACE_DONE: a namespace `send_namespace` named is no longer published.
    /// Drafts 7 to 15: PUBLISH_NAMESPACE_DONE if `send_namespace` sent its PUBLISH_NAMESPACE.
    pub fn send_namespace_done(&mut self, subscription: &NamespaceSubscription<Q>, suffix: NamespaceTuple, t: &mut impl Transport) -> Result<()> {
        if let Some(announcing) = self.announcing_subscriptions.get_mut(&subscription.request_id()) {
            let namespace = announcing.prefix.join(&suffix)?;
            if let Some(Some(announcement)) = announcing.named.remove(&namespace) {
                self.end_announcement(announcement, t);
            }
            return Ok(());
        }
        self.send_on_prefix_subscription(subscription.request_id(), &ControlMessageEnum::NamespaceDone(NamespaceDoneMessage { suffix }), t)
    }

    /// PUBLISH_BLOCKED: the track with `suffix` after the subscription's prefix and `track_name` gets
    /// no PUBLISH, none may follow (draft-ietf-moq-transport-18 §6.1).
    /// - `moq_wire::Error::Unsupported` before draft 18, the track just gets no PUBLISH
    pub fn send_publish_blocked(&mut self, subscription: &TracksSubscription<Q>, suffix: NamespaceTuple, track_name: Vec<u8>, t: &mut impl Transport) -> Result<()> {
        let draft = self.effective_version().draft();
        if draft < 18 {
            return Err(Error::Wire(moq_wire::Error::Unsupported(format!("PUBLISH_BLOCKED in draft {draft}"))));
        }
        self.send_on_prefix_subscription(subscription.request_id(), &ControlMessageEnum::PublishBlocked(PublishBlockedMessage { suffix, track_name }), t)
    }

    fn send_on_prefix_subscription(&mut self, request_id: RequestId, cm: &ControlMessageEnum, t: &mut impl Transport) -> Result<()> {
        self.ensure_open()?;
        if !self.prefix_subscriptions.contains(&request_id) {
            return Err(Error::RequestCancelled);
        }
        self.send_response(request_id, cm, t);
        Ok(())
    }

    /// Ends the subscription by its stream's FIN, for the subscriber every namespace it named is done (§10.18).
    pub fn end_namespace_subscription(&mut self, mut subscription: NamespaceSubscription<Q>, t: &mut impl Transport) {
        let request_id = self.resolve(&mut subscription.obligation);
        self.end_prefix_subscription(request_id, t);
    }

    /// Ends the subscription by its stream's FIN, the PUBLISHes it caused stay.
    pub fn end_tracks_subscription(&mut self, mut subscription: TracksSubscription<Q>, t: &mut impl Transport) {
        let request_id = self.resolve(&mut subscription.obligation);
        self.end_prefix_subscription(request_id, t);
    }

    /// Drafts 7 to 15: the subscriber ended its SUBSCRIBE_NAMESPACE, named by Request ID in draft 15, by prefix before.
    /// - it wants no PUBLISH_NAMESPACE_DONE either: what was announced for it is forgotten (draft-ietf-moq-transport-15 §9.24)
    pub(super) fn unsubscribed_namespace(&mut self, cm: UnsubscribeNamespaceMessage, t: &mut impl Transport) {
        let by_prefix = |prefix: &NamespaceTuple| {
            let accepted = self.announcing_subscriptions.iter().find(|(_, s)| s.prefix == *prefix).map(|(&id, _)| id);
            accepted.or_else(|| self.unanswered_requests.iter()
                .find(|(_, u)| matches!(u, Unanswered::SubscribeNamespace { prefix: p } if p == prefix))
                .map(|(&id, _)| id))
        };
        let Some(request_id) = cm.request_id.or_else(|| cm.prefix.as_ref().and_then(by_prefix)) else { return };
        let Some(announcing) = self.announcing_subscriptions.remove(&request_id) else {
            self.cancel_request(request_id, t);
            return;
        };
        for announcement in announcing.named.into_values().flatten() {
            self.sent_namespaces.remove(&announcement);
            self.pending_sent_publish_namespace.remove(&announcement);
        }
        self.events.push_back(Event::PrefixSubscriptionEnded { request_id });
    }

    /// Drafts 7 to 15 withdraw the namespaces it announced, as they are done when its stream ends from draft 16.
    pub(super) fn end_prefix_subscription(&mut self, request_id: RequestId, t: &mut impl Transport) {
        if let Some(announcing) = self.announcing_subscriptions.remove(&request_id) {
            for announcement in announcing.named.into_values().flatten() {
                self.end_announcement(announcement, t);
            }
        } else if self.prefix_subscriptions.remove(&request_id) {
            self.control_channel.end_request_stream(request_id, t);
        }
    }
}
