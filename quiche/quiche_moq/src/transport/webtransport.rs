//! A MoQ session on a WebTransport session.

use moq_core::transport::StreamError;
use moq_core::wire::{ResetCode, SessionCloseCode};
use quiche::h3;
use quiche_webtransport as wt;

pub(super) struct Carrier<'a> {
    pub session_id: u64,
    pub wt: &'a mut wt::Connection,
    pub h3: &'a mut h3::Connection,
}

fn error(e: wt::Error) -> StreamError {
    match e {
        wt::Error::Done => StreamError::Done,
        wt::Error::Fin => StreamError::Fin,
        // Stream already removed after a prior Fin — same "nothing more to read" outcome.
        wt::Error::NoStreamState => StreamError::Fin,
        wt::Error::StreamReset(c) => StreamError::StreamReset(c),
        wt::Error::StreamStopped(c) => StreamError::StreamStopped(c),
        wt::Error::InsufficientCapacity => StreamError::InsufficientCapacity,
        wt::Error::InvalidStreamState(c) => StreamError::InvalidStreamState(c),
        wt::Error::MissingSessionID | wt::Error::InvalidHeaders(_) | wt::Error::InvalidCapsule(_) | wt::Error::Transport(_) => {
            log::debug!("transport failed: {e:?}");
            StreamError::Failed
        }
    }
}

impl Carrier<'_> {
    /// Drives h3 and WebTransport, before the session reads what arrived.
    pub fn poll(&mut self, quic: &mut quiche::Connection) {
        self.wt.poll_h3(self.h3, quic);
        self.wt.poll(self.h3, quic);
    }

    pub fn readable_streams(&self) -> Vec<u64> {
        self.wt.readable_streams(self.session_id).to_vec()
    }

    pub fn recv_stream(&mut self, quic: &mut quiche::Connection, stream_id: u64, buf: &mut [u8]) -> Result<usize, StreamError> {
        self.wt.recv_stream(stream_id, self.session_id, self.h3, quic, buf).map_err(error)
    }

    pub fn send_stream(&mut self, quic: &mut quiche::Connection, stream_id: u64, data: &[u8], fin: bool) -> Result<usize, StreamError> {
        self.wt.stream_send(stream_id, self.h3, quic, data, fin).map_err(error)
    }

    pub fn send_stream_if_capacity(&mut self, quic: &mut quiche::Connection, stream_id: u64, data: &[u8], fin: bool) -> Result<usize, StreamError> {
        self.wt.stream_send_if_capacity(stream_id, self.h3, quic, data, fin).map(|()| data.len()).map_err(error)
    }

    pub fn open_stream(&mut self, quic: &mut quiche::Connection, bidi: bool) -> Result<u64, StreamError> {
        self.wt.open_stream(self.session_id, self.h3, quic, bidi).map_err(error)
    }

    /// Through h3, which then frees the stream's H3 state.
    pub fn reset_stream(&mut self, quic: &mut quiche::Connection, stream_id: u64, code: ResetCode) {
        self.wt.shutdown_stream(stream_id, quiche::Shutdown::Write, code.to_u32(), self.h3, quic).ok();
        self.wt.stream_send_ended(stream_id);
    }

    pub fn stop_sending(&mut self, quic: &mut quiche::Connection, stream_id: u64, code: ResetCode) {
        self.wt.shutdown_stream(stream_id, quiche::Shutdown::Read, code.to_u32(), self.h3, quic).ok();
        self.wt.stream_recv_ended(stream_id);
    }

    pub fn send_datagram(&mut self, quic: &mut quiche::Connection, datagram: &[u8]) -> Result<(), StreamError> {
        // the peer takes no datagrams
        if !self.h3.dgram_enabled_by_peer(quic) {
            return Err(StreamError::Failed);
        }
        self.wt.send_datagram(self.session_id, quic, datagram).map_err(error)
    }

    pub fn recv_datagram(&mut self) -> Option<Vec<u8>> {
        self.wt.recv_datagram(self.session_id)
    }

    pub fn close_session(&mut self, quic: &mut quiche::Connection, code: SessionCloseCode, reason: &str) {
        self.wt.close_session(self.session_id, code.into(), reason, quic, self.h3).ok();
    }
}
