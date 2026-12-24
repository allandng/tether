use std::net::SocketAddr;
use std::time::Duration;

use anyhow::{Context, bail};
use futures_util::{SinkExt, StreamExt};
use tether_protocol::{
    AuthResult, CAP_AUDIO, CAP_CAN_CONTROL, CAP_CAN_HOST, CAP_FILES, ClipboardData, Decoded,
    Displays, FrameData, Hello, Message, PROTOCOL_VERSION, PairResult, Role,
};
use tokio::net::TcpStream;
use tokio::time::timeout;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tracing::{debug, info, warn};

use crate::auth::{PairOutcome, PairingAuth};
use crate::files::{FileTransfers, is_file_message};
use crate::input::InjectCommand;
use crate::server::{AuthPolicy, ServerState};

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
/// How long a refused controller has to send its pairing code, measured from
/// the start of auth. A person reads the code off the host and types it, so
/// the handshake's 5 s is far too short; bounded (as on WebRTC) so a peer
/// can't hold the controller slot forever.
const PAIRING_WINDOW: Duration = Duration::from_secs(90);

type Ws = WebSocketStream<TcpStream>;

/// Drive one controller session: WS upgrade, Hello handshake, then relay
/// frames out / input events in until the peer disconnects.
pub async fn run(stream: TcpStream, peer: SocketAddr, state: ServerState) -> anyhow::Result<()> {
    let mut ws = tokio_tungstenite::accept_async(stream)
        .await
        .context("websocket upgrade failed")?;

    match handshake(&mut ws).await {
        Ok(hello) => {
            info!(%peer, caps = hello.capabilities, "controller connected");
        }
        Err(e) => {
            // Polite close so the controller can show a reason; ignore failures.
            let _ = ws.close(None).await;
            return Err(e);
        }
    }

    // Device-pairing / token auth gate (direct LAN link → constant binding).
    if let Err(e) = auth_gate(&mut ws, &state).await {
        let _ = ws.close(None).await;
        return Err(e);
    }

    let mut viewer = state.viewers.join(state.bitrate_ceiling_kbps);
    let mut frames = state.frames.clone();
    let mut resolution = state.resolution.clone();
    let current_resolution = *resolution.borrow_and_update();
    send(&mut ws, &Message::Resolution(current_resolution)).await?;
    // A controller connecting mid-stream should get the current frame
    // immediately rather than waiting for the next capture.
    frames.mark_changed();
    // ...and the current host clipboard, so paste works before the next copy.
    let mut clipboard = state.clipboard_out.clone();
    let current_clip = clipboard.borrow_and_update().clone();
    if let Some(text) = current_clip {
        send(&mut ws, &Message::ClipboardData(ClipboardData { text })).await?;
    }
    // ...and the display list, so the controller can offer a picker.
    let mut displays = state.displays.clone();
    let current_displays = displays.borrow_and_update().clone();
    if !current_displays.is_empty() {
        send(
            &mut ws,
            &Message::Displays(Displays {
                displays: current_displays,
            }),
        )
        .await?;
    }
    // ...and what this host is (OS for the controller's modifier policy).
    send(&mut ws, &state.host_info()).await?;

    let (mut files, mut files_out) = FileTransfers::new(state.files.clone(), peer.to_string());

    loop {
        tokio::select! {
            Some(msg) = files_out.control.recv() => send(&mut ws, &msg).await?,
            Some(msg) = files_out.data.recv() => send(&mut ws, &msg).await?,
            changed = frames.changed() => {
                if changed.is_err() {
                    bail!("frame source closed");
                }
                let frame = frames.borrow_and_update().clone();
                // A socket slower than the stream skips frames (latest wins).
                if let Some(f) = frame.filter(|f| viewer.admit(f)) {
                    let msg = Message::FrameData(FrameData {
                        codec: f.codec,
                        seq: f.seq,
                        timestamp_micros: f.timestamp_micros,
                        payload: f.payload,
                    });
                    send(&mut ws, &msg).await?;
                }
            }
            changed = resolution.changed() => {
                if changed.is_err() {
                    bail!("resolution source closed");
                }
                let current_resolution = *resolution.borrow_and_update();
                send(&mut ws, &Message::Resolution(current_resolution)).await?;
            }
            changed = clipboard.changed() => {
                if changed.is_err() {
                    bail!("clipboard source closed");
                }
                let text = clipboard.borrow_and_update().clone();
                if let Some(text) = text {
                    send(&mut ws, &Message::ClipboardData(ClipboardData { text })).await?;
                }
            }
            changed = displays.changed() => {
                if changed.is_err() {
                    bail!("display source closed");
                }
                let list = displays.borrow_and_update().clone();
                send(&mut ws, &Message::Displays(Displays { displays: list })).await?;
            }
            incoming = ws.next() => {
                match incoming {
                    None | Some(Ok(WsMessage::Close(_))) => {
                        info!(%peer, "controller disconnected");
                        return Ok(());
                    }
                    Some(Ok(WsMessage::Binary(bytes))) => match Message::decode(&bytes) {
                        Ok(Decoded::Message { message, .. }) if is_file_message(&message) => {
                            files.handle(message).await;
                        }
                        _ => handle_incoming(&bytes, &state).await,
                    },
                    Some(Ok(_)) => {} // text/ping/pong: ignore (tungstenite answers pings)
                    Some(Err(e)) => {
                        info!(%peer, error = %e, "connection error, ending session");
                        return Ok(());
                    }
                }
            }
        }
    }
}

async fn handle_incoming(bytes: &[u8], state: &ServerState) {
    match Message::decode(bytes) {
        Ok(Decoded::Message {
            message: Message::InputEvent(ev),
            ..
        }) => {
            debug!(?ev, "input event");
            // If the injector is gone the daemon is shutting down; drop silently.
            let _ = state.input_tx.send(InjectCommand::Event(ev)).await;
        }
        Ok(Decoded::Message {
            message: Message::TextInput(t),
            ..
        }) => {
            let _ = state.input_tx.send(InjectCommand::Text(t.text)).await;
        }
        Ok(Decoded::Message {
            message: Message::ClipboardData(c),
            ..
        }) => {
            let _ = state.clipboard_in.send(c.text);
        }
        Ok(Decoded::Message {
            message: Message::SelectDisplay(s),
            ..
        }) => {
            let _ = state.select_display.send(s.id);
        }
        Ok(Decoded::Unknown { msg_type, .. }) => {
            debug!(msg_type, "ignoring unknown message type");
        }
        Ok(other) => warn!(?other, "unexpected message from controller"),
        Err(e) => warn!(error = %e, "undecodable message from controller"),
    }
}

/// Shared by both transports (WS here, data channel in webrtc.rs).
pub fn validate_controller_hello(hello: &Hello) -> Result<(), String> {
    if hello.version != PROTOCOL_VERSION {
        return Err(format!(
            "protocol version mismatch: controller speaks v{}, host speaks v{PROTOCOL_VERSION}",
            hello.version
        ));
    }
    if hello.role != Role::Controller {
        return Err(format!(
            "peer Hello has role {:?}, expected Controller",
            hello.role
        ));
    }
    if hello.capabilities & CAP_CAN_CONTROL == 0 {
        return Err("peer lacks can_control capability".into());
    }
    Ok(())
}

/// The host's Hello. `audio`: this host will attach a system-audio track
/// (WebRTC only — the LAN transport never carries audio).
pub fn host_hello(audio: bool) -> Message {
    let mut capabilities = CAP_CAN_HOST | CAP_CAN_CONTROL | CAP_FILES;
    if audio {
        capabilities |= CAP_AUDIO;
    }
    Message::Hello(Hello {
        version: PROTOCOL_VERSION,
        role: Role::Host,
        capabilities,
    })
}

/// What the transport should do after feeding one auth-phase message through
/// [`handle_auth_message`].
#[derive(Debug, PartialEq, Eq)]
pub enum AuthDecision {
    /// Authenticated — start streaming.
    Proceed,
    /// Refuse and close the session.
    Reject,
    /// Inconclusive (e.g. token rejected) — keep reading auth messages so the
    /// controller can try pairing.
    Continue,
}

/// Transport-agnostic auth gate, run after the Hello exchange on both the WS
/// and WebRTC control channels. The controller always sends `Auth` first
/// (token may be empty); on rejection it may follow with `PairRequest`.
///
/// `channel_binding` is the DTLS-fingerprint hash for WebRTC (defeats a relay
/// MITM) or a fixed constant for the direct LAN WebSocket. Returns the response
/// to send back and the decision.
pub fn handle_auth_message(
    auth: &mut PairingAuth,
    policy: AuthPolicy,
    msg: &Message,
    channel_binding: &[u8; 32],
    now_unix: u64,
) -> (Option<Message>, AuthDecision) {
    // The gate is active once a device is paired or pairing is required, unless
    // explicitly overridden for dev/LAN — and while a pairing code is armed:
    // the operator ran `--pair`/`tetherd pair` to pair a device, so the
    // controller must be asked for the code rather than waved through
    // unpaired (which would leave the host with no paired device at all).
    let gate_active = !policy.allow_unpaired
        && (policy.require_pairing || !auth.is_empty() || auth.code_armed(now_unix));

    match msg {
        Message::Auth(a) => {
            let ok = !gate_active || auth.verify_token(&a.device_id, &a.token, now_unix);
            if ok {
                (
                    Some(Message::AuthResult(AuthResult { ok: true })),
                    AuthDecision::Proceed,
                )
            } else {
                // token no good; let the controller attempt pairing next
                (
                    Some(Message::AuthResult(AuthResult { ok: false })),
                    AuthDecision::Continue,
                )
            }
        }
        Message::PairRequest(p) => {
            match auth.verify_pairing(&p.device_id, &p.name, &p.proof, channel_binding, now_unix) {
                Ok(PairOutcome::Paired { token }) => (
                    Some(Message::PairResult(PairResult { ok: true, token })),
                    AuthDecision::Proceed,
                ),
                // The session stays open for the next code (within the auth
                // deadline). Ending it would add no protection: the code is
                // spent and the lockout is host-wide, so a guess costs the
                // same either way, while over WebRTC the close would overtake
                // this reply and leave the user with no idea what happened.
                Ok(_) => (
                    Some(Message::PairResult(PairResult {
                        ok: false,
                        token: String::new(),
                    })),
                    AuthDecision::Continue,
                ),
                Err(e) => {
                    warn!(error = %e, "pairing verification error");
                    (
                        Some(Message::PairResult(PairResult {
                            ok: false,
                            token: String::new(),
                        })),
                        AuthDecision::Reject,
                    )
                }
            }
        }
        other => {
            warn!(?other, "unexpected message during auth");
            (None, AuthDecision::Reject)
        }
    }
}

/// Channel binding for the direct LAN WebSocket transport (no relay → no MITM
/// vector, so a fixed constant both ends agree on). Mirrored in the controller.
pub fn ws_channel_binding() -> [u8; 32] {
    crate::auth::channel_binding("tether-lan-direct", "tether-lan-direct")
}

async fn handshake(ws: &mut Ws) -> anyhow::Result<Hello> {
    let hello = timeout(HANDSHAKE_TIMEOUT, read_hello(ws))
        .await
        .context("handshake timed out")??;
    validate_controller_hello(&hello).map_err(anyhow::Error::msg)?;
    // no audio over LAN: there is no media-track concept on a WebSocket
    send(ws, &host_hello(false)).await?;
    Ok(hello)
}

/// Run the auth gate over the WS control channel. Reads Auth/PairRequest
/// messages and applies the shared decision logic until the session is
/// authenticated or refused.
async fn auth_gate(ws: &mut Ws, state: &ServerState) -> anyhow::Result<()> {
    let binding = ws_channel_binding();
    let started = tokio::time::Instant::now();
    // The controller sends Auth straight away; after a refusal the next
    // message waits on a person typing the pairing code.
    let mut deadline = started + HANDSHAKE_TIMEOUT;
    loop {
        let msg = tokio::time::timeout_at(deadline, read_message(ws))
            .await
            .context("auth timed out")??;
        let (response, decision) = {
            let mut auth = state.auth.lock().await;
            handle_auth_message(
                &mut auth,
                state.auth_policy,
                &msg,
                &binding,
                crate::auth::now_unix(),
            )
        };
        if let Some(resp) = response {
            send(ws, &resp).await?;
        }
        match decision {
            AuthDecision::Proceed => return Ok(()),
            AuthDecision::Reject => bail!("controller failed authentication"),
            AuthDecision::Continue => deadline = started + PAIRING_WINDOW,
        }
    }
}

async fn read_message(ws: &mut Ws) -> anyhow::Result<Message> {
    loop {
        match ws.next().await {
            None | Some(Ok(WsMessage::Close(_))) => bail!("peer closed during auth"),
            Some(Ok(WsMessage::Binary(bytes))) => match Message::decode(&bytes)? {
                Decoded::Message { message, .. } => return Ok(message),
                Decoded::Unknown { .. } => {} // skip unknown types
                Decoded::NeedMoreData => bail!("truncated message"),
            },
            Some(Ok(_)) => {} // control frames
            Some(Err(e)) => return Err(e.into()),
        }
    }
}

async fn read_hello(ws: &mut Ws) -> anyhow::Result<Hello> {
    loop {
        match ws.next().await {
            None => bail!("peer closed before Hello"),
            Some(Ok(WsMessage::Binary(bytes))) => match Message::decode(&bytes)? {
                Decoded::Message {
                    message: Message::Hello(h),
                    ..
                } => return Ok(h),
                other => bail!("expected Hello, got {other:?}"),
            },
            Some(Ok(WsMessage::Close(_))) => bail!("peer closed before Hello"),
            Some(Ok(_)) => {} // ignore control frames
            Some(Err(e)) => return Err(e.into()),
        }
    }
}

async fn send(ws: &mut Ws, msg: &Message) -> anyhow::Result<()> {
    ws.send(WsMessage::Binary(msg.encode()))
        .await
        .context("websocket send failed")
}

#[cfg(test)]
mod tests {
    use super::*;
    use tether_protocol::Auth;

    fn unpaired_auth() -> Message {
        Message::Auth(Auth {
            device_id: "phone".into(),
            token: String::new(),
        })
    }

    fn decide(auth: &mut PairingAuth, policy: AuthPolicy, now: u64) -> AuthDecision {
        handle_auth_message(auth, policy, &unpaired_auth(), &ws_channel_binding(), now).1
    }

    #[test]
    fn an_armed_code_asks_unpaired_controllers_to_pair() {
        let dir = std::env::temp_dir().join(format!("tether-gate-{}", std::process::id()));
        let mut auth = PairingAuth::load_or_create(&dir).unwrap();
        let open = AuthPolicy {
            require_pairing: false,
            allow_unpaired: false,
        };
        assert!(auth.is_empty());
        // nothing paired, nothing armed: the first-run LAN path stays open
        assert_eq!(decide(&mut auth, open, 1000), AuthDecision::Proceed);

        // `--pair` / `tetherd pair`: the controller must be asked for the code
        auth.arm(1000);
        assert_eq!(decide(&mut auth, open, 1001), AuthDecision::Continue);
        // ... unless the operator explicitly opted out of pairing
        let dev = AuthPolicy {
            allow_unpaired: true,
            ..open
        };
        assert_eq!(decide(&mut auth, dev, 1001), AuthDecision::Proceed);

        // once the code expires unused, the host is back to its first-run state
        assert_eq!(decide(&mut auth, open, 1000 + 300), AuthDecision::Proceed);
        std::fs::remove_dir_all(&dir).ok();
    }
}
