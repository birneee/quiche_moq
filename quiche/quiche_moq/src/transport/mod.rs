mod raw;
mod webtransport;

use moq_core::transport::{StreamError, StreamIds, Transport};
use moq_core::wire::{ResetCode, SessionCloseCode};
use quiche::h3;
use quiche_webtransport as wt;

/// Bridges `moq_core::Transport` over a quiche connection, on a WebTransport session or the
/// connection itself (native QUIC, draft-ietf-moq-transport-18 §3.1.4).
pub struct QuicheTransport<'a> {
    quic: &'a mut quiche::Connection,
    carrier: Carrier<'a>,
}

enum Carrier<'a> {
    WebTransport(webtransport::Carrier<'a>),
    /// the streams the session opens next
    Raw(&'a mut StreamIds),
}

impl<'a> QuicheTransport<'a> {
    pub fn new(session_id: u64, wt: &'a mut wt::Connection, h3: &'a mut h3::Connection, quic: &'a mut quiche::Connection) -> Self {
        Self { quic, carrier: Carrier::WebTransport(webtransport::Carrier { session_id, wt, h3 }) }
    }

    /// A session that is the whole QUIC connection, `streams` of `StreamIds::new(quic.is_server())`.
    pub fn raw(quic: &'a mut quiche::Connection, streams: &'a mut StreamIds) -> Self {
        Self { quic, carrier: Carrier::Raw(streams) }
    }

    pub fn quic(&mut self) -> &mut quiche::Connection {
        self.quic
    }

    /// Drives h3 and WebTransport, before the session reads what arrived.
    pub fn poll_webtransport(&mut self) {
        if let Carrier::WebTransport(wt) = &mut self.carrier {
            wt.poll(self.quic);
        }
    }

    /// Streams of the session with data to read.
    pub fn readable_streams(&self) -> Vec<u64> {
        match &self.carrier {
            Carrier::WebTransport(wt) => wt.readable_streams(),
            Carrier::Raw(_) => raw::readable_streams(self.quic),
        }
    }

    fn open_stream(&mut self, bidi: bool) -> Result<u64, StreamError> {
        match &mut self.carrier {
            Carrier::WebTransport(wt) => wt.open_stream(self.quic, bidi),
            Carrier::Raw(streams) => raw::open_stream(self.quic, streams, bidi),
        }
    }
}

impl Transport for QuicheTransport<'_> {
    fn recv_stream(&mut self, stream_id: u64, buf: &mut [u8]) -> Result<usize, StreamError> {
        match &mut self.carrier {
            Carrier::WebTransport(wt) => wt.recv_stream(self.quic, stream_id, buf),
            Carrier::Raw(_) => raw::recv_stream(self.quic, stream_id, buf),
        }
    }

    fn send_stream(&mut self, stream_id: u64, data: &[u8], fin: bool) -> Result<usize, StreamError> {
        match &mut self.carrier {
            Carrier::WebTransport(wt) => wt.send_stream(self.quic, stream_id, data, fin),
            Carrier::Raw(_) => raw::send_stream(self.quic, stream_id, data, fin),
        }
    }

    fn send_stream_if_capacity(&mut self, stream_id: u64, data: &[u8], fin: bool) -> Result<usize, StreamError> {
        match &mut self.carrier {
            Carrier::WebTransport(wt) => wt.send_stream_if_capacity(self.quic, stream_id, data, fin),
            Carrier::Raw(_) => raw::send_stream_if_capacity(self.quic, stream_id, data, fin),
        }
    }

    fn open_uni_stream(&mut self) -> Result<u64, StreamError> {
        self.open_stream(false)
    }

    fn open_bidi_stream(&mut self) -> Result<u64, StreamError> {
        self.open_stream(true)
    }

    fn set_stream_priority(&mut self, stream_id: u64, urgency: u8, _order: u8, incremental: bool) {
        // TODO quiche schedules by urgency only, streams of one track can't be ordered by publisher priority
        self.quic.stream_priority(stream_id, urgency, incremental).ok();
    }

    fn reset_stream(&mut self, stream_id: u64, code: ResetCode) {
        match &mut self.carrier {
            Carrier::WebTransport(wt) => wt.reset_stream(self.quic, stream_id, code),
            Carrier::Raw(_) => raw::shutdown_stream(self.quic, stream_id, quiche::Shutdown::Write, code),
        }
    }

    /// quiche drops the stream's buffered and future data.
    fn stop_sending(&mut self, stream_id: u64, code: ResetCode) -> bool {
        match &mut self.carrier {
            Carrier::WebTransport(wt) => wt.stop_sending(self.quic, stream_id, code),
            Carrier::Raw(_) => raw::shutdown_stream(self.quic, stream_id, quiche::Shutdown::Read, code),
        }
        true
    }

    fn stream_stopped(&mut self, stream_id: u64) -> bool {
        matches!(self.quic.stream_capacity(stream_id), Err(quiche::Error::StreamStopped(_)))
    }

    fn stream_finished(&mut self, stream_id: u64) -> bool {
        self.quic.stream_finished(stream_id)
    }

    fn send_datagram(&mut self, datagram: &[u8]) -> Result<(), StreamError> {
        match &mut self.carrier {
            Carrier::WebTransport(wt) => wt.send_datagram(self.quic, datagram),
            Carrier::Raw(_) => raw::send_datagram(self.quic, datagram),
        }
    }

    fn recv_datagram(&mut self) -> Option<Vec<u8>> {
        match &mut self.carrier {
            Carrier::WebTransport(wt) => wt.recv_datagram(),
            Carrier::Raw(_) => raw::recv_datagram(self.quic),
        }
    }

    fn close_session(&mut self, code: SessionCloseCode, reason: &str) {
        match &mut self.carrier {
            Carrier::WebTransport(wt) => wt.close_session(self.quic, code, reason),
            Carrier::Raw(_) => raw::close_session(self.quic, code, reason),
        }
    }

    #[cfg(feature = "qlog")]
    fn qlog_streamer(&mut self) -> Option<&mut qlog::streamer::QlogStreamer> {
        self.quic.qlog_streamer()
    }
}
