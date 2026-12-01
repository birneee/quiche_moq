use crate::bytes::{FromBytes, ToBytes};
use crate::control_message::{required, ControlMessage};
use crate::{Frame, NamespaceTuple, Reader, RequestId, Writer};
use crate::{Version, UNSUBSCRIBE_NAMESPACE_MESSAGE_ID};

/// Withdraws a SUBSCRIBE_NAMESPACE of drafts 7 to 15 (draft-ietf-moq-transport-15 §9.24), UNSUBSCRIBE_ANNOUNCES
/// before draft 14: by its prefix until draft 14, by its Request ID in draft 15. Later drafts end the
/// subscription's stream.
#[derive(Debug)]
pub struct UnsubscribeNamespaceMessage {
    /// draft 15
    pub request_id: Option<RequestId>,
    /// until draft 14
    pub prefix: Option<NamespaceTuple>,
}

impl ControlMessage for UnsubscribeNamespaceMessage {
    const MESSAGE_IDS: &'static [u64] = &[UNSUBSCRIBE_NAMESPACE_MESSAGE_ID];

    fn qlog_type_name(&self) -> &'static str { "unsubscribe_namespace" }

    fn accepts(version: Version) -> bool { version.draft() <= 15 }

    fn to_body_bytes(&self, b: &mut Writer, version: Version) -> crate::error::Result<()> {
        match version.draft() {
            ..=14 => required(self.prefix.as_ref(), "the prefix")?.to_bytes(b, version),
            _ => Ok(b.varint(required(self.request_id, "a Request ID")?.0)?),
        }
    }

    fn from_body_bytes(b: &mut Reader<'_, Frame>, version: Version) -> crate::error::Result<Self> {
        Ok(match version.draft() {
            ..=14 => Self { request_id: None, prefix: Some(NamespaceTuple::from_bytes(b, version)?) },
            _ => Self { request_id: Some(RequestId(b.varint()?)), prefix: None },
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bytes::{from_slice, to_vec};

    #[rstest::rstest]
    fn round_trips(#[values(7, 14, 15)] draft: u8) {
        let version = Version::from_draft(draft).unwrap();
        let message = if draft <= 14 {
            UnsubscribeNamespaceMessage { request_id: None, prefix: Some(NamespaceTuple::new(vec![b"a".to_vec()]).unwrap()) }
        } else {
            UnsubscribeNamespaceMessage { request_id: Some(RequestId(2)), prefix: None }
        };
        let decoded: UnsubscribeNamespaceMessage = from_slice(&to_vec(&message, version).unwrap(), version).unwrap();
        assert_eq!((decoded.request_id, decoded.prefix), (message.request_id, message.prefix));
    }
}
