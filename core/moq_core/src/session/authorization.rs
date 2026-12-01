//! The AUTHORIZATION TOKENs our requests carry, and the aliases they register with the peer
//! (draft-ietf-moq-transport-19 §10.2.2).

use super::*;

/// What a registered token takes of the peer's MAX_AUTH_TOKEN_CACHE_SIZE: 16 bytes and its value.
fn cache_size(value: &[u8]) -> u64 {
    16 + value.len() as u64
}

#[derive(Default)]
pub(super) struct RequestAuthorization {
    tokens: Vec<AuthorizationToken>,
    /// the peer's MAX_AUTH_TOKEN_CACHE_SIZE
    peer_cache_size: u64,
    /// the aliases the peer registered, with their size in its cache
    registered: HashMap<u64, u64>,
    /// aliases registered by an unanswered request, from draft 17 usable only on its stream
    awaiting: HashMap<RequestId, Vec<(u64, u64)>>,
    /// what the request being sent registers and deletes, until `sent` or `unsent`
    pending: Pending,
}

#[derive(Default)]
struct Pending {
    registers: Vec<(u64, u64)>,
    deletes: Vec<(u64, u64)>,
}

impl RequestAuthorization {
    pub(super) fn set(&mut self, tokens: Vec<AuthorizationToken>) {
        self.tokens = tokens;
    }

    /// The peer's SETUP: its cache size, and which REGISTERs of our SETUP it kept, those that fit (§10.3.1.4).
    pub(super) fn peer_setup(&mut self, peer_cache_size: u64, ours: &[AuthorizationToken]) {
        self.peer_cache_size = peer_cache_size;
        for token in ours {
            if let AuthorizationToken::Register { alias, value, .. } = token
                && self.fits(value)
            {
                self.registered.insert(*alias, cache_size(value));
            }
        }
    }

    fn registrations(&self) -> impl Iterator<Item = &(u64, u64)> {
        self.awaiting.values().flatten().chain(&self.pending.registers)
    }

    fn fits(&self, value: &[u8]) -> bool {
        let used: u64 = self.registered.values().chain(self.registrations().map(|(_, size)| size)).sum();
        used + cache_size(value) <= self.peer_cache_size
    }

    /// The tokens of the request to send: a REGISTER once, then USE_ALIAS; USE_VALUE while its alias can't be used,
    /// for a peer without room or until the registering request is answered, see `sent`. A DELETE is sent for a
    /// registered alias only.
    pub(super) fn for_request(&mut self) -> Vec<AuthorizationToken> {
        let tokens = core::mem::take(&mut self.tokens);
        let carried = tokens.iter().filter_map(|token| Some(match token {
            AuthorizationToken::Register { alias, token_type, value } => {
                let alias = *alias;
                let use_value = || AuthorizationToken::UseValue { token_type: *token_type, value: value.clone() };
                if self.registered.contains_key(&alias) {
                    AuthorizationToken::UseAlias { alias }
                } else if self.registrations().any(|&(a, _)| a == alias) || !self.fits(value) {
                    use_value()
                } else {
                    self.pending.registers.push((alias, cache_size(value)));
                    token.clone()
                }
            }
            AuthorizationToken::Delete { alias } => {
                let size = self.registered.remove(alias)?;
                self.pending.deletes.push((*alias, size));
                token.clone()
            }
            AuthorizationToken::UseAlias { .. } | AuthorizationToken::UseValue { .. } => token.clone(),
        })).collect();
        self.tokens = tokens;
        carried
    }

    /// The tokens of `for_request` went out with `request_id`: its aliases are registered, from draft 17 for other
    /// streams once it is answered (`streams`, §10.2.2).
    pub(super) fn sent(&mut self, request_id: RequestId, streams: bool) {
        let Pending { registers, .. } = core::mem::take(&mut self.pending);
        match streams {
            true => self.awaiting.entry(request_id).or_default().extend(registers),
            false => self.registered.extend(registers),
        }
    }

    /// The tokens of `for_request` were not sent.
    pub(super) fn unsent(&mut self) {
        let Pending { deletes, .. } = core::mem::take(&mut self.pending);
        self.registered.extend(deletes);
    }

    /// The peer answered `request_id`: the aliases it registered are usable on every stream.
    pub(super) fn answered(&mut self, request_id: RequestId) {
        if let Some(aliases) = self.awaiting.remove(&request_id) {
            self.registered.extend(aliases);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `for_request` of a request that was sent.
    fn send(authorization: &mut RequestAuthorization, request_id: u64, streams: bool) -> Vec<AuthorizationToken> {
        let tokens = authorization.for_request();
        authorization.sent(RequestId(request_id), streams);
        tokens
    }

    fn register(alias: u64) -> AuthorizationToken {
        AuthorizationToken::Register { alias, token_type: 1, value: b"token".to_vec() }
    }

    fn use_value() -> AuthorizationToken {
        AuthorizationToken::UseValue { token_type: 1, value: b"token".to_vec() }
    }

    #[test]
    fn an_alias_is_registered_once_then_used() {
        let mut authorization = RequestAuthorization::default();
        authorization.peer_setup(100, &[]);
        authorization.set(vec![register(1)]);
        assert_eq!(send(&mut authorization, 0, false), [register(1)]);
        assert_eq!(send(&mut authorization, 2, false), [AuthorizationToken::UseAlias { alias: 1 }]);
    }

    /// From draft 17 requests go on streams of their own: the alias waits for the registering request's answer.
    #[test]
    fn on_request_streams_the_alias_waits_for_the_answer() {
        let mut authorization = RequestAuthorization::default();
        authorization.peer_setup(100, &[]);
        authorization.set(vec![register(1)]);
        assert_eq!(send(&mut authorization, 0, true), [register(1)]);
        assert_eq!(send(&mut authorization, 2, true), [use_value()]);
        authorization.answered(RequestId(0));
        assert_eq!(send(&mut authorization, 4, true), [AuthorizationToken::UseAlias { alias: 1 }]);
    }

    #[test]
    fn a_token_the_peer_has_no_room_for_goes_by_value() {
        let mut authorization = RequestAuthorization::default();
        authorization.peer_setup(16 + 5, &[]);
        authorization.set(vec![register(1), register(2)]);
        let second = AuthorizationToken::UseValue { token_type: 1, value: b"token".to_vec() };
        assert_eq!(send(&mut authorization, 0, false), [register(1), second]);
    }

    /// REGISTERs of our SETUP the peer had room for are registered (§10.3.1.4).
    #[test]
    fn setup_registrations_that_fit_count() {
        let mut authorization = RequestAuthorization::default();
        authorization.peer_setup(16 + 5, &[register(1), register(2)]);
        authorization.set(vec![register(1), register(2)]);
        assert_eq!(send(&mut authorization, 0, false), [AuthorizationToken::UseAlias { alias: 1 }, use_value()]);
    }

    /// What a request that wasn't sent registered or deleted is not.
    #[test]
    fn an_unsent_request_changes_nothing() {
        let mut authorization = RequestAuthorization::default();
        authorization.peer_setup(100, &[]);
        authorization.set(vec![register(1)]);
        authorization.for_request();
        authorization.unsent();
        assert_eq!(send(&mut authorization, 0, false), [register(1)]);
        authorization.set(vec![AuthorizationToken::Delete { alias: 1 }]);
        authorization.for_request();
        authorization.unsent();
        authorization.set(vec![register(1)]);
        assert_eq!(send(&mut authorization, 2, false), [AuthorizationToken::UseAlias { alias: 1 }]);
    }

    #[test]
    fn a_delete_frees_the_alias_and_only_a_registered_one_is_sent() {
        let mut authorization = RequestAuthorization::default();
        authorization.peer_setup(16 + 5, &[]);
        authorization.set(vec![register(1)]);
        send(&mut authorization, 0, false);
        authorization.set(vec![AuthorizationToken::Delete { alias: 1 }, AuthorizationToken::Delete { alias: 9 }]);
        assert_eq!(send(&mut authorization, 2, false), [AuthorizationToken::Delete { alias: 1 }]);
        authorization.set(vec![register(2)]);
        assert_eq!(send(&mut authorization, 4, false), [register(2)]);
    }
}
