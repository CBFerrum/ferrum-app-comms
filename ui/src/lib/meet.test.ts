import { describe, expect, it } from "vitest";
import {
  PALETTE,
  acceptReaction,
  controlsFor,
  guestState,
  handMessage,
  hands,
  mayRecord,
  mediaProblem,
  meetLink,
  meetPath,
  notSetUp,
  openCall,
  opensBeside,
  raisedOrder,
  reactionMessage,
  recordingWords,
  segmentId,
  RETURN_SECONDS,
  breakoutStep,
  seatAutomatically,
  stageFor,
  whoOf,
  type BreakoutState,
  type Hands,
} from "./meet";

const ORIGIN = "https://erp.example.com";
const ID = "74486aa5-c53f-4a79-9861-c44e700c1197";

describe("meet", () => {
  it("opens this app's meeting links inside it", () => {
    expect(meetLink("event", ID, ORIGIN)).toBe(`${ORIGIN}/meet/event/${ID}`);
    expect(meetPath(meetLink("event", ID, ORIGIN), ORIGIN)).toBe(`/meet/event/${ID}`);
    expect(meetPath(`${ORIGIN}/app/meet/Room/${ID.toUpperCase()}/`, ORIGIN)).toBe(`/meet/room/${ID}`);
    expect(meetPath(`/app/meet/channel/${ID}`, ORIGIN)).toBe(`/meet/channel/${ID}`);
    expect(meetPath(`${ORIGIN}/meet/room/${ID}`, ORIGIN)).toBe(`/meet/room/${ID}`);
  });

  it("leaves other links alone", () => {
    for (const href of [
      "https://meet.google.com/abc-defg-hij",
      `https://evil.example.net/app/meet/event/${ID}`,
      `${ORIGIN}/app/meet/event/${ID}`,
      `${ORIGIN}/app/meet/space/${ID}`,
      `${ORIGIN}/meet/event/${ID}/extra`,
      `${ORIGIN}/app/drive?item=${ID}`,
      "not a link at all ::",
      "",
      null,
    ])
      expect(meetPath(href, ORIGIN), String(href)).toBeNull();
  });
});

describe("calls on phones", () => {
  it("opens a call beside the page on a computer and over it on a phone", () => {
    expect([opensBeside({ coarse: false, width: 1280 }), opensBeside({ coarse: true, width: 1280 }), opensBeside({ coarse: false, width: 390 }), opensBeside({ coarse: true, width: 820 })]).toEqual([true, false, false, false]);
    const click = () => ({ prevented: false, preventDefault() { this.prevented = true; } });
    const phone = click();
    openCall(phone, "/meet/room/1", { coarse: true, width: 390 });
    expect(phone.prevented).toBe(false); // the link goes where it points
    const keyed = { ...click(), ctrlKey: true };
    openCall(keyed, "/meet/room/1", { coarse: false, width: 1280 });
    expect(keyed.prevented).toBe(false);
  });

  it("says what keeps a camera and microphone from working", () => {
    expect(mediaProblem({ secure: true, devices: true })).toBeNull();
    expect(mediaProblem({ secure: false, devices: false })).toContain("secure connection");
    expect(mediaProblem({ secure: true, devices: false })).toContain("cannot use a camera");
  });

  it("tells a meeting server that is not there from one that failed", () => {
    expect(notSetUp("video meetings are not set up on this server")).toBe(true);
    expect(notSetUp("could not establish signal connection")).toBe(false);
  });
});

describe("what a call keeps", () => {
  it("names each caption segment by when it was heard, and its place", () => {
    expect(segmentId(1_700_000_000_000, 3)).toBe("loyw3v28-3");
    expect(segmentId(0, 0)).toMatch(/^[a-z0-9._-]+$/);
  });

  it("says where a recording stands", () => {
    expect(recordingWords({ status: "EGRESS_ACTIVE", ended_at: null, location: null, error: null })).toBe("Recording");
    expect(recordingWords({ status: "EGRESS_COMPLETE", ended_at: "x", location: "s3://m/1.mp4", error: null })).toBe("Saved at s3://m/1.mp4");
    expect(recordingWords({ status: "EGRESS_FAILED", ended_at: "x", location: null, error: "no space" })).toBe("Failed: no space");
  });
});

describe("a host's controls", () => {
  it("offers Mute and Remove to a host for others, never for oneself or to anyone else", () => {
    expect(controlsFor(true, "me.1", "you.1")).toEqual({ mute: true, remove: true });
    expect(controlsFor(true, "me.1", "me.1")).toEqual({ mute: false, remove: false });
    expect(controlsFor(false, "me.1", "you.1")).toEqual({ mute: false, remove: false });
    expect(controlsFor(true, undefined, "")).toEqual({ mute: false, remove: false });
  });

  it("hides Record from a non-host only when the meeting says hosts record", () => {
    expect([mayRecord(false, "Everyone"), mayRecord(false, undefined), mayRecord(false, "Hosts"), mayRecord(true, "Hosts")]).toEqual([true, true, false, true]);
  });
});

describe("a guest's answers", () => {
  it("maps a pass, a wait, a refusal and an expiry", () => {
    expect(guestState({ token: "t" }, false)).toBe("pass");
    expect(guestState({ waiting: true }, true)).toBe("waiting");
    expect(guestState({ status: 403 }, true)).toBe("refused");
    expect(guestState({ status: 404 }, true)).toBe("expired");
    expect(guestState({ status: 404 }, false)).toBe("failed");
    expect(guestState({ status: 500 }, true)).toBe("failed");
  });
});

describe("raised hands", () => {
  const empty: Hands = new Map();
  const say = (state: Hands, up: boolean, at: number, from: string, now: number) => hands(state, handMessage(up, at), from, now);

  it("lists them in the order they were raised, by LiveKit's sender", () => {
    let s = say(empty, true, 2000, "bo", 2100);
    s = say(s, true, 1000, "ana", 2200);
    expect(raisedOrder(s)).toEqual(["ana", "bo"]);
    s = say(s, false, 0, "ana", 2300);
    expect(raisedOrder(s)).toEqual(["bo"]);
  });

  it("drops a hand when its person leaves, and one not heard for a minute", () => {
    let s = say(empty, true, 1000, "ana", 1000);
    s = say(s, true, 1500, "bo", 30_000);
    expect(raisedOrder(hands(s, null, "ana", 30_001))).toEqual(["bo"]);
    expect(raisedOrder(hands(s, handMessage(true, 1500), "bo", 61_001))).toEqual(["bo"]);
    expect(raisedOrder(hands(s, new TextEncoder().encode("{}"), "cy", 61_001))).toEqual(["bo"]);
    expect(raisedOrder(hands(s, new TextEncoder().encode("{}"), "cy", 91_000))).toEqual([]);
  });

  it("ignores garbage, oversized messages and a time from the future", () => {
    const bad = ["not json", "[1]", "null", '{"up":"yes","at":1}', '{"up":true}', '{"up":true,"at":"1"}', `{"up":true,"at":1,"pad":"${"x".repeat(300)}"}`];
    for (const b of bad) expect(hands(empty, new TextEncoder().encode(b), "ana", 10).size, b).toBe(0);
    expect(hands(empty, new Uint8Array([0xff, 0xfe]), "ana", 10).size).toBe(0);
    expect(hands(empty, handMessage(true, 9_999_999), "ana", 10).get("ana")?.at).toBe(10);
  });
});

describe("reactions", () => {
  it("accepts a palette emoji and nothing else", () => {
    for (const e of PALETTE) expect(acceptReaction(reactionMessage(e))).toBe(e);
    for (const b of ['{"emoji":"💩"}', '{"emoji":"<b>"}', '{"emoji":1}', "{}", "nope", `{"emoji":"👍","pad":"${"x".repeat(300)}"}`]) expect(acceptReaction(new TextEncoder().encode(b)), b).toBeNull();
  });
});

describe("the stage", () => {
  it("is the grid unless a layout or a tile says otherwise", () => {
    expect(stageFor("grid", { screen: "s", pinned: "p", speaker: "v" })).toEqual({ mode: "grid", focus: null });
    expect(stageFor("auto", {})).toEqual({ mode: "grid", focus: null });
    expect(stageFor("auto", { pinned: "p", speaker: "v" })).toEqual({ mode: "focus", focus: "p" });
    expect(stageFor("auto", { screen: "s", pinned: "p" })).toEqual({ mode: "focus", focus: "s" });
    expect(stageFor("auto", { speaker: "v" })).toEqual({ mode: "grid", focus: null });
  });

  it("puts the speaker in focus when nothing is shared or pinned", () => {
    expect(stageFor("speaker", { speaker: "v" })).toEqual({ mode: "focus", focus: "v" });
    expect(stageFor("speaker", { pinned: "p", speaker: "v" })).toEqual({ mode: "focus", focus: "p" });
    expect(stageFor("speaker", { screen: "s", pinned: "p", speaker: "v" })).toEqual({ mode: "focus", focus: "s" });
    expect(stageFor("speaker", {})).toEqual({ mode: "grid", focus: null });
  });
});

describe("breakout rooms", () => {
  const main: BreakoutState = { step: "main" };
  it("keys a seat as the server does", () => {
    expect([whoOf("u.1"), whoOf("guest.abc.1"), whoOf("guest.abc"), whoOf("plain")]).toEqual(["u", "guest.abc", "guest.abc", "plain"]);
  });

  it("seats everyone but the host, rooms differing by at most one", () => {
    const ids = ["a.1", "b.1", "c.1", "d.1", "e.1", "host.9", "a.2"];
    const seats = seatAutomatically(ids, 2, "host.3", (x) => x);
    expect(Object.keys(seats).sort()).toEqual(["a", "b", "c", "d", "e"]);
    const sizes = [1, 2].map((r) => Object.values(seats).filter((n) => n === r).length);
    expect(Math.abs(sizes[0] - sizes[1])).toBeLessThanOrEqual(1);
    expect(seatAutomatically(["g.1"], 3, "h.1", (x) => x)).toEqual({ g: 1 });
  });

  it("walks main, invited, moving, in, returning and main again", () => {
    let s = breakoutStep(main, { type: "fetched", open: true, seat: 2 });
    expect(s).toEqual({ step: "invited", room: 2 });
    s = breakoutStep(s, { type: "join", room: 2 });
    expect(s).toEqual({ step: "moving", room: 2 });
    s = breakoutStep(s, { type: "joined" });
    expect(s).toEqual({ step: "in", room: 2 });
    s = breakoutStep(s, { type: "fetched", open: false, seat: null });
    expect(s).toEqual({ step: "returning", seconds: RETURN_SECONDS });
    for (let i = 0; i < RETURN_SECONDS - 1; i++) s = breakoutStep(s, { type: "tick" });
    expect(s).toEqual({ step: "returning", seconds: 1 });
    expect(breakoutStep(s, { type: "tick" })).toEqual(main);
  });

  it("chooses when there is no seat, drops the invitation when the rooms close, and returns at once when asked or shut", () => {
    expect(breakoutStep(main, { type: "fetched", open: true, seat: null })).toEqual({ step: "invited", room: "choose" });
    expect(breakoutStep({ step: "invited", room: 1 }, { type: "fetched", open: false, seat: null })).toEqual(main);
    expect(breakoutStep({ step: "in", room: 1 }, { type: "back" })).toEqual(main);
    expect(breakoutStep({ step: "returning", seconds: 9 }, { type: "back" })).toEqual(main);
    expect(breakoutStep({ step: "in", room: 3 }, { type: "shut" })).toEqual(main);
  });

  it("stays where it was when a pass is refused, and ignores what does not apply", () => {
    expect(breakoutStep({ step: "moving", room: 2 }, { type: "refused" })).toEqual({ step: "invited", room: 2 });
    expect(breakoutStep({ step: "in", room: 2 }, { type: "fetched", open: true, seat: 1 })).toEqual({ step: "in", room: 2 });
    expect(breakoutStep(main, { type: "join", room: 1 })).toEqual(main);
    expect(breakoutStep(main, { type: "tick" })).toEqual(main);
    expect(breakoutStep(main, { type: "joined" })).toEqual(main);
  });
});
