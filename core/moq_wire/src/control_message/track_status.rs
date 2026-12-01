use crate::prelude::*;
use crate::AuthorizationToken;
use crate::bytes::{FromBytes, ToBytes};
use crate::control_message::subscribe::SubscribeMessage;
use crate::control_message::{required, ControlMessage, RequestErrorMessage, SubscribeOkMessage};
use crate::error::{Error, Result};
use crate::message_parameters::MessageParams;
use crate::{Frame, KeyValuePairs, Location, NamespaceTrackname, ReasonPhrase, Reader, RequestErrorCode, RequestId, TrackAlias, Version, Writer};
use crate::{TRACK_STATUS_ERROR_MESSAGE_ID, TRACK_STATUS_MESSAGE_ID, TRACK_STATUS_OK_MESSAGE_ID};

/// TRACK_STATUS (draft-ietf-moq-transport-19 §10.14), TRACK_STATUS_REQUEST before draft 13.
/// SUBSCRIBE's layout from draft 13, the subscription hints left at their defaults.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrackStatusMessage {
    /// From draft 11
    pub request_id: Option<RequestId>,
    pub namespace_trackname: NamespaceTrackname,
    /// AUTHORIZATION TOKEN parameters, for the application to authorize the request
    pub authorization_tokens: Vec<AuthorizationToken>,
}

impl ControlMessage for TrackStatusMessage {
    const MESSAGE_IDS: &'static [u64] = &[TRACK_STATUS_MESSAGE_ID];

    fn qlog_type_name(&self) -> &'static str { "track_status" }

    fn to_body_bytes(&self, b: &mut Writer, version: Version) -> Result<()> {
        if version.draft() >= 13 {
            let request_id = required(self.request_id, "the Request ID of TRACK_STATUS")?;
            let subscribe = SubscribeMessage { authorization_tokens: self.authorization_tokens.clone(), ..SubscribeMessage::new(request_id, self.namespace_trackname.clone()) };
            return subscribe.to_body_bytes(b, version);
        }
        if version.draft() >= 11 {
            b.varint(required(self.request_id, "the Request ID of TRACK_STATUS_REQUEST")?.0)?;
        }
        self.namespace_trackname.to_bytes(b, version)?;
        if version.draft() >= 11 {
            let mut params = MessageParams::new();
            AuthorizationToken::put(&self.authorization_tokens, &mut params, version)?;
            params.to_bytes(b, version)?;
        }
        Ok(())
    }

    fn from_body_bytes(b: &mut Reader<'_, Frame>, version: Version) -> Result<Self> {
        if version.draft() >= 13 {
            let subscribe = SubscribeMessage::from_body_bytes(b, version)?;
            return Ok(Self { request_id: Some(subscribe.request_id), namespace_trackname: subscribe.namespace_trackname, authorization_tokens: subscribe.authorization_tokens });
        }
        let request_id = (version.draft() >= 11).then(|| b.varint().map(RequestId)).transpose()?;
        let namespace_trackname = NamespaceTrackname::from_bytes(b, version)?;
        let mut authorization_tokens = Vec::new();
        if version.draft() >= 11 {
            let mut params = MessageParams::from_bytes(b, version)?;
            authorization_tokens = AuthorizationToken::take(&mut params, version)?;
            params.finish(version)?;
        }
        Ok(Self { request_id, namespace_trackname, authorization_tokens })
    }
}

/// The Status Code of TRACK_STATUS before draft 13, both its success and its failure.
mod status_code {
    pub(super) const IN_PROGRESS: u64 = 0x00;
    pub(super) const DOES_NOT_EXIST: u64 = 0x01;
    pub(super) const NOT_BEGUN: u64 = 0x02;
    pub(super) const FINISHED: u64 = 0x03;
    /// a relay that can't obtain the status
    pub(super) const UNKNOWN: u64 = 0x04;
}

const NO_LOCATION: Location = Location { group: 0, object: 0 };

/// The TRACK_STATUS reply before draft 13 (draft-ietf-moq-transport-12 §8.21), whose Status Code tells success
/// from failure. Drafts 7 to 10 name the track instead of the request.
#[derive(Debug)]
pub struct TrackStatusReplyMessage {
    /// drafts 7 to 10 resolve it by `namespace_trackname`
    pub(crate) request_id: RequestId,
    /// drafts 7 to 10
    pub namespace_trackname: Option<NamespaceTrackname>,
    /// the Largest Location, `None` for a track not yet begun
    pub status: core::result::Result<Option<Location>, RequestErrorCode>,
}

impl TrackStatusReplyMessage {
    pub fn request_id(&self) -> RequestId {
        self.request_id
    }
}

impl ControlMessage for TrackStatusReplyMessage {
    const MESSAGE_IDS: &'static [u64] = &[TRACK_STATUS_OK_MESSAGE_ID];

    fn qlog_type_name(&self) -> &'static str { "track_status" }

    fn accepts(version: Version) -> bool { version.draft() <= 12 }

    fn to_body_bytes(&self, b: &mut Writer, version: Version) -> Result<()> {
        let (status, largest) = match self.status {
            Ok(Some(largest)) => (status_code::IN_PROGRESS, largest),
            Ok(None) => (status_code::NOT_BEGUN, NO_LOCATION),
            Err(RequestErrorCode::DoesNotExist) => (status_code::DOES_NOT_EXIST, NO_LOCATION),
            Err(_) => (status_code::UNKNOWN, NO_LOCATION),
        };
        match version.draft() {
            ..=10 => required(self.namespace_trackname.as_ref(), "the track TRACK_STATUS names before draft 11")?.to_bytes(b, version)?,
            11..=12 => b.varint(self.request_id.0)?,
            draft => return Err(Error::Unsupported(format!("TRACK_STATUS reply in draft {draft}"))),
        }
        b.varint(status)?;
        largest.to_bytes(b, version)?;
        if version.draft() >= 11 {
            MessageParams::new().to_bytes(b, version)?;
        }
        Ok(())
    }

    fn from_body_bytes(b: &mut Reader<'_, Frame>, version: Version) -> Result<Self> {
        let (request_id, namespace_trackname) = match version.draft() {
            ..=10 => (RequestId(0), Some(NamespaceTrackname::from_bytes(b, version)?)),
            11..=12 => (RequestId(b.varint()?), None),
            draft => return Err(Error::ProtocolViolation(format!("TRACK_STATUS reply in draft {draft}"))),
        };
        let code = b.varint()?;
        let largest = Location::from_bytes(b, version)?;
        if version.draft() >= 11 {
            MessageParams::from_bytes(b, version)?.finish(version)?;
        }
        let status = match code {
            status_code::IN_PROGRESS | status_code::FINISHED | status_code::UNKNOWN => Ok(Some(largest)),
            status_code::NOT_BEGUN if largest == NO_LOCATION => Ok(None),
            status_code::DOES_NOT_EXIST if largest == NO_LOCATION => Err(RequestErrorCode::DoesNotExist),
            _ => return Err(Error::ProtocolViolation(format!("TRACK_STATUS with Status Code {code} and Largest Location {largest:?}"))),
        };
        Ok(Self { request_id, namespace_trackname, status })
    }
}

/// TRACK_STATUS_OK (draft-ietf-moq-transport-19 §10.14): a REQUEST_OK from draft 15, SUBSCRIBE_OK's layout in
/// drafts 13 and 14, a TRACK_STATUS with a success Status Code before.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrackStatusOkMessage {
    pub(crate) request_id: RequestId,
    /// drafts 7 to 10 name the track
    pub namespace_trackname: Option<NamespaceTrackname>,
    pub largest_location: Option<Location>,
    /// drafts 13 and 14
    pub track_properties: KeyValuePairs,
}

impl TrackStatusOkMessage {
    pub fn new(request_id: RequestId, namespace_trackname: NamespaceTrackname, largest_location: Option<Location>, track_properties: KeyValuePairs) -> Self {
        Self { request_id, namespace_trackname: Some(namespace_trackname), largest_location, track_properties }
    }

    pub fn request_id(&self) -> RequestId {
        self.request_id
    }
}

impl ControlMessage for TrackStatusOkMessage {
    const MESSAGE_IDS: &'static [u64] = &[TRACK_STATUS_OK_MESSAGE_ID];

    fn qlog_type_name(&self) -> &'static str { "track_status_ok" }

    fn to_body_bytes(&self, b: &mut Writer, version: Version) -> Result<()> {
        match version.draft() {
            ..=12 => TrackStatusReplyMessage { request_id: self.request_id, namespace_trackname: self.namespace_trackname.clone(), status: Ok(self.largest_location) }
                .to_body_bytes(b, version),
            13..=14 => SubscribeOkMessage::new(self.request_id, TrackAlias(0), self.largest_location, KeyValuePairs::new())
                .with_track_properties(self.track_properties.clone())
                .to_body_bytes(b, version),
            _ => Err(Error::Unsupported(format!("TRACK_STATUS_OK in draft {}, a REQUEST_OK there", version.draft()))),
        }
    }

    fn accepts(version: Version) -> bool { (13..=14).contains(&version.draft()) }

    fn from_body_bytes(b: &mut Reader<'_, Frame>, version: Version) -> Result<Self> {
        match version.draft() {
            13..=14 => {
                let ok = SubscribeOkMessage::from_body_bytes(b, version)?;
                Ok(Self { request_id: ok.request_id(), namespace_trackname: None, largest_location: ok.largest_location(), track_properties: ok.track_properties().clone() })
            }
            _ => Err(Error::ProtocolViolation(format!("TRACK_STATUS_OK type in draft {}", version.draft()))),
        }
    }
}

/// TRACK_STATUS_ERROR of drafts 13 and 14, SUBSCRIBE_ERROR's layout. A TRACK_STATUS with a failure Status Code
/// before, REQUEST_ERROR from draft 15.
#[derive(Debug)]
pub struct TrackStatusErrorMessage {
    pub(crate) request_id: RequestId,
    /// drafts 7 to 10 name the track
    pub namespace_trackname: Option<NamespaceTrackname>,
    error_code: RequestErrorCode,
    error_reason: ReasonPhrase,
}

impl TrackStatusErrorMessage {
    pub fn new(request_id: RequestId, namespace_trackname: NamespaceTrackname, error_code: RequestErrorCode) -> Self {
        Self { request_id, namespace_trackname: Some(namespace_trackname), error_code, error_reason: ReasonPhrase::default() }
    }

    pub fn request_id(&self) -> RequestId {
        self.request_id
    }

    pub fn into_request_error(self) -> RequestErrorMessage {
        RequestErrorMessage::new(self.request_id, self.error_code).with_reason(self.error_reason)
    }
}

impl ControlMessage for TrackStatusErrorMessage {
    const MESSAGE_IDS: &'static [u64] = &[TRACK_STATUS_ERROR_MESSAGE_ID];

    fn qlog_type_name(&self) -> &'static str { "track_status_error" }

    fn accepts(version: Version) -> bool { (13..=14).contains(&version.draft()) }

    fn message_id_for_version(version: Version) -> u64 {
        if version.draft() <= 12 { TRACK_STATUS_OK_MESSAGE_ID } else { TRACK_STATUS_ERROR_MESSAGE_ID }
    }

    fn to_body_bytes(&self, b: &mut Writer, version: Version) -> Result<()> {
        match version.draft() {
            ..=12 => TrackStatusReplyMessage { request_id: self.request_id, namespace_trackname: self.namespace_trackname.clone(), status: Err(self.error_code) }
                .to_body_bytes(b, version),
            13..=14 => RequestErrorMessage::new(self.request_id, self.error_code).with_reason(self.error_reason.clone()).to_body_bytes(b, version),
            _ => Err(Error::Unsupported(format!("TRACK_STATUS_ERROR in draft {}, a REQUEST_ERROR there", version.draft()))),
        }
    }

    fn from_body_bytes(b: &mut Reader<'_, Frame>, version: Version) -> Result<Self> {
        if !(13..=14).contains(&version.draft()) {
            return Err(Error::ProtocolViolation(format!("TRACK_STATUS_ERROR in draft {}", version.draft())));
        }
        let error = RequestErrorMessage::from_body_bytes(b, version)?;
        Ok(Self { request_id: error.request_id(), namespace_trackname: None, error_code: error.error_code(), error_reason: error.error_reason().clone() })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bytes::{from_slice, to_vec};
    use crate::{MOQ_VERSION_DRAFT_07, MOQ_VERSION_DRAFT_11, MOQ_VERSION_DRAFT_12, MOQ_VERSION_DRAFT_14, MOQ_VERSION_DRAFT_16, MOQ_VERSION_DRAFT_19};
    use rstest::rstest;

    fn track() -> NamespaceTrackname {
        "n--t".parse().unwrap()
    }

    #[rstest]
    #[case(MOQ_VERSION_DRAFT_07, None)]
    #[case(MOQ_VERSION_DRAFT_11, Some(RequestId(2)))]
    #[case(MOQ_VERSION_DRAFT_14, Some(RequestId(2)))]
    #[case(MOQ_VERSION_DRAFT_16, Some(RequestId(2)))]
    #[case(MOQ_VERSION_DRAFT_19, Some(RequestId(2)))]
    fn request_round_trips(#[case] version: Version, #[case] request_id: Option<RequestId>) {
        let request = TrackStatusMessage { request_id, namespace_trackname: track(), authorization_tokens: Vec::new() };
        assert_eq!(from_slice::<TrackStatusMessage>(&to_vec(&request, version).unwrap(), version).unwrap(), request);
    }

    /// draft-ietf-moq-transport-07 §6.21: the track, Status Code, Last Group and Last Object.
    #[test]
    fn draft_7_reply_names_the_track() {
        let ok = TrackStatusOkMessage::new(RequestId(0), track(), Some(Location { group: 3, object: 4 }), KeyValuePairs::new());
        // type, length, namespace (1 field "n"), track "t", in progress, group, object
        assert_eq!(to_vec(&ok, MOQ_VERSION_DRAFT_07).unwrap(), [0x0E, 8, 1, 1, b'n', 1, b't', 0, 3, 4]);
        let error = TrackStatusErrorMessage::new(RequestId(0), track(), RequestErrorCode::DoesNotExist);
        assert_eq!(to_vec(&error, MOQ_VERSION_DRAFT_07).unwrap(), [0x0E, 8, 1, 1, b'n', 1, b't', 1, 0, 0]);
    }

    #[rstest]
    #[case(MOQ_VERSION_DRAFT_07, Ok(Some(Location { group: 3, object: 4 })))]
    #[case(MOQ_VERSION_DRAFT_07, Err(RequestErrorCode::DoesNotExist))]
    #[case(MOQ_VERSION_DRAFT_11, Ok(None))]
    #[case(MOQ_VERSION_DRAFT_12, Err(RequestErrorCode::DoesNotExist))]
    fn reply_before_draft_13_round_trips(#[case] version: Version, #[case] status: core::result::Result<Option<Location>, RequestErrorCode>) {
        let named = version.draft() <= 10;
        let reply = TrackStatusReplyMessage { request_id: RequestId(if named { 0 } else { 2 }), namespace_trackname: named.then(track), status };
        let decoded = from_slice::<TrackStatusReplyMessage>(&to_vec(&reply, version).unwrap(), version).unwrap();
        assert_eq!((decoded.request_id, decoded.namespace_trackname, decoded.status), (reply.request_id, reply.namespace_trackname, reply.status));
    }

    /// draft-ietf-moq-transport-12 §8.21: a finished track and a relay's best guess carry the Largest Location,
    /// other values are malformed.
    #[rstest]
    #[case(status_code::FINISHED, 3, Some(Ok(Some(Location { group: 3, object: 3 }))))]
    #[case(status_code::UNKNOWN, 3, Some(Ok(Some(Location { group: 3, object: 3 }))))]
    #[case(status_code::NOT_BEGUN, 3, None)]
    #[case(status_code::DOES_NOT_EXIST, 3, None)]
    #[case(5, 0, None)]
    fn reply_status_codes(#[case] code: u64, #[case] at: u8, #[case] status: Option<core::result::Result<Option<Location>, RequestErrorCode>>) {
        let version = MOQ_VERSION_DRAFT_12;
        // type, length, Request ID, Status Code, Largest Location, no parameters
        let bytes = [0x0E, 0, 5, 2, code as u8, at, at, 0];
        let decoded = from_slice::<TrackStatusReplyMessage>(&bytes, version);
        assert_eq!(decoded.ok().map(|reply| reply.status), status);
    }

    #[test]
    fn draft_14_reply_round_trips() {
        let version = MOQ_VERSION_DRAFT_14;
        let ok = TrackStatusOkMessage { namespace_trackname: None, ..TrackStatusOkMessage::new(RequestId(2), track(), Some(Location { group: 3, object: 4 }), KeyValuePairs::new()) };
        let decoded = from_slice::<TrackStatusOkMessage>(&to_vec(&ok, version).unwrap(), version).unwrap();
        assert_eq!((decoded.request_id, decoded.largest_location), (RequestId(2), ok.largest_location));
        let error = TrackStatusErrorMessage::new(RequestId(2), track(), RequestErrorCode::DoesNotExist);
        let decoded = from_slice::<TrackStatusErrorMessage>(&to_vec(&error, version).unwrap(), version).unwrap();
        assert_eq!((decoded.request_id, decoded.error_code), (RequestId(2), RequestErrorCode::DoesNotExist));
    }
}
