//! Python and Kotlin bindings of [`moq_quinn`] by UniFFI, namespace `moq`: blocking calls on a shared tokio
//! runtime, so a Kotlin caller needs no coroutines library.

use std::sync::{Arc, LazyLock, Mutex};

use moq_quinn::Trust;
use tokio::runtime::Runtime;

uniffi::setup_scaffolding!("moq");

static RUNTIME: LazyLock<Runtime> = LazyLock::new(|| Runtime::new().expect("tokio runtime"));

#[derive(Debug, uniffi::Error)]
#[uniffi(flat_error)]
pub enum MoqError {
    Failed(String),
}

impl std::fmt::Display for MoqError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self::Failed(message) = self;
        f.write_str(message)
    }
}

fn failed(e: impl std::fmt::Display) -> MoqError {
    MoqError::Failed(e.to_string())
}

#[derive(uniffi::Record)]
pub struct Object {
    pub group: u64,
    pub object: u64,
    pub payload: Vec<u8>,
}

/// Connects to the MoQ server at `url`.
/// - `certificate_hash`: the server certificate's SHA-256 in hex, without it the system's roots verify it
/// - `accept_requests`: keeps the server's requests for `Session.next_request`, else they are rejected
#[uniffi::export]
pub fn connect(url: String, certificate_hash: Option<String>, accept_requests: bool) -> Result<Arc<Session>, MoqError> {
    let trust = certificate_hash.map_or(Ok(Trust::SystemRoots), |hash| Trust::certificate_hash(&hash)).map_err(failed)?;
    let (session, requests) = RUNTIME.block_on(moq_quinn::connect(&url, trust)).map_err(failed)?;
    Ok(Arc::new(Session { session, requests: Mutex::new(accept_requests.then_some(requests)) }))
}

#[derive(uniffi::Object)]
pub struct Session {
    session: moq_quinn::MoqSession,
    /// dropped unless requests are accepted, which rejects them
    requests: Mutex<Option<moq_quinn::Requests>>,
}

#[uniffi::export]
impl Session {
    /// Subscribes to `track` (`namespace--track`) from its next group, once the server accepts.
    pub fn subscribe(&self, track: String) -> Result<Arc<Track>, MoqError> {
        let track = RUNTIME.block_on(self.session.subscribe(&track)).map_err(failed)?;
        Ok(Arc::new(Track(Mutex::new(track))))
    }

    /// The next subscription the server requests, none once the session ended or without `accept_requests`.
    pub fn next_request(&self) -> Option<Arc<Request>> {
        let request = RUNTIME.block_on(self.requests.lock().unwrap().as_mut()?.next())?;
        Some(Arc::new(Request { track: request.track(), request: Mutex::new(Some(request)) }))
    }
}

#[derive(uniffi::Object)]
pub struct Track(Mutex<moq_quinn::MoqTrack>);

#[uniffi::export]
impl Track {
    /// The next object in order, none once the session ended.
    pub fn next_object(&self) -> Option<Object> {
        let object = RUNTIME.block_on(self.0.lock().unwrap().next_object())?;
        Some(Object { group: object.location.group, object: object.location.object, payload: object.payload })
    }
}

/// A subscription the server requests, rejected unless accepted.
#[derive(uniffi::Object)]
pub struct Request {
    track: String,
    request: Mutex<Option<moq_quinn::SubscribeRequest>>,
}

#[uniffi::export]
impl Request {
    /// `namespace--track`
    pub fn track(&self) -> String {
        self.track.clone()
    }

    /// Accepts it, once: to send its objects.
    pub fn accept(&self) -> Result<Arc<Publication>, MoqError> {
        let request = self.request.lock().unwrap().take().ok_or_else(|| failed("accepted already"))?;
        let publication = RUNTIME.block_on(request.accept()).map_err(failed)?;
        Ok(Arc::new(Publication(Mutex::new(Some(publication)))))
    }
}

/// An accepted subscription.
#[derive(uniffi::Object)]
pub struct Publication(Mutex<Option<moq_quinn::Publication>>);

impl Publication {
    fn publish<R>(&self, f: impl FnOnce(&mut moq_quinn::Publication) -> Result<R, moq_quinn::SessionError>) -> Result<R, MoqError> {
        f(self.0.lock().unwrap().as_mut().ok_or_else(|| failed("finished"))?).map_err(failed)
    }
}

#[uniffi::export]
impl Publication {
    /// Sends the next object of the current group: each subscriber gets it at its own pace.
    pub fn send_object(&self, payload: Vec<u8>) -> Result<(), MoqError> {
        self.publish(|publication| publication.send_object(&payload))
    }

    /// Ends the current group: the next object starts a new one, where a new subscriber joins.
    pub fn end_group(&self) -> Result<(), MoqError> {
        self.publish(|publication| {
            publication.end_group();
            Ok(())
        })
    }

    /// Ends the track after the objects sent so far.
    pub fn finish(&self) -> Result<(), MoqError> {
        self.0.lock().unwrap().take().ok_or_else(|| failed("finished"))?.finish();
        Ok(())
    }
}
