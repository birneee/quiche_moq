//! A clock track, the same app on every transport: the server publishes the time once per tick, each in its
//! own group, the client prints it.

#[cfg(not(target_family = "wasm"))]
pub mod tls;

use std::future::Future;

use futures::future::{select, Either};
use moq_core::DropQueue;
use moq_core_async::{MoqSession, Requests, Track};

pub const TRACK: &str = "clock--second";

/// Publishes the time to every subscriber of [`TRACK`] after each `tick`, until the session ends: one track,
/// each time stored once and served to all of them.
pub async fn serve<Q: DropQueue, F: Future>(mut requests: Requests<Q>, mut tick: impl FnMut() -> F) {
    let track = Track::new();
    let mut publication = track.publish();
    let mut next_tick = Box::pin(tick());
    loop {
        match select(Box::pin(requests.next()), &mut next_tick).await {
            Either::Left((None, _)) => return,
            // another track is dropped, which rejects it
            Either::Left((Some(request), _)) if request.track() == TRACK => drop(request.accept_track(&track).await),
            Either::Left(_) => {}
            Either::Right(_) => {
                next_tick = Box::pin(tick());
                let sent = publication.send_object(chrono::Local::now().to_rfc3339().as_bytes());
                if let Err(e) = sent {
                    log::warn!("time not published: {e}");
                }
                publication.end_group();
            }
        }
    }
}

/// Subscribes to `track` and prints its objects after `prefix`, until the session ends.
pub async fn print_track<Q: DropQueue>(session: &MoqSession<Q>, track: &str, prefix: &str) -> Result<(), moq_core_async::Error> {
    let mut track = session.subscribe(track).await?;
    while let Some(object) = track.next_object().await {
        println!("{prefix}{}", String::from_utf8_lossy(&object.payload));
    }
    Ok(())
}

/// Subscribes to [`TRACK`] and prints the times, until the session ends.
pub async fn print<Q: DropQueue>(session: &MoqSession<Q>) -> Result<(), moq_core_async::Error> {
    print_track(session, TRACK, "").await
}

/// For tests: subscribes to [`TRACK`] and returns once 3 well-formed times arrived.
pub async fn receive_times<Q: DropQueue>(session: &MoqSession<Q>) {
    let mut track = session.subscribe(TRACK).await.expect("subscribe");
    for _ in 0..3 {
        let object = track.next_object().await.expect("time object");
        chrono::DateTime::parse_from_rfc3339(std::str::from_utf8(&object.payload).unwrap()).expect("RFC 3339 time");
    }
}
