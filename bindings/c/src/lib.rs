//! C API of moq_core, see `include/moq.h`: a MoQ session over a transport the caller implements in C.
//!
//! Sans-IO like moq_core: the caller's event loop calls [`moq_session_handle`] whenever its QUIC stack has news,
//! with the streams that have data to read. C QUIC stacks (ngtcp2, picoquic, lsquic, msquic) work that way, as quiche.
//!
//! Safety, for every function: pointers come from this API or point to valid memory of the given length,
//! a session is used by one thread at a time.
#![allow(clippy::missing_safety_doc)]

use std::collections::{HashMap, VecDeque};
use std::ffi::{CStr, c_char, c_void};
use std::slice;

use moq_core::request::{PublishNamespace, Subscribe};
use moq_core::wire::control_message::{FetchKind, FetchRange};
use moq_core::wire::fetch::FetchEntry;
use moq_core::wire::object::ObjectStatus;
use moq_core::wire::{KeyValuePairs, Location, ResetCode, SessionCloseCode, TrackAlias, Version, DEFAULT_PUBLISHER_PRIORITY};
use moq_core::{
    Announcement, Config, Event, FetchOptions, Fetching, IncomingRequest, LocalDropQueue, LocationFilter, MoqTransportSession, OutgoingDatagram, OutgoingObject, Publication,
    RecvObjHdr, Request, StreamError, SubscribeOk, SubscribeOptions, Subscription, Timestamp, Transport,
    VersionNegotiation,
};

/// Statuses are negative, returned instead of a byte count, stream ID, request ID or track alias.
/// Nothing now, try again on the next event.
pub const MOQ_DONE: i64 = -1;
/// The stream ended.
pub const MOQ_FIN: i64 = -2;
/// No flow control credit or stream credit now.
pub const MOQ_INSUFFICIENT_CAPACITY: i64 = -3;
/// The peer reset the stream, `*code` holds its code.
pub const MOQ_STREAM_RESET: i64 = -4;
/// The peer sent STOP_SENDING, `*code` holds its code.
pub const MOQ_STREAM_STOPPED: i64 = -5;
pub const MOQ_INVALID_STREAM_STATE: i64 = -6;
pub const MOQ_FAILED: i64 = -7;

/// Answer with `moq_session_accept_subscribe`, else it is rejected.
pub const MOQ_EVENT_SUBSCRIBE_REQUEST: u32 = 1;
/// `track_alias` names the objects of the subscription.
pub const MOQ_EVENT_SUBSCRIBE_OK: u32 = 2;
pub const MOQ_EVENT_REQUEST_FAILED: u32 = 3;
/// The peer announces the namespace in `track`: answer with `moq_session_accept_namespace`, else it is rejected.
pub const MOQ_EVENT_NAMESPACE_REQUEST: u32 = 4;
/// Our `moq_session_publish_namespace` was accepted.
pub const MOQ_EVENT_PUBLISH_NAMESPACE_OK: u32 = 5;
/// The peer withdrew the namespace in `track`, accepted as `request_id`.
pub const MOQ_EVENT_NAMESPACE_DONE: u32 = 6;
/// Our `moq_session_fetch` was accepted, read its objects by `moq_session_recv_fetch_object`.
pub const MOQ_EVENT_FETCH_OK: u32 = 7;

/// The subgroup of `moq_session_send_object`, one per group is the simple case.
const SUBGROUP_ID: u64 = 0;

/// The largest datagram `recv_datagram` is offered room for.
const MAX_DATAGRAM: usize = 65535;

/// The transport, one QUIC connection or WebTransport session: `moq_core::Transport` as callbacks, `ctx` first.
/// Stream IDs follow QUIC's numbering (RFC 9000 2.1), MoQ tells uni from bidi streams by it.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct MoqTransport {
    pub ctx: *mut c_void,
    /// Reads up to `len` bytes: the bytes read, or `MOQ_DONE`, `MOQ_FIN`, `MOQ_STREAM_RESET`.
    pub recv_stream:
        unsafe extern "C" fn(ctx: *mut c_void, stream_id: u64, buf: *mut u8, len: usize, code: *mut u64) -> i64,
    /// Writes up to `len` bytes, FIN after all of them: the bytes written, or `MOQ_DONE`, `MOQ_STREAM_STOPPED`.
    pub send_stream: unsafe extern "C" fn(
        ctx: *mut c_void,
        stream_id: u64,
        data: *const u8,
        len: usize,
        fin: bool,
        code: *mut u64,
    ) -> i64,
    /// As `send_stream`, but all `len` bytes or `MOQ_INSUFFICIENT_CAPACITY`.
    pub send_stream_if_capacity: unsafe extern "C" fn(
        ctx: *mut c_void,
        stream_id: u64,
        data: *const u8,
        len: usize,
        fin: bool,
        code: *mut u64,
    ) -> i64,
    /// Opens a stream: its ID, or `MOQ_INSUFFICIENT_CAPACITY` without stream credit.
    pub open_stream: unsafe extern "C" fn(ctx: *mut c_void, bidi: bool) -> i64,
    /// Lower urgency first (RFC 9218), among equal urgency the lower order, a no-op without priorities.
    pub set_stream_priority: unsafe extern "C" fn(ctx: *mut c_void, stream_id: u64, urgency: u8, order: u8, incremental: bool),
    /// RESET_STREAM.
    pub reset_stream: unsafe extern "C" fn(ctx: *mut c_void, stream_id: u64, code: u64),
    /// STOP_SENDING: true if the stream discards what still arrives, false if it stays readable until it ends.
    pub stop_sending: unsafe extern "C" fn(ctx: *mut c_void, stream_id: u64, code: u64) -> bool,
    /// The peer sent STOP_SENDING.
    pub stream_stopped: unsafe extern "C" fn(ctx: *mut c_void, stream_id: u64) -> bool,
    /// All data and the FIN are acknowledged, or the stream is gone.
    pub stream_finished: unsafe extern "C" fn(ctx: *mut c_void, stream_id: u64) -> bool,
    /// Closes the connection or session.
    pub close_session: unsafe extern "C" fn(ctx: *mut c_void, code: u32, reason: *const u8, len: usize),
    /// Sends a QUIC datagram (RFC 9221), an HTTP/3 datagram in WebTransport: 0, or a status. `NULL` without datagrams.
    pub send_datagram: Option<unsafe extern "C" fn(ctx: *mut c_void, data: *const u8, len: usize) -> i64>,
    /// Reads the next received datagram into `buf`: its length, or `MOQ_DONE` if none waits. `NULL` without datagrams.
    pub recv_datagram: Option<unsafe extern "C" fn(ctx: *mut c_void, buf: *mut u8, len: usize) -> i64>,
}

/// A callback's result: bytes or a status, `code` for a reset or stopped stream.
fn stream_result(result: i64, code: u64, stream_id: u64) -> Result<usize, StreamError> {
    match result {
        n if n >= 0 => Ok(n as usize),
        MOQ_DONE => Err(StreamError::Done),
        MOQ_FIN => Err(StreamError::Fin),
        MOQ_INSUFFICIENT_CAPACITY => Err(StreamError::InsufficientCapacity),
        MOQ_STREAM_RESET => Err(StreamError::StreamReset(code)),
        MOQ_STREAM_STOPPED => Err(StreamError::StreamStopped(code)),
        MOQ_INVALID_STREAM_STATE => Err(StreamError::InvalidStreamState(stream_id)),
        _ => Err(StreamError::Failed),
    }
}

impl Transport for MoqTransport {
    fn recv_stream(&mut self, stream_id: u64, buf: &mut [u8]) -> Result<usize, StreamError> {
        let mut code = 0;
        let result = unsafe { (self.recv_stream)(self.ctx, stream_id, buf.as_mut_ptr(), buf.len(), &mut code) };
        stream_result(result, code, stream_id)
    }

    fn send_stream(&mut self, stream_id: u64, data: &[u8], fin: bool) -> Result<usize, StreamError> {
        let mut code = 0;
        let result = unsafe { (self.send_stream)(self.ctx, stream_id, data.as_ptr(), data.len(), fin, &mut code) };
        stream_result(result, code, stream_id)
    }

    fn send_stream_if_capacity(&mut self, stream_id: u64, data: &[u8], fin: bool) -> Result<usize, StreamError> {
        let mut code = 0;
        let send = self.send_stream_if_capacity;
        let result = unsafe { send(self.ctx, stream_id, data.as_ptr(), data.len(), fin, &mut code) };
        stream_result(result, code, stream_id)
    }

    fn open_uni_stream(&mut self) -> Result<u64, StreamError> {
        open(unsafe { (self.open_stream)(self.ctx, false) })
    }

    fn open_bidi_stream(&mut self) -> Result<u64, StreamError> {
        open(unsafe { (self.open_stream)(self.ctx, true) })
    }

    fn set_stream_priority(&mut self, stream_id: u64, urgency: u8, order: u8, incremental: bool) {
        unsafe { (self.set_stream_priority)(self.ctx, stream_id, urgency, order, incremental) }
    }

    fn send_datagram(&mut self, datagram: &[u8]) -> Result<(), StreamError> {
        let send = self.send_datagram.ok_or(StreamError::Failed)?;
        stream_result(unsafe { send(self.ctx, datagram.as_ptr(), datagram.len()) }, 0, 0).map(|_| ())
    }

    fn recv_datagram(&mut self) -> Option<Vec<u8>> {
        let recv = self.recv_datagram?;
        let mut buf = vec![0; MAX_DATAGRAM];
        let len = usize::try_from(unsafe { recv(self.ctx, buf.as_mut_ptr(), buf.len()) }).ok()?;
        buf.truncate(len);
        Some(buf)
    }

    fn reset_stream(&mut self, stream_id: u64, code: ResetCode) {
        unsafe { (self.reset_stream)(self.ctx, stream_id, code.into()) }
    }

    fn stop_sending(&mut self, stream_id: u64, code: ResetCode) -> bool {
        unsafe { (self.stop_sending)(self.ctx, stream_id, code.into()) }
    }

    fn stream_stopped(&mut self, stream_id: u64) -> bool {
        unsafe { (self.stream_stopped)(self.ctx, stream_id) }
    }

    fn stream_finished(&mut self, stream_id: u64) -> bool {
        unsafe { (self.stream_finished)(self.ctx, stream_id) }
    }

    fn close_session(&mut self, code: SessionCloseCode, reason: &str) {
        unsafe { (self.close_session)(self.ctx, code.into(), reason.as_ptr(), reason.len()) }
    }
}

/// No stream credit is a status, as `Done`.
fn open(result: i64) -> Result<u64, StreamError> {
    match stream_result(result, 0, 0) {
        Ok(id) => Ok(id as u64),
        Err(StreamError::Done) => Err(StreamError::InsufficientCapacity),
        Err(e) => Err(e),
    }
}

fn status(e: moq_core::Error) -> i64 {
    match e {
        moq_core::Error::Done => MOQ_DONE,
        moq_core::Error::Fin => MOQ_FIN,
        moq_core::Error::InsufficientCapacity => MOQ_INSUFFICIENT_CAPACITY,
        e => {
            log::debug!("moq_ffi: {e:?}");
            MOQ_FAILED
        }
    }
}

/// A session event, see `moq_session_next_event`.
#[repr(C)]
pub struct MoqEvent {
    pub kind: u32,
    pub request_id: u64,
    pub track_alias: u64,
    /// `namespace--track` of a `MOQ_EVENT_SUBSCRIBE_REQUEST`, the namespace of a namespace event, NUL terminated,
    /// truncated
    pub track: [c_char; 256],
}

impl MoqEvent {
    fn new(kind: u32, request_id: u64, track_alias: u64, track: &str) -> Self {
        let mut event = Self { kind, request_id, track_alias, track: [0; 256] };
        for (dst, &src) in event.track.iter_mut().zip(track.as_bytes().iter().take(255)) {
            *dst = src as c_char;
        }
        event
    }
}

/// An object header, see `moq_session_recv_object`.
#[repr(C)]
pub struct MoqObject {
    pub group: u64,
    pub object: u64,
    pub payload_len: u64,
}

/// A MoQ session, opaque.
pub struct MoqSession {
    session: MoqTransportSession<LocalDropQueue>,
    t: MoqTransport,
    events: VecDeque<MoqEvent>,
    /// by request ID, answered by `moq_session_accept_subscribe`
    subscribe_requests: HashMap<u64, Request<Subscribe, LocalDropQueue>>,
    /// by request ID, dropping one unsubscribes
    subscriptions: HashMap<u64, Subscription<LocalDropQueue>>,
    /// by track alias, dropping one ends the track
    publications: HashMap<u64, Publication<LocalDropQueue>>,
    /// the unread payload of received datagrams, by track alias and location
    datagrams: HashMap<(u64, Location), Vec<u8>>,
    /// by request ID, answered by `moq_session_accept_namespace`
    namespace_requests: HashMap<u64, Request<PublishNamespace, LocalDropQueue>>,
    /// our announcements by request ID, dropping one withdraws it
    announcements: HashMap<u64, Announcement<LocalDropQueue>>,
    /// our fetches by request ID, dropping one cancels it
    fetches: HashMap<u64, Fetching<LocalDropQueue>>,
}

impl MoqSession {
    fn new(session: MoqTransportSession<LocalDropQueue>, t: MoqTransport) -> *mut Self {
        let session = Self {
            session,
            t,
            events: VecDeque::new(),
            subscribe_requests: HashMap::new(),
            subscriptions: HashMap::new(),
            publications: HashMap::new(),
            datagrams: HashMap::new(),
            namespace_requests: HashMap::new(),
            announcements: HashMap::new(),
            fetches: HashMap::new(),
        };
        Box::into_raw(Box::new(session))
    }

    /// Other requests are dropped, which rejects them.
    fn queue(&mut self, event: Event<LocalDropQueue>) {
        match event {
            Event::Request(IncomingRequest::Subscribe(request)) => {
                let request_id = request.request_id().0;
                let track = request.message().namespace_trackname.to_string();
                self.events.push_back(MoqEvent::new(MOQ_EVENT_SUBSCRIBE_REQUEST, request_id, 0, &track));
                self.subscribe_requests.insert(request_id, request);
            }
            // without an object cache, answered without LARGEST_OBJECT
            Event::Request(IncomingRequest::RequestUpdate(update)) => {
                let _ = self.session.accept_request(update, None, &mut self.t);
            }
            Event::SubscribeOk { request_id, track_alias, .. } => {
                self.events.push_back(MoqEvent::new(MOQ_EVENT_SUBSCRIBE_OK, request_id.0, track_alias.0, ""));
            }
            Event::Request(IncomingRequest::PublishNamespace(request)) => {
                let request_id = request.request_id().0;
                let namespace = request.message().track_namespace().to_string();
                self.events.push_back(MoqEvent::new(MOQ_EVENT_NAMESPACE_REQUEST, request_id, 0, &namespace));
                self.namespace_requests.insert(request_id, request);
            }
            Event::PublishNamespaceOk { request_id } => {
                self.events.push_back(MoqEvent::new(MOQ_EVENT_PUBLISH_NAMESPACE_OK, request_id.0, 0, ""));
            }
            Event::NamespaceWithdrawn { request_id, namespace } => {
                self.events.push_back(MoqEvent::new(MOQ_EVENT_NAMESPACE_DONE, request_id.0, 0, &namespace.to_string()));
            }
            Event::FetchOk { request_id, .. } => {
                self.events.push_back(MoqEvent::new(MOQ_EVENT_FETCH_OK, request_id.0, 0, ""));
            }
            Event::RequestFailed { request_id, .. } => {
                self.subscriptions.remove(&request_id.0);
                self.announcements.remove(&request_id.0);
                self.fetches.remove(&request_id.0);
                self.events.push_back(MoqEvent::new(MOQ_EVENT_REQUEST_FAILED, request_id.0, 0, ""));
            }
            _ => {}
        }
    }
}

/// A session of draft `draft` only: what the caller negotiated by ALPN or WebTransport protocol from draft 15,
/// offered in band before. `None` for a draft this implementation does not speak.
fn config(draft: u8) -> Option<Config> {
    let version_negotiation = VersionNegotiation::only(Version::from_draft(draft)?);
    Some(Config { version_negotiation, ..Config::default() })
}

/// A client session of MoQ draft `draft` (7 to 19), sends its setup right away. `NULL` on failure.
/// The transport is copied, its `ctx` must outlive the session.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn moq_session_connect(transport: *const MoqTransport, draft: u8) -> *mut MoqSession {
    let Some(config) = config(draft) else { return std::ptr::null_mut() };
    let mut t = unsafe { *transport };
    match MoqTransportSession::connect(&mut t, config) {
        Ok(session) => MoqSession::new(session, t),
        Err(e) => {
            log::debug!("moq_ffi: connect: {e:?}");
            std::ptr::null_mut()
        }
    }
}

/// A server session of MoQ draft `draft` (7 to 19). `NULL` on failure.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn moq_session_accept(transport: *const MoqTransport, draft: u8) -> *mut MoqSession {
    let Some(config) = config(draft) else { return std::ptr::null_mut() };
    match MoqTransportSession::accept(config) {
        Ok(session) => MoqSession::new(session, unsafe { *transport }),
        Err(_) => std::ptr::null_mut(),
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn moq_session_free(session: *mut MoqSession) {
    if !session.is_null() {
        drop(unsafe { Box::from_raw(session) });
    }
}

/// Processes what the transport received, `readable` the streams with data, then queues events.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn moq_session_handle(session: *mut MoqSession, readable: *const u64, len: usize) {
    let s = unsafe { &mut *session };
    let readable = if len == 0 { &[] } else { unsafe { slice::from_raw_parts(readable, len) } };
    s.session.handle(&mut s.t, readable, Timestamp::now());
    while let Some(event) = s.session.next_event() {
        s.queue(event);
    }
}

/// The setup is done.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn moq_session_initialized(session: *const MoqSession) -> bool {
    unsafe { &*session }.session.initialized()
}

/// Takes the next event into `event`, false if there is none.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn moq_session_next_event(session: *mut MoqSession, event: *mut MoqEvent) -> bool {
    let Some(next) = unsafe { &mut *session }.events.pop_front() else { return false };
    unsafe { event.write(next) };
    true
}

/// Subscribes to `track` (`namespace--track`) from its next group: its request ID, or a status.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn moq_session_subscribe(session: *mut MoqSession, track: *const c_char) -> i64 {
    let s = unsafe { &mut *session };
    let Some(track) = unsafe { CStr::from_ptr(track) }.to_str().ok().and_then(|track| track.parse().ok()) else {
        return MOQ_FAILED;
    };
    let options = SubscribeOptions { filter: LocationFilter::NextGroupStart, ..Default::default() };
    match s.session.subscribe(&track, options, &mut s.t) {
        Ok(subscription) => {
            let request_id = subscription.request_id().0;
            s.subscriptions.insert(request_id, subscription);
            request_id as i64
        }
        Err(e) => status(e),
    }
}

/// Announces `namespace` (fields joined by `-`, as in `namespace--track`): its request ID, or a status.
/// Answered by `MOQ_EVENT_PUBLISH_NAMESPACE_OK` or `MOQ_EVENT_REQUEST_FAILED`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn moq_session_publish_namespace(session: *mut MoqSession, namespace: *const c_char) -> i64 {
    let s = unsafe { &mut *session };
    let Some(namespace) = unsafe { CStr::from_ptr(namespace) }.to_str().ok().and_then(|namespace| namespace.parse().ok()) else {
        return MOQ_FAILED;
    };
    match s.session.publish_namespace(namespace, &mut s.t) {
        Ok(announcement) => {
            let request_id = announcement.request_id().0;
            s.announcements.insert(request_id, announcement);
            request_id as i64
        }
        Err(e) => status(e),
    }
}

/// Withdraws the namespace `moq_session_publish_namespace` announced as `request_id`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn moq_session_publish_namespace_done(session: *mut MoqSession, request_id: u64) {
    let s = unsafe { &mut *session };
    if let Some(announcement) = s.announcements.remove(&request_id) {
        s.session.publish_namespace_done(announcement, &mut s.t);
    }
}

/// Accepts a `MOQ_EVENT_NAMESPACE_REQUEST`: 0, or a status.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn moq_session_accept_namespace(session: *mut MoqSession, request_id: u64) -> i64 {
    let s = unsafe { &mut *session };
    let Some(request) = s.namespace_requests.remove(&request_id) else { return MOQ_FAILED };
    match s.session.accept_request(request, (), &mut s.t) {
        Ok(()) => 0,
        Err(e) => status(e),
    }
}

/// Fetches the objects of `track` (`namespace--track`) from `start_group`/`start_object` to `end_group`/`end_object`,
/// both inclusive (draft-ietf-moq-transport-19 §10.12): its request ID, or a status.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn moq_session_fetch(
    session: *mut MoqSession,
    track: *const c_char,
    start_group: u64,
    start_object: u64,
    end_group: u64,
    end_object: u64,
) -> i64 {
    let s = unsafe { &mut *session };
    let Some(track) = unsafe { CStr::from_ptr(track) }.to_str().ok().and_then(|track| track.parse().ok()) else {
        return MOQ_FAILED;
    };
    let range = FetchRange { start: Location { group: start_group, object: start_object }, end: Location { group: end_group, object: end_object }.next() };
    match s.session.fetch(FetchKind::Standalone { namespace_trackname: track, range }, FetchOptions::default(), &mut s.t) {
        Ok(fetching) => {
            let request_id = fetching.request_id().0;
            s.fetches.insert(request_id, fetching);
            request_id as i64
        }
        Err(e) => status(e),
    }
}

/// The next object of fetch `request_id` into `object`: 1, or a status, `MOQ_FIN` once all were read.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn moq_session_recv_fetch_object(session: *mut MoqSession, request_id: u64, object: *mut MoqObject) -> i64 {
    let s = unsafe { &mut *session };
    let Some(fetching) = s.fetches.get(&request_id) else { return MOQ_FAILED };
    loop {
        match s.session.recv_fetch_entry(fetching, &mut s.t) {
            Ok(FetchEntry::Object(next)) => {
                let next = MoqObject { group: next.location.group, object: next.location.object, payload_len: next.payload_len as u64 };
                unsafe { object.write(next) };
                return 1;
            }
            // objects that don't exist or are unknown, the gap tells
            Ok(FetchEntry::EndOfRange { .. }) => continue,
            Err(e) => {
                if !matches!(e, moq_core::Error::Done) {
                    s.fetches.remove(&request_id);
                }
                return status(e);
            }
        }
    }
}

/// Reads the payload of the object `moq_session_recv_fetch_object` returned: the bytes read, or a status.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn moq_session_recv_fetch_payload(session: *mut MoqSession, request_id: u64, buf: *mut u8, len: usize) -> i64 {
    let s = unsafe { &mut *session };
    let Some(fetching) = s.fetches.get(&request_id) else { return MOQ_FAILED };
    let buf = if len == 0 { &mut [] } else { unsafe { slice::from_raw_parts_mut(buf, len) } };
    match s.session.recv_fetch_pld(fetching, buf, &mut s.t) {
        Ok(n) => n as i64,
        Err(e) => status(e),
    }
}

/// Accepts a `MOQ_EVENT_SUBSCRIBE_REQUEST`: the track alias to send objects on, or a status.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn moq_session_accept_subscribe(session: *mut MoqSession, request_id: u64) -> i64 {
    let s = unsafe { &mut *session };
    let Some(request) = s.subscribe_requests.remove(&request_id) else { return MOQ_FAILED };
    match s.session.accept_request(request, SubscribeOk::default(), &mut s.t) {
        Ok(publication) => {
            let track_alias = publication.track_alias().0;
            s.publications.insert(track_alias, publication);
            track_alias as i64
        }
        Err(e) => status(e),
    }
}

/// Starts object `object` of group `group` on its subgroup 0 with a payload of `len` bytes: the payload bytes sent,
/// or a status. The rest follows by `moq_session_send_payload`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn moq_session_send_object(
    session: *mut MoqSession,
    track_alias: u64,
    group: u64,
    object: u64,
    payload: *const u8,
    len: usize,
    end_of_group: bool,
) -> i64 {
    unsafe { moq_session_send_subgroup_object(session, track_alias, group, SUBGROUP_ID, object, payload, len, end_of_group) }
}

/// As `moq_session_send_object`, on subgroup `subgroup` of the group, each subgroup a stream of its own.
#[unsafe(no_mangle)]
#[allow(clippy::too_many_arguments)]
pub unsafe extern "C" fn moq_session_send_subgroup_object(
    session: *mut MoqSession,
    track_alias: u64,
    group: u64,
    subgroup: u64,
    object: u64,
    payload: *const u8,
    len: usize,
    end_of_group: bool,
) -> i64 {
    let s = unsafe { &mut *session };
    let location = Location { group, object };
    let header = OutgoingObject { end_of_group, ..OutgoingObject::new(location, subgroup, len) };
    match s.session.send_obj_hdr(TrackAlias(track_alias), header, &mut s.t) {
        Ok(()) => unsafe { moq_session_send_payload(session, track_alias, group, object, payload, len) },
        Err(e) => status(e),
    }
}

/// Continues the payload of an object: the bytes sent, or a status.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn moq_session_send_payload(
    session: *mut MoqSession,
    track_alias: u64,
    group: u64,
    object: u64,
    payload: *const u8,
    len: usize,
) -> i64 {
    let s = unsafe { &mut *session };
    let payload = if len == 0 { &[] } else { unsafe { slice::from_raw_parts(payload, len) } };
    match s.session.send_obj_pld(TrackAlias(track_alias), Location { group, object }, payload, &mut s.t) {
        Ok(n) => n as i64,
        Err(e) => status(e),
    }
}

/// Ends the stream of the group's subgroup 0 after its objects.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn moq_session_finish_group(session: *mut MoqSession, track_alias: u64, group: u64) {
    unsafe { moq_session_finish_subgroup(session, track_alias, group, SUBGROUP_ID) }
}

/// Ends the stream of subgroup `subgroup` of the group after its objects.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn moq_session_finish_subgroup(session: *mut MoqSession, track_alias: u64, group: u64, subgroup: u64) {
    let s = unsafe { &mut *session };
    s.session.fin_send_subgroup(TrackAlias(track_alias), group, subgroup, &mut s.t);
}

/// Sends object `object` of group `group` whole in a datagram (draft-ietf-moq-transport-19 §11.3): 0, or a status.
/// Lost datagrams are not resent, the transport needs `send_datagram`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn moq_session_send_datagram(
    session: *mut MoqSession,
    track_alias: u64,
    group: u64,
    object: u64,
    payload: *const u8,
    len: usize,
    end_of_group: bool,
) -> i64 {
    let s = unsafe { &mut *session };
    let payload = if len == 0 { &[] } else { unsafe { slice::from_raw_parts(payload, len) } };
    let datagram = OutgoingDatagram {
        location: Location { group, object },
        publisher_priority: DEFAULT_PUBLISHER_PRIORITY,
        end_of_group,
        status: ObjectStatus::Normal,
        properties: &KeyValuePairs::new(),
        received_at: None,
        payload,
    };
    match s.session.send_datagram_obj(TrackAlias(track_alias), datagram, &mut s.t) {
        Ok(()) => 0,
        Err(e) => status(e),
    }
}

/// Writes up to `capacity` aliases of tracks with objects to read: their number.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn moq_session_readable(session: *mut MoqSession, aliases: *mut u64, capacity: usize) -> usize {
    let readable = unsafe { &*session }.session.readable();
    for (i, track_alias) in readable.iter().take(capacity).enumerate() {
        unsafe { aliases.add(i).write(track_alias.0) };
    }
    readable.len()
}

/// The next object's header into `object`, from a stream or a datagram: 1, or a status (`MOQ_DONE` if there is
/// none yet).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn moq_session_recv_object(session: *mut MoqSession, track_alias: u64, object: *mut MoqObject) -> i64 {
    let s = unsafe { &mut *session };
    loop {
        match s.session.recv_new_obj_hdr(TrackAlias(track_alias), &mut s.t) {
            Ok(RecvObjHdr::Header { location, header, .. }) => {
                let next = MoqObject { group: location.group, object: location.object, payload_len: header.payload_len() as u64 };
                unsafe { object.write(next) };
                return 1;
            }
            Ok(RecvObjHdr::Datagram { location, payload, .. }) => {
                let next = MoqObject { group: location.group, object: location.object, payload_len: payload.len() as u64 };
                if !payload.is_empty() {
                    s.datagrams.insert((track_alias, location), payload);
                }
                unsafe { object.write(next) };
                return 1;
            }
            Ok(RecvObjHdr::SubgroupFinished { .. } | RecvObjHdr::SubgroupReset { .. }) => continue,
            Err(e) => return status(e),
        }
    }
}

/// Reads the payload of an object `moq_session_recv_object` returned: the bytes read, or a status.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn moq_session_recv_payload(
    session: *mut MoqSession,
    track_alias: u64,
    group: u64,
    object: u64,
    buf: *mut u8,
    len: usize,
) -> i64 {
    let s = unsafe { &mut *session };
    let buf = if len == 0 { &mut [] } else { unsafe { slice::from_raw_parts_mut(buf, len) } };
    let location = Location { group, object };
    if let Some(payload) = s.datagrams.get_mut(&(track_alias, location)) {
        let n = buf.len().min(payload.len());
        buf[..n].copy_from_slice(&payload[..n]);
        payload.drain(..n);
        if payload.is_empty() {
            s.datagrams.remove(&(track_alias, location));
        }
        return n as i64;
    }
    match s.session.recv_obj_pld(TrackAlias(track_alias), location, buf, &mut s.t) {
        Ok(n) => n as i64,
        Err(e) => status(e),
    }
}
