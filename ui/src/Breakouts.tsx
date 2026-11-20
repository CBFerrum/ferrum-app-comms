// Breakout rooms in the call (Comms' Meeting operations open_breakouts, close_breakouts and broadcast, and the routes
// under /meet/{kind}/{id}/breakouts). A host opens rooms and seats people; everyone in the call is poked and asks Comms
// what is true now: a poke on LiveKit's data channel is never read for content and never trusted for who sent it.
// What is shown always comes from the server's answer, and a pass is replaced only after the new one arrived. Moving to
// another room reconnects with the new pass (the Stage mounts the call again for it).

import { useParticipants, useRoomContext } from "@livekit/components-react";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { DisconnectReason, RoomEvent } from "livekit-client";
import { createContext, useCallback, useContext, useEffect, useMemo, useReducer, useRef, useState } from "react";
import { Button } from "@ferrum/kit/primitives";
import { ApiError, api, docPath, errorMessage, newKey, t as tr, isolate } from "@ferrum/client";
import { confirmDialog, Dialog, toast } from "@ferrum/kit";
import {
  BREAKOUTS_TOPIC,
  MEET,
  RETURN_SECONDS,
  breakoutStep,
  seatAutomatically,
  whoOf,
  type BreakoutState,
  type Breakouts,
  type MeetKind,
  type MeetPass,
} from "./lib/meet";

/** Replaces the pass the call runs on (and the room it is for: none is the main room). */
export type Move = (pass: MeetPass, room: number | null) => void;
export const MoveContext = createContext<Move | null>(null);
export const useMove = () => useContext(MoveContext);

/** What the call is part of, for the routes: a member's meeting, or a guest's tenant (a guest proves themselves with their pass). */
export type Where = { kind: MeetKind; id: string; guest?: undefined } | { guest: { tenant: string; pass: string }; kind?: undefined; id?: undefined };

const none: Breakouts = { open: false, rooms: [], seat: null, self_select: false, message: null, host: false };
const key = (w: Where) => ["meet", "breakouts", w.kind ?? "guest", w.id ?? ""];

/** A member's pass for a room, or the main room when none. */
async function passFor(where: Where, room: number | null, pass: MeetPass): Promise<MeetPass> {
  if (where.guest) {
    const url = `/api/site/${encodeURIComponent(where.guest.tenant)}/comms/meet/breakout`;
    const r = await api.post<MeetPass & { room: number | null }>(url, room === null ? { pass: pass.token, back: true } : { pass: pass.token, room });
    return { ...r, title: pass.title };
  }
  if (room === null) return api.post<MeetPass>(`${MEET}/${where.kind}/${where.id}/token`);
  const r = await api.post<{ url: string; token: string; title: string }>(`${MEET}/${where.kind}/${where.id}/breakout/token`, { room });
  return { ...pass, ...r };
}

interface ParticipantProps {
  where: Where;
  /** The pass the call runs on now. */
  pass: MeetPass;
  /** The breakout room this call is in; none is the main room. */
  room: number | null;
}

/** The person's own part: asked into a room, in it, told it is closing, and returned. Inside the call. */
export function BreakoutParticipant({ where, pass, room: inRoom }: ParticipantProps) {
  const livekit = useRoomContext();
  const move = useMove();
  const [state, dispatch] = useReducer(breakoutStep, inRoom === null ? { step: "main" } : { step: "in", room: inRoom }) as [BreakoutState, (e: Parameters<typeof breakoutStep>[1]) => void];
  const [plan, setPlan] = useState<Breakouts>(none);
  const [hidden, setHidden] = useState(false);
  const [problem, setProblem] = useState<string | null>(null);
  const [said, setSaid] = useState<string | null>(null);
  const heard = useRef<string | null>(null);
  const returning = useRef(false);

  const fetchPlan = useCallback(async () => {
    try {
      if (where.guest) {
        // A guest has no signed-in routes: their pass asks. A seat answers with a pass; a refusal while in a room means the rooms closed.
        const r = await api.post<{ room: number | null; breakouts: Breakouts }>(`/api/site/${encodeURIComponent(where.guest.tenant)}/comms/meet/breakout`, { pass: where.guest.pass });
        setPlan({ ...r.breakouts, seat: r.room });
        dispatch({ type: "fetched", open: true, seat: r.room });
      } else {
        const p = await api.get<Breakouts>(`${MEET}/${where.kind}/${where.id}/breakouts`);
        setPlan(p);
        dispatch({ type: "fetched", open: p.open, seat: p.seat });
        if (p.message && p.message.at !== heard.current) {
          heard.current = p.message.at;
          setSaid(p.message.text);
        }
      }
      setProblem(null);
    } catch (e) {
      if (where.guest && e instanceof ApiError && e.status === 404) dispatch({ type: "fetched", open: false, seat: null });
      else setProblem(errorMessage(e));
    }
  }, [where]);

  // Asked when the call starts, on every poke, and now and then in case a poke was missed.
  useEffect(() => {
    void fetchPlan();
    const onData = (_p: Uint8Array, _from: unknown, _kind: unknown, topic?: string) => topic === BREAKOUTS_TOPIC && void fetchPlan();
    livekit.on(RoomEvent.DataReceived, onData);
    const every = setInterval(() => void fetchPlan(), 30_000);
    return () => {
      livekit.off(RoomEvent.DataReceived, onData);
      clearInterval(every);
    };
  }, [livekit, fetchPlan]);

  const join = async (n: number) => {
    dispatch({ type: "join", room: n });
    try {
      const next = await passFor(where, n, pass);
      move?.(next, n);
    } catch (e) {
      dispatch({ type: "refused" });
      toast(errorMessage(e), "error");
    }
  };
  const back = useCallback(async () => {
    if (returning.current) return;
    returning.current = true;
    try {
      move?.(await passFor(where, null, pass), null);
    } catch (e) {
      returning.current = false;
      toast(errorMessage(e), "error");
    }
  }, [where, pass, move]);

  // The rooms closing: a countdown (announced once, not each second), then the main room; a room shut under us returns at once.
  useEffect(() => {
    if (state.step !== "returning") return;
    const timer = setInterval(() => dispatch({ type: "tick" }), 1000);
    return () => clearInterval(timer);
  }, [state.step]);
  useEffect(() => {
    if (inRoom !== null && state.step === "main") void back();
  }, [state.step, inRoom, back]);
  useEffect(() => {
    const onGone = (reason?: DisconnectReason) => {
      if (inRoom !== null && reason === DisconnectReason.ROOM_DELETED) dispatch({ type: "shut" });
    };
    livekit.on(RoomEvent.Disconnected, onGone);
    return () => void livekit.off(RoomEvent.Disconnected, onGone);
  }, [livekit, inRoom]);
  useEffect(() => setHidden(false), [state.step === "invited" ? String(state.room) : "-"]); // eslint-disable-line react-hooks/exhaustive-deps

  const name = (n: number) => plan.rooms.find((r) => r.n === n)?.name ?? tr("Room {n}", { n });
  return (
    <>
      {inRoom !== null && (
        <div className="absolute start-1/2 top-2 z-30 flex -translate-x-1/2 flex-wrap items-center gap-2 rounded bg-background/90 px-3 py-1 text-xs shadow" role="group" aria-label={tr("Breakout room")}>
          <strong>{isolate(name(inRoom))}</strong>
          {state.step === "returning" ? (
            <>
              <span role="status">{tr("The rooms are closing. You return in {n} seconds", { n: RETURN_SECONDS })}</span>
              <Button size="xs" onClick={() => void back()}>
                {tr("Return now")}
              </Button>
            </>
          ) : (
            <Button size="xs" variant="outline" onClick={() => void back()}>
              {tr("Back to the main room")}
            </Button>
          )}
        </div>
      )}
      {said && (
        <div className="absolute inset-x-0 top-12 z-30 mx-auto flex max-w-lg items-center justify-between gap-2 rounded bg-background/90 px-3 py-2 text-sm shadow" role="status">
          <span>{isolate(said)}</span>
          <Button size="xs" variant="ghost" onClick={() => setSaid(null)}>
            {tr("Dismiss")}
          </Button>
        </div>
      )}
      {problem && state.step !== "main" && (
        <p className="absolute start-2 bottom-24 z-30 rounded bg-background/90 px-2 py-1 text-xs" role="alert">
          {isolate(problem)}{" "}
          <Button size="xs" variant="ghost" onClick={() => void fetchPlan()}>
            {tr("Retry")}
          </Button>
        </p>
      )}
      {(state.step === "invited" || state.step === "moving") && !hidden && (
        <Dialog
          open
          title={state.room === "choose" ? tr("Choose a room") : tr("You are asked into {room}", { room: name(state.room as number) })}
          onClose={() => setHidden(true)}
          footer={
            <Button variant="outline" onClick={() => setHidden(true)}>
              {tr("Not now")}
            </Button>
          }
        >
          {state.step === "moving" ? (
            <p className="text-sm text-muted-foreground">{tr("Moving…")}</p>
          ) : state.room === "choose" ? (
            <ul className="grid gap-2" aria-label={tr("Rooms")}>
              {plan.rooms.map((r) => (
                <li key={r.n} className="flex items-center justify-between gap-2 text-sm">
                  {isolate(r.name)}
                  <Button size="xs" onClick={() => void join(r.n)}>
                    {tr("Join")}
                  </Button>
                </li>
              ))}
            </ul>
          ) : (
            <Button onClick={() => void join(state.room as number)}>{tr("Join now")}</Button>
          )}
        </Dialog>
      )}
    </>
  );
}

/** The host's part, in the People panel: plan, seat, open; while open the rooms with their people, a message, close. */
export function BreakoutHost({ where, meeting, me, pass }: { where: Where; meeting?: string; me?: string; pass: MeetPass }) {
  const qc = useQueryClient();
  const move = useMove();
  const livekit = useRoomContext();
  const people = useParticipants();
  const state = useQuery({
    queryKey: key(where),
    queryFn: () => api.get<Breakouts>(`${MEET}/${where.kind}/${where.id}/breakouts`),
    enabled: !!where.kind,
    refetchInterval: 5_000,
  });
  const plan = state.data ?? none;
  const [rooms, setRooms] = useState(2);
  const [auto, setAuto] = useState(true);
  const [seats, setSeats] = useState<Record<string, number>>({});
  const [text, setText] = useState("");
  // One key for the dialog's opening: a second press sends the same key, and a new plan makes a new one.
  const openKey = useRef(newKey());
  const act = (action: string, params: Record<string, unknown>, k?: string) =>
    api.post(docPath("Meeting", meeting ?? "", "actions", action), params, { idempotencyKey: k ?? newKey() });
  const refresh = () => void qc.invalidateQueries({ queryKey: key(where) });
  const names = useMemo(() => new Map(people.map((p) => [whoOf(p.identity), p.name || tr("Someone")])), [people]);
  const others = [...names.keys()].filter((w) => w !== whoOf(me ?? ""));
  const shuffled = () => setSeats(seatAutomatically(people.map((p) => p.identity), rooms, me ?? ""));
  useEffect(() => {
    if (auto && !plan.open) shuffled();
  }, [auto, rooms, people.length, plan.open]); // eslint-disable-line react-hooks/exhaustive-deps

  const open = useMutation({
    mutationFn: () => act("open_breakouts", { rooms, seats: JSON.stringify(auto ? seats : {}), self_select: !auto }, openKey.current),
    onSuccess: () => {
      openKey.current = newKey();
      refresh();
    },
    onError: (e) => toast(errorMessage(e), "error"),
  });
  const close = async () => {
    if (!(await confirmDialog({ title: tr("Close the rooms?"), message: tr("Everyone is told at once and returns to the main room in {n} seconds.", { n: RETURN_SECONDS }), confirmLabel: tr("Close rooms") }))) return;
    try {
      await act("close_breakouts", {});
      refresh();
    } catch (e) {
      toast(errorMessage(e), "error");
    }
  };
  const say = async () => {
    try {
      await act("broadcast", { text: text.trim() });
      setText("");
      toast(tr("Sent to every room"));
      refresh();
    } catch (e) {
      toast(errorMessage(e), "error");
    }
  };
  const enter = async (n: number) => {
    try {
      const r = await api.post<{ url: string; token: string; title: string }>(`${MEET}/${where.kind}/${where.id}/breakout/token`, { room: n });
      move?.({ ...pass, ...r }, n);
    } catch (e) {
      toast(errorMessage(e), "error");
    }
  };
  void livekit;

  if (!meeting) return null;
  return (
    <section className="grid gap-2" aria-labelledby="people-breakouts">
      <h3 id="people-breakouts" className="text-sm font-medium">
        {tr("Breakout rooms")}
      </h3>
      {state.isError ? (
        <p className="text-sm">
          {isolate(errorMessage(state.error))}{" "}
          <Button size="xs" variant="outline" onClick={() => void state.refetch()}>
            {tr("Retry")}
          </Button>
        </p>
      ) : state.isPending ? (
        <p className="text-sm text-muted-foreground">{tr("Loading…")}</p>
      ) : plan.open ? (
        <>
          <ul className="grid gap-1" aria-label={tr("Rooms")}>
            {plan.rooms.map((r) => {
              const here = Object.entries(plan.seats ?? {}).filter(([, n]) => n === r.n).map(([w]) => names.get(w) ?? tr("Someone"));
              return (
                <li key={r.n} className="flex items-center justify-between gap-2 text-sm">
                  <span className="min-w-0">
                    <strong>{isolate(r.name)}</strong> <span className="text-muted-foreground">{isolate(here.join(", ") || tr("Nobody seated"))}</span>
                  </span>
                  <Button size="xs" variant="outline" aria-label={tr("Join {room}", { room: r.name })} onClick={() => void enter(r.n)}>
                    {tr("Join")}
                  </Button>
                </li>
              );
            })}
          </ul>
          <label className="grid gap-1 text-sm">
            {tr("Message all rooms")}
            <textarea className="rounded border bg-background px-2 py-1" maxLength={500} rows={2} value={text} onChange={(e) => setText(e.target.value)} />
          </label>
          <div className="flex gap-2">
            <Button size="sm" disabled={!text.trim()} onClick={() => void say()}>
              {tr("Send")}
            </Button>
            <Button size="sm" variant="outline" onClick={() => void close()}>
              {tr("Close rooms")}
            </Button>
          </div>
        </>
      ) : (
        <>
          <label className="flex items-center justify-between gap-2 text-sm">
            {tr("Number of rooms")}
            <input type="number" min={2} max={20} className="w-20 rounded border bg-background px-2 py-1" value={rooms} onChange={(e) => setRooms(Math.min(20, Math.max(2, Number(e.target.value) || 2)))} />
          </label>
          <fieldset className="grid gap-1 text-sm">
            <legend className="sr-only">{tr("Who goes where")}</legend>
            <label className="flex items-center gap-2">
              <input type="radio" checked={auto} onChange={() => setAuto(true)} /> {tr("Seat people automatically")}
            </label>
            <label className="flex items-center gap-2">
              <input type="radio" checked={!auto} onChange={() => setAuto(false)} /> {tr("Let people choose")}
            </label>
          </fieldset>
          {auto && (
            <ul className="grid gap-1" aria-label={tr("Seating")}>
              {others.map((w) => (
                <li key={w} className="flex items-center justify-between gap-2 text-sm">
                  {isolate(names.get(w) ?? tr("Someone"))}
                  <select
                    className="rounded border bg-background px-2 py-1 text-sm"
                    aria-label={tr("Room for {name}", { name: names.get(w) ?? tr("Someone") })}
                    value={seats[w] ?? 1}
                    onChange={(e) => setSeats({ ...seats, [w]: Number(e.target.value) })}
                  >
                    {Array.from({ length: rooms }, (_, i) => (
                      <option key={i + 1} value={i + 1}>
                        {tr("Room {n}", { n: i + 1 })}
                      </option>
                    ))}
                  </select>
                </li>
              ))}
            </ul>
          )}
          <Button size="sm" disabled={open.isPending} onClick={() => open.mutate()}>
            {tr("Open rooms")}
          </Button>
        </>
      )}
    </section>
  );
}
