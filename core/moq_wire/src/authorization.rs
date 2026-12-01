//! The AUTHORIZATION TOKEN parameter and Setup Option (draft-ietf-moq-transport-19 §10.2.2, §10.3.1.4): a Token
//! structure from draft 11, before AUTHORIZATION INFO, the value alone.

use crate::prelude::*;
use crate::error::{Error, Result};
use crate::message_parameters::{MessageParams, Param};
use crate::Version;

const DELETE: u64 = 0x0;
const REGISTER: u64 = 0x1;
const USE_ALIAS: u64 = 0x2;
const USE_VALUE: u64 = 0x3;

/// A Token structure, by its Alias Type.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthorizationToken {
    /// retires `alias`
    Delete { alias: u64 },
    /// the token, `alias` names it from now on
    Register { alias: u64, token_type: u64, value: Vec<u8> },
    /// the token `alias` names
    UseAlias { alias: u64 },
    UseValue { token_type: u64, value: Vec<u8> },
}

impl AuthorizationToken {
    /// - `Error::KeyValueFormatting` if the Token structure can't be decoded
    pub(crate) fn decode(bytes: &[u8], version: Version) -> Result<Self> {
        if version.draft() <= 10 {
            return Ok(Self::UseValue { token_type: 0, value: bytes.to_vec() });
        }
        let malformed = |_| Error::KeyValueFormatting("a Token structure".into());
        let mut r = version.frame_reader(bytes);
        let token = match r.varint().map_err(malformed)? {
            DELETE => Self::Delete { alias: r.varint().map_err(malformed)? },
            REGISTER => {
                let (alias, token_type) = (r.varint().map_err(malformed)?, r.varint().map_err(malformed)?);
                Self::Register { alias, token_type, value: r.rest().to_vec() }
            }
            USE_ALIAS => Self::UseAlias { alias: r.varint().map_err(malformed)? },
            USE_VALUE => Self::UseValue { token_type: r.varint().map_err(malformed)?, value: r.rest().to_vec() },
            ty => return Err(Error::KeyValueFormatting(format!("Token Alias Type {ty}"))),
        };
        r.finish().map_err(malformed)?;
        Ok(token)
    }

    pub(crate) fn encode(&self, version: Version) -> Result<Vec<u8>> {
        let mut bytes = Vec::new();
        if version.draft() <= 10 {
            let Self::UseValue { value, .. } = self else { return Err(Error::Unencodable("a token alias before draft 11")) };
            return Ok(value.clone());
        }
        let mut w = version.writer(&mut bytes);
        match self {
            Self::Delete { alias } => {
                w.varint(DELETE)?;
                w.varint(*alias)?;
            }
            Self::Register { alias, token_type, value } => {
                w.varint(REGISTER)?;
                w.varint(*alias)?;
                w.varint(*token_type)?;
                w.bytes(value);
            }
            Self::UseAlias { alias } => {
                w.varint(USE_ALIAS)?;
                w.varint(*alias)?;
            }
            Self::UseValue { token_type, value } => {
                w.varint(USE_VALUE)?;
                w.varint(*token_type)?;
                w.bytes(value);
            }
        }
        Ok(bytes)
    }

    /// Every AUTHORIZATION TOKEN parameter of a message.
    pub(crate) fn take(params: &mut MessageParams, version: Version) -> Result<Vec<Self>> {
        params.take_all_bytes(Param::AuthorizationToken).iter().map(|bytes| Self::decode(bytes, version)).collect()
    }

    pub(crate) fn put(tokens: &[Self], params: &mut MessageParams, version: Version) -> Result<()> {
        for token in tokens {
            params.put_bytes(Param::AuthorizationToken, token.encode(version)?);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{MOQ_VERSION_DRAFT_07, MOQ_VERSION_DRAFT_19};

    #[test]
    fn every_alias_type_round_trips() {
        let version = MOQ_VERSION_DRAFT_19;
        for token in [
            AuthorizationToken::Delete { alias: 3 },
            AuthorizationToken::Register { alias: 3, token_type: 1, value: b"jwt".to_vec() },
            AuthorizationToken::UseAlias { alias: 3 },
            AuthorizationToken::UseValue { token_type: 0, value: b"secret".to_vec() },
        ] {
            assert_eq!(AuthorizationToken::decode(&token.encode(version).unwrap(), version).unwrap(), token);
        }
    }

    /// draft-ietf-moq-transport-19 §10.2.2: Alias Type, Token Alias, Token Type, Token Value.
    #[test]
    fn register_as_its_figure_5() {
        let token = AuthorizationToken::Register { alias: 3, token_type: 1, value: b"ab".to_vec() };
        assert_eq!(token.encode(MOQ_VERSION_DRAFT_19).unwrap(), [1, 3, 1, b'a', b'b']);
    }

    #[test]
    fn an_undecodable_token_is_a_formatting_error() {
        for bytes in [&[][..], &[4, 1][..], &[0, 3, 9][..]] {
            assert!(matches!(AuthorizationToken::decode(bytes, MOQ_VERSION_DRAFT_19), Err(Error::KeyValueFormatting(_))), "{bytes:?}");
        }
    }

    /// AUTHORIZATION INFO before draft 11: the value alone.
    #[test]
    fn draft_7_carries_the_value_alone() {
        let token = AuthorizationToken::decode(b"info", MOQ_VERSION_DRAFT_07).unwrap();
        assert_eq!(token, AuthorizationToken::UseValue { token_type: 0, value: b"info".to_vec() });
        assert_eq!(token.encode(MOQ_VERSION_DRAFT_07).unwrap(), b"info");
    }
}
