//! A MoQ session that is the whole QUIC connection (native QUIC, draft-ietf-moq-transport-18 §3.1.4).

use moq_core::transport::{StreamError, StreamIds};
use moq_core::wire::{ResetCode, SessionCloseCode};

fn error(e: quiche::Error) -> StreamError {
    match e {
        quiche::Error::Done | quiche::Error::StreamLimit => StreamError::Done,
        quiche::Error::StreamReset(c) => StreamError::StreamReset(c),
        quiche::Error::StreamStopped(c) => StreamError::StreamStopped(c),
        // collected after its FIN was read
        quiche::Error::InvalidStreamState(_) => StreamError::Fin,
        e => {
            log::debug!("transport failed: {e:?}");
            StreamError::Failed
        }
    }
}

pub(super) fn readable_streams(quic: &quiche::Connection) -> Vec<u64> {
    quic.readable().collect()
}

pub(super) fn recv_stream(quic: &mut quiche::Connection, stream_id: u64, buf: &mut [u8]) -> Result<usize, StreamError> {
    match quic.stream_recv(stream_id, buf) {
        Ok((0, true)) => Err(StreamError::Fin),
        Ok((n, _)) => Ok(n),
        Err(e) => Err(error(e)),
    }
}

pub(super) fn send_stream(quic: &mut quiche::Connection, stream_id: u64, data: &[u8], fin: bool) -> Result<usize, StreamError> {
    match quic.stream_send(stream_id, data, fin) {
        Err(quiche::Error::InvalidStreamState(id)) => Err(StreamError::InvalidStreamState(id)),
        sent => sent.map_err(error),
    }
}

pub(super) fn send_stream_if_capacity(quic: &mut quiche::Connection, stream_id: u64, data: &[u8], fin: bool) -> Result<usize, StreamError> {
    // a stream not opened yet has its initial credit
    if quic.stream_capacity(stream_id).is_ok_and(|capacity| capacity < data.len()) {
        return Err(StreamError::InsufficientCapacity);
    }
    send_stream(quic, stream_id, data, fin)
}

/// The stream opens with its first write.
pub(super) fn open_stream(quic: &quiche::Connection, streams: &mut StreamIds, bidi: bool) -> Result<u64, StreamError> {
    let left = if bidi { quic.peer_streams_left_bidi() } else { quic.peer_streams_left_uni() };
    // as WebTransport reports the peer's stream limit
    if left == 0 {
        return Err(StreamError::InsufficientCapacity);
    }
    Ok(streams.next(bidi))
}

pub(super) fn shutdown_stream(quic: &mut quiche::Connection, stream_id: u64, direction: quiche::Shutdown, code: ResetCode) {
    quic.stream_shutdown(stream_id, direction, code.into()).ok();
}

pub(super) fn send_datagram(quic: &mut quiche::Connection, datagram: &[u8]) -> Result<(), StreamError> {
    match quic.dgram_send(datagram) {
        Err(quiche::Error::BufferTooShort) => Err(StreamError::Done),
        // the peer takes no datagrams
        Err(quiche::Error::InvalidState) => Err(StreamError::Failed),
        sent => sent.map_err(error),
    }
}

pub(super) fn recv_datagram(quic: &mut quiche::Connection) -> Option<Vec<u8>> {
    let mut datagram = vec![0; quic.dgram_recv_front_len()?];
    let len = quic.dgram_recv(&mut datagram).ok()?;
    datagram.truncate(len);
    Some(datagram)
}

/// With CONNECTION_CLOSE, the session is the connection (draft-ietf-moq-transport-18 §3.5).
pub(super) fn close_session(quic: &mut quiche::Connection, code: SessionCloseCode, reason: &str) {
    quic.close(true, u32::from(code).into(), reason.as_bytes()).ok();
}
