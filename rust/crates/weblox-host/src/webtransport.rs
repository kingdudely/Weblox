//! WebTransport framing helpers.
//!
//! The first byte of a `RbxTransport` datagram is the quarter-stream id of the
//! CONNECT stream, which is 0 for the join stream.  A non-zero prefix belongs
//! to a different stream, and a datagram shorter than prefix + header cannot
//! be an RbxTransport packet.  This matches `weblox_wt_datagram_payload()`.

/// Strip the quarter-stream prefix, or return `None` for a foreign stream.
pub fn datagram_payload(data: &[u8]) -> Option<&[u8]> {
    if data.len() < 2 || data[0] != 0 {
        return None;
    }
    Some(&data[1..])
}

/// Mirrors `weblox_wt_datagram_selftest()` in `src/webtransport.c`.
pub fn datagram_selftest() -> bool {
    let framed = [0x00, 0x05, 0x00, 0x01];
    let wrong = [0x01, 0x05];

    match datagram_payload(&framed) {
        Some(p) if p == [0x05, 0x00, 0x01] => {}
        _ => return false,
    }
    if datagram_payload(&wrong).is_some() {
        return false;
    }
    if datagram_payload(&framed[..1]).is_some() {
        return false;
    }
    if datagram_payload(&[]).is_some() {
        return false;
    }
    true
}
