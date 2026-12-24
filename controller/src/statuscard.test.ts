import { describe, expect, it } from "vitest";
import { NO_PICTURE_HINT_MS, type SessionState, statusCard } from "./statuscard";

const state = (s: Partial<SessionState>): SessionState => ({
  name: "Studio",
  status: "connecting",
  detail: "",
  fatal: false,
  retryInMs: null,
  pairing: "none",
  hasPicture: false,
  waitingMs: 0,
  macHost: false,
  ...s,
});

describe("statusCard", () => {
  it("is out of the way once the screen shows", () => {
    expect(statusCard(state({ status: "connected", hasPicture: true }))).toBeNull();
  });

  it("explains a connected session with no picture only after a moment", () => {
    const early = statusCard(state({ status: "connected", waitingMs: 100, macHost: true }));
    expect(early).toMatchObject({ busy: true, detail: "" });
    const mac = statusCard(state({ status: "connected", waitingMs: NO_PICTURE_HINT_MS, macHost: true }));
    expect(mac?.detail).toContain("Screen Recording");
    const pc = statusCard(state({ status: "connected", waitingMs: NO_PICTURE_HINT_MS }));
    expect(pc?.detail).not.toContain("Screen Recording");
  });

  it("asks for a code, and says when one was wrong", () => {
    expect(statusCard(state({ pairing: "needed" }))).toMatchObject({ pairForm: true, problem: false, busy: false });
    expect(statusCard(state({ pairing: "failed" }))).toMatchObject({ pairForm: true, problem: true });
    // the form goes away while a code is being checked, so it can't be sent twice
    expect(statusCard(state({ pairing: "checking" }))).toMatchObject({ pairForm: false, busy: true });
  });

  it("counts down to the next attempt and offers to skip the wait", () => {
    const card = statusCard(state({ status: "closed", detail: "the host didn't answer", retryInMs: 2400 }));
    expect(card).toMatchObject({ detail: "The host didn't answer. Trying again in 3 s.", retry: "Try now" });
  });

  it("promises no retry after a fatal close", () => {
    const card = statusCard(state({ status: "closed", detail: "wrong secret", fatal: true }));
    expect(card?.detail).toBe("Wrong secret.");
    expect(card?.retry).toBe("Connect again");
  });
});
