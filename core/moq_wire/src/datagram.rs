//! OBJECT_DATAGRAM (draft-ietf-moq-transport-19 §11.3.1): from draft 14 its Type is a set of flags, before
//! that each form has its own, see `before_draft_14`.

use crate::error::{Error, Result};
use crate::key_value_pairs::KeyValuePairs;
use crate::object::ObjectStatus;
use crate::prelude::*;
use crate::{Location, TrackAlias, Version};

const PROPERTIES: u64 = 0x01;
const END_OF_GROUP: u64 = 0x02;
const ZERO_OBJECT_ID: u64 = 0x04;
/// from draft 15
const DEFAULT_PRIORITY: u64 = 0x08;
const STATUS: u64 = 0x20;

/// One Object in a datagram, its payload the rest of the datagram.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObjectDatagram {
    pub track_alias: TrackAlias,
    pub location: Location,
    /// `None`: the subscription's, from draft 15
    pub publisher_priority: Option<u8>,
    /// No Object after this one in its Group.
    pub end_of_group: bool,
    pub properties: KeyValuePairs,
    /// `Some` for an Object without payload.
    pub status: Option<ObjectStatus>,
}

impl ObjectDatagram {
    /// The datagram and its payload.
    pub fn decode(datagram: &[u8], version: Version) -> Result<(Self, &[u8])> {
        if version.draft() < 14 {
            return before_draft_14::decode(datagram, version);
        }
        let mut b = version.frame_reader(datagram);
        let ty = b.varint()?;
        let defined = if version.draft() == 14 { PROPERTIES | END_OF_GROUP | ZERO_OBJECT_ID | STATUS } else { PROPERTIES | END_OF_GROUP | ZERO_OBJECT_ID | DEFAULT_PRIORITY | STATUS };
        let status_ends_group = ty & STATUS != 0 && ty & END_OF_GROUP != 0;
        let zero_id_status_in_14 = version.draft() == 14 && ty & STATUS != 0 && ty & ZERO_OBJECT_ID != 0;
        if ty & !defined != 0 || status_ends_group || zero_id_status_in_14 {
            return Err(Error::ProtocolViolation(format!("datagram type {ty:#x}")));
        }
        let track_alias = TrackAlias(b.varint()?);
        let group = b.varint()?;
        let object = if ty & ZERO_OBJECT_ID != 0 { 0 } else { b.varint()? };
        let publisher_priority = if ty & DEFAULT_PRIORITY != 0 { None } else { Some(b.u8()?) };
        let properties = if ty & PROPERTIES != 0 {
            let len = b.varint()?;
            if len == 0 {
                return Err(Error::ProtocolViolation("datagram with the PROPERTIES bit and no properties".into()));
            }
            KeyValuePairs::decode_to_end(&mut b.frame(len)?, version)?
        } else {
            KeyValuePairs::new()
        };
        let status = if ty & STATUS != 0 { Some(ObjectStatus::decode(b.varint()?, version)?) } else { None };
        if status.is_some_and(|s| s != ObjectStatus::Normal) && !properties.is_empty() {
            return Err(Error::ProtocolViolation("properties on an Object that isn't Normal".into()));
        }
        let payload = if status.is_some() { b.finish()?; &[][..] } else { b.rest() };
        let datagram = Self { track_alias, location: Location { group, object }, publisher_priority, end_of_group: ty & END_OF_GROUP != 0, properties, status };
        Ok((datagram, payload))
    }

    /// The datagram carrying `payload`, empty with a `status`.
    pub fn encode(&self, payload: &[u8], version: Version) -> Result<Vec<u8>> {
        if self.status.is_some() && !payload.is_empty() {
            return Err(Error::Unencodable("a status datagram with payload"));
        }
        if version.draft() < 14 {
            return before_draft_14::encode(self, payload, version);
        }
        if self.status.is_some() && self.end_of_group {
            return Err(Error::Unencodable("a status datagram ending its Group"));
        }
        let publisher_priority = match (self.publisher_priority, version.draft()) {
            (None, ..=14) => return Err(Error::Unencodable("DEFAULT_PRIORITY before draft 15")),
            (priority, _) => priority,
        };
        let flag = |set: bool, bit: u64| if set { bit } else { 0 };
        let status = self.status;
        let zero_object_id = self.location.object == 0 && !(version.draft() == 14 && status.is_some());
        let ty = flag(!self.properties.is_empty(), PROPERTIES) | flag(self.end_of_group, END_OF_GROUP) | flag(zero_object_id, ZERO_OBJECT_ID)
            | flag(publisher_priority.is_none(), DEFAULT_PRIORITY) | flag(status.is_some(), STATUS);
        let mut buf = Vec::new();
        let mut b = version.writer(&mut buf);
        b.varint(ty)?;
        b.varint(self.track_alias.0)?;
        b.varint(self.location.group)?;
        if !zero_object_id {
            b.varint(self.location.object)?;
        }
        if let Some(priority) = publisher_priority {
            b.u8(priority);
        }
        if !self.properties.is_empty() {
            b.with_varint_length(|b| self.properties.encode_uncounted(b, version))?;
        }
        match status {
            Some(status) => b.varint(status.encode(version)?)?,
            None => b.bytes(payload),
        }
        Ok(buf)
    }
}

/// Drafts 7 to 13: OBJECT_DATAGRAM and OBJECT_DATAGRAM_STATUS.
/// - draft 7 (§7.2), 8 (§8.2): Type 0x1, a payload length, the status follows a length of 0; draft 8 with
///   counted extensions, and a status datagram 0x2 without them
/// - drafts 9, 10 (§9.2): 0x1 with payload, 0x2 with status, both with an Extension Headers Length
/// - draft 11 (§9.2, §9.3): 0x0 with payload, 0x2 with status, bit 0x1 for extensions
/// - drafts 12, 13 (§9.3.1): 0x0 with payload, bit 0x1 for extensions, 0x2 for End of Group. Their status
///   datagram is given the Types 0x2 and 0x3 too (§9.3.2), which can't be told apart: it is not encoded, and
///   read as the object datagram the Type table names
mod before_draft_14 {
    use super::*;

    const OBJECT: u64 = 0x1;
    const STATUS: u64 = 0x2;
    const EXTENSIONS: u64 = 0x1;
    const END_OF_GROUP: u64 = 0x2;

    /// What follows the Publisher Priority.
    struct Form {
        status: bool,
        extensions: Extensions,
        end_of_group: bool,
    }

    enum Extensions {
        Absent,
        /// draft 8: Extension Count
        Counted,
        /// may be empty
        Length,
        /// not empty
        Announced,
    }

    impl Form {
        fn decode(ty: u64, draft: u8) -> Option<Self> {
            let announced = |ty: u64| if ty & EXTENSIONS != 0 { Extensions::Announced } else { Extensions::Absent };
            Some(match (draft, ty) {
                (7, OBJECT) => Self { status: false, extensions: Extensions::Absent, end_of_group: false },
                (8, OBJECT) => Self { status: false, extensions: Extensions::Counted, end_of_group: false },
                (8, STATUS) => Self { status: true, extensions: Extensions::Absent, end_of_group: false },
                (9..=10, OBJECT | STATUS) => Self { status: ty == STATUS, extensions: Extensions::Length, end_of_group: false },
                (11, 0x0..=0x3) => Self { status: ty & 0x2 != 0, extensions: announced(ty), end_of_group: false },
                (12..=13, 0x0..=0x3) => Self { status: false, extensions: announced(ty), end_of_group: ty & END_OF_GROUP != 0 },
                _ => return None,
            })
        }
    }

    pub(super) fn decode(datagram: &[u8], version: Version) -> Result<(ObjectDatagram, &[u8])> {
        let draft = version.draft();
        let mut b = version.frame_reader(datagram);
        let ty = b.varint()?;
        let form = Form::decode(ty, draft).ok_or_else(|| Error::ProtocolViolation(format!("datagram type {ty:#x}")))?;
        let track_alias = TrackAlias(b.varint()?);
        let location = Location { group: b.varint()?, object: b.varint()? };
        let publisher_priority = Some(b.u8()?);
        let properties = match form.extensions {
            Extensions::Absent => KeyValuePairs::new(),
            Extensions::Counted => KeyValuePairs::decode_counted(&mut b, version)?,
            Extensions::Length | Extensions::Announced => {
                let len = b.varint()?;
                if len == 0 && matches!(form.extensions, Extensions::Announced) {
                    return Err(Error::ProtocolViolation("datagram announcing extensions it lacks".into()));
                }
                KeyValuePairs::decode_to_end(&mut b.frame(len)?, version)?
            }
        };
        // drafts 7 and 8 name the payload's length, an Object without payload its status
        let payload_len = if draft <= 8 && !form.status { Some(b.varint()?) } else { None };
        let status = if form.status || payload_len == Some(0) { Some(ObjectStatus::decode(b.varint()?, version)?) } else { None };
        let payload = if status.is_some() { b.finish()?; &[][..] } else { b.rest() };
        if payload_len.is_some_and(|len| len != payload.len() as u64) {
            return Err(Error::ProtocolViolation("datagram whose payload is not of the length it names".into()));
        }
        // without payload and Normal: an empty Object
        let status = status.filter(|&status| form.status || status != ObjectStatus::Normal);
        Ok((ObjectDatagram { track_alias, location, publisher_priority, end_of_group: form.end_of_group, properties, status }, payload))
    }

    pub(super) fn encode(datagram: &ObjectDatagram, payload: &[u8], version: Version) -> Result<Vec<u8>> {
        let draft = version.draft();
        let ObjectDatagram { track_alias, location, publisher_priority, end_of_group, properties, status } = datagram;
        let publisher_priority = publisher_priority.ok_or(Error::Unencodable("DEFAULT_PRIORITY before draft 15"))?;
        // an Object without payload is one of status Normal
        let status = status.filter(|&status| status != ObjectStatus::Normal);
        let flag = |set: bool, bit: u64| if set { bit } else { 0 };
        // draft 8's status datagram has no extensions
        let status_datagram_of_8 = draft == 8 && status.is_some() && properties.is_empty();
        let ty = match (draft, status) {
            (8, _) if status_datagram_of_8 => STATUS,
            (..=8, _) => OBJECT,
            (9..=10, None) => OBJECT,
            (9..=10, Some(_)) => STATUS,
            (11, _) => flag(status.is_some(), 0x2) | flag(!properties.is_empty(), EXTENSIONS),
            (_, Some(_)) => return Err(Error::Unencodable("an Object Status in a datagram of drafts 12 and 13, whose Types are those of End of Group")),
            (_, None) => flag(*end_of_group, END_OF_GROUP) | flag(!properties.is_empty(), EXTENSIONS),
        };
        let mut buf = Vec::new();
        let mut b = version.writer(&mut buf);
        b.varint(ty)?;
        b.varint(track_alias.0)?;
        b.varint(location.group)?;
        b.varint(location.object)?;
        b.u8(publisher_priority);
        match draft {
            7 if !properties.is_empty() => return Err(Error::Unsupported("object properties before draft 8".into())),
            7 => {}
            8 if status_datagram_of_8 => {}
            8 => properties.encode_counted(&mut b, version)?,
            9..=10 => b.with_varint_length(|b| properties.encode_uncounted(b, version))?,
            _ if properties.is_empty() => {}
            _ => b.with_varint_length(|b| properties.encode_uncounted(b, version))?,
        }
        if draft <= 8 && !status_datagram_of_8 {
            b.varint(payload.len() as u64)?;
        }
        match status {
            Some(status) => b.varint(status.encode(version)?)?,
            None if draft <= 8 && payload.is_empty() => b.varint(ObjectStatus::Normal.encode(version)?)?,
            None => b.bytes(payload),
        }
        Ok(buf)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{KeyValuePair, MOQ_VERSION_DRAFT_14, MOQ_VERSION_DRAFT_16, MOQ_VERSION_DRAFT_18, VarintKey};

    fn datagram(object: u64) -> ObjectDatagram {
        ObjectDatagram {
            track_alias: TrackAlias(3),
            location: Location { group: 5, object },
            publisher_priority: Some(128),
            end_of_group: false,
            properties: KeyValuePairs::new(),
            status: None,
        }
    }

    #[rstest::rstest]
    fn round_trips(
        #[values(MOQ_VERSION_DRAFT_14, MOQ_VERSION_DRAFT_16, MOQ_VERSION_DRAFT_18)] version: Version,
        #[values(0, 7)] object: u64,
        #[values(false, true)] end_of_group: bool,
        #[values(false, true)] with_properties: bool,
    ) {
        let mut properties = KeyValuePairs::new();
        if with_properties {
            properties.insert(KeyValuePair::Varint(VarintKey::new(2), 9));
        }
        let sent = ObjectDatagram { end_of_group, properties, ..datagram(object) };
        let bytes = sent.encode(b"payload", version).unwrap();
        let (received, payload) = ObjectDatagram::decode(&bytes, version).unwrap();
        assert_eq!(received, sent);
        assert_eq!(payload, b"payload");
    }

    #[rstest::rstest]
    fn round_trips_before_draft_14(#[values(7, 8, 9, 10, 11, 12, 13)] draft: u8, #[values(b"payload", b"")] payload: &[u8], #[values(false, true)] with_properties: bool) {
        let version = Version::from_draft(draft).unwrap();
        let mut properties = KeyValuePairs::new();
        if with_properties && draft >= 8 {
            properties.insert(KeyValuePair::Varint(VarintKey::new(2), 9));
        }
        let sent = ObjectDatagram { end_of_group: draft >= 12, properties, ..datagram(7) };
        let bytes = sent.encode(payload, version).unwrap();
        assert_eq!(ObjectDatagram::decode(&bytes, version).unwrap(), (sent, payload));
    }

    /// Drafts 12 and 13 give the status datagram the Types of End of Group (§9.3.1, §9.3.2).
    #[rstest::rstest]
    fn status_round_trips_before_draft_14(#[values(7, 8, 9, 10, 11, 12, 13)] draft: u8) {
        let version = Version::from_draft(draft).unwrap();
        let sent = ObjectDatagram { status: Some(ObjectStatus::EndOfGroup), ..datagram(7) };
        match (draft, sent.encode(&[], version)) {
            (12..=13, encoded) => assert!(matches!(encoded, Err(Error::Unencodable(_))), "{encoded:?}"),
            (_, encoded) => assert_eq!(ObjectDatagram::decode(&encoded.unwrap(), version).unwrap(), (sent, &[][..])),
        }
    }

    #[rstest::rstest]
    #[case::draft_7_as_its_figure_27(7, &[0x1, 3, 5, 7, 128, 2, b'h', b'i'])]
    #[case::draft_8_status_datagram(8, &[0x2, 3, 5, 7, 128, 3])]
    #[case::draft_10_with_empty_extensions(10, &[0x1, 3, 5, 7, 128, 0, b'h', b'i'])]
    #[case::draft_11_without_extensions(11, &[0x0, 3, 5, 7, 128, b'h', b'i'])]
    #[case::draft_13_end_of_group(13, &[0x2, 3, 5, 7, 128, b'h', b'i'])]
    fn datagrams_before_draft_14_as_specified(#[case] draft: u8, #[case] bytes: &[u8]) {
        let version = Version::from_draft(draft).unwrap();
        let (received, payload) = ObjectDatagram::decode(bytes, version).unwrap();
        assert_eq!(received.location, Location { group: 5, object: 7 });
        assert_eq!(received.end_of_group, draft == 13);
        assert_eq!(received.encode(payload, version).unwrap(), bytes);
    }

    #[rstest::rstest]
    #[case::draft_7_has_no_status_datagram(7, &[0x2, 3, 5, 7, 128, 3])]
    #[case::payload_shorter_than_named(8, &[0x1, 3, 5, 7, 128, 0, 4, b'h'])]
    #[case::announced_extensions_missing(11, &[0x1, 3, 5, 7, 128, 0])]
    #[case::undefined_type(13, &[0x4, 3, 5, 7, 128])]
    fn invalid_datagrams_before_draft_14_are_protocol_violations(#[case] draft: u8, #[case] bytes: &[u8]) {
        let decoded = ObjectDatagram::decode(bytes, Version::from_draft(draft).unwrap());
        assert!(matches!(decoded, Err(Error::ProtocolViolation(_))), "{decoded:?}");
    }

    #[rstest::rstest]
    fn status_round_trips(#[values(MOQ_VERSION_DRAFT_14, MOQ_VERSION_DRAFT_18)] version: Version, #[values(0, 7)] object: u64) {
        let sent = ObjectDatagram { status: Some(ObjectStatus::EndOfGroup), ..datagram(object) };
        let bytes = sent.encode(&[], version).unwrap();
        assert_eq!(ObjectDatagram::decode(&bytes, version).unwrap(), (sent, &[][..]));
    }

    #[test]
    fn default_priority_from_draft_15() {
        let sent = ObjectDatagram { publisher_priority: None, ..datagram(1) };
        assert!(sent.encode(b"x", MOQ_VERSION_DRAFT_14).is_err());
        let bytes = sent.encode(b"x", MOQ_VERSION_DRAFT_16).unwrap();
        assert_eq!(bytes[0], 0x08);
        assert_eq!(ObjectDatagram::decode(&bytes, MOQ_VERSION_DRAFT_16).unwrap().0, sent);
    }

    /// draft-ietf-moq-transport-18 §11.3.1
    #[rstest::rstest]
    #[case::status_and_end_of_group(&[0x22, 3, 5, 7, 128, 3])]
    #[case::undefined_bit(&[0x10, 3, 5, 7, 128])]
    #[case::empty_properties(&[0x01, 3, 5, 7, 128, 0])]
    #[case::properties_on_status_other_than_normal(&[0x21, 3, 5, 7, 128, 2, 2, 9, 3])]
    #[case::undefined_status(&[0x20, 3, 5, 7, 128, 2])]
    fn invalid_datagrams_are_protocol_violations(#[case] bytes: &[u8]) {
        assert!(matches!(ObjectDatagram::decode(bytes, MOQ_VERSION_DRAFT_16), Err(Error::ProtocolViolation(_))));
    }
}
