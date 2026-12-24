//! Tether signaling server: a presence directory and SDP/ICE relay. It never
//! carries media — WebRTC's DTLS gives the media path end-to-end encryption;
//! this server only introduces peers.

pub mod identity;
pub mod protocol;
pub mod server;
pub mod turn;

/// WebSocket liveness timing for one side of a signaling connection. A peer
/// that slept, changed networks or lost its NAT mapping leaves a socket that
/// looks open forever; pinging, and giving up on silence, is what finds out.
#[derive(Debug, Clone, Copy)]
pub struct Keepalive {
    /// Send a ping this often. The other side's WebSocket library answers.
    pub ping: std::time::Duration,
    /// Give the connection up when nothing at all arrived for this long.
    pub silence: std::time::Duration,
}
