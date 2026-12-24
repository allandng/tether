// What the card over the remote screen says whenever there is no live picture:
// connecting, asking for a pairing code, retrying, or stopped. Pure, so the
// wording and which controls appear are unit-tested; main.ts renders it.

export type Pairing = "none" | "needed" | "failed" | "checking";

export interface SessionState {
  /** The machine's name or address. */
  name: string;
  status: "connecting" | "connected" | "closed";
  /** Why it closed. */
  detail: string;
  /** Closed for good: nothing will retry on its own. */
  fatal: boolean;
  /** Until the next automatic attempt; null when none is scheduled. */
  retryInMs: number | null;
  pairing: Pairing;
  /** A frame has arrived on this connection. */
  hasPicture: boolean;
  /** How long the connection has been up without one. */
  waitingMs: number;
  /** The host is a Mac, where a blank screen usually means a missing grant. */
  macHost: boolean;
}

export interface StatusCard {
  title: string;
  detail: string;
  /** Show the spinner: something is in progress. */
  busy: boolean;
  /** The detail is a problem, not progress. */
  problem: boolean;
  pairForm: boolean;
  /** Label of the retry button, if there is one. */
  retry: string | null;
}

/** A blank screen is normal for a moment; past this, say what to check. */
export const NO_PICTURE_HINT_MS = 5000;

const sentence = (s: string) => (s ? s[0]!.toUpperCase() + s.slice(1) + (/[.!?…]$/.test(s) ? "" : ".") : "");

/** null while the remote screen is showing. */
export function statusCard(s: SessionState): StatusCard | null {
  const card = { detail: "", busy: false, problem: false, pairForm: false, retry: null };
  if (s.status === "connected") {
    if (s.hasPicture) return null;
    const stuck = s.waitingMs >= NO_PICTURE_HINT_MS;
    return {
      ...card,
      title: `Waiting for ${s.name}’s screen…`,
      detail: !stuck
        ? ""
        : s.macHost
          ? "Nothing has arrived yet. On the Mac, check that tetherd is allowed under System Settings → Privacy & Security → Screen Recording."
          : "Nothing has arrived yet. The computer may be locked or its display asleep.",
      busy: true,
    };
  }
  if (s.status === "connecting") {
    if (s.pairing === "none") return { ...card, title: `Connecting to ${s.name}…`, busy: true };
    if (s.pairing === "checking") return { ...card, title: `Pairing with ${s.name}…`, busy: true };
    const failed = s.pairing === "failed";
    return {
      ...card,
      title: `Pair with ${s.name}`,
      detail: failed
        ? "That code is wrong or has expired. Run “tetherd pair” on that computer for a new one."
        : "Run “tetherd pair” on that computer and enter the code it shows.",
      problem: failed,
      pairForm: true,
    };
  }
  const why = sentence(s.detail);
  if (s.fatal) {
    return { ...card, title: `Not connected to ${s.name}`, detail: why, problem: true, retry: "Connect again" };
  }
  const seconds = Math.ceil((s.retryInMs ?? 0) / 1000);
  const next = seconds > 0 ? `Trying again in ${seconds} s.` : "Trying again…";
  return {
    ...card,
    title: `Can’t reach ${s.name}`,
    detail: why ? `${why} ${next}` : next,
    problem: true,
    retry: "Try now",
  };
}
