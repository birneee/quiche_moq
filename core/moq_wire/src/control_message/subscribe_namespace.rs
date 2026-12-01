use crate::prelude::*;
use crate::bytes::{FromBytes, ToBytes};
use crate::control_message::{decode_request_id, encode_request_id, ControlMessage};
use crate::message_parameters::{MessageParams, Param};
use crate::{AuthorizationToken, Error, Frame, NamespaceTuple, ReasonPhrase, Reader, RequestErrorCode, RequestId, Version, Writer};
use crate::{NAMESPACE_DONE_MESSAGE_ID, NAMESPACE_MESSAGE_ID, SUBSCRIBE_NAMESPACE_ERROR_MESSAGE_ID, SUBSCRIBE_NAMESPACE_MESSAGE_ID, SUBSCRIBE_NAMESPACE_OK_MESSAGE_ID, SUBSCRIBE_NAMESPACE_REQUEST_MESSAGE_ID};
use crate::control_message::required;

/// The drafts with SUBSCRIBE_NAMESPACE on its own stream, answered by NAMESPACE and NAMESPACE_DONE on it.
fn on_request_stream(version: Version) -> bool {
    version.draft() >= 16
}

/// What a SUBSCRIBE_NAMESPACE of drafts 16 and 17 asks for by its Subscribe Options
/// (draft-ietf-moq-transport-17 §9.20). From draft 18 it is NAMESPACE, PUBLISH is SUBSCRIBE_TRACKS's.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SubscribeOptions {
    Publish,
    #[default]
    Namespace,
    Both,
}

/// SUBSCRIBE_NAMESPACE (draft-ietf-moq-transport-18 §10.18): the namespaces under `prefix`, now and later.
/// Type 0x11 in drafts 16 and 17.
#[derive(Debug)]
pub struct SubscribeNamespaceMessage {
    pub request_id: RequestId,
    pub prefix: NamespaceTuple,
    pub options: SubscribeOptions,
    /// The Forward State of the PUBLISHes `options` asks for, drafts 16 and 17
    pub forward: bool,
    /// AUTHORIZATION TOKEN parameters, for the application to authorize the request
    pub authorization_tokens: Vec<AuthorizationToken>,
}

impl SubscribeNamespaceMessage {
    fn has_options(version: Version) -> bool {
        version.draft() <= 17
    }
}

impl ControlMessage for SubscribeNamespaceMessage {
    const MESSAGE_IDS: &'static [u64] = &[SUBSCRIBE_NAMESPACE_REQUEST_MESSAGE_ID, SUBSCRIBE_NAMESPACE_MESSAGE_ID];

    fn qlog_type_name(&self) -> &'static str { "subscribe_namespace" }

    fn accepts(version: Version) -> bool { on_request_stream(version) }

    fn message_id_for_version(version: Version) -> u64 {
        if Self::has_options(version) { SUBSCRIBE_NAMESPACE_MESSAGE_ID } else { SUBSCRIBE_NAMESPACE_REQUEST_MESSAGE_ID }
    }

    fn to_body_bytes(&self, b: &mut Writer, version: Version) -> crate::Result<()> {
        encode_request_id(b, self.request_id, version)?;
        self.prefix.to_bytes(b, version)?;
        match self.options {
            options if Self::has_options(version) => b.varint(options as u64)?,
            SubscribeOptions::Namespace => {}
            _ => return Err(Error::Unencodable("PUBLISH by SUBSCRIBE_NAMESPACE from draft 18, SUBSCRIBE_TRACKS asks for it")),
        }
        let mut params = MessageParams::new();
        if !self.forward && Self::has_options(version) {
            params.put_u8(Param::Forward, 0);
        }
        AuthorizationToken::put(&self.authorization_tokens, &mut params, version)?;
        params.to_bytes(b, version)
    }

    fn from_body_bytes(b: &mut Reader<'_, Frame>, version: Version) -> crate::Result<Self> {
        let request_id = decode_request_id(b, version)?;
        let prefix = NamespaceTuple::from_bytes(b, version)?;
        let options = match Self::has_options(version).then(|| b.varint()).transpose()? {
            None | Some(1) => SubscribeOptions::Namespace,
            Some(0) => SubscribeOptions::Publish,
            Some(2) => SubscribeOptions::Both,
            Some(other) => return Err(Error::ProtocolViolation(format!("SUBSCRIBE_NAMESPACE with Subscribe Options {other}"))),
        };
        let mut params = MessageParams::from_bytes(b, version)?;
        let forward = match Self::has_options(version) {
            true => params.take_forward()?.unwrap_or(true),
            false => true,
        };
        let authorization_tokens = AuthorizationToken::take(&mut params, version)?;
        params.finish(version)?;
        Ok(Self { request_id, prefix, options, forward, authorization_tokens })
    }
}

/// SUBSCRIBE_NAMESPACE of drafts 7 to 15 on the control stream, SUBSCRIBE_ANNOUNCES before draft 14
/// (draft-ietf-moq-transport-15 §9.23): answered by PUBLISH_NAMESPACE messages of the publisher.
#[derive(Debug)]
pub struct ControlStreamSubscribeNamespaceMessage {
    /// `None` until draft 10
    pub request_id: Option<RequestId>,
    pub prefix: NamespaceTuple,
    /// AUTHORIZATION TOKEN parameters, for the application to authorize the request
    pub authorization_tokens: Vec<AuthorizationToken>,
}

impl ControlMessage for ControlStreamSubscribeNamespaceMessage {
    const MESSAGE_IDS: &'static [u64] = &[SUBSCRIBE_NAMESPACE_MESSAGE_ID];

    fn qlog_type_name(&self) -> &'static str { "subscribe_namespace" }

    fn accepts(version: Version) -> bool { version.draft() <= 15 }

    fn to_body_bytes(&self, b: &mut Writer, version: Version) -> crate::Result<()> {
        if version.draft() >= 11 {
            encode_request_id(b, required(self.request_id, "a Request ID")?, version)?;
        }
        self.prefix.to_bytes(b, version)?;
        let mut params = MessageParams::new();
        AuthorizationToken::put(&self.authorization_tokens, &mut params, version)?;
        params.to_bytes(b, version)
    }

    fn from_body_bytes(b: &mut Reader<'_, Frame>, version: Version) -> crate::Result<Self> {
        let request_id = if version.draft() >= 11 { Some(decode_request_id(b, version)?) } else { None };
        let prefix = NamespaceTuple::from_bytes(b, version)?;
        let mut params = MessageParams::from_bytes(b, version)?;
        let authorization_tokens = AuthorizationToken::take(&mut params, version)?;
        params.finish(version)?;
        Ok(Self { request_id, prefix, authorization_tokens })
    }
}

/// Accepts a [`ControlStreamSubscribeNamespaceMessage`] until draft 14, REQUEST_OK does in draft 15.
/// Drafts 7 to 10 name its prefix, later ones its Request ID.
#[derive(Debug)]
pub struct SubscribeNamespaceOkMessage {
    pub request_id: Option<RequestId>,
    pub prefix: NamespaceTuple,
}

impl ControlMessage for SubscribeNamespaceOkMessage {
    const MESSAGE_IDS: &'static [u64] = &[SUBSCRIBE_NAMESPACE_OK_MESSAGE_ID];

    fn qlog_type_name(&self) -> &'static str { "subscribe_namespace_ok" }

    fn accepts(version: Version) -> bool { version.draft() <= 14 }

    fn to_body_bytes(&self, b: &mut Writer, version: Version) -> crate::Result<()> {
        match version.draft() {
            ..=10 => self.prefix.to_bytes(b, version),
            _ => Ok(b.varint(required(self.request_id, "a Request ID")?.0)?),
        }
    }

    fn from_body_bytes(b: &mut Reader<'_, Frame>, version: Version) -> crate::Result<Self> {
        Ok(match version.draft() {
            ..=10 => Self { request_id: None, prefix: NamespaceTuple::from_bytes(b, version)? },
            _ => Self { request_id: Some(RequestId(b.varint()?)), prefix: NamespaceTuple::default() },
        })
    }
}

/// Refuses a [`ControlStreamSubscribeNamespaceMessage`] until draft 14, REQUEST_ERROR does in draft 15.
/// Drafts 7 to 10 name its prefix, later ones its Request ID.
#[derive(Debug)]
pub struct SubscribeNamespaceErrorMessage {
    pub request_id: Option<RequestId>,
    pub prefix: NamespaceTuple,
    pub error_code: RequestErrorCode,
    pub error_reason: ReasonPhrase,
}

impl ControlMessage for SubscribeNamespaceErrorMessage {
    const MESSAGE_IDS: &'static [u64] = &[SUBSCRIBE_NAMESPACE_ERROR_MESSAGE_ID];

    fn qlog_type_name(&self) -> &'static str { "subscribe_namespace_error" }

    fn accepts(version: Version) -> bool { version.draft() <= 14 }

    fn to_body_bytes(&self, b: &mut Writer, version: Version) -> crate::Result<()> {
        match version.draft() {
            ..=10 => self.prefix.to_bytes(b, version)?,
            _ => { b.varint(required(self.request_id, "a Request ID")?.0)?; }
        }
        b.varint(self.error_code.into())?;
        Ok(self.error_reason.encode(b)?)
    }

    fn from_body_bytes(b: &mut Reader<'_, Frame>, version: Version) -> crate::Result<Self> {
        let (request_id, prefix) = match version.draft() {
            ..=10 => (None, NamespaceTuple::from_bytes(b, version)?),
            _ => (Some(RequestId(b.varint()?)), NamespaceTuple::default()),
        };
        let error_code = RequestErrorCode::from(b.varint()?);
        let error_reason = ReasonPhrase::decode(b)?;
        Ok(Self { request_id, prefix, error_code, error_reason })
    }
}

/// NAMESPACE (§10.16): a namespace under the SUBSCRIBE_NAMESPACE's prefix, by the fields after it.
#[derive(Debug)]
pub struct NamespaceMessage {
    pub suffix: NamespaceTuple,
}

impl ControlMessage for NamespaceMessage {
    const MESSAGE_IDS: &'static [u64] = &[NAMESPACE_MESSAGE_ID];

    fn qlog_type_name(&self) -> &'static str { "namespace" }

    fn accepts(version: Version) -> bool { on_request_stream(version) }

    fn to_body_bytes(&self, b: &mut Writer, version: Version) -> crate::Result<()> {
        self.suffix.to_bytes(b, version)
    }

    fn from_body_bytes(b: &mut Reader<'_, Frame>, version: Version) -> crate::Result<Self> {
        Ok(Self { suffix: NamespaceTuple::from_bytes(b, version)? })
    }
}

/// NAMESPACE_DONE (§10.17): a namespace a NAMESPACE named is no longer published.
#[derive(Debug)]
pub struct NamespaceDoneMessage {
    pub suffix: NamespaceTuple,
}

impl ControlMessage for NamespaceDoneMessage {
    const MESSAGE_IDS: &'static [u64] = &[NAMESPACE_DONE_MESSAGE_ID];

    fn qlog_type_name(&self) -> &'static str { "namespace_done" }

    fn accepts(version: Version) -> bool { on_request_stream(version) }

    fn to_body_bytes(&self, b: &mut Writer, version: Version) -> crate::Result<()> {
        self.suffix.to_bytes(b, version)
    }

    fn from_body_bytes(b: &mut Reader<'_, Frame>, version: Version) -> crate::Result<Self> {
        Ok(Self { suffix: NamespaceTuple::from_bytes(b, version)? })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bytes::{from_slice, to_vec};
    use crate::control_message::ControlMessageEnum;
    use crate::MOQ_VERSION_DRAFT_18;

    /// draft-ietf-moq-transport-07 §6.13, draft-ietf-moq-transport-15 §9.23
    #[rstest::rstest]
    fn control_stream_subscribe_namespace_round_trips(#[values(7, 11, 15)] draft: u8) {
        let version = Version::from_draft(draft).unwrap();
        let request_id = (draft >= 11).then_some(RequestId(4));
        let message = ControlStreamSubscribeNamespaceMessage { request_id, prefix: NamespaceTuple::new(vec![b"moq-test".to_vec()]).unwrap(), authorization_tokens: Vec::new() };
        let ControlMessageEnum::ControlStreamSubscribeNamespace(decoded) = from_slice(&to_vec(&message, version).unwrap(), version).unwrap() else { panic!("not decoded as SUBSCRIBE_NAMESPACE") };
        assert_eq!((decoded.request_id, decoded.prefix), (message.request_id, message.prefix));
    }

    /// draft-ietf-moq-transport-07 §6.24, draft-ietf-moq-transport-14 §9.29
    #[rstest::rstest]
    #[case(7, [0x12, 3, 1, 1, b'a'].as_slice())]
    #[case(14, [0x12, 0, 1, 4].as_slice())]
    fn subscribe_namespace_ok_as_its_figure(#[case] draft: u8, #[case] bytes: &[u8]) {
        let version = Version::from_draft(draft).unwrap();
        let message = SubscribeNamespaceOkMessage { request_id: (draft >= 11).then_some(RequestId(4)), prefix: NamespaceTuple::new(vec![b"a".to_vec()]).unwrap() };
        assert_eq!(to_vec(&message, version).unwrap(), bytes);
    }

    #[rstest::rstest]
    fn subscribe_namespace_error_round_trips(#[values(7, 14)] draft: u8) {
        let version = Version::from_draft(draft).unwrap();
        let (request_id, prefix) = if draft <= 10 { (None, NamespaceTuple::new(vec![b"a".to_vec()]).unwrap()) } else { (Some(RequestId(4)), NamespaceTuple::default()) };
        let message = SubscribeNamespaceErrorMessage { request_id, prefix, error_code: RequestErrorCode::NotSupported, error_reason: ReasonPhrase::default() };
        let decoded: SubscribeNamespaceErrorMessage = from_slice(&to_vec(&message, version).unwrap(), version).unwrap();
        assert_eq!((decoded.request_id, decoded.prefix, decoded.error_code), (message.request_id, message.prefix, message.error_code));
    }

    #[rstest::rstest]
    #[case(16, SubscribeOptions::Both, true)]
    #[case(17, SubscribeOptions::Publish, false)]
    #[case(18, SubscribeOptions::Namespace, true)]
    fn subscribe_namespace_round_trips(#[case] draft: u8, #[case] options: SubscribeOptions, #[case] forward: bool) {
        let version = Version::from_draft(draft).unwrap();
        let message = SubscribeNamespaceMessage { request_id: RequestId(4), prefix: NamespaceTuple::new(vec![b"moq-test".to_vec()]).unwrap(), options, forward, authorization_tokens: Vec::new() };
        let ControlMessageEnum::SubscribeNamespace(decoded) = from_slice(&to_vec(&message, version).unwrap(), version).unwrap() else { panic!("not decoded as SUBSCRIBE_NAMESPACE") };
        assert_eq!((decoded.request_id, decoded.prefix, decoded.options, decoded.forward), (message.request_id, message.prefix, message.options, message.forward));
    }

    /// draft-ietf-moq-transport-16 §9.25: type, length, Request ID, prefix, Subscribe Options, no parameters.
    #[test]
    fn draft_16_subscribe_namespace_as_its_figure_26() {
        let version = Version::from_draft(16).unwrap();
        let message = SubscribeNamespaceMessage { request_id: RequestId(2), prefix: NamespaceTuple::new(vec![b"a".to_vec()]).unwrap(), options: SubscribeOptions::Namespace, forward: true, authorization_tokens: Vec::new() };
        assert_eq!(to_vec(&message, version).unwrap(), [0x11, 0, 6, 2, 1, 1, b'a', 1, 0]);
    }

    #[test]
    fn publish_by_subscribe_namespace_is_unencodable_from_draft_18() {
        let message = SubscribeNamespaceMessage { request_id: RequestId(4), prefix: NamespaceTuple::default(), options: SubscribeOptions::Both, forward: true, authorization_tokens: Vec::new() };
        assert!(matches!(to_vec(&message, MOQ_VERSION_DRAFT_18), Err(Error::Unencodable(_))));
    }

    /// Types 0x8 and 0xE are NAMESPACE and NAMESPACE_DONE from draft 16, other messages before.
    #[test]
    fn namespace_messages_take_their_type_by_draft() {
        let version = MOQ_VERSION_DRAFT_18;
        let suffix = NamespaceTuple::new(vec![b"interop".to_vec()]).unwrap();
        let namespace = to_vec(&NamespaceMessage { suffix: suffix.clone() }, version).unwrap();
        assert!(matches!(from_slice(&namespace, version).unwrap(), ControlMessageEnum::Namespace(m) if m.suffix == suffix));
        let done = to_vec(&NamespaceDoneMessage { suffix: suffix.clone() }, version).unwrap();
        assert!(matches!(from_slice(&done, version).unwrap(), ControlMessageEnum::NamespaceDone(m) if m.suffix == suffix));
    }
}
