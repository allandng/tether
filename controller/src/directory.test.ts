import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { Directory } from "./directory";

class FakeSocket {
  static readonly OPEN = 1;
  static all: FakeSocket[] = [];
  readyState = 1;
  onmessage: ((e: { data: string }) => void) | null = null;
  onclose: (() => void) | null = null;
  closed = false;
  constructor() {
    FakeSocket.all.push(this);
  }
  send() {}
  close() {
    this.closed = true;
  }
  receive(msg: object) {
    this.onmessage?.({ data: JSON.stringify(msg) });
  }
}

let doc: EventTarget & { visibilityState: string };
let win: EventTarget;

beforeEach(() => {
  vi.useFakeTimers();
  FakeSocket.all = [];
  doc = Object.assign(new EventTarget(), { visibilityState: "visible" });
  win = new EventTarget();
  vi.stubGlobal("document", doc);
  vi.stubGlobal("window", win);
  vi.stubGlobal("WebSocket", FakeSocket);
});
afterEach(() => {
  vi.useRealTimers();
  vi.unstubAllGlobals();
});

function online() {
  const onState = vi.fn();
  const directory = new Directory({ onHosts: vi.fn(), onState });
  directory.start({ url: "ws://signal/ws", secret: "s", deviceId: "me", deviceName: "Me" });
  FakeSocket.all[0]!.receive({ type: "registered", ice_servers: [] });
  expect(onState).toHaveBeenLastCalledWith("online", undefined);
  return { directory, onState };
}

describe("Directory", () => {
  it("reconnects when the network changes, though its socket still looks open", () => {
    online();
    doc.dispatchEvent(new Event("visibilitychange"));
    expect(FakeSocket.all).toHaveLength(1); // merely looked at: nothing to redo
    win.dispatchEvent(new Event("online"));
    expect(FakeSocket.all).toHaveLength(2);
    expect(FakeSocket.all[0]!.closed).toBe(true);
  });

  it("leaves the list to another tab until the user comes back to this one", () => {
    const { onState } = online();
    FakeSocket.all[0]!.receive({ type: "error", code: "replaced", message: "" });
    expect(onState).toHaveBeenLastCalledWith("error", "open in another tab");
    vi.advanceTimersByTime(120_000);
    expect(FakeSocket.all).toHaveLength(1);
    doc.dispatchEvent(new Event("visibilitychange"));
    expect(FakeSocket.all).toHaveLength(2);
  });

  it("backs off between retries after a drop", () => {
    online();
    FakeSocket.all[0]!.onclose?.();
    vi.advanceTimersByTime(1400);
    expect(FakeSocket.all).toHaveLength(2);
    FakeSocket.all[1]!.onclose?.();
    vi.advanceTimersByTime(1300);
    expect(FakeSocket.all).toHaveLength(2);
    vi.advanceTimersByTime(1400);
    expect(FakeSocket.all).toHaveLength(3);
  });
});
