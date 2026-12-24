// WebRTC transport: signal → offer → two data channels → ProtocolSession.
//
// Channel layout (mirrored by tetherd's webrtc module):
//   "tether-ctl"   reliable + ordered  Hello, Resolution, InputEvent
//   "tether-media" reliable + ordered  FrameData, chunked (see chunks.ts)
//   "tether-bulk"  reliable + ordered  oversized messages (clipboard),
//                                      chunked — SCTP caps single messages
//                                      at ~64 KiB
//
// The controller always initiates: it creates both channels and the offer;
// the host answers. Media stays peer-to-peer (DTLS); the signal server only
// introduces us.

import { FrameReassembler, chunkFrame } from "./chunks";
import {
  CONNECT_TIMEOUT_MS,
  type ConnectionEvents,
  FILE_HIGH_WATER,
  type LinkStats,
  type Transport,
} from "./connection";
import { loadOrCreateIdentity } from "./identity";
import { channelBinding, sdpFingerprint, tokenStore } from "./pairing";
import {
  CONTROLLER_LEFT,
  type FileMessage,
  type InputEvent,
  encodeClipboardData,
  encodeMessage,
  encodeSessionEnded,
} from "./protocol";
import { type AuthContext, ProtocolSession } from "./session";
import { SignalingClient } from "./signaling";

export interface RtcConfig {
  signalUrl: string; // full ws:// or wss:// URL — see signalUrl() in signaling.ts
  secret: string;
  deviceId: string;
  deviceName: string;
  targetHostId: string;
  stunServers?: string[];
}

const DEFAULT_STUN = ["stun:stun.l.google.com:19302"];

/** How long a "disconnected" peer connection may take to recover: a moment of
 * packet loss or a Wi-Fi roam gets through, a lost host is replaced soon. */
export const DISCONNECT_GRACE_MS = 4000;

/** Time for our goodbye to leave before the connection closes under it. */
const GOODBYE_MS = 250;

export class WebRtcTransport implements Transport {
  private pc: RTCPeerConnection | null = null;
  private ctl: RTCDataChannel | null = null;
  private bulk: RTCDataChannel | null = null;
  private bulkSeq = 0;
  private signaling: SignalingClient | null = null;
  private session: ProtocolSession | null = null;
  private readonly reassembler = new FrameReassembler();
  private readonly bulkReassembler = new FrameReassembler();
  private connectTimer: ReturnType<typeof setTimeout> | null = null;
  private graceTimer: ReturnType<typeof setTimeout> | null = null;
  lastRxAt = 0;

  constructor(private readonly events: ConnectionEvents) {}

  connect(config: RtcConfig): void {
    this.close();
    this.events.onStatus("connecting");

    const pc = new RTCPeerConnection({
      iceServers: [{ urls: config.stunServers ?? DEFAULT_STUN }],
    });
    this.pc = pc;

    const authCtx: AuthContext = {
      deviceId: config.deviceId,
      deviceName: config.deviceName,
      getToken: () => tokenStore.get(config.targetHostId),
      setToken: (t) => tokenStore.set(config.targetHostId, t),
      // Bind the pairing proof to the negotiated DTLS fingerprints so a
      // malicious signal relay that MITMs the connection can't pair itself.
      channelBinding: async () => {
        const local = pc.localDescription?.sdp ? sdpFingerprint(pc.localDescription.sdp) : null;
        const remote = pc.remoteDescription?.sdp ? sdpFingerprint(pc.remoteDescription.sdp) : null;
        if (local && remote) return channelBinding(local, remote);
        return channelBinding("tether-no-fp", "tether-no-fp"); // matches host fallback
      },
    };

    const session = new ProtocolSession(
      {
        onConnected: () => this.events.onStatus("connected"),
        onResolution: (r) => this.events.onResolution(r),
        onFrame: (f) => this.events.onFrame(f),
        onClipboard: (text) => this.events.onClipboard(text),
        onDisplays: (d) => this.events.onDisplays(d),
        onHostInfo: (i) => this.events.onHostInfo(i),
        onFileMessage: (m) => this.events.onFileMessage(m),
        onPairingRequired: () => this.events.onPairingRequired(),
        onPairingFailed: () => this.events.onPairingFailed(),
        onEnd: (detail, fatal) => this.fail(detail, fatal),
      },
      (bytes) => {
        // our encoders always allocate plain ArrayBuffers; the cast just
        // narrows ArrayBufferLike for RTCDataChannel.send's signature
        if (this.ctl?.readyState === "open") this.ctl.send(bytes as Uint8Array<ArrayBuffer>);
      },
      authCtx,
      true, // WebRTC can carry the host's audio track
    );
    this.session = session;

    // System audio (Phase 10): a receive-only audio m-line for the host to
    // answer on. A host without --audio (or an older host) simply never sends
    // a track; the video data channels are unaffected either way.
    pc.addTransceiver("audio", { direction: "recvonly" });
    pc.ontrack = (e) => {
      if (e.track.kind !== "audio") return;
      const stream = e.streams[0] ?? new MediaStream([e.track]);
      // The browser surfaces a track for our recvonly transceiver even when
      // the host sends nothing (no --audio); offer the speaker only once
      // audio actually flows, which is when the track unmutes.
      if (!e.track.muted) {
        this.events.onAudioTrack?.(stream);
      } else {
        e.track.addEventListener("unmute", () => this.events.onAudioTrack?.(stream), { once: true });
      }
    };

    const ctl = pc.createDataChannel("tether-ctl", { ordered: true });
    ctl.binaryType = "arraybuffer";
    this.ctl = ctl;
    // Covers everything up to the open channel: a signal server that accepts
    // and says nothing, a host that never answers, ICE that never settles.
    let registered = false;
    this.connectTimer = setTimeout(() => {
      this.fail(
        pc.remoteDescription
          ? "couldn't find a network path to the host"
          : registered
            ? "the host didn't answer"
            : "the signal server didn't answer",
      );
    }, CONNECT_TIMEOUT_MS);
    ctl.onopen = () => {
      this.clearTimers(); // the session's own handshake timer takes over
      session.start();
    };
    ctl.onmessage = (e) => {
      this.lastRxAt = Date.now();
      if (e.data instanceof ArrayBuffer) session.onMessage(e.data);
    };
    ctl.onclose = () => {
      if (this.pc === pc) this.fail("the host closed the connection");
    };

    // Reliable + ordered: H.264 delta frames poison the stream if any
    // predecessor is lost, so loss-tolerance moved to the host (it drops raw
    // frames before the encoder, and follows a gap with a keyframe). Chunking
    // remains for the 64KiB message-size cap.
    const media = pc.createDataChannel("tether-media", { ordered: true });
    media.binaryType = "arraybuffer";
    media.onmessage = (e) => {
      this.lastRxAt = Date.now();
      if (!(e.data instanceof ArrayBuffer)) return;
      const wire = this.reassembler.onChunk(e.data);
      if (wire) session.onMessage(wire);
    };

    const bulk = pc.createDataChannel("tether-bulk", { ordered: true });
    bulk.binaryType = "arraybuffer";
    bulk.bufferedAmountLowThreshold = FILE_HIGH_WATER / 4;
    this.bulk = bulk;
    bulk.onmessage = (e) => {
      this.lastRxAt = Date.now();
      if (!(e.data instanceof ArrayBuffer)) return;
      const wire = this.bulkReassembler.onChunk(e.data);
      if (wire) session.onMessage(wire);
    };

    // The host trickles its candidates from the moment it starts answering, so
    // the first can overtake our applying the answer. Adding one before that
    // is an error and loses it, possibly the only path that works.
    let answered = false;
    const early: RTCIceCandidateInit[] = [];
    const addCandidate = (c: RTCIceCandidateInit) => void pc.addIceCandidate(c).catch(() => {});

    const signaling = new SignalingClient({
      onRegistered: (iceServers) => {
        registered = true;
        void (async () => {
          try {
            // Apply the server-supplied ICE servers (STUN + ephemeral TURN)
            // before negotiating, so relay candidates are gathered.
            if (iceServers.length > 0) {
              pc.setConfiguration({
                iceServers: iceServers.map((s) => ({
                  urls: s.urls,
                  username: s.username,
                  credential: s.credential,
                })),
              });
            }
            const offer = await pc.createOffer();
            await pc.setLocalDescription(offer);
            signaling.send({ type: "offer", target: config.targetHostId, sdp: offer.sdp ?? "" });
          } catch (e) {
            this.fail(`offer failed: ${e}`);
          }
        })();
      },
      onAnswer: (_from, sdp) => {
        void pc
          .setRemoteDescription({ type: "answer", sdp })
          .then(() => {
            answered = true;
            for (const c of early.splice(0)) addCandidate(c);
          })
          .catch((e) => {
            if (this.pc === pc) this.fail(`bad answer: ${e}`);
          });
      },
      onIce: (_from, candidate) => {
        let init: RTCIceCandidateInit;
        try {
          init = JSON.parse(candidate) as RTCIceCandidateInit;
        } catch {
          return; // unparseable candidate: drop
        }
        if (answered) addCandidate(init);
        else early.push(init);
      },
      onPeers: () => {},
      // Signaling is only needed for setup; once the ctl channel is open its
      // troubles are harmless. Except `replaced`: another tab of this browser
      // took our device id, and is about to take the session too.
      onError: (code, message) => {
        if (this.ctl?.readyState === "open" && code !== "replaced") return;
        this.fail(signalErrorText(code, message), FATAL_SIGNAL_CODES.has(code));
      },
      onClosed: () => {
        if (this.ctl?.readyState !== "open") this.fail("can't reach the signal server");
      },
    });
    this.signaling = signaling;

    pc.onicecandidate = (e) => {
      if (e.candidate) {
        signaling.send({
          type: "ice",
          target: config.targetHostId,
          candidate: JSON.stringify(e.candidate.toJSON()),
        });
      }
    };
    pc.onconnectionstatechange = () => {
      this.clearGrace();
      if (pc.connectionState === "failed") {
        this.fail(session.connected ? "connection lost" : "couldn't find a network path to the host");
      } else if (pc.connectionState === "disconnected") {
        this.graceTimer = setTimeout(() => this.fail("connection lost"), DISCONNECT_GRACE_MS);
      }
    };

    signaling.connect(config.signalUrl, async (nonce) => {
      const identity = await loadOrCreateIdentity();
      return {
        device_id: config.deviceId,
        name: config.deviceName,
        caps: { can_host: false, can_control: true },
        auth: config.secret,
        // Undefined (not null) when this browser lacks Ed25519, so the fields
        // are omitted from the JSON entirely.
        ...(identity
          ? {
              pubkey: identity.pubkey,
              sig: await identity.sign(nonce, config.deviceId),
            }
          : {}),
      };
    });
  }

  get connected(): boolean {
    return (this.session?.connected ?? false) && this.ctl?.readyState === "open";
  }

  sendInput(ev: InputEvent): void {
    this.session?.sendInput(ev);
  }

  sendClipboard(text: string): void {
    // Always via the bulk channel: a single data-channel message caps out
    // around 64 KiB, and clipboard may be up to 256 KiB.
    this.sendBulk(encodeClipboardData({ text }));
  }

  sendFile(msg: FileMessage): void {
    this.sendBulk(encodeMessage(msg));
  }

  /** One message's chunks go out back to back under one bulk sequence
   * number: the host's reassembler is latest-wins per sequence. */
  private sendBulk(wire: Uint8Array): void {
    if (!this.connected || this.bulk?.readyState !== "open") return;
    this.bulkSeq = (this.bulkSeq + 1) >>> 0;
    for (const chunk of chunkFrame(this.bulkSeq, wire)) {
      this.bulk.send(chunk as Uint8Array<ArrayBuffer>);
    }
  }

  drainFiles(): Promise<void> {
    const bulk = this.bulk;
    if (!bulk || bulk.bufferedAmount <= FILE_HIGH_WATER) return Promise.resolve();
    return new Promise((resolve) => {
      const done = () => {
        bulk.removeEventListener("bufferedamountlow", done);
        bulk.removeEventListener("close", done);
        resolve();
      };
      bulk.addEventListener("bufferedamountlow", done);
      bulk.addEventListener("close", done);
    });
  }

  sendText(text: string): void {
    // Small committed text rides the reliable ctl channel via the session.
    this.session?.sendText(text);
  }

  selectDisplay(id: number): void {
    this.session?.sendSelectDisplay(id);
  }

  submitPairingCode(code: string): void {
    void this.session?.submitPairingCode(code);
  }

  async linkStats(): Promise<LinkStats | null> {
    const pc = this.pc;
    if (!pc) return null;
    return linkStatsFrom(await pc.getStats());
  }

  private clearGrace(): void {
    if (this.graceTimer) clearTimeout(this.graceTimer);
    this.graceTimer = null;
  }

  private clearTimers(): void {
    this.clearGrace();
    if (this.connectTimer) clearTimeout(this.connectTimer);
    this.connectTimer = null;
  }

  close(): void {
    this.clearTimers();
    this.signaling?.close();
    this.signaling = null;
    this.session?.close();
    this.session = null;
    const ctl = this.ctl;
    this.ctl = null;
    this.bulk = null;
    const pc = this.pc;
    this.pc = null;
    if (!pc) return;
    pc.onconnectionstatechange = null;
    // A closed peer connection just goes silent, and the host would go on
    // capturing, its slot taken, until ICE gives up on us half a minute later.
    if (ctl?.readyState === "open") {
      ctl.onmessage = null;
      ctl.send(encodeSessionEnded({ reason: CONTROLLER_LEFT }) as Uint8Array<ArrayBuffer>);
      setTimeout(() => pc.close(), GOODBYE_MS);
    } else {
      pc.close();
    }
  }

  private fail(detail: string, fatal = false): void {
    if (!this.pc) return; // already closed
    this.close();
    this.events.onStatus("closed", detail, fatal);
  }
}

/** Signal-server errors that retrying won't fix: wrong secret, a target that
 * isn't a valid host, or a protocol-order bug. (`unknown_target` is transient —
 * the host may just be momentarily offline — so it is NOT fatal.) */
// Refusals that retrying cannot fix. The identity codes join the list because
// a pinned device id will keep rejecting this browser's key until someone
// intervenes on the server; silently reconnecting forever would just hide it.
const FATAL_SIGNAL_CODES = new Set([
  "bad_auth",
  "target_not_host",
  "not_registered",
  "identity_required",
  "identity_mismatch",
  "bad_identity",
  "identity_failed",
  "replaced",
]);

/** The signal server's refusals in the user's terms. */
export function signalErrorText(code: string, message: string): string {
  switch (code) {
    case "bad_auth":
      return "the signal server refused the secret — check it in Settings";
    case "unknown_target":
      return "it's offline, or not connected to the signal server";
    case "replaced":
      return "Tether is connected from another tab of this browser";
    default:
      return message || code;
  }
}

/** The path in use, from an RTCStatsReport: the transport's selected
 * candidate pair, or (Firefox, which has no transport entry) the pair marked
 * selected. */
export function linkStatsFrom(report: { forEach(fn: (s: unknown) => void): void }): LinkStats | null {
  type Stat = {
    id: string;
    type: string;
    selectedCandidatePairId?: string;
    selected?: boolean;
    localCandidateId?: string;
    remoteCandidateId?: string;
    currentRoundTripTime?: number;
    candidateType?: string;
  };
  const byId = new Map<string, Stat>();
  let pair: Stat | undefined;
  let pairId: string | undefined;
  report.forEach((raw) => {
    const s = raw as Stat;
    byId.set(s.id, s);
    if (s.type === "transport") pairId = s.selectedCandidatePairId ?? pairId;
    if (s.type === "candidate-pair" && s.selected) pair = s;
  });
  if (pairId) pair = byId.get(pairId) ?? pair;
  if (!pair) return null;
  const relay = (id?: string) => id !== undefined && byId.get(id)?.candidateType === "relay";
  return {
    relayed: relay(pair.localCandidateId) || relay(pair.remoteCandidateId),
    rttMs: pair.currentRoundTripTime === undefined ? null : Math.round(pair.currentRoundTripTime * 1000),
  };
}
