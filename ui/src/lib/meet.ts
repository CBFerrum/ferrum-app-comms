// Video meetings (Comms' /api/app/comms/meet; Ferrum docs/plan/collaboration.md, C4): whether this
// server has them, and the links that open one. A meeting is `{kind}/{id}`: a chat channel's call,
// a calendar event's meeting or a room started here.

import { useQuery } from "@tanstack/react-query";
import { api, shell, t } from "@ferrum/client";

export const MEET = "/api/app/comms/meet";

export type MeetKind = "channel" | "event" | "room";

/** What Comms answers for a meeting the caller may join: LiveKit's address and their token. */
export interface MeetPass {
  url: string;
  token: string;
  title: string;
  /** A room's guest link (this app's path), while it has one. */
  guest_path?: string | null;
  /** This person's own identity in the call (what a host's Mute and Remove name). */
  identity?: string;
  /** The meeting record the host's controls act on (`Meeting`). */
  meeting?: string;
  /** Whether this person is a host of the meeting. */
  host?: boolean;
  /** Who may record: Everyone, or Hosts only. */
  recording_by?: string;
  /** The waiting room: Guests wait until a host lets them in (empty or Off: no one waits). */
  lobby?: string;
}

/** What a host may do to one person in the call: never to oneself (they leave instead), nothing as a guest of the room. */
export function controlsFor(host: boolean, me: string | undefined, participant: string): { mute: boolean; remove: boolean } {
  const others = host && !!participant && participant !== me;
  return { mute: others, remove: others };
}

/** Whether this person may start and stop a recording: everyone, or only hosts when the meeting says so. */
export const mayRecord = (host: boolean | undefined, by: string | undefined) => by !== "Hosts" || !!host;

/** A guest's answer, by what came back: a pass, the knock's "wait", or why not. `knocked`: they hold a knock. */
export type GuestState = "pass" | "waiting" | "refused" | "expired" | "failed";
export function guestState(answer: { status?: number; waiting?: boolean; token?: string }, knocked: boolean): GuestState {
  if (answer.waiting === true) return "waiting";
  if (typeof answer.token === "string") return "pass";
  if (answer.status === 403) return "refused";
  if (answer.status === 404 && knocked) return "expired";
  return "failed";
}

/** A person waiting to be let in (`GET …/knocks`). */
export interface Knock {
  id: string;
  name: string;
  waiting_since: string;
}

/** Whether the operator set up meetings (a LiveKit server). */
export function useMeetAvailable(enabled = true) {
  return useQuery({
    queryKey: ["meet", "available"],
    queryFn: ({ signal }) => api.get<{ available: boolean }>(MEET, undefined, signal).then((r) => r.available),
    enabled,
    retry: false,
    staleTime: 10 * 60_000,
  });
}

/** Whether the operator runs recordings too (LiveKit Egress beside LiveKit). */
export function useMeetRecordings(enabled = true) {
  return useQuery({
    queryKey: ["meet", "setup"],
    queryFn: ({ signal }) => api.get<{ available: boolean; recordings?: boolean }>(MEET, undefined, signal).then((r) => !!r.recordings),
    enabled,
    retry: false,
    staleTime: 10 * 60_000,
  });
}

/** A meeting's address, to share or to keep in a calendar event (Comms' own page). */
export const meetLink = (kind: MeetKind, id: string, origin = location.origin) => `${origin}/meet/${kind}/${id}`;

/** The page in this app (`/meet/{kind}/{id}`) a meeting link of this app opens, from today's links
 *  and the web app's earlier ones for a channel or a room (`/app/meet/…`; its event links are no longer served); null for others. */
export function meetPath(href: string | null | undefined, origin = location.origin): string | null {
  if (!href) return null;
  let url: URL;
  try {
    url = new URL(href.trim(), origin);
  } catch {
    return null;
  }
  const m = url.origin === origin ? /^(?:\/app\/meet\/(channel|room)|\/meet\/(channel|event|room))\/([0-9a-f-]{36})\/?$/i.exec(url.pathname) : null;
  return m ? `/meet/${(m[1] ?? m[2]).toLowerCase()}/${m[3].toLowerCase()}` : null;
}

/** What the browser and the device are, as far as opening a call goes. */
export interface Setting {
  /** A touch screen is the main way of pointing. */
  coarse: boolean;
  width: number;
}

/** Whether a call opens in a window of its own beside the page: on a computer yes; on a phone or
 *  a small tablet the call takes the whole screen, and Back returns to where it began. */
export const opensBeside = (s: Setting) => !s.coarse && s.width >= 768;

const here = (): Setting => ({
  coarse: typeof matchMedia === "function" && matchMedia("(pointer: coarse)").matches,
  width: typeof innerWidth === "number" ? innerWidth : 1024,
});

/** Opens a meeting in its companion window, which outlives the page that opened it (Ferrum
 *  docs/plan/apps-ui.md §12.6): inside the click, or the browser blocks it. A click with a modifier
 *  opens the link as the browser would, and so does one on a phone, where the call fills the screen. */
export function openCall(e: { preventDefault(): void; metaKey?: boolean; ctrlKey?: boolean; shiftKey?: boolean }, url: string, setting: Setting = here()) {
  if (e.metaKey || e.ctrlKey || e.shiftKey || !opensBeside(setting)) return;
  e.preventDefault();
  shell().companion({ kind: "meet", url, width: 1100, height: 720 });
}

/** What stands between this browser and a camera or microphone, in words; none if nothing does. */
export function mediaProblem(env: { secure: boolean; devices: boolean } = { secure: typeof isSecureContext === "boolean" ? isSecureContext : true, devices: typeof navigator !== "undefined" && !!navigator.mediaDevices?.getUserMedia }): string | null {
  if (!env.secure) return t("This page was not opened over a secure connection (https), so your browser will not let it use the camera or the microphone. You can still join and listen, and watch others.");
  if (!env.devices) return t("This browser cannot use a camera or a microphone. You can still join and listen, and watch others.");
  return null;
}

/** Whether a failure was the server saying video meetings are not set up (as opposed to this one failing). */
export const notSetUp = (message: string) => /not set up/i.test(message);

/** A recording of a meeting, as Comms keeps it (LiveKit Egress's status). */
export interface Recording {
  id: string;
  status: string;
  started_at: string;
  ended_at: string | null;
  location: string | null;
  error: string | null;
}

/** A segment's id: this browser's, unique in the meeting for this person. */
export const segmentId = (at: number, n: number) => `${at.toString(36)}-${n}`;

/** What a recording's status says, in words. */
export function recordingWords(r: Pick<Recording, "status" | "ended_at" | "location" | "error">): string {
  if (r.error) return `Failed: ${r.error}`;
  switch (r.status) {
    case "EGRESS_STARTING":
      return t("Starting");
    case "EGRESS_ACTIVE":
      return t("Recording");
    case "EGRESS_ENDING":
      return t("Finishing the file");
    case "EGRESS_COMPLETE":
      return r.location ? t("Saved at {location}", { location: r.location }) : t("Saved");
    case "EGRESS_LIMIT_REACHED":
      return t("Stopped at the server's limit");
    default:
      return r.ended_at ? "Ended" : r.status;
  }
}

// ───────────── raise hand, reactions and layout (LiveKit's data channel; no server) ─────────────

export const HAND_TOPIC = "ferrum.hand";
export const REACTION_TOPIC = "ferrum.reaction";
/** The most a message on these topics may weigh; anything larger is ignored. */
export const MAX_MESSAGE = 256;
/** How long a raised hand stays without being sent again (it is sent every 20 seconds while up). */
export const HAND_STALE_MS = 60_000;
export const HAND_REPEAT_MS = 20_000;
/** The reactions on offer: nothing else is ever shown. */
export const PALETTE = ["👍", "👏", "❤️", "😂", "😮", "🎉"] as const;

/** A raised hand: when it went up (the sender's word) and when it was last heard (ours). */
export interface Hand {
  at: number;
  seen: number;
}
export type Hands = ReadonlyMap<string, Hand>;

const decode = (bytes: Uint8Array): unknown => {
  if (bytes.byteLength > MAX_MESSAGE) return null;
  try {
    return JSON.parse(new TextDecoder().decode(bytes));
  } catch {
    return null;
  }
};

/** The hands still fresh at `now`. */
export const pruneHands = (state: Hands, now: number): Hands => new Map([...state].filter(([, h]) => now - h.seen < HAND_STALE_MS));

/** The hands after one message from `from` (LiveKit's identity of the sender, never the message's own say) at `now`;
 *  `null` means the sender left. Anything else than `{up: boolean, at: number}` is ignored; entries not heard for a minute go. */
export function hands(state: Hands, message: Uint8Array | null, from: string, now: number): Hands {
  const next = new Map(pruneHands(state, now));
  if (message === null) {
    next.delete(from);
    return next;
  }
  const m = decode(message);
  if (typeof m !== "object" || m === null) return next;
  const { up, at } = m as { up?: unknown; at?: unknown };
  if (up === false) next.delete(from);
  else if (up === true && typeof at === "number" && Number.isFinite(at)) next.set(from, { at: Math.min(at, now), seen: now });
  return next;
}

/** Who has a hand up, the first to raise it first. */
export const raisedOrder = (state: Hands): string[] => [...state].sort((a, b) => a[1].at - b[1].at || (a[0] < b[0] ? -1 : 1)).map(([who]) => who);

/** What a hand message says, to send. */
export const handMessage = (up: boolean, at: number) => new TextEncoder().encode(JSON.stringify(up ? { up, at } : { up }));

/** The emoji a reaction message carries, when it is one of the palette's and small enough; else none. */
export function acceptReaction(bytes: Uint8Array): string | null {
  const m = decode(bytes);
  const emoji = typeof m === "object" && m !== null ? (m as { emoji?: unknown }).emoji : undefined;
  return typeof emoji === "string" && (PALETTE as readonly string[]).includes(emoji) ? emoji : null;
}

export const reactionMessage = (emoji: string) => new TextEncoder().encode(JSON.stringify({ emoji }));

export type Layout = "auto" | "grid" | "speaker";
export const LAYOUTS: Layout[] = ["auto", "grid", "speaker"];
const LAYOUT_KEY = "ferrum.meet.layout";

/** The layout this browser keeps (default Automatic); storage may be absent or refuse. */
export function savedLayout(): Layout {
  try {
    const v = localStorage.getItem(LAYOUT_KEY);
    return (LAYOUTS as string[]).includes(v ?? "") ? (v as Layout) : "auto";
  } catch {
    return "auto";
  }
}
export function saveLayout(layout: Layout) {
  try {
    localStorage.setItem(LAYOUT_KEY, layout);
  } catch {
    /* kept for this visit only */
  }
}

/** What the stage shows: the grid, or one tile in focus (the rest in the carousel). `screen` is a shared screen's tile,
 *  `pinned` a tile someone pinned, `speaker` the one who spoke last (kept while nobody speaks). */
export function stageFor(layout: Layout, tiles: { screen?: string | null; pinned?: string | null; speaker?: string | null }): { mode: "grid" | "focus"; focus: string | null } {
  if (layout === "grid") return { mode: "grid", focus: null };
  const focus = tiles.screen ?? tiles.pinned ?? (layout === "speaker" ? (tiles.speaker ?? null) : null);
  return focus ? { mode: "focus", focus } : { mode: "grid", focus: null };
}

// ───────────── breakout rooms (Comms' Meeting operations open_breakouts, close_breakouts, broadcast) ─────────────

export const BREAKOUTS_TOPIC = "ferrum.breakouts";
/** After the rooms close, how long a person has before they are returned to the main room. */
export const RETURN_SECONDS = 30;

/** What Comms answers of the rooms (`GET …/breakouts`): hosts also get who sits where. */
export interface Breakouts {
  open: boolean;
  rooms: { n: number; name: string }[];
  seat: number | null;
  self_select: boolean;
  message: { text: string; at: string } | null;
  host: boolean;
  seats?: Record<string, number>;
}

/** Whom a seat belongs to, as the server keys it (Comms' `who`): a member's user id, a guest of a room or event whole. */
export function whoOf(identity: string): string {
  const i = identity.lastIndexOf(".");
  if (i < 0) return identity;
  return identity.startsWith("guest.") && identity.split(".").length === 2 ? identity : identity.slice(0, i);
}

/** Seats everyone but `me` (the host) round-robin over a shuffled list, one seat per person (`who`), so that rooms differ
 *  in size by at most one. `shuffle` is injected so that tests are not random. */
export function seatAutomatically(
  identities: string[],
  rooms: number,
  me: string,
  shuffle: <T>(items: T[]) => T[] = (items) => [...items].sort(() => Math.random() - 0.5),
): Record<string, number> {
  const mine = whoOf(me);
  const people = [...new Set(shuffle(identities.map(whoOf).filter((w) => w !== mine)))];
  const seats: Record<string, number> = {};
  people.forEach((w, i) => (seats[w] = (i % Math.max(rooms, 1)) + 1));
  return seats;
}

/** One person's place in the rooms. */
export type BreakoutState =
  | { step: "main" }
  | { step: "invited"; room: number | "choose" }
  | { step: "moving"; room: number }
  | { step: "in"; room: number }
  | { step: "returning"; seconds: number };

export type BreakoutEvent =
  /** The server's answer about the rooms (a poke, a connection, a timer asked for it). */
  | { type: "fetched"; open: boolean; seat: number | null }
  | { type: "join"; room: number }
  | { type: "joined" }
  /** A pass was refused: stay where we were, the screen shows the server's words. */
  | { type: "refused" }
  | { type: "back" }
  | { type: "tick" }
  /** The room was shut under us. */
  | { type: "shut" };

/** The arrows of the person's state: a failed fetch is no event at all, so the state is kept. */
export function breakoutStep(s: BreakoutState, e: BreakoutEvent): BreakoutState {
  switch (e.type) {
    case "fetched":
      if (s.step === "main" || s.step === "invited") return e.open ? { step: "invited", room: e.seat ?? "choose" } : { step: "main" };
      if (s.step === "in" && !e.open) return { step: "returning", seconds: RETURN_SECONDS };
      return s;
    case "join":
      return s.step === "invited" || s.step === "in" ? { step: "moving", room: e.room } : s;
    case "joined":
      return s.step === "moving" ? { step: "in", room: s.room } : s;
    case "refused":
      return s.step === "moving" ? { step: "invited", room: s.room } : s;
    case "tick":
      return s.step === "returning" ? (s.seconds <= 1 ? { step: "main" } : { step: "returning", seconds: s.seconds - 1 }) : s;
    case "back":
    case "shut":
      return s.step === "in" || s.step === "returning" ? { step: "main" } : s;
  }
}
