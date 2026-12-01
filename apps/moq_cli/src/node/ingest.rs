//! Upstream subscriptions to the cache.

use super::*;

/// Drives every MoQ subscription feeding `track`'s cache forward one tick.
/// - Sends SUBSCRIBE for active subscriptions (passive ones wait for an
///   incoming PUBLISH — see `answer_publish`).
/// - Polls for the alias, reads available objects into the cache by its `moq_session::Intake`, which merges
///   what several subscriptions fill (multi-source/multipath).
/// - Drops a subscription that ends (rejected, `PUBLISH_DONE`, malformed
///   track); if that empties `track.subscriptions`, marks every
///   `LocalAliasState` `gone` for the finalize pass to `PUBLISH_DONE`.
pub(super) fn drive_track_subscriptions(nt: &NamespaceTrackname, track: &mut LocalTrack, conns: &mut ConnMap<ConnAppData>) -> (bool, Option<ClientId>) {
    if track.subscriptions.is_empty() { return (false, None); }
    let mut progress = false;
    // Set the moment any subscription racing for `nt` (the incumbent leader
    // or a `trigger_race` participant) is the first to land a real Object
    // at or after the race's target Location. Resolved by the caller (`resolve_race` needs the
    // whole `&mut LocalTrack` back, which this function's own destructured
    // borrow below can't give up mid-call).
    let mut race_winner: Option<ClientId> = None;
    let LocalTrack { cache, subscriptions, aliases, track_properties, upstream_largest, race, stats, .. } = track;
    let mut ended: Vec<usize> = Vec::new();
    // PUBLISH_DONE status for the subscribers if the last subscription ends
    let mut end_status = PublishDoneStatus::TrackEnded;
    // objects a subscription stopped filling mid-payload
    let mut abandoned: Vec<Location> = Vec::new();
    for (i, sub) in subscriptions.iter_mut().enumerate() {
        if sub.request_id.is_none() {
            if sub.passive { continue; } // wait for incoming PUBLISH to set track_alias
            let Some((mut moq, handles)) = conn_for(conns, sub.client_id) else { continue };
            // the relay's own configured timeout, not its subscribers' (draft-16 §9.2.2.2)
            match moq.session.subscribe(nt, sub.options, &mut moq.t) {
                Ok(subscription) => {
                    sub.request_id = Some(subscription.request_id());
                    handles.subscriptions.insert(subscription.request_id(), subscription);
                    info!("conn {} subscribe {nt}", sub.client_id);
                }
                Err(quiche_moq::Error::SessionClosed) => {
                    info!("conn {} subscribe {nt}: session closed", sub.client_id);
                    ended.push(i);
                    continue;
                }
                Err(e) => { error!("subscribe {nt}: {e:?}"); continue; }
            }
        }
        if sub.track_alias.is_none()
            && let Some(rid) = sub.request_id {
                let Some(responses) = responses_for(conns, sub.client_id) else { continue };
                match responses.take_subscribe(rid) {
                    Some(Ok((alias, ok_msg))) => {
                        sub.track_alias = Some(alias);
                        sub.start = Some(FilterRange::resolve(sub.options.filter, ok_msg.largest_location()).start.unwrap_or(Location { group: 0, object: 0 }));
                        *track_properties = ok_msg.track_properties().clone();
                        *upstream_largest = (*upstream_largest).max(ok_msg.largest_location());
                        info!("conn {} accepted subscribe {nt}", sub.client_id);
                    }
                    Some(Err(e)) => {
                        // Upstream (or #upstream fallback) doesn't have this
                        // namespace after all — this subscription is done for.
                        error!("subscribe rejected {nt}: {e}");
                        ended.push(i);
                        continue;
                    }
                    None => {}
                }
            }
        let Some(alias) = sub.track_alias else { continue };
        let Some(mut moq) = moq_handle_for(conns, sub.client_id) else { continue };
        // The first real Object at or after an in-flight race's target, from the incumbent leader (`sub.race`) or
        // a raced participant, wins, unless `poll_active_race` already decided by response. `Data` only:
        // `Keep`/`Switch` decide by REQUEST_UPDATE_OK.
        let racing_from = race.as_ref()
            .filter(|r| r.mode == crate::args::RaceMode::Data)
            .and_then(|r| r.active.as_ref())
            .filter(|active| sub.race || active.participants.contains_key(&sub.client_id))
            .map(|active| active.target);
        let client_id = sub.client_id;
        let read = sub.intake.read(moq.session, &mut moq.t, alias, cache, moq_core::Timestamp::now(), &mut |received| match received {
            Received::Object { location, payload_len } => {
                stats.record(payload_len);
                if race_winner.is_none() && racing_from.is_some_and(|target| location >= target) {
                    race_winner = Some(client_id);
                }
            }
            Received::Refused(_) => stats.canceled += 1,
        });
        // a `#race` standby resumes at the leader's partial objects (`replace_lost_leader`)
        let resumed = read.ended.is_some() && sub.race && race.as_ref().is_some_and(RaceState::has_standby);
        let left = sub.intake.take_abandoned();
        if !resumed {
            abandoned.extend(left);
        }
        progress |= read.progress;
        if let Some(status) = read.ended {
            end_status = status;
            ended.push(i);
        }
    }
    for &i in ended.iter().rev() {
        let sub = subscriptions.remove(i);
        unsubscribe_upstream(conns, sub.client_id, sub.request_id);
    }
    for loc in abandoned {
        cancel_abandoned(cache, subscriptions, stats, loc);
    }
    // a `#race` standby takes over (`replace_lost_leader`)
    if !ended.is_empty() && subscriptions.is_empty() && !race.as_ref().is_some_and(RaceState::has_standby) {
        for a in aliases.iter_mut() { a.publish_done = Some(end_status); }
    }
    (progress, race_winner)
}

/// Largest payload read per call from a fetch stream.
pub(super) const RECV_CHUNK: usize = 16 * 1024;
