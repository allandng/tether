//! WebRTC host session: register with the signal server, answer offers,
//! bridge the data channels onto the same `ServerState` the LAN transport
//! uses.
//!
//! Channel layout (mirrors controller/src/webrtc.ts):
//!   "tether-ctl"   reliable + ordered    Hello, Resolution, InputEvent
//!   "tether-media" reliable + ordered    FrameData, chunked (see below)
//!   "tether-bulk"  reliable + ordered    clipboard and files, chunked
//!
//! An offer replaces the same controller's earlier session, and the oldest
//! one once `--max-controllers` is reached: a reconnecting controller gets in
//! immediately instead of waiting out ICE disconnect timers. (Within one
//! secret this allows takeover — logged in deferred.md.)
//!
//! Signaling only introduces peers. Established sessions outlive the
//! connection to the signal server, which reconnects behind them.

use std::sync::{Arc, OnceLock};
use std::time::Duration;

use anyhow::Context;
use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use tether_protocol::{
    ClipboardData, Decoded, Displays, FrameData, HOST_BUSY, Message, Resolution, SESSION_REPLACED,
    SessionEnded,
};
use tether_signal::Keepalive;
use tether_signal::protocol::{
    Caps, ClientMessage, ErrorCode, IceServer as ServerIceServer, ServerMessage,
};
use tokio::sync::{Mutex, mpsc, watch};
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tracing::{debug, info, warn};
use webrtc::api::APIBuilder;
use webrtc::data_channel::RTCDataChannel;
use webrtc::ice_transport::ice_candidate::RTCIceCandidateInit;
use webrtc::ice_transport::ice_server::RTCIceServer;
use webrtc::peer_connection::RTCPeerConnection;
use webrtc::peer_connection::configuration::RTCConfiguration;
use webrtc::peer_connection::sdp::session_description::RTCSessionDescription;

use crate::adaptive::{BitrateController, HIGH_WATER};
use crate::audio::AudioFeed;
use crate::files::{FileTransfers, is_file_message};
use crate::input::InjectCommand;
use crate::server::ServerState;
use crate::session::validate_controller_hello;
use webrtc::api::interceptor_registry::register_default_interceptors;
use webrtc::api::media_engine::{MIME_TYPE_OPUS, MediaEngine};
use webrtc::interceptor::registry::Registry;
use webrtc::media::Sample;
use webrtc::peer_connection::peer_connection_state::RTCPeerConnectionState;
use webrtc::rtp_transceiver::rtp_codec::RTCRtpCodecCapability;
use webrtc::track::track_local::TrackLocal;
use webrtc::track::track_local::track_local_static_sample::TrackLocalStaticSample;

// ---------------------------------------------------------------------------
// Frame chunking — byte-identical to controller/src/chunks.ts:
//   [ u32 LE frame_seq ][ u16 LE chunk_idx ][ u16 LE chunk_count ][ slice ]
// over slices of the complete tether wire message.

// 16 KiB per message is the safe interop bound for data channels (and
// webrtc-rs silently drops inbound messages at its 64 KiB buffer boundary).
pub const CHUNK_PAYLOAD: usize = 16 * 1024 - 8;
const CHUNK_HEADER: usize = 8;

/// Whole-phase deadline for a peer to authenticate after acquiring a controller
/// permit. Generous because first-time pairing waits on a human typing a code,
/// but bounded so a peer that knows the signal secret can't grab the (default
/// single) controller slot and then never authenticate — without this it would
/// hold the slot until ICE/DTLS times out on its own, denying real controllers.
const AUTH_PHASE_TIMEOUT: Duration = Duration::from_secs(90);

pub fn chunk_frame(frame_seq: u32, wire: &[u8]) -> Vec<Bytes> {
    let count = wire.len().div_ceil(CHUNK_PAYLOAD).max(1);
    let mut chunks = Vec::with_capacity(count);
    for idx in 0..count {
        let slice =
            &wire[idx * CHUNK_PAYLOAD..(idx * CHUNK_PAYLOAD + CHUNK_PAYLOAD).min(wire.len())];
        let mut chunk = Vec::with_capacity(CHUNK_HEADER + slice.len());
        chunk.extend_from_slice(&frame_seq.to_le_bytes());
        chunk.extend_from_slice(&(idx as u16).to_le_bytes());
        chunk.extend_from_slice(&(count as u16).to_le_bytes());
        chunk.extend_from_slice(slice);
        chunks.push(Bytes::from(chunk));
    }
    chunks
}

/// Latest-wins reassembler (the host only sends in Phase 2; this lives here
/// for symmetry, the e2e test, and the future host-receives path).
#[derive(Default)]
pub struct FrameReassembler {
    seq: Option<u32>,
    count: usize,
    received: usize,
    parts: Vec<Option<Bytes>>,
}

impl FrameReassembler {
    pub fn on_chunk(&mut self, bytes: &[u8]) -> Option<Bytes> {
        if bytes.len() < CHUNK_HEADER {
            return None;
        }
        let seq = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        let idx = u16::from_le_bytes([bytes[4], bytes[5]]) as usize;
        let count = u16::from_le_bytes([bytes[6], bytes[7]]) as usize;
        if count == 0 || idx >= count {
            return None;
        }
        if self.seq != Some(seq) {
            if let Some(current) = self.seq
                && seq_older(seq, current)
            {
                return None;
            }
            self.seq = Some(seq);
            self.count = count;
            self.received = 0;
            self.parts = vec![None; count];
        }
        if count != self.count || self.parts[idx].is_some() {
            return None;
        }
        self.parts[idx] = Some(Bytes::copy_from_slice(&bytes[CHUNK_HEADER..]));
        self.received += 1;
        if self.received < self.count {
            return None;
        }
        let mut wire =
            Vec::with_capacity(self.parts.iter().map(|p| p.as_ref().unwrap().len()).sum());
        for part in self.parts.drain(..) {
            wire.extend_from_slice(&part.unwrap());
        }
        self.seq = None;
        Some(Bytes::from(wire))
    }
}

fn seq_older(a: u32, b: u32) -> bool {
    b.wrapping_sub(a) < 0x8000_0000
}

// ---------------------------------------------------------------------------
// Signal client + peer session

#[derive(Debug, Clone)]
pub struct RtcConfig {
    /// ws:// or wss:// URL of the signal server's /ws endpoint.
    pub signal_url: String,
    pub secret: String,
    pub device_id: String,
    pub device_name: String,
    pub stun: Vec<String>,
    /// Ed25519 seed for this host's signal-directory identity, derived from
    /// `host.key` (see `PairingAuth::signal_identity_seed`). The server pins
    /// `device_id -> pubkey` on first use, so nobody else past the shared
    /// secret can claim this id and evict us.
    pub identity_seed: [u8; 32],
    pub keepalive: Keepalive,
}

/// Prove possession of this host's identity key over the server's per-connection
/// nonce. Returns `(pubkey_hex, sig_hex)` for the `Register` message.
fn sign_registration(seed: &[u8; 32], nonce: &str, device_id: &str) -> (String, String) {
    use ed25519_dalek::{Signer, SigningKey};
    let key = SigningKey::from_bytes(seed);
    let sig = key.sign(&tether_signal::identity::register_payload(nonce, device_id));
    (
        hex::encode(key.verifying_key().to_bytes()),
        hex::encode(sig.to_bytes()),
    )
}

/// Register as a host and serve WebRTC sessions until shutdown is signalled.
/// Reconnects to the signal server with backoff; peers already connected keep
/// streaming meanwhile.
pub async fn run_host(
    config: RtcConfig,
    state: ServerState,
    mut shutdown: watch::Receiver<bool>,
) -> anyhow::Result<()> {
    let mut peers = Peers::default();
    let result = serve_offers(&config, &state, &mut peers, &mut shutdown).await;
    peers.end_all().await;
    result
}

async fn serve_offers(
    config: &RtcConfig,
    state: &ServerState,
    peers: &mut Peers,
    shutdown: &mut watch::Receiver<bool>,
) -> anyhow::Result<()> {
    let mut backoff = Duration::from_secs(1);
    loop {
        if *shutdown.borrow() {
            return Ok(());
        }
        let started = tokio::time::Instant::now();
        match signal_session(config, state, peers, shutdown).await {
            Ok(()) => info!("signal connection closed, reconnecting"),
            Err(e) => warn!(error = %e, "signal connection failed"),
        }
        if *shutdown.borrow() {
            return Ok(());
        }
        // A session that survived a while means the server was healthy.
        if started.elapsed() > Duration::from_secs(10) {
            backoff = Duration::from_secs(1);
        }
        tokio::select! {
            _ = tokio::time::sleep(backoff) => {}
            _ = shutdown.changed() => return Ok(()),
        }
        backoff = (backoff * 2).min(Duration::from_secs(30));
    }
}

/// How often to ping the signal server, and how long it may stay silent before
/// the connection is given up for dead. A sleeping laptop, a changed network or
/// a NAT dropping the mapping all leave a socket that looks open and never
/// delivers another offer; nothing else would notice.
pub const SIGNAL_KEEPALIVE: Keepalive = Keepalive {
    ping: Duration::from_secs(20),
    silence: Duration::from_secs(60),
};
const SIGNAL_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

/// Close a peer connection, but don't wait forever: webrtc-rs resets each data
/// channel through the same bounded queue as unsent data, so with video queued
/// for a peer that has gone, `close` blocks. For the same reason a `send` can,
/// so whatever sends on a peer must also stop when its session is over.
async fn close_peer(pc: &RTCPeerConnection) {
    const LIMIT: Duration = Duration::from_secs(2);
    if tokio::time::timeout(LIMIT, pc.close()).await.is_ok() {
        return;
    }
    // `close` can't be retried; do the steps it didn't reach, or the
    // connection's sockets and tasks would outlive it.
    debug!("peer connection close is stuck; stopping its transports");
    let sctp = pc.sctp();
    let dtls = sctp.transport();
    let _ = tokio::time::timeout(LIMIT, sctp.stop()).await;
    let _ = tokio::time::timeout(LIMIT, dtls.stop()).await;
    let _ = tokio::time::timeout(LIMIT, dtls.ice_transport().stop()).await;
}

/// [`close_peer`] for a task that holds a controller slot, which must not have
/// to wait for it.
fn hang_up(pc: &Arc<RTCPeerConnection>) {
    let pc = Arc::clone(pc);
    tokio::spawn(async move { close_peer(&pc).await });
}

struct ActivePeer {
    controller_id: String,
    pc: Arc<RTCPeerConnection>,
    /// Set true on replace/teardown to force the ctl task to exit — closing the
    /// peer alone doesn't (the ctl task's own dc Arc keeps its input channel
    /// alive), so without this its OwnedSemaphorePermit would leak and reject
    /// the very reconnect the replace exists to enable.
    shutdown_tx: watch::Sender<bool>,
    /// The control channel, once the controller has opened it.
    ctl: CtlSlot,
}

type CtlSlot = Arc<OnceLock<Arc<RTCDataChannel>>>;

/// Tell the controller why the host is about to close its session, and give
/// the message time to get out: closing right after a send discards it, and it
/// queues behind video already sent (up to ~1 MB, seconds on a slow link).
/// Bounded, as the controller may be long gone. Hold no slot across this.
async fn say_goodbye(ctl: &RTCDataChannel, reason: u8) {
    let _ = tokio::time::timeout(Duration::from_secs(10), async {
        let bye = Message::SessionEnded(SessionEnded { reason }).encode();
        if ctl.send(&bye).await.is_ok() {
            while ctl.buffered_amount().await > 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }
    })
    .await;
}

impl ActivePeer {
    fn is_dead(&self) -> bool {
        matches!(
            self.pc.connection_state(),
            RTCPeerConnectionState::Failed | RTCPeerConnectionState::Closed
        )
    }

    async fn end(self) {
        let _ = self.shutdown_tx.send(true); // free its permit promptly
        close_peer(&self.pc).await;
    }

    /// Another controller takes this one's place. The slot is freed at once;
    /// the goodbye happens in the background, so the newcomer doesn't wait.
    fn replace(self) {
        let _ = self.shutdown_tx.send(true);
        tokio::spawn(async move {
            if let Some(ctl) = self.ctl.get() {
                say_goodbye(ctl, SESSION_REPLACED).await;
            }
            close_peer(&self.pc).await;
        });
    }
}

/// The live peer sessions, oldest first. Owned by [`run_host`] rather than by
/// one signaling connection: once a peer is up its media flows directly, so
/// the signal server restarting must not end it.
#[derive(Default)]
struct Peers(Vec<ActivePeer>);

impl Peers {
    /// End whichever sessions must go for `from` to connect.
    fn make_room(&mut self, from: &str, max: usize, slot_free: bool) {
        self.0.retain(|p| !p.is_dead());
        let ids: Vec<&str> = self.0.iter().map(|p| p.controller_id.as_str()).collect();
        if let Some(i) = session_to_replace(&ids, from, max, slot_free) {
            let old = self.0.remove(i);
            info!(old = %old.controller_id, "replacing peer session");
            old.replace();
        }
    }

    fn get(&self, controller_id: &str) -> Option<&ActivePeer> {
        self.0.iter().find(|p| p.controller_id == controller_id)
    }

    async fn end_all(&mut self) {
        for peer in self.0.drain(..) {
            peer.end().await;
        }
    }
}

/// Which of the live sessions (`ids`, oldest first) an offer from `from` ends.
/// A controller always replaces its own earlier session: a reload or reconnect
/// must not wait out ICE timers. Others are left alone until the host is full;
/// then the oldest makes way, which at `--max-controllers 1` means the
/// newcomer takes over.
fn session_to_replace(ids: &[&str], from: &str, max: usize, slot_free: bool) -> Option<usize> {
    if let Some(own) = ids.iter().position(|id| *id == from) {
        return Some(own);
    }
    // LAN sessions hold slots too, so the host can be full below `max` peers.
    let full = ids.len() >= max || !slot_free;
    (full && !ids.is_empty()).then_some(0)
}

async fn signal_session(
    config: &RtcConfig,
    state: &ServerState,
    peers: &mut Peers,
    shutdown: &mut watch::Receiver<bool>,
) -> anyhow::Result<()> {
    let (ws, _) = tokio::time::timeout(
        SIGNAL_CONNECT_TIMEOUT,
        tokio_tungstenite::connect_async(&config.signal_url),
    )
    .await
    .context("connecting to signal server timed out")?
    .context("connecting to signal server")?;
    let (mut ws_sink, mut ws_stream) = ws.split();

    // Writer task: peer-connection callbacks queue messages here. It also
    // pings, so there is always something for the server to answer.
    let (signal_tx, mut signal_rx) = mpsc::unbounded_channel::<ClientMessage>();
    let keepalive = config.keepalive;
    let writer = tokio::spawn(async move {
        let mut ping = tokio::time::interval(keepalive.ping);
        ping.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            let frame = tokio::select! {
                msg = signal_rx.recv() => {
                    let Some(msg) = msg else { break };
                    let Ok(json) = serde_json::to_string(&msg) else {
                        continue;
                    };
                    WsMessage::Text(json.into())
                }
                _ = ping.tick() => WsMessage::Ping(Bytes::new()),
            };
            if ws_sink.send(frame).await.is_err() {
                break;
            }
        }
    });

    // Registration waits for the server's Challenge — we can't sign a nonce we
    // haven't been given yet. See ServerMessage::Challenge below.

    // ICE servers (STUN + ephemeral TURN) supplied by the signal server on
    // Registered; defaults to the local STUN config until then.
    let mut ice_servers: Vec<RTCIceServer> = to_rtc_ice(&[], config);

    let result = async {
        loop {
            let msg = tokio::select! {
                m = tokio::time::timeout(keepalive.silence, ws_stream.next()) => {
                    m.map_err(|_| anyhow::anyhow!("signal server went silent"))?
                }
                _ = shutdown.changed() => {
                    if *shutdown.borrow() {
                        info!("shutdown signalled, closing webrtc session");
                        return Ok(());
                    }
                    continue;
                }
            };
            let Some(msg) = msg else { break };
            let msg = msg.context("signal stream error")?;
            let WsMessage::Text(text) = msg else {
                if matches!(msg, WsMessage::Close(_)) {
                    return Ok(());
                }
                continue;
            };
            let parsed: ServerMessage = match serde_json::from_str(&text) {
                Ok(m) => m,
                Err(e) => {
                    warn!(error = %e, "unparseable signal message");
                    continue;
                }
            };
            match parsed {
                ServerMessage::Challenge { nonce } => {
                    let (pubkey, sig) =
                        sign_registration(&config.identity_seed, &nonce, &config.device_id);
                    signal_tx.send(ClientMessage::Register {
                        device_id: config.device_id.clone(),
                        name: config.device_name.clone(),
                        caps: Caps {
                            can_host: true,
                            can_control: true,
                        },
                        auth: config.secret.clone(),
                        pubkey: Some(pubkey),
                        sig: Some(sig),
                        os: tether_protocol::host_os::name().into(),
                    })?;
                }
                ServerMessage::Registered {
                    ice_servers: servers,
                } => {
                    info!(
                        device_id = %config.device_id,
                        ice = servers.len(),
                        "registered with signal server"
                    );
                    ice_servers = to_rtc_ice(&servers, config);
                }
                ServerMessage::Offer { from, sdp } => {
                    info!(%from, "received offer, starting peer session");
                    let slot_free = state.controller_slots.available_permits() > 0;
                    peers.make_room(&from, state.max_controllers, slot_free);
                    let (shutdown_tx, shutdown_rx) = watch::channel(false);
                    let ctl = CtlSlot::default();
                    let ice = ice_servers.clone();
                    let session = PeerSession {
                        from: from.clone(),
                        shutdown: shutdown_rx,
                        ctl: Arc::clone(&ctl),
                    };
                    match answer_offer(state, &signal_tx, session, sdp, ice).await {
                        Ok(pc) => peers.0.push(ActivePeer {
                            controller_id: from,
                            pc,
                            shutdown_tx,
                            ctl,
                        }),
                        Err(e) => warn!(error = %e, "failed to answer offer"),
                    }
                }
                ServerMessage::Ice { from, candidate } => match peers.get(&from) {
                    Some(peer) => match serde_json::from_str::<RTCIceCandidateInit>(&candidate) {
                        Ok(init) => {
                            if let Err(e) = peer.pc.add_ice_candidate(init).await {
                                debug!(error = %e, "add_ice_candidate failed");
                            }
                        }
                        Err(e) => debug!(error = %e, "bad ice candidate json"),
                    },
                    None => debug!(%from, "ice for unknown peer, dropping"),
                },
                ServerMessage::Error { code, message } => {
                    if code == ErrorCode::Replaced {
                        anyhow::bail!("another tetherd registered this device id: {message}");
                    }
                    // An identity refusal will not fix itself by retrying, and
                    // the reconnect loop would otherwise hammer the server
                    // forever with the same rejected key. Say what to do.
                    if matches!(
                        code,
                        ErrorCode::IdentityMismatch
                            | ErrorCode::IdentityRequired
                            | ErrorCode::BadIdentity
                    ) {
                        anyhow::bail!(
                            "signal server refused this host's identity ({code:?}): {message}. \
                             The device id is pinned to a different host.key — either pick a \
                             different --device-id, or remove this id from the server's \
                             --identity-store if you really did replace the host."
                        );
                    }
                    warn!(?code, %message, "signal server error");
                }
                ServerMessage::Peers { .. } | ServerMessage::Answer { .. } => {}
            }
        }
        Ok(())
    }
    .await;

    writer.abort();
    result
}

/// Convert signal-server ICE entries to webrtc-rs `RTCIceServer`s, falling back
/// to the host's local STUN config when the server advertised none.
fn to_rtc_ice(servers: &[ServerIceServer], config: &RtcConfig) -> Vec<RTCIceServer> {
    if servers.is_empty() {
        return vec![RTCIceServer {
            urls: config.stun.clone(),
            ..Default::default()
        }];
    }
    servers
        .iter()
        .map(|s| RTCIceServer {
            urls: s.urls.clone(),
            username: s.username.clone().unwrap_or_default(),
            credential: s.credential.clone().unwrap_or_default(),
        })
        .collect()
}

/// The session side of an [`ActivePeer`].
struct PeerSession {
    from: String,
    shutdown: watch::Receiver<bool>,
    ctl: CtlSlot,
}

async fn answer_offer(
    state: &ServerState,
    signal_tx: &mpsc::UnboundedSender<ClientMessage>,
    session: PeerSession,
    offer_sdp: String,
    ice_servers: Vec<RTCIceServer>,
) -> anyhow::Result<Arc<RTCPeerConnection>> {
    let PeerSession {
        from,
        shutdown,
        ctl,
    } = session;
    // Opus is registered even without --audio so that an offer carrying an
    // audio m-line (any current controller) negotiates cleanly either way.
    let mut media = MediaEngine::default();
    media.register_default_codecs()?;
    let registry = register_default_interceptors(Registry::new(), &mut media)?;
    let api = APIBuilder::new()
        .with_media_engine(media)
        .with_interceptor_registry(registry)
        .build();
    let pc = Arc::new(
        api.new_peer_connection(RTCConfiguration {
            ice_servers,
            ..Default::default()
        })
        .await?,
    );

    // Trickle our candidates to the controller.
    {
        let signal_tx = signal_tx.clone();
        let target = from.clone();
        pc.on_ice_candidate(Box::new(move |candidate| {
            let signal_tx = signal_tx.clone();
            let target = target.clone();
            Box::pin(async move {
                if let Some(c) = candidate
                    && let Ok(init) = c.to_json()
                    && let Ok(json) = serde_json::to_string(&init)
                {
                    let _ = signal_tx.send(ClientMessage::Ice {
                        target,
                        candidate: json,
                    });
                }
            })
        }));
    }

    // The controller creates all channels; wire them up as they arrive. The
    // media + bulk pumps must NOT stream until the ctl channel authenticates,
    // or an unpaired peer that merely knows the signal secret could open
    // tether-media/tether-bulk and receive the screen / read-write the
    // clipboard without ever passing the auth gate. `authed` is the shared
    // gate: the ctl channel flips it true on success; dropping the sender
    // (auth failure / ctl never opens) makes the other pumps bail.
    let (authed_tx, authed_rx) = watch::channel(false);
    let audio_authed = authed_rx.clone();

    // A controller that goes away (tab closed, Back, network gone) leaves no
    // trace on the ctl channel — its close never reaches us — only in the
    // peer connection failing once ICE gives up. Without this the session
    // would hold its controller slot (shared with LAN) until the next offer
    // or a restart.
    let (gone_tx, gone_rx) = watch::channel(false);
    pc.on_peer_connection_state_change(Box::new(move |s| {
        if matches!(
            s,
            RTCPeerConnectionState::Failed | RTCPeerConnectionState::Closed
        ) {
            let _ = gone_tx.send(true);
        }
        Box::pin(async {})
    }));

    {
        let state = state.clone();
        let pc_for_dc = Arc::clone(&pc);
        // the controller's signal device id, for the file-transfer audit log
        let peer_label = from.clone();
        let mut authed_tx = Some(authed_tx);
        let mut ctl_shutdown = Some(shutdown);
        pc.on_data_channel(Box::new(move |dc: Arc<RTCDataChannel>| {
            let state = state.clone();
            let pc_for_dc = Arc::clone(&pc_for_dc);
            let peer = peer_label.clone();
            let ctl_authed_tx = authed_tx.take(); // moved to the (single) ctl channel
            let ctl_shutdown = ctl_shutdown.take();
            let authed_rx = authed_rx.clone();
            let gone = gone_rx.clone();
            if dc.label() == "tether-ctl" {
                let _ = ctl.set(Arc::clone(&dc));
            }
            Box::pin(async move {
                debug!(label = %dc.label(), "data channel announced");
                match dc.label() {
                    "tether-ctl" => wire_ctl_channel(
                        dc,
                        state,
                        pc_for_dc.clone(),
                        ctl_authed_tx,
                        ctl_shutdown,
                        gone,
                    ),
                    "tether-media" => wire_media_channel(dc, state.clone(), authed_rx),
                    "tether-bulk" => wire_bulk_channel(dc, state, authed_rx, peer),
                    other => debug!(label = %other, "ignoring unexpected data channel"),
                }
            })
        }));
    }

    // System audio (Phase 10): only if this host has it AND the offer has an
    // audio m-line to answer on — an older controller's offer doesn't, and
    // a track then would need a renegotiation it can't do. Attached before
    // the offer is applied (see attach_audio).
    match (&state.audio, offer_wants_audio(&offer_sdp)) {
        (Some(feed), true) => attach_audio(&pc, feed.clone(), audio_authed).await?,
        (Some(_), false) => {
            info!("controller offered no audio m-line (older controller); no audio")
        }
        _ => {}
    }
    pc.set_remote_description(RTCSessionDescription::offer(offer_sdp)?)
        .await?;
    let answer = pc.create_answer(None).await?;
    pc.set_local_description(answer.clone()).await?;
    signal_tx.send(ClientMessage::Answer {
        target: from,
        sdp: answer.sdp,
    })?;
    Ok(pc)
}

/// Does this SDP offer have an audio section the host can send on?
pub fn offer_wants_audio(sdp: &str) -> bool {
    sdp.lines().any(|l| l.starts_with("m=audio"))
}

/// Add an Opus track and pump the shared audio feed into it — but only once
/// the ctl channel has authenticated this peer, exactly like the media and
/// bulk pumps. Ends when the peer connection goes away.
async fn attach_audio(
    pc: &Arc<RTCPeerConnection>,
    feed: AudioFeed,
    mut authed: watch::Receiver<bool>,
) -> anyhow::Result<()> {
    let track = Arc::new(TrackLocalStaticSample::new(
        RTCRtpCodecCapability {
            mime_type: MIME_TYPE_OPUS.to_owned(),
            clock_rate: crate::audio::SAMPLE_RATE,
            channels: crate::audio::CHANNELS as u16,
            ..Default::default()
        },
        "audio".to_owned(),
        "tether".to_owned(),
    ));
    // Must run *before* the offer is applied: set_remote_description then
    // matches the offer's recvonly audio section to this local send
    // transceiver (by kind and direction). Added afterwards, the track would
    // get a new transceiver the answer never negotiates, and the transceiver
    // the offer created can't take a track (webrtc-rs gives it no send
    // encoding), so the audio would go nowhere.
    let sender = pc
        .add_track(Arc::clone(&track) as Arc<dyn TrackLocal + Send + Sync>)
        .await
        .context("adding the audio track")?;
    // Drain RTCP so the interceptors (NACK, reports) keep working.
    tokio::spawn(async move {
        let mut buf = vec![0u8; 1500];
        while sender.read(&mut buf).await.is_ok() {}
    });
    let pc = Arc::downgrade(pc);
    tokio::spawn(async move {
        if !await_authed(&mut authed).await {
            return;
        }
        info!("streaming system audio to controller");
        let mut packets = feed.subscribe();
        loop {
            let data = match packets.recv().await {
                Ok(p) => p,
                Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                    debug!(skipped = n, "audio pump behind; skipping packets");
                    continue;
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
            };
            let alive = pc.upgrade().is_some_and(|pc| {
                !matches!(
                    pc.connection_state(),
                    RTCPeerConnectionState::Closed | RTCPeerConnectionState::Failed
                )
            });
            // or displaced, and only still connected to be told so
            if !alive || !session_live(&authed) {
                return;
            }
            let sample = Sample {
                data,
                duration: crate::audio::FRAME_DURATION,
                ..Default::default()
            };
            if track.write_sample(&sample).await.is_err() {
                return;
            }
        }
    });
    Ok(())
}

/// Derive the pairing channel binding from the negotiated DTLS fingerprints,
/// read from this peer's local + remote SDP. Under an honest connection both
/// ends compute the same value; a relay that swaps fingerprints to MITM yields
/// different values on each side, so the channel-bound pairing proof fails.
async fn dtls_channel_binding(pc: &RTCPeerConnection) -> [u8; 32] {
    let local = pc
        .local_description()
        .await
        .and_then(|d| sdp_fingerprint(&d.sdp));
    let remote = pc
        .remote_description()
        .await
        .and_then(|d| sdp_fingerprint(&d.sdp));
    match (local, remote) {
        (Some(l), Some(r)) => crate::auth::channel_binding(&l, &r),
        // If a fingerprint is somehow missing, fall back to a fixed binding;
        // pairing still requires the code but loses MITM resistance — logged.
        _ => {
            warn!("missing DTLS fingerprint; pairing MITM resistance degraded");
            crate::auth::channel_binding("tether-no-fp", "tether-no-fp")
        }
    }
}

/// Extract the `a=fingerprint:` value from an SDP (first occurrence).
fn sdp_fingerprint(sdp: &str) -> Option<String> {
    sdp.lines()
        .find_map(|l| l.trim().strip_prefix("a=fingerprint:"))
        .map(|v| v.to_owned())
}

/// Run the auth gate over the WebRTC ctl channel. Returns true if authenticated.
async fn run_auth_gate(
    dc: &Arc<RTCDataChannel>,
    in_rx: &mut mpsc::Receiver<Bytes>,
    state: &ServerState,
    binding: &[u8; 32],
) -> bool {
    loop {
        let Some(bytes) = in_rx.recv().await else {
            return false;
        };
        let msg = match Message::decode(&bytes) {
            Ok(Decoded::Message { message, .. }) => message,
            _ => continue,
        };
        let (response, decision) = {
            let mut auth = state.auth.lock().await;
            crate::session::handle_auth_message(
                &mut auth,
                state.auth_policy,
                &msg,
                binding,
                crate::auth::now_unix(),
            )
        };
        if let Some(resp) = response
            && dc.send(&resp.encode()).await.is_err()
        {
            return false;
        }
        match decision {
            crate::session::AuthDecision::Proceed => return true,
            crate::session::AuthDecision::Reject => return false,
            crate::session::AuthDecision::Continue => {}
        }
    }
}

/// Control channel: Hello handshake, device auth, Resolution, input events.
/// `authed_tx` gates the media/bulk pumps — flipped true once authenticated;
/// dropped (without sending) on any failure so those pumps bail and never
/// stream to an unauthenticated peer. Auth failure tears down the whole peer
/// connection, not just this channel.
fn wire_ctl_channel(
    dc: Arc<RTCDataChannel>,
    state: ServerState,
    pc: Arc<RTCPeerConnection>,
    authed_tx: Option<watch::Sender<bool>>,
    shutdown: Option<watch::Receiver<bool>>,
    gone: watch::Receiver<bool>,
) {
    let (in_tx, mut in_rx) = mpsc::channel::<Bytes>(256);
    dc.on_message(Box::new(move |msg| {
        let in_tx = in_tx.clone();
        Box::pin(async move {
            let _ = in_tx.send(msg.data).await;
        })
    }));

    tokio::spawn(async move {
        // Handshake: the controller speaks first, and only after the channel
        // opens, so replies are safe to send from here on. Any early return
        // drops authed_tx, signalling the media/bulk pumps to bail.
        let Some(first) = in_rx.recv().await else {
            return;
        };
        let hello = match Message::decode(&first) {
            Ok(Decoded::Message {
                message: Message::Hello(h),
                ..
            }) => h,
            other => {
                warn!(?other, "expected Hello on ctl channel");
                hang_up(&pc);
                return;
            }
        };
        if let Err(reason) = validate_controller_hello(&hello) {
            warn!(%reason, "rejecting controller");
            hang_up(&pc);
            return;
        }
        if dc.send(&state.hello().encode()).await.is_err() {
            return;
        }

        // Acquire a controller permit (shared with the LAN transport, capped at
        // --max-controllers) BEFORE the auth gate, so an over-cap peer is
        // refused without consuming a one-time pairing code or persisting a
        // token — matching the LAN path, which acquires at accept time. The
        // OwnedSemaphorePermit releases on every exit path (incl. panic).
        let _permit = match Arc::clone(&state.controller_slots).try_acquire_owned() {
            Ok(p) => p,
            Err(_) => {
                warn!("rejecting webrtc controller: controller slots full");
                say_goodbye(&dc, HOST_BUSY).await;
                hang_up(&pc);
                return;
            }
        };

        // Device-pairing / token auth gate, bound to the DTLS fingerprints so a
        // malicious signal relay can't MITM the pairing. Bounded by a deadline
        // so an unauthenticating peer can't hold the controller slot forever.
        let binding = dtls_channel_binding(&pc).await;
        let mut shutdown = shutdown;
        let mut gone = Some(gone);
        // A controller reloading its page at the pairing prompt is replaced or
        // gone long before the deadline; its slot must be free for the retry.
        let authed = tokio::select! {
            ok = run_auth_gate(&dc, &mut in_rx, &state, &binding) => ok,
            _ = tokio::time::sleep(AUTH_PHASE_TIMEOUT) => {
                warn!("webrtc controller did not authenticate within the deadline");
                false
            }
            // replaced or torn down: whoever signalled closes the connection
            _ = wait_shutdown(&mut shutdown) => return,
            _ = wait_shutdown(&mut gone) => false,
        };
        if !authed {
            // Tear down the ENTIRE peer connection, not just ctl — otherwise the
            // already-open media/bulk channels would keep their pumps alive.
            hang_up(&pc);
            return;
        }
        // authenticated + permitted — release the media/bulk pumps
        if let Some(tx) = &authed_tx {
            let _ = tx.send(true);
        }

        // The session proper, apart from what ends it: a reply can block on a
        // peer that has stopped reading, and must not hide the teardown.
        let session = async {
            let mut resolution = state.resolution.clone();
            let current: Resolution = *resolution.borrow_and_update();
            if dc
                .send(&Message::Resolution(current).encode())
                .await
                .is_err()
            {
                return;
            }
            let mut displays = state.displays.clone();
            let current_displays = displays.borrow_and_update().clone();
            if !current_displays.is_empty() {
                let msg = Message::Displays(Displays {
                    displays: current_displays,
                });
                if dc.send(&msg.encode()).await.is_err() {
                    return;
                }
            }
            if dc.send(&state.host_info().encode()).await.is_err() {
                return;
            }
            info!("webrtc controller connected");

            loop {
                tokio::select! {
                    changed = resolution.changed() => {
                        if changed.is_err() {
                            break;
                        }
                        let current: Resolution = *resolution.borrow_and_update();
                        if dc.send(&Message::Resolution(current).encode()).await.is_err() {
                            break;
                        }
                    }
                    changed = displays.changed() => {
                        if changed.is_err() {
                            break;
                        }
                        let list = displays.borrow_and_update().clone();
                        if dc.send(&Message::Displays(Displays { displays: list }).encode()).await.is_err() {
                            break;
                        }
                    }
                    incoming = in_rx.recv() => {
                        let Some(bytes) = incoming else { break };
                        match Message::decode(&bytes) {
                            Ok(Decoded::Message { message: Message::InputEvent(ev), .. }) => {
                                let _ = state.input_tx.send(InjectCommand::Event(ev)).await;
                            }
                            Ok(Decoded::Message { message: Message::TextInput(t), .. }) => {
                                let _ = state.input_tx.send(InjectCommand::Text(t.text)).await;
                            }
                            Ok(Decoded::Message { message: Message::ClipboardData(c), .. }) => {
                                let _ = state.clipboard_in.send(c.text);
                            }
                            Ok(Decoded::Message { message: Message::SelectDisplay(s), .. }) => {
                                let _ = state.select_display.send(s.id);
                            }
                            Ok(Decoded::Message { message: Message::SessionEnded(_), .. }) => {
                                info!("webrtc controller left");
                                hang_up(&pc);
                                break;
                            }
                            Ok(Decoded::Unknown { msg_type, .. }) => {
                                debug!(msg_type, "ignoring unknown message type");
                            }
                            other => warn!(?other, "unexpected ctl message"),
                        }
                    }
                }
            }
        };
        tokio::select! {
            _ = session => {}
            // replaced/torn down → exit so the permit drops (closing the pc
            // alone won't end this task; see ActivePeer::shutdown_tx)
            _ = wait_shutdown(&mut shutdown) => {
                info!("webrtc controller session ended (replaced/teardown)");
            }
            // the controller vanished: free its slot and the pc's pumps
            _ = wait_shutdown(&mut gone) => {
                info!("webrtc controller gone (peer connection failed or closed)");
                hang_up(&pc);
            }
        }
        // release anything this controller held (mid-drag disconnect/replace)
        let _ = state.input_tx.send(InjectCommand::ReleaseAll).await;
        info!("webrtc controller disconnected");
    });
}

/// Bulk channel: messages too large for, or too bulky to share, the control
/// channel — clipboard (both directions) and file transfer (Phase 11) — in the
/// same chunk framing as media. Inbound and outbound each run as one ordered
/// stream: the controller's reassembler is latest-wins per bulk sequence
/// number, so every outbound message's chunks must go out back to back, which
/// is why one writer task owns the channel's send side.
fn wire_bulk_channel(
    dc: Arc<RTCDataChannel>,
    state: ServerState,
    authed: watch::Receiver<bool>,
    peer: String,
) {
    /// Pause file data above this much queued in the SCTP send buffer, so a
    /// large transfer neither balloons memory nor starves the media channel.
    const BULK_HIGH_WATER: usize = 1024 * 1024;

    let (files, mut files_out) = FileTransfers::new(state.files.clone(), format!("webrtc:{peer}"));
    let (file_in_tx, mut file_in_rx) = mpsc::channel::<Message>(64);
    // inbound: reassemble → decode → clipboard straight to the host board,
    // file messages to the engine task. Dropped until the peer is
    // authenticated, so an unpaired peer can't write the pasteboard or disk.
    let reassembler = Arc::new(Mutex::new(FrameReassembler::default()));
    {
        let state = state.clone();
        let authed_in = authed.clone();
        dc.on_message(Box::new(move |msg| {
            let reassembler = reassembler.clone();
            let state = state.clone();
            let authed_in = authed_in.clone();
            let file_in_tx = file_in_tx.clone();
            Box::pin(async move {
                if !session_live(&authed_in) {
                    return; // not authenticated yet, or already displaced
                }
                let Some(wire) = reassembler.lock().await.on_chunk(&msg.data) else {
                    return;
                };
                match Message::decode(&wire) {
                    Ok(Decoded::Message {
                        message: Message::ClipboardData(c),
                        ..
                    }) => {
                        let _ = state.clipboard_in.send(c.text);
                    }
                    Ok(Decoded::Message { message, .. }) if is_file_message(&message) => {
                        // Awaiting here backpressures the SCTP reader while the
                        // engine writes to disk.
                        let _ = file_in_tx.send(message).await;
                    }
                    other => debug!(?other, "ignoring unexpected bulk message"),
                }
            })
        }));
    }

    // the engine: one per peer, owns in-flight transfers. Dropped — deleting
    // partial uploads and stopping downloads — when the channel closes.
    let closed = Arc::new(tokio::sync::Notify::new());
    {
        let closed = closed.clone();
        dc.on_close(Box::new(move || {
            closed.notify_one();
            Box::pin(async {})
        }));
    }
    tokio::spawn(async move {
        let mut files = files;
        loop {
            tokio::select! {
                _ = closed.notified() => break,
                msg = file_in_rx.recv() => match msg {
                    Some(msg) => files.handle(msg).await,
                    None => break,
                },
            }
        }
    });

    // outbound writer: host clipboard (current value at open, then changes),
    // engine replies, and download chunks — control before data.
    let mut authed = authed;
    let opened = Arc::new(tokio::sync::Notify::new());
    {
        let opened = opened.clone();
        dc.on_open(Box::new(move || {
            opened.notify_one();
            Box::pin(async {})
        }));
    }
    tokio::spawn(async move {
        opened.notified().await;
        if !await_authed(&mut authed).await {
            return; // peer never authenticated; send nothing
        }
        let mut clipboard = state.clipboard_out.clone();
        clipboard.mark_changed();
        let mut bulk_seq: u32 = 0;
        loop {
            let (msg, is_data) = tokio::select! {
                biased;
                changed = clipboard.changed() => {
                    if changed.is_err() {
                        return;
                    }
                    let text = clipboard.borrow_and_update().clone();
                    let Some(text) = text else { continue };
                    (Message::ClipboardData(ClipboardData { text }), false)
                }
                Some(msg) = files_out.control.recv() => (msg, false),
                Some(msg) = files_out.data.recv() => (msg, true),
                _ = session_over(&mut authed) => return,
            };
            bulk_seq = bulk_seq.wrapping_add(1);
            let wire = msg.encode();
            let send = async {
                while is_data && dc.buffered_amount().await > BULK_HIGH_WATER {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                send_chunks(&dc, bulk_seq, &wire).await
            };
            let sent = tokio::select! {
                sent = send => sent,
                _ = session_over(&mut authed) => return,
            };
            if sent.is_err() {
                return; // channel closed; session is ending
            }
        }
    });
}

/// Resolve when the peer is shut down (replace/teardown): the watch flips true
/// or its sender drops. `None` never resolves (defensive — ctl always has one).
async fn wait_shutdown(rx: &mut Option<watch::Receiver<bool>>) {
    match rx {
        Some(r) => loop {
            if *r.borrow() {
                return;
            }
            if r.changed().await.is_err() {
                return; // sender gone → treat as shutdown
            }
        },
        None => std::future::pending::<()>().await,
    }
}

/// Wait until the ctl channel authenticates the peer (true), or the gate
/// sender is dropped on auth failure (false). Gates the screen/clipboard pumps.
async fn await_authed(rx: &mut watch::Receiver<bool>) -> bool {
    loop {
        if *rx.borrow() {
            return true;
        }
        if rx.changed().await.is_err() {
            return false; // ctl auth failed / channel gone
        }
    }
}

/// Authenticated, and the ctl session (which owns the sending half of the
/// gate) still runs: a displaced peer stays connected for its goodbye.
fn session_live(authed: &watch::Receiver<bool>) -> bool {
    *authed.borrow() && authed.has_changed().is_ok()
}

/// Resolve when the ctl session has ended: it owns the sending half of the
/// auth gate for as long as it runs.
async fn session_over(authed: &mut watch::Receiver<bool>) {
    while authed.changed().await.is_ok() {}
}

async fn send_chunks(dc: &RTCDataChannel, seq: u32, wire: &[u8]) -> Result<(), webrtc::Error> {
    for chunk in chunk_frame(seq, wire) {
        dc.send(&chunk).await?;
    }
    Ok(())
}

/// Media channel: pump encoded frames out as chunks, latest-wins under
/// backpressure (skip frames while the SCTP buffer is deep), steering the
/// encoder's bitrate by how that buffer drains. Streams nothing until the ctl
/// channel has authenticated the peer.
fn wire_media_channel(dc: Arc<RTCDataChannel>, state: ServerState, authed: watch::Receiver<bool>) {
    const MAX_BUFFERED: usize = 1_000_000;
    const BITRATE_FLOOR_KBPS: u32 = 600;

    let opened = Arc::new(tokio::sync::Notify::new());
    {
        let opened = opened.clone();
        dc.on_open(Box::new(move || {
            opened.notify_one();
            Box::pin(async {})
        }));
    }

    let mut authed = authed;
    tokio::spawn(async move {
        opened.notified().await;
        if !await_authed(&mut authed).await {
            return; // peer never authenticated; stream nothing
        }
        let mut viewer = state.viewers.join(state.bitrate_ceiling_kbps);
        let mut bitrate = BitrateController::new(state.bitrate_ceiling_kbps, BITRATE_FLOOR_KBPS);
        let mut sample =
            tokio::time::interval(Duration::from_millis(crate::adaptive::SAMPLE_INTERVAL_MS));
        sample.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut frames = state.frames.clone();
        frames.mark_changed(); // a mid-stream joiner gets the current frame
        loop {
            tokio::select! {
                changed = frames.changed() => if changed.is_err() {
                    return;
                },
                _ = sample.tick() => {
                    viewer.set_bitrate(bitrate.sample(dc.buffered_amount().await));
                    continue;
                }
                _ = session_over(&mut authed) => return,
            }
            let Some(frame) = frames.borrow_and_update().clone() else {
                continue;
            };
            // Once a frame is dropped the stream needs a keyframe — the
            // biggest frame there is — so first let the queue drain.
            let limit = if viewer.is_behind(&frame) {
                HIGH_WATER
            } else {
                MAX_BUFFERED
            };
            if dc.buffered_amount().await > limit {
                debug!("media channel backed up, dropping frame");
                continue;
            }
            if !viewer.admit(&frame) {
                continue;
            }
            let wire = Message::FrameData(FrameData {
                codec: frame.codec,
                seq: frame.seq,
                timestamp_micros: frame.timestamp_micros,
                payload: frame.payload,
            })
            .encode();
            let sent = tokio::select! {
                sent = send_chunks(&dc, frame.seq, &wire) => sent,
                _ = session_over(&mut authed) => return,
            };
            if sent.is_err() {
                return; // channel closed
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_offer_replaces_its_own_session_or_the_oldest_when_full() {
        let two = ["a", "b"];
        // the same controller again: only its own session, however full
        assert_eq!(session_to_replace(&two, "b", 2, false), Some(1));
        assert_eq!(session_to_replace(&two, "b", 9, true), Some(1));
        // a newcomer fits alongside until the cap, then the oldest goes
        assert_eq!(session_to_replace(&two, "c", 3, true), None);
        assert_eq!(session_to_replace(&two, "c", 2, false), Some(0));
        // the default cap of one is a takeover
        assert_eq!(session_to_replace(&["a"], "c", 1, false), Some(0));
        // LAN sessions can hold the remaining slots...
        assert_eq!(session_to_replace(&["a"], "c", 2, false), Some(0));
        // ...or all of them, and those are never ours to end
        assert_eq!(session_to_replace(&[], "c", 1, false), None);
    }

    #[test]
    fn a_session_is_live_from_authentication_to_its_end() {
        let (tx, rx) = watch::channel(false);
        assert!(!session_live(&rx));
        tx.send(true).unwrap();
        assert!(session_live(&rx));
        drop(tx); // the ctl task ended
        assert!(!session_live(&rx));
    }

    #[test]
    fn chunk_header_matches_ts_format() {
        // Pinned against controller/src/chunks.ts: u32 LE seq, u16 LE idx,
        // u16 LE count.
        let chunks = chunk_frame(0x01020304, &[0xAA; 100]);
        assert_eq!(chunks.len(), 1);
        assert_eq!(&chunks[0][..8], &[0x04, 0x03, 0x02, 0x01, 0, 0, 1, 0]);
        assert_eq!(&chunks[0][8..], &[0xAA; 100]);
    }

    #[test]
    fn chunk_and_reassemble_round_trip() {
        let wire: Vec<u8> = (0..(CHUNK_PAYLOAD * 2 + 500))
            .map(|i| (i % 251) as u8)
            .collect();
        let chunks = chunk_frame(7, &wire);
        assert_eq!(chunks.len(), 3);
        let mut r = FrameReassembler::default();
        assert!(r.on_chunk(&chunks[0]).is_none());
        assert!(r.on_chunk(&chunks[2]).is_none()); // out of order
        assert_eq!(r.on_chunk(&chunks[1]).unwrap(), Bytes::from(wire));
    }

    #[test]
    fn newer_frame_discards_partial_older() {
        let old = chunk_frame(1, &[1u8; CHUNK_PAYLOAD + 1]);
        let new_wire = vec![9u8; 100];
        let mut r = FrameReassembler::default();
        assert!(r.on_chunk(&old[0]).is_none());
        assert_eq!(
            r.on_chunk(&chunk_frame(2, &new_wire)[0]).unwrap(),
            Bytes::from(new_wire)
        );
        assert!(
            r.on_chunk(&old[1]).is_none(),
            "straggler must not resurrect old frame"
        );
    }
}
