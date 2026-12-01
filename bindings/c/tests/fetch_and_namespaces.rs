//! The C API's namespaces and fetch against a moq_core session, the C transport bridged to moq_core's mock one.

use std::ffi::{CStr, CString, c_void};

use moq_core::test_utils::{MockTransport, mock_transports};
use moq_core::wire::fetch::{FetchEntry, FetchObject};
use moq_core::wire::object::ObjectStatus;
use moq_core::wire::{GroupOrder, KeyValuePairs, Location, ResetCode, SessionCloseCode, Version};
use moq_core::{Config, Event, FetchOk, IncomingRequest, MoqTransportSession, StreamError, Timestamp, Transport, VersionNegotiation};
use moq_ffi::*;

fn mock(ctx: *mut c_void) -> &'static mut MockTransport {
    unsafe { &mut *(ctx as *mut MockTransport) }
}

/// A transport result as the C API's status.
fn status(result: Result<usize, StreamError>, code: *mut u64) -> i64 {
    match result {
        Ok(n) => n as i64,
        Err(StreamError::Done) => MOQ_DONE,
        Err(StreamError::Fin) => MOQ_FIN,
        Err(StreamError::InsufficientCapacity) => MOQ_INSUFFICIENT_CAPACITY,
        Err(StreamError::StreamReset(c)) => {
            unsafe { code.write(c) };
            MOQ_STREAM_RESET
        }
        Err(StreamError::StreamStopped(c)) => {
            unsafe { code.write(c) };
            MOQ_STREAM_STOPPED
        }
        Err(StreamError::InvalidStreamState(_)) => MOQ_INVALID_STREAM_STATE,
        Err(_) => MOQ_FAILED,
    }
}

unsafe extern "C" fn recv_stream(ctx: *mut c_void, id: u64, buf: *mut u8, len: usize, code: *mut u64) -> i64 {
    status(mock(ctx).recv_stream(id, unsafe { std::slice::from_raw_parts_mut(buf, len) }), code)
}

unsafe extern "C" fn send_stream(ctx: *mut c_void, id: u64, data: *const u8, len: usize, fin: bool, code: *mut u64) -> i64 {
    let data = if len == 0 { &[][..] } else { unsafe { std::slice::from_raw_parts(data, len) } };
    status(mock(ctx).send_stream(id, data, fin), code)
}

unsafe extern "C" fn send_stream_if_capacity(ctx: *mut c_void, id: u64, data: *const u8, len: usize, fin: bool, code: *mut u64) -> i64 {
    let data = if len == 0 { &[][..] } else { unsafe { std::slice::from_raw_parts(data, len) } };
    status(mock(ctx).send_stream_if_capacity(id, data, fin), code)
}

unsafe extern "C" fn open_stream(ctx: *mut c_void, bidi: bool) -> i64 {
    let opened = if bidi { mock(ctx).open_bidi_stream() } else { mock(ctx).open_uni_stream() };
    status(opened.map(|id| id as usize), std::ptr::null_mut())
}

unsafe extern "C" fn set_stream_priority(ctx: *mut c_void, id: u64, urgency: u8, order: u8, incremental: bool) {
    mock(ctx).set_stream_priority(id, urgency, order, incremental)
}

unsafe extern "C" fn reset_stream(ctx: *mut c_void, id: u64, code: u64) {
    mock(ctx).reset_stream(id, ResetCode::from(code))
}

unsafe extern "C" fn stop_sending(ctx: *mut c_void, id: u64, code: u64) -> bool {
    mock(ctx).stop_sending(id, ResetCode::from(code))
}

unsafe extern "C" fn stream_stopped(ctx: *mut c_void, id: u64) -> bool {
    mock(ctx).stream_stopped(id)
}

unsafe extern "C" fn stream_finished(ctx: *mut c_void, id: u64) -> bool {
    mock(ctx).stream_finished(id)
}

unsafe extern "C" fn close_session(ctx: *mut c_void, code: u32, reason: *const u8, len: usize) {
    let reason = std::str::from_utf8(unsafe { std::slice::from_raw_parts(reason, len) }).unwrap_or("");
    mock(ctx).close_session(SessionCloseCode::from(code), reason)
}

struct Peers {
    client: *mut MoqSession,
    client_t: *mut MockTransport,
    server: MoqTransportSession,
    server_t: MockTransport,
}

impl Peers {
    fn new(draft: u8) -> Self {
        let (client_t, server_t) = mock_transports();
        let client_t = Box::into_raw(Box::new(client_t));
        let transport = MoqTransport {
            ctx: client_t as *mut c_void,
            recv_stream,
            send_stream,
            send_stream_if_capacity,
            open_stream,
            set_stream_priority,
            reset_stream,
            stop_sending,
            stream_stopped,
            stream_finished,
            close_session,
            send_datagram: None,
            recv_datagram: None,
        };
        let client = unsafe { moq_session_connect(&transport, draft) };
        assert!(!client.is_null());
        let config = Config { version_negotiation: VersionNegotiation::only(Version::from_draft(draft).unwrap()), ..Config::default() };
        let mut peers = Self { client, client_t, server: MoqTransportSession::accept(config).unwrap(), server_t };
        peers.advance();
        assert!(unsafe { moq_session_initialized(peers.client) });
        peers
    }

    /// A few round trips.
    fn advance(&mut self) {
        for _ in 0..4 {
            self.server_t.deliver();
            let readable = self.server_t.readable_streams();
            self.server.handle(&mut self.server_t, &readable, Timestamp::now());
            self.server_t.deliver();
            let readable = unsafe { &*self.client_t }.readable_streams();
            unsafe { moq_session_handle(self.client, readable.as_ptr(), readable.len()) };
        }
    }

    fn client_events(&mut self) -> Vec<(u32, u64, String)> {
        let mut event = MoqEvent { kind: 0, request_id: 0, track_alias: 0, track: [0; 256] };
        let mut events = Vec::new();
        while unsafe { moq_session_next_event(self.client, &mut event) } {
            let track = unsafe { CStr::from_ptr(event.track.as_ptr()) }.to_string_lossy().into_owned();
            events.push((event.kind, event.request_id, track));
        }
        events
    }

    fn server_request(&mut self) -> IncomingRequest {
        loop {
            match self.server.next_event().expect("a request") {
                Event::Request(request) => return request,
                _ => continue,
            }
        }
    }
}

impl Drop for Peers {
    fn drop(&mut self) {
        unsafe { moq_session_free(self.client) };
        drop(unsafe { Box::from_raw(self.client_t) });
    }
}

fn c(s: &str) -> CString {
    CString::new(s).unwrap()
}

#[test]
fn namespaces_are_announced_both_ways() {
    for draft in [14, 19] {
        let mut p = Peers::new(draft);
        let announced = unsafe { moq_session_publish_namespace(p.client, c("clock").as_ptr()) };
        assert!(announced >= 0, "draft {draft}");
        p.advance();
        let IncomingRequest::PublishNamespace(request) = p.server_request() else { panic!("expected a PUBLISH_NAMESPACE, draft {draft}") };
        p.server.accept_request(request, (), &mut p.server_t).unwrap();
        let _announcement = p.server.publish_namespace("served".parse().unwrap(), &mut p.server_t).unwrap();
        p.advance();
        let events = p.client_events();
        assert!(events.contains(&(MOQ_EVENT_PUBLISH_NAMESPACE_OK, announced as u64, String::new())), "{events:?}, draft {draft}");
        let &(_, request_id, ref namespace) = events.iter().find(|(kind, ..)| *kind == MOQ_EVENT_NAMESPACE_REQUEST).expect("a namespace request");
        assert_eq!(namespace, "served");
        assert_eq!(unsafe { moq_session_accept_namespace(p.client, request_id) }, 0);
        p.advance();
        let accepted = std::iter::from_fn(|| p.server.next_event()).any(|e| matches!(e, Event::PublishNamespaceOk { .. }));
        assert!(accepted, "draft {draft}");
    }
}

#[test]
fn a_fetch_is_read_to_its_end() {
    for draft in [14, 19] {
        let mut p = Peers::new(draft);
        let fetch = unsafe { moq_session_fetch(p.client, c("clock--tick").as_ptr(), 0, 0, 1, 0) };
        assert!(fetch >= 0, "draft {draft}");
        p.advance();
        let IncomingRequest::Fetch(request) = p.server_request() else { panic!("expected a FETCH, draft {draft}") };
        let ok = FetchOk { end_of_track: false, end_location: Location { group: 1, object: 1 }, group_order: GroupOrder::Ascending };
        let response = p.server.accept_request(request, ok, &mut p.server_t).unwrap();
        for (group, payload) in [(0, &b"tick 0"[..]), (1, b"tick 1")] {
            let object = FetchObject {
                location: Location { group, object: 0 },
                subgroup_id: Some(0),
                publisher_priority: 0,
                properties: KeyValuePairs::new(),
                payload_len: payload.len(),
                status: ObjectStatus::Normal,
            };
            p.server.send_fetch_entry(&response, &FetchEntry::Object(object), &mut p.server_t).unwrap();
            p.server.send_fetch_pld(&response, payload, &mut p.server_t).unwrap();
        }
        p.server.finish_fetch(response, &mut p.server_t).unwrap();
        p.advance();
        assert!(p.client_events().contains(&(MOQ_EVENT_FETCH_OK, fetch as u64, String::new())), "draft {draft}");
        let mut read = Vec::new();
        let mut object = MoqObject { group: 0, object: 0, payload_len: 0 };
        let end = loop {
            match unsafe { moq_session_recv_fetch_object(p.client, fetch as u64, &mut object) } {
                1 => {
                    let mut payload = vec![0; object.payload_len as usize];
                    let n = unsafe { moq_session_recv_fetch_payload(p.client, fetch as u64, payload.as_mut_ptr(), payload.len()) };
                    assert_eq!(n, payload.len() as i64);
                    read.push((object.group, String::from_utf8(payload).unwrap()));
                }
                status => break status,
            }
        };
        assert_eq!(end, MOQ_FIN, "draft {draft}");
        assert_eq!(read, [(0, "tick 0".to_string()), (1, "tick 1".to_string())], "draft {draft}");
    }
}

