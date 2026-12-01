//! Node bindings of [`moq_quinn`] by NAPI-RS: async functions return Promises.

use std::sync::Arc;

use moq_quinn::Trust;
use napi::bindgen_prelude::{Buffer, Result};
use napi_derive::napi;
use tokio::sync::Mutex;

fn failed(e: impl std::fmt::Display) -> napi::Error {
    napi::Error::from_reason(e.to_string())
}

/// IDs beyond 2^53 lose precision as JS numbers.
#[napi(object)]
pub struct Object {
    pub group: i64,
    pub object: i64,
    pub payload: Buffer,
}

/// Connects to the MoQ server at `url`.
/// - `certificate_hash`: the server certificate's SHA-256 in hex, without it the system's roots verify it
/// - `accept_requests`: keeps the server's requests for `Session.nextRequest`, else they are rejected
#[napi]
pub async fn connect(url: String, certificate_hash: Option<String>, accept_requests: Option<bool>) -> Result<Session> {
    let trust = certificate_hash.map_or(Ok(Trust::SystemRoots), |hash| Trust::certificate_hash(&hash)).map_err(failed)?;
    let (session, requests) = moq_quinn::connect(&url, trust).await.map_err(failed)?;
    Ok(Session { session, requests: Arc::new(Mutex::new(accept_requests.unwrap_or(false).then_some(requests))) })
}

#[napi]
pub struct Session {
    session: moq_quinn::MoqSession,
    /// dropped unless requests are accepted, which rejects them
    requests: Arc<Mutex<Option<moq_quinn::Requests>>>,
}

#[napi]
impl Session {
    /// Subscribes to `track` (`namespace--track`) from its next group, once the server accepts.
    #[napi]
    pub async fn subscribe(&self, track: String) -> Result<Track> {
        let track = self.session.subscribe(&track).await.map_err(failed)?;
        Ok(Track { track: Arc::new(Mutex::new(track)) })
    }

    /// The next subscription the server requests, none once the session ended or without `acceptRequests`.
    #[napi]
    pub async fn next_request(&self) -> Option<Request> {
        let request = self.requests.lock().await.as_mut()?.next().await?;
        Some(Request { track: request.track(), request: Arc::new(Mutex::new(Some(request))) })
    }
}

#[napi]
pub struct Track {
    track: Arc<Mutex<moq_quinn::MoqTrack>>,
}

#[napi]
impl Track {
    /// The next object in order, none once the session ended.
    #[napi]
    pub async fn next_object(&self) -> Option<Object> {
        let object = self.track.lock().await.next_object().await?;
        Some(Object { group: object.location.group as i64, object: object.location.object as i64, payload: object.payload.into() })
    }
}

/// A subscription the server requests, rejected unless accepted.
#[napi]
pub struct Request {
    track: String,
    request: Arc<Mutex<Option<moq_quinn::SubscribeRequest>>>,
}

#[napi]
impl Request {
    /// `namespace--track`
    #[napi(getter)]
    pub fn track(&self) -> String {
        self.track.clone()
    }

    /// Accepts it, once: to send its objects.
    #[napi]
    pub async fn accept(&self) -> Result<Publication> {
        let request = self.request.lock().await.take().ok_or_else(|| failed("accepted already"))?;
        let publication = request.accept().await.map_err(failed)?;
        Ok(Publication { publication: Arc::new(Mutex::new(Some(publication))) })
    }
}

/// An accepted subscription.
#[napi]
pub struct Publication {
    publication: Arc<Mutex<Option<moq_quinn::Publication>>>,
}

#[napi]
impl Publication {
    /// Sends the next object of the current group: each subscriber gets it at its own pace.
    #[napi]
    pub async fn send_object(&self, payload: Buffer) -> Result<()> {
        let payload = payload.to_vec();
        let mut publication = self.publication.lock().await;
        publication.as_mut().ok_or_else(|| failed("finished"))?.send_object(&payload).map_err(failed)
    }

    /// Ends the current group: the next object starts a new one, where a new subscriber joins.
    #[napi]
    pub async fn end_group(&self) -> Result<()> {
        self.publication.lock().await.as_mut().ok_or_else(|| failed("finished"))?.end_group();
        Ok(())
    }

    /// Ends the track after the objects sent so far.
    #[napi]
    pub async fn finish(&self) -> Result<()> {
        self.publication.lock().await.take().ok_or_else(|| failed("finished"))?.finish();
        Ok(())
    }
}
