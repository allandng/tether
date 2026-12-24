//! Peer-session lifecycle over real WebRTC: what an established session
//! survives, who may connect alongside whom, and when capture runs. The
//! single-session path (frames, input, clipboard) is covered by webrtc_e2e.rs.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use tether_protocol::{
    Auth, AuthResult, CAP_CAN_CONTROL, CONTROLLER_LEFT, Decoded, HOST_BUSY, Hello, Message,
    PROTOCOL_VERSION, Resolution, Role, SESSION_REPLACED, SessionEnded,
};
use tether_signal::Keepalive;
use tether_signal::protocol::{Caps, ClientMessage, ServerMessage};
use tetherd::capture::{RawFrame, ScreenCapturer};
use tetherd::encode::JpegEncoder;
use tetherd::server::{AuthPolicy, ServerState};
use tetherd::viewers::Viewers;
use tetherd::webrtc::{RtcConfig, run_host};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Semaphore, mpsc, watch};
use tokio_tungstenite::tungstenite::Message as WsMessage;
use webrtc::api::APIBuilder;
use webrtc::data_channel::RTCDataChannel;
use webrtc::data_channel::data_channel_init::RTCDataChannelInit;
use webrtc::ice_transport::ice_candidate::RTCIceCandidateInit;
use webrtc::peer_connection::RTCPeerConnection;
use webrtc::peer_connection::configuration::RTCConfiguration;
use webrtc::peer_connection::sdp::session_description::RTCSessionDescription;

const SECRET: &str = "sessions-secret";
const HOST: &str = "mac";
const DEADLINE: Duration = Duration::from_secs(20);

/// Noise, so a JPEG is as big as a real screen's (~100 KB): some failures
/// only happen with video in flight.
struct NoiseCapturer(Vec<u8>);

const SIZE: Resolution = Resolution {
    width: 320,
    height: 320,
};

impl NoiseCapturer {
    fn new() -> Self {
        let mut x = 1u32;
        let noise = (0..SIZE.width * SIZE.height * 4).map(|_| {
            // xorshift32
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            x as u8
        });
        NoiseCapturer(noise.collect())
    }
}

impl ScreenCapturer for NoiseCapturer {
    fn resolution(&self) -> Resolution {
        SIZE
    }
    fn next_frame(&mut self) -> anyhow::Result<RawFrame> {
        std::thread::sleep(Duration::from_millis(33));
        self.0.rotate_left(4);
        Ok(RawFrame::from_bgra(
            SIZE.width,
            SIZE.height,
            SIZE.width as usize * 4,
            self.0.clone(),
            1,
        ))
    }
}

/// What the host's route to the signal server does right now.
#[derive(Clone, Copy, PartialEq)]
enum Link {
    Up,
    /// Existing connections are cut and new ones refused.
    Cut,
    /// Bytes stop flowing but nothing closes: a sleeping laptop, a lost NAT
    /// mapping.
    Frozen,
}

struct World {
    /// The signal server, reached directly (controllers) ...
    signal: std::net::SocketAddr,
    /// ... and the switch on the proxy the host reaches it through.
    link: watch::Sender<Link>,
    host_connections: Arc<AtomicUsize>,
    slots: Arc<Semaphore>,
    viewers: Arc<Viewers>,
    _shutdown: watch::Sender<bool>,
    _clipboard: watch::Sender<Option<String>>,
}

async fn world(max_controllers: usize, require_pairing: bool, keepalive: Keepalive) -> World {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let signal = listener.local_addr().unwrap();
    let app = tether_signal::server::AppState::new(SECRET.into());
    tokio::spawn(async move {
        let _ = axum::serve(listener, tether_signal::server::router(app)).await;
    });

    let (link, link_rx) = watch::channel(Link::Up);
    let proxy = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_addr = proxy.local_addr().unwrap();
    let host_connections = Arc::new(AtomicUsize::new(0));
    let accepted = Arc::clone(&host_connections);
    tokio::spawn(async move {
        loop {
            let (mut inbound, _) = proxy.accept().await.unwrap();
            let mut link = link_rx.clone();
            if *link.borrow() == Link::Cut {
                continue;
            }
            accepted.fetch_add(1, Ordering::SeqCst);
            tokio::spawn(async move {
                let mut outbound = TcpStream::connect(signal).await.unwrap();
                let state = tokio::select! {
                    _ = tokio::io::copy_bidirectional(&mut inbound, &mut outbound) => return,
                    s = link.wait_for(|l| *l != Link::Up) => *s.unwrap(),
                };
                if state == Link::Frozen {
                    // hold both sockets open, moving nothing
                    std::future::pending::<()>().await;
                }
            });
        }
    });

    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let auth_dir = std::env::temp_dir().join(format!(
        "tether-sessions-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::SeqCst)
    ));
    let pipeline = tetherd::pipeline::start(|| Ok(NoiseCapturer::new()), || JpegEncoder::new(75))
        .expect("pipeline");
    let (input_tx, mut input_rx) = mpsc::channel(64);
    tokio::spawn(async move { while input_rx.recv().await.is_some() {} });
    let (clipboard, clipboard_out) = watch::channel(None);
    let (clipboard_in, _) = std::sync::mpsc::channel();
    let slots = Arc::new(Semaphore::new(max_controllers));
    let viewers = Arc::clone(&pipeline.viewers);
    let state = ServerState {
        resolution: pipeline.resolution,
        frames: pipeline.frames,
        input_tx,
        clipboard_out,
        clipboard_in,
        auth: Arc::new(tokio::sync::Mutex::new(
            tetherd::auth::PairingAuth::load_or_create(&auth_dir).expect("auth"),
        )),
        auth_policy: AuthPolicy {
            require_pairing,
            allow_unpaired: !require_pairing,
        },
        viewers: pipeline.viewers,
        bitrate_ceiling_kbps: 4000,
        controller_slots: Arc::clone(&slots),
        max_controllers,
        displays: pipeline.displays,
        select_display: pipeline.select_display,
        host_name: HOST.into(),
        files: Arc::new(tetherd::files::FileConfig {
            dir: auth_dir.join("uploads"),
            max_upload_bytes: 1 << 20,
        }),
        audio: None,
    };
    let (shutdown, shutdown_rx) = watch::channel(false);
    tokio::spawn(run_host(
        RtcConfig {
            signal_url: format!("ws://{proxy_addr}/ws"),
            secret: SECRET.into(),
            device_id: HOST.into(),
            device_name: HOST.into(),
            stun: vec![],
            identity_seed: [42u8; 32],
            keepalive,
        },
        state,
        shutdown_rx,
    ));
    World {
        signal,
        link,
        host_connections,
        slots,
        viewers,
        _shutdown: shutdown,
        _clipboard: clipboard,
    }
}

const PATIENT: Keepalive = Keepalive {
    ping: Duration::from_secs(20),
    silence: Duration::from_secs(60),
};

/// A controller, shaped like the browser's: it owns both channels.
struct Controller {
    pc: Arc<RTCPeerConnection>,
    ctl: Arc<RTCDataChannel>,
    ctl_rx: mpsc::UnboundedReceiver<Bytes>,
    media_rx: mpsc::UnboundedReceiver<Bytes>,
    /// Set to stop reading the media channel.
    stall_media: Arc<AtomicBool>,
}

impl Controller {
    /// Register as `id`, wait for the host to be listed, offer, and say Hello.
    async fn dial(world: &World, id: &str) -> Controller {
        let pc = Arc::new(
            APIBuilder::new()
                .build()
                .new_peer_connection(RTCConfiguration::default())
                .await
                .unwrap(),
        );
        let stall_media = Arc::new(AtomicBool::new(false));
        let channel = |label: &'static str| {
            let pc = Arc::clone(&pc);
            let stall = (label == "tether-media").then(|| Arc::clone(&stall_media));
            async move {
                let dc = pc
                    .create_data_channel(
                        label,
                        Some(RTCDataChannelInit {
                            ordered: Some(true),
                            ..Default::default()
                        }),
                    )
                    .await
                    .unwrap();
                let (tx, rx) = mpsc::unbounded_channel();
                dc.on_message(Box::new(move |m| {
                    let _ = tx.send(m.data);
                    let stalled = stall.as_ref().is_some_and(|s| s.load(Ordering::SeqCst));
                    Box::pin(async move {
                        if stalled {
                            std::future::pending::<()>().await;
                        }
                    })
                }));
                (dc, rx)
            }
        };
        let (ctl, ctl_rx) = channel("tether-ctl").await;
        let (_media, media_rx) = channel("tether-media").await;
        let opened = Arc::clone(&ctl);
        let device_id = id.to_owned();
        ctl.on_open(Box::new(move || {
            Box::pin(async move {
                let hello = Message::Hello(Hello {
                    version: PROTOCOL_VERSION,
                    role: Role::Controller,
                    capabilities: CAP_CAN_CONTROL,
                });
                let auth = Message::Auth(Auth {
                    device_id,
                    token: String::new(),
                });
                let _ = opened.send(&hello.encode()).await;
                let _ = opened.send(&auth.encode()).await;
            })
        }));

        let (ws, _) = tokio_tungstenite::connect_async(format!("ws://{}/ws", world.signal))
            .await
            .unwrap();
        let (mut sink, mut stream) = ws.split();
        let (sig_tx, mut sig_rx) = mpsc::unbounded_channel::<ClientMessage>();
        tokio::spawn(async move {
            while let Some(m) = sig_rx.recv().await {
                let json = serde_json::to_string(&m).unwrap();
                let _ = sink.send(WsMessage::Text(json.into())).await;
            }
        });
        let ice_tx = sig_tx.clone();
        pc.on_ice_candidate(Box::new(move |c| {
            if let Some(init) = c.and_then(|c| c.to_json().ok()) {
                let _ = ice_tx.send(ClientMessage::Ice {
                    target: HOST.into(),
                    candidate: serde_json::to_string(&init).unwrap(),
                });
            }
            Box::pin(async {})
        }));
        sig_tx
            .send(ClientMessage::Register {
                device_id: id.into(),
                name: id.into(),
                caps: Caps {
                    can_host: false,
                    can_control: true,
                },
                auth: SECRET.into(),
                pubkey: None,
                sig: None,
                os: String::new(),
            })
            .unwrap();
        let peer = Arc::clone(&pc);
        tokio::spawn(async move {
            let mut offered = false;
            while let Some(Ok(msg)) = stream.next().await {
                let WsMessage::Text(text) = msg else { continue };
                match serde_json::from_str::<ServerMessage>(&text).unwrap() {
                    ServerMessage::Peers { peers }
                        if !offered && peers.iter().any(|p| p.device_id == HOST) =>
                    {
                        offered = true;
                        let offer = peer.create_offer(None).await.unwrap();
                        peer.set_local_description(offer.clone()).await.unwrap();
                        let _ = sig_tx.send(ClientMessage::Offer {
                            target: HOST.into(),
                            sdp: offer.sdp,
                        });
                    }
                    ServerMessage::Answer { sdp, .. } => {
                        let answer = RTCSessionDescription::answer(sdp).unwrap();
                        let _ = peer.set_remote_description(answer).await;
                    }
                    ServerMessage::Ice { candidate, .. } => {
                        if let Ok(init) = serde_json::from_str::<RTCIceCandidateInit>(&candidate) {
                            let _ = peer.add_ice_candidate(init).await;
                        }
                    }
                    _ => {}
                }
            }
        });
        Controller {
            pc,
            ctl,
            ctl_rx,
            media_rx,
            stall_media,
        }
    }

    /// The host's verdict on our (empty) token.
    async fn auth_result(&mut self) -> bool {
        tokio::time::timeout(DEADLINE, async {
            loop {
                let bytes = self.ctl_rx.recv().await.expect("ctl closed");
                if let Ok(Decoded::Message {
                    message: Message::AuthResult(AuthResult { ok }),
                    ..
                }) = Message::decode(&bytes)
                {
                    return ok;
                }
            }
        })
        .await
        .expect("no auth verdict")
    }

    /// Why the host says it ended the session.
    async fn goodbye(&mut self) -> u8 {
        tokio::time::timeout(DEADLINE, async {
            loop {
                let bytes = self.ctl_rx.recv().await.expect("closed without a word");
                if let Ok(Decoded::Message {
                    message: Message::SessionEnded(ended),
                    ..
                }) = Message::decode(&bytes)
                {
                    return ended.reason;
                }
            }
        })
        .await
        .expect("no goodbye")
    }

    /// Frames are arriving *now* — not merely left over in the queue.
    async fn assert_streaming(&mut self) {
        while self.media_rx.try_recv().is_ok() {}
        for _ in 0..2 {
            tokio::time::timeout(DEADLINE, self.media_rx.recv())
                .await
                .expect("video stopped")
                .expect("media closed");
        }
    }
}

/// A controller that leaves (a page reload, say) with video still queued for
/// it. webrtc-rs can't finish closing until that queue drains, which it never
/// will; the slot must not wait for it.
#[tokio::test(flavor = "multi_thread")]
async fn leaving_with_video_in_flight_frees_the_slot() {
    let world = world(1, false, PATIENT).await;
    let mut phone = Controller::dial(&world, "phone").await;
    assert!(phone.auth_result().await);
    phone.assert_streaming().await;

    // Stop reading video, and give the buffers on both sides time to fill
    // (~1.2 MB, at ~100 KB a frame).
    phone.stall_media.store(true, Ordering::SeqCst);
    tokio::time::sleep(Duration::from_secs(2)).await;

    let left = Message::SessionEnded(SessionEnded {
        reason: CONTROLLER_LEFT,
    });
    phone.ctl.send(&left.encode()).await.unwrap();
    eventually("the slot is free", || {
        world.viewers.count() == 0 && world.slots.available_permits() == 1
    })
    .await;
}

/// LAN sessions hold slots too; those aren't displaced, so the newcomer is
/// turned away, and told so.
#[tokio::test(flavor = "multi_thread")]
async fn a_controller_turned_away_from_a_full_host_is_told() {
    let world = world(1, false, PATIENT).await;
    let _lan_session = world.slots.acquire().await.unwrap();
    let mut phone = Controller::dial(&world, "phone").await;
    assert_eq!(phone.goodbye().await, HOST_BUSY);
}

async fn eventually(what: &str, done: impl Fn() -> bool) {
    tokio::time::timeout(DEADLINE, async {
        while !done() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("never happened: {what}"));
}

/// The signal server restarting (or the host's route to it dropping) must not
/// touch a session that is already peer-to-peer, and the host must come back
/// for the next controller.
#[tokio::test(flavor = "multi_thread")]
async fn a_session_outlives_the_signaling_connection() {
    let world = world(2, false, PATIENT).await;
    let mut first = Controller::dial(&world, "phone").await;
    assert!(first.auth_result().await);
    first.assert_streaming().await;

    world.link.send(Link::Cut).unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    first.assert_streaming().await;
    assert_eq!(world.slots.available_permits(), 1);

    world.link.send(Link::Up).unwrap();
    eventually("host reconnects", || {
        world.host_connections.load(Ordering::SeqCst) >= 2
    })
    .await;
    let mut second = Controller::dial(&world, "tablet").await;
    assert!(second.auth_result().await);
    second.assert_streaming().await;
    first.assert_streaming().await;
}

/// A signaling socket that stays open but went dead must be noticed.
#[tokio::test(flavor = "multi_thread")]
async fn a_silent_signal_connection_is_replaced() {
    let world = world(
        1,
        false,
        Keepalive {
            ping: Duration::from_millis(200),
            silence: Duration::from_millis(1000),
        },
    )
    .await;
    let connections = Arc::clone(&world.host_connections);
    eventually("host registers", || connections.load(Ordering::SeqCst) == 1).await;
    // Idle but healthy: the pings keep it, well past the silence limit.
    tokio::time::sleep(Duration::from_millis(2500)).await;
    assert_eq!(
        connections.load(Ordering::SeqCst),
        1,
        "dropped while healthy"
    );

    world.link.send(Link::Frozen).unwrap();
    eventually("host reconnects", || {
        connections.load(Ordering::SeqCst) >= 2
    })
    .await;
}

/// `--max-controllers 2` over WebRTC: two watch together, the first to
/// reconnect replaces only itself, and a third takes the oldest one's place.
#[tokio::test(flavor = "multi_thread")]
async fn controllers_share_the_host_up_to_the_cap() {
    let world = world(2, false, PATIENT).await;
    let mut phone = Controller::dial(&world, "phone").await;
    assert!(phone.auth_result().await);
    let mut tablet = Controller::dial(&world, "tablet").await;
    assert!(tablet.auth_result().await);
    phone.assert_streaming().await;
    tablet.assert_streaming().await;
    assert_eq!(world.viewers.count(), 2);

    let mut phone_again = Controller::dial(&world, "phone").await;
    assert!(phone_again.auth_result().await);
    phone_again.assert_streaming().await;
    tablet.assert_streaming().await;

    let mut laptop = Controller::dial(&world, "laptop").await;
    assert!(laptop.auth_result().await);
    laptop.assert_streaming().await;
    phone_again.assert_streaming().await;
    assert_eq!(
        world.viewers.count(),
        2,
        "the oldest session should be gone"
    );
}

/// Reloading the page at the pairing prompt: the abandoned session must not
/// sit on the only slot until its 90 s deadline.
#[tokio::test(flavor = "multi_thread")]
async fn a_reload_at_the_pairing_prompt_gets_straight_back_in() {
    let world = world(1, true, PATIENT).await;
    let mut before = Controller::dial(&world, "phone").await;
    assert!(!before.auth_result().await, "should be asked to pair");
    assert_eq!(world.slots.available_permits(), 0);

    let mut after = Controller::dial(&world, "phone").await;
    assert!(!after.auth_result().await, "should be asked to pair again");
    assert_eq!(before.goodbye().await, SESSION_REPLACED);
    // Unauthenticated controllers are no reason to capture the screen.
    assert_eq!(world.viewers.count(), 0);
}

/// The capture side of a session ending: no viewer may be left behind, or an
/// unwatched host would go on capturing.
#[tokio::test(flavor = "multi_thread")]
async fn a_replaced_or_closed_session_stops_counting_as_a_viewer() {
    let world = world(1, false, PATIENT).await;
    let mut phone = Controller::dial(&world, "phone").await;
    assert!(phone.auth_result().await);
    phone.assert_streaming().await;
    assert_eq!(world.viewers.count(), 1);

    let mut tablet = Controller::dial(&world, "tablet").await;
    assert!(tablet.auth_result().await);
    tablet.assert_streaming().await;
    assert_eq!(world.viewers.count(), 1);
    // told why, so it doesn't reconnect and take the host straight back
    assert_eq!(phone.goodbye().await, SESSION_REPLACED);

    // Leaving politely frees the host at once...
    let left = Message::SessionEnded(SessionEnded {
        reason: CONTROLLER_LEFT,
    });
    tablet.ctl.send(&left.encode()).await.unwrap();
    eventually("the slot is free", || {
        world.viewers.count() == 0 && world.slots.available_permits() == 1
    })
    .await;

    // ...and one that just vanishes, once ICE notices (~30 s).
    let mut laptop = Controller::dial(&world, "laptop").await;
    assert!(laptop.auth_result().await);
    laptop.assert_streaming().await;
    laptop.pc.close().await.unwrap();
    tokio::time::timeout(Duration::from_secs(45), async {
        while world.viewers.count() != 0 {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("still counted as watching after leaving");
}
