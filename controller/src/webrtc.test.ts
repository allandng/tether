import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { CONNECT_TIMEOUT_MS, type ConnectionEvents } from "./connection";
import { DISCONNECT_GRACE_MS, WebRtcTransport, linkStatsFrom } from "./webrtc";

class FakeChannel extends EventTarget {
  readyState = "connecting";
  binaryType = "";
  bufferedAmount = 0;
  onopen: (() => void) | null = null;
  onclose: (() => void) | null = null;
  onmessage: ((e: { data: unknown }) => void) | null = null;
  readonly sent: Uint8Array[] = [];
  send(bytes: Uint8Array) {
    this.sent.push(bytes);
  }
  open() {
    this.readyState = "open";
    this.onopen?.();
  }
}

class FakePeer {
  static last: FakePeer;
  connectionState = "new";
  localDescription: { sdp: string } | null = null;
  remoteDescription: { sdp: string } | null = null;
  onconnectionstatechange: (() => void) | null = null;
  readonly channels: Record<string, FakeChannel> = {};
  readonly candidates: unknown[] = [];
  closed = false;
  /** Lets the test decide when setRemoteDescription finishes. */
  applyAnswer: () => void = () => {};
  constructor() {
    FakePeer.last = this;
  }
  createDataChannel(label: string) {
    return (this.channels[label] = new FakeChannel());
  }
  addTransceiver() {}
  setConfiguration() {}
  createOffer = async () => ({ type: "offer", sdp: "offer-sdp" });
  setLocalDescription = async (d: { sdp: string }) => {
    this.localDescription = d;
  };
  setRemoteDescription = (d: { sdp: string }) =>
    new Promise<void>((resolve) => {
      this.applyAnswer = () => {
        this.remoteDescription = d;
        resolve();
      };
    });
  addIceCandidate = async (c: unknown) => {
    if (!this.remoteDescription) throw new Error("InvalidStateError");
    this.candidates.push(c);
  };
  become(state: string) {
    this.connectionState = state;
    this.onconnectionstatechange?.();
  }
  close() {
    this.closed = true;
  }
}

class FakeSocket {
  static readonly OPEN = 1;
  static last: FakeSocket;
  readyState = 1;
  onmessage: ((e: { data: string }) => void) | null = null;
  onclose: (() => void) | null = null;
  readonly sent: string[] = [];
  constructor(readonly url: string) {
    FakeSocket.last = this;
  }
  send(text: string) {
    this.sent.push(text);
  }
  close() {}
  receive(msg: object) {
    this.onmessage?.({ data: JSON.stringify(msg) });
  }
}

const flush = () => vi.advanceTimersByTimeAsync(0);

function dial() {
  const onStatus = vi.fn();
  const events = { onStatus } as unknown as ConnectionEvents;
  const transport = new WebRtcTransport(events);
  transport.connect({
    signalUrl: "ws://signal/ws",
    secret: "s",
    deviceId: "me",
    deviceName: "Me",
    targetHostId: "mac",
  });
  onStatus.mockClear(); // "connecting"
  return { transport, onStatus, pc: FakePeer.last, signal: FakeSocket.last };
}

beforeEach(() => {
  vi.useFakeTimers();
  vi.stubGlobal("RTCPeerConnection", FakePeer);
  vi.stubGlobal("WebSocket", FakeSocket);
});
afterEach(() => {
  vi.useRealTimers();
  vi.unstubAllGlobals();
});

describe("WebRtcTransport setup", () => {
  it("keeps candidates that overtake the answer", async () => {
    const { pc, signal } = dial();
    signal.receive({ type: "registered", ice_servers: [] });
    await flush();
    expect(JSON.parse(signal.sent.at(-1)!)).toMatchObject({ type: "offer", target: "mac" });

    signal.receive({ type: "answer", from: "mac", sdp: "answer-sdp" });
    signal.receive({ type: "ice", from: "mac", candidate: '{"candidate":"first"}' });
    signal.receive({ type: "ice", from: "mac", candidate: "not json" });
    await flush();
    expect(pc.candidates).toEqual([]);

    pc.applyAnswer();
    await flush();
    signal.receive({ type: "ice", from: "mac", candidate: '{"candidate":"second"}' });
    await flush();
    expect(pc.candidates).toEqual([{ candidate: "first" }, { candidate: "second" }]);
  });

  it("gives up on a host that never answers, and allows a retry", async () => {
    const { onStatus, pc, signal } = dial();
    signal.receive({ type: "registered", ice_servers: [] });
    await vi.advanceTimersByTimeAsync(CONNECT_TIMEOUT_MS + 1);
    expect(onStatus).toHaveBeenCalledExactlyOnceWith("closed", "the host didn't answer", false);
    expect(pc.closed).toBe(true);
  });

  it("tells a dead signal server from a silent host", async () => {
    const { onStatus } = dial();
    await vi.advanceTimersByTimeAsync(CONNECT_TIMEOUT_MS + 1);
    expect(onStatus).toHaveBeenCalledExactlyOnceWith("closed", "the signal server didn't answer", false);
  });

  it("explains a wrong secret and doesn't retry it", () => {
    const { onStatus, signal } = dial();
    signal.receive({ type: "error", code: "bad_auth", message: "bad secret" });
    expect(onStatus).toHaveBeenCalledExactlyOnceWith("closed", expect.stringContaining("Settings"), true);
  });

  it("reports nothing after close", async () => {
    const { transport, onStatus, pc, signal } = dial();
    pc.channels["tether-ctl"]!.open(); // arms the handshake timer
    transport.close();
    pc.channels["tether-ctl"]!.onclose?.();
    signal.onclose?.();
    await vi.advanceTimersByTimeAsync(120_000);
    expect(onStatus).not.toHaveBeenCalled();
  });
});

describe("WebRtcTransport once up", () => {
  const up = () => {
    const d = dial();
    d.pc.channels["tether-ctl"]!.open();
    vi.clearAllTimers(); // the handshake isn't under test
    return d;
  };

  it("rides out a short network blip", async () => {
    const { onStatus, pc } = up();
    pc.become("disconnected");
    await vi.advanceTimersByTimeAsync(DISCONNECT_GRACE_MS - 1);
    pc.become("connected");
    await vi.advanceTimersByTimeAsync(DISCONNECT_GRACE_MS * 2);
    expect(onStatus).not.toHaveBeenCalled();

    pc.become("disconnected");
    await vi.advanceTimersByTimeAsync(DISCONNECT_GRACE_MS + 1);
    expect(onStatus).toHaveBeenCalledExactlyOnceWith("closed", "connection lost", false);
  });

  it("says goodbye before hanging up, so the host stops capturing", async () => {
    const { transport, pc } = up();
    transport.close();
    expect(Array.from(pc.channels["tether-ctl"]!.sent.at(-1)!)).toEqual([2, 0, 0, 0, 0x13, 3]);
    expect(pc.closed).toBe(false);
    await vi.advanceTimersByTimeAsync(1000);
    expect(pc.closed).toBe(true);
  });

  it("doesn't need the signal server any more", () => {
    const { onStatus, signal } = up();
    signal.receive({ type: "error", code: "unknown_target", message: "mac is not online" });
    signal.onclose?.();
    expect(onStatus).not.toHaveBeenCalled();
  });

  it("yields to another tab instead of fighting it for the host", () => {
    const { onStatus, signal } = up();
    signal.receive({ type: "error", code: "replaced", message: "" });
    expect(onStatus).toHaveBeenCalledExactlyOnceWith("closed", expect.stringContaining("another tab"), true);
  });
});

describe("linkStatsFrom", () => {
  const report = (...stats: object[]) => stats;
  const candidates = [
    { id: "L", type: "local-candidate", candidateType: "host" },
    { id: "R", type: "remote-candidate", candidateType: "srflx" },
    { id: "T", type: "local-candidate", candidateType: "relay" },
  ];

  it("reads the transport's selected pair", () => {
    const pairs = [
      { id: "P1", type: "candidate-pair", localCandidateId: "T", remoteCandidateId: "R", currentRoundTripTime: 0.2 },
      { id: "P2", type: "candidate-pair", localCandidateId: "L", remoteCandidateId: "R", currentRoundTripTime: 0.0124 },
    ];
    const via = (id: string) => report({ id: "t", type: "transport", selectedCandidatePairId: id }, ...pairs, ...candidates);
    expect(linkStatsFrom(via("P2"))).toEqual({ relayed: false, rttMs: 12 });
    expect(linkStatsFrom(via("P1"))).toEqual({ relayed: true, rttMs: 200 });
  });

  it("falls back to Firefox's selected flag, and to nothing", () => {
    const pair = { id: "P", type: "candidate-pair", selected: true, localCandidateId: "L", remoteCandidateId: "R" };
    expect(linkStatsFrom(report(pair, ...candidates))).toEqual({ relayed: false, rttMs: null });
    expect(linkStatsFrom(report(...candidates))).toBeNull();
  });
});
