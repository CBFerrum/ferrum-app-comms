// Who is in the call, and what a host may do about it (Comms' Meeting operations: mute, remove, end, set_recording,
// set_lobby, admit, refuse). The same operations an agent calls; the meeting server carries them out within seconds,
// so the list below changes by itself when LiveKit does it. Members only: a guest of a room has no panel.

import { useParticipants, useRoomContext } from "@livekit/components-react";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { Hand, UserCheck, Users } from "lucide-react";
import { useEffect, useRef, useState } from "react";
import { Badge, Button, Switch } from "@ferrum/kit/primitives";
import { api, docPath, errorMessage, newKey, t as tr, isolate } from "@ferrum/client";
import { confirmDialog, Dialog, toast } from "@ferrum/kit";
import { useHands } from "./Call";
import { BreakoutHost } from "./Breakouts";
import { MEET, controlsFor, type Knock, type MeetKind, type MeetPass } from "./lib/meet";

interface Props {
  kind: MeetKind;
  id: string;
  /** The `Meeting` record the controls act on; none until the server made it. */
  meeting?: string;
  host: boolean;
  /** This person's own identity in the call. */
  me?: string;
  lobby: boolean;
  recordingBy: string;
  onLobby: (on: boolean) => void;
  onRecordingBy: (by: string) => void;
  /** The pass the call runs on (the host's Join moves it). */
  pass: MeetPass;
}

/** How often the host's list of people waiting is asked for: quickly while the panel is open, slowly for the badge. */
const OPEN_MS = 3_000;
const CLOSED_MS = 10_000;

export function People({ kind, id, meeting, host, me, lobby, recordingBy, onLobby, onRecordingBy, pass }: Props) {
  const room = useRoomContext();
  const people = useParticipants();
  const raised = useHands()?.order ?? [];
  const qc = useQueryClient();
  const [open, setOpen] = useState(false);
  const [said, setSaid] = useState("");
  const seen = useRef<string[]>([]);

  const act = useMutation({
    mutationFn: ({ action, params }: { action: string; params?: Record<string, unknown> }) =>
      api.post<Record<string, unknown>>(docPath("Meeting", meeting ?? "", "actions", action), params ?? {}, { idempotencyKey: newKey() }),
    onError: (e) => toast(errorMessage(e), "error"),
  });
  const control = (action: string, params?: Record<string, unknown>, then?: () => void) =>
    act.mutate({ action, params }, { onSuccess: () => then?.() });

  const knocks = useQuery({
    queryKey: ["meet", "knocks", kind, id],
    queryFn: ({ signal }) => api.get<{ knocks: Knock[] }>(`${MEET}/${kind}/${id}/knocks`, undefined, signal).then((r) => r.knocks),
    enabled: host && lobby,
    refetchInterval: open ? OPEN_MS : CLOSED_MS,
  });
  const waiting = knocks.data ?? [];
  // A new person waiting is said once.
  useEffect(() => {
    const ids = waiting.map((k) => k.id);
    const fresh = waiting.find((k) => !seen.current.includes(k.id));
    seen.current = ids;
    if (fresh) setSaid(tr("{name} is waiting to be let in", { name: fresh.name }));
  }, [waiting.map((k) => k.id).join("|")]); // eslint-disable-line react-hooks/exhaustive-deps

  const decide = (knock: Knock, action: "admit" | "refuse") =>
    control(action, { knock: knock.id }, () => void qc.invalidateQueries({ queryKey: ["meet", "knocks", kind, id] }));

  const turnLobby = async (on: boolean) => {
    if (!on && waiting.length > 0) {
      const sure = await confirmDialog({
        title: tr("Turn off the waiting room?"),
        message: tr("{n} people are still waiting. They keep waiting until you let them in or turn them away.", { n: waiting.length }),
        confirmLabel: tr("Turn off"),
      });
      if (!sure) return;
    }
    control("set_lobby", { mode: on ? "Guests" : "Off" }, () => onLobby(on));
  };

  const remove = async (identity: string, name: string) => {
    const sure = await confirmDialog({
      title: tr("Remove {name}?", { name }),
      message: tr("They leave the call and cannot rejoin for six hours. A guest who came by the room's link can come back while that link is on."),
      confirmLabel: tr("Remove"),
    });
    if (sure) control("remove", { identity }, () => toast(tr("Asked the meeting server")));
  };
  const end = async () => {
    const sure = await confirmDialog({
      title: tr("End the meeting for everyone?"),
      message: tr("Everyone is sent out of the call. People can join again from the link."),
      confirmLabel: tr("End meeting"),
    });
    if (sure) control("end", {}, () => toast(tr("Asked the meeting server")));
  };

  return (
    <>
      <Button size="xs" variant="outline" onClick={() => setOpen(true)} aria-label={waiting.length ? tr("People, {n} waiting", { n: waiting.length }) : tr("People")}>
        <Users className="size-3.5" aria-hidden /> {tr("People")}
        {waiting.length > 0 && <Badge variant="secondary">{waiting.length}</Badge>}
      </Button>
      <p className="sr-only" role="status">
        {isolate(said)}
      </p>
      {open && (
        <Dialog open title={tr("People")} onClose={() => setOpen(false)} footer={<Button onClick={() => setOpen(false)}>{tr("Done")}</Button>}>
          <div className="grid gap-4">
            {host && (
              <section className="grid gap-2" aria-labelledby="people-lobby">
                <div className="flex items-center justify-between gap-2">
                  <h3 id="people-lobby" className="text-sm font-medium">
                    {tr("Waiting room")}
                  </h3>
                  <label className="flex items-center gap-2 text-sm">
                    <Switch checked={lobby} disabled={!meeting || act.isPending} onCheckedChange={(on) => void turnLobby(on)} aria-label={tr("Waiting room")} />
                    {lobby ? tr("On") : tr("Off")}
                  </label>
                </div>
                {lobby && (
                  <>
                    <p className="text-xs text-muted-foreground">{tr("People outside the workspace wait here until a host lets them in. Members are not held.")}</p>
                    {knocks.isError ? (
                      <p className="text-sm">{isolate(errorMessage(knocks.error))}</p>
                    ) : knocks.isPending ? (
                      <p className="text-sm text-muted-foreground">{tr("Loading…")}</p>
                    ) : waiting.length === 0 ? (
                      <p className="text-sm text-muted-foreground">{tr("Nobody is waiting.")}</p>
                    ) : (
                      <>
                        <h4 className="text-xs font-medium">{tr("Waiting ({n})", { n: waiting.length })}</h4>
                        <ul className="grid gap-1" aria-label={tr("People waiting")}>
                          {waiting.map((k) => (
                            <li key={k.id} className="flex items-center justify-between gap-2 text-sm">
                              <span className="min-w-0 truncate">{isolate(k.name)}</span>
                              <span className="flex shrink-0 gap-1">
                                <Button size="xs" disabled={act.isPending} aria-label={tr("Admit {name}", { name: k.name })} onClick={() => decide(k, "admit")}>
                                  <UserCheck className="size-3.5" aria-hidden /> {tr("Admit")}
                                </Button>
                                <Button size="xs" variant="outline" disabled={act.isPending} aria-label={tr("Turn away {name}", { name: k.name })} onClick={() => decide(k, "refuse")}>
                                  {tr("Turn away")}
                                </Button>
                              </span>
                            </li>
                          ))}
                        </ul>
                      </>
                    )}
                  </>
                )}
              </section>
            )}
            <section className="grid gap-2" aria-labelledby="people-list">
              <h3 id="people-list" className="text-sm font-medium">
                {tr("In the call ({n})", { n: people.length })}
              </h3>
              <ul className="grid gap-1" aria-label={tr("People in the call")}>
                {people.map((p) => {
                  const you = p.identity === room.localParticipant.identity;
                  const name = p.name || tr("Someone");
                  const can = controlsFor(host, me, p.identity);
                  return (
                    <li key={p.identity} className="flex items-center justify-between gap-2 text-sm">
                      <span className="flex min-w-0 items-center gap-1">
                        <span className="truncate">{isolate(name)}</span>
                        {you && <span className="text-muted-foreground">{tr("(you)")}</span>}
                        {you && host && <Badge variant="outline">{tr("Host")}</Badge>}
                        {raised.includes(p.identity) && <Hand className="size-3.5" aria-label={tr("Hand raised")} />}
                      </span>
                      {(can.mute || can.remove) && (
                        <span className="flex shrink-0 gap-1">
                          {can.mute && (
                            <Button size="xs" variant="outline" disabled={act.isPending} aria-label={tr("Mute {name}", { name })} onClick={() => control("mute", { identity: p.identity }, () => toast(tr("Asked the meeting server")))}>
                              {tr("Mute")}
                            </Button>
                          )}
                          {can.remove && (
                            <Button size="xs" variant="outline" disabled={act.isPending} aria-label={tr("Remove {name}", { name })} onClick={() => void remove(p.identity, name)}>
                              {tr("Remove")}
                            </Button>
                          )}
                        </span>
                      )}
                    </li>
                  );
                })}
              </ul>
            </section>
            {host && <BreakoutHost where={{ kind, id }} meeting={meeting} me={me} pass={pass} />}
            {host && (
              <section className="grid gap-2" aria-labelledby="people-host">
                <h3 id="people-host" className="text-sm font-medium">
                  {tr("Host controls")}
                </h3>
                <label className="flex items-center justify-between gap-2 text-sm">
                  {tr("Who may record")}
                  <select
                    className="rounded border bg-background px-2 py-1 text-sm"
                    value={recordingBy === "Hosts" ? "Hosts" : "Everyone"}
                    disabled={!meeting || act.isPending}
                    onChange={(e) => control("set_recording", { by: e.target.value }, () => onRecordingBy(e.target.value))}
                  >
                    <option value="Everyone">{tr("Everyone")}</option>
                    <option value="Hosts">{tr("Hosts only")}</option>
                  </select>
                </label>
                <Button variant="outline" size="sm" disabled={!meeting || act.isPending} onClick={() => void end()}>
                  {tr("End meeting for everyone")}
                </Button>
              </section>
            )}
          </div>
        </Dialog>
      )}
    </>
  );
}
