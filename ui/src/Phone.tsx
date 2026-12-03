// The phone (design gapclose/design/S14-S15-S16.md C2.9): /phone is a person's call log and a dial pad, /phone/c/{id} one
// call (ringing: Answer; in call: hang up, record; after: how long, the recording), /phone/_intent/call what another
// app's Call button opens. Every change goes through Comms' operations (comms.phone_line.dial, comms.phone_call.answer,
// .hang_up, .record, .stop_recording) with a key per press; the call's sound is LiveKit's, as a meeting's.

import { useQuery, useQueryClient } from "@tanstack/react-query";
import { useEffect, useRef, useState, type FormEvent } from "react";
import { Link, useLocation, useNavigate, useParams, useSearchParams } from "react-router";
import { LiveKitRoom, RoomAudioRenderer } from "@livekit/components-react";
import { ApiError, api, docPath, errorMessage, isolate, newKey, t } from "@ferrum/client";
import { Badge, EmptyState, PageHeader, StatePanel, toast, type Tone } from "@ferrum/kit";
import { Button, Input, Label } from "@ferrum/kit/primitives";
import { Failure } from "./States";

const PHONE = "/api/app/comms/phone";

interface Status {
  available: boolean;
  lines: { id: string; number: string; label?: string | null }[];
  manager: boolean;
  recordings: boolean;
}

interface Call {
  id: string;
  line: string;
  direction: "Inbound" | "Outbound";
  other_number: string | null;
  state: string;
  user: string | null;
  started_at: string | null;
  duration_seconds: number | null;
  recording: string | null;
  error: string | null;
}

interface Pass {
  url: string;
  token: string;
}

/** A call's state as a badge, by its stored id. */
const TONES: Record<string, Tone> = { Ringing: "amber", Dialing: "amber", Answered: "green", Ended: "neutral", Missed: "red", Voicemail: "purple", Failed: "red" };
const OPEN = ["Ringing", "Dialing", "Answered"];

/** A call's state in the person's words. */
function stateWord(state: string): string {
  switch (state) {
    case "Ringing":
      return t("Ringing");
    case "Dialing":
      return t("Dialing");
    case "Answered":
      return t("In call");
    case "Ended":
      return t("Ended");
    case "Missed":
      return t("Missed");
    case "Voicemail":
      return t("Voicemail");
    case "Failed":
      return t("Failed");
    default:
      return state;
  }
}

function useStatus() {
  return useQuery({ queryKey: ["phone", "status"], queryFn: ({ signal }) => api.get<Status>(`${PHONE}/status`, undefined, signal) });
}

/** An operation on a call or a line, with a key for this press. */
const act = <T,>(entity: string, id: string, action: string, params: Record<string, unknown> = {}) =>
  api.post<T>(docPath(entity, id, "actions", action), params, { idempotencyKey: newKey() });

function seconds(n: number | null | undefined): string {
  const s = Math.max(0, Math.round(n ?? 0));
  return `${Math.floor(s / 60)}:${String(s % 60).padStart(2, "0")}`;
}

function NoPhone({ manager }: { manager: boolean }) {
  return (
    <EmptyState title={t("No phone line is set up")}>
      <p className="text-sm text-muted-foreground">
        {manager
          ? t("Add a trunk from your phone provider and a line on it under Phone, then send the trunk to the phone server.")
          : t("Ask an administrator for a phone line.")}
      </p>
    </EmptyState>
  );
}

/** /phone: the dial pad and the call log (a person's own calls and their lines'; a manager's every call). */
export function PhonePage() {
  const navigate = useNavigate();
  const status = useStatus();
  const log = useQuery({
    queryKey: ["phone", "calls"],
    queryFn: ({ signal }) =>
      api.get<{ rows: Call[] }>(docPath("PhoneCall"), { fields: "id,direction,other_number,state,user,started_at,duration_seconds", order: "started_at desc", limit: 50 }, signal),
  });
  const [line, setLine] = useState("");
  const [to, setTo] = useState("");
  const [busy, setBusy] = useState(false);
  if (status.isPending) return <StatePanel kind="loading" />;
  if (status.isError) return <Failure error={status.error} onRetry={() => void status.refetch()} />;
  const s = status.data;
  const from = line || s.lines[0]?.id || "";
  const dial = async (e: FormEvent) => {
    e.preventDefault();
    if (!to.trim() || busy) return;
    setBusy(true);
    try {
      const placed = await act<{ call: string; url: string; token: string }>("PhoneLine", from, "dial", { to: to.trim() });
      void navigate(`/phone/c/${placed.call}`, { state: { pass: { url: placed.url, token: placed.token } } });
    } catch (err) {
      toast(errorMessage(err), "error");
      setBusy(false);
    }
  };
  return (
    <div className="mx-auto grid max-w-3xl gap-4 px-4 py-6">
      <PageHeader title={t("Phone")} />
      {!s.available ? (
        <NoPhone manager={s.manager} />
      ) : (
        <form onSubmit={(e) => void dial(e)} className="grid gap-2 sm:grid-cols-[auto_1fr_auto] sm:items-end">
          {s.lines.length > 1 && (
            <div className="grid gap-1">
              <Label htmlFor="phone-line">{t("From")}</Label>
              <select id="phone-line" className="input" value={from} onChange={(e) => setLine(e.target.value)}>
                {s.lines.map((l) => (
                  <option key={l.id} value={l.id}>
                    {l.label ? `${l.label} (${l.number})` : l.number}
                  </option>
                ))}
              </select>
            </div>
          )}
          <div className="grid gap-1">
            <Label htmlFor="phone-to">{t("Number")}</Label>
            <Input id="phone-to" type="tel" inputMode="tel" placeholder="+44 20 7946 0000" value={to} onChange={(e) => setTo(e.target.value)} />
          </div>
          <Button type="submit" disabled={busy || !to.trim()}>
            {t("Call")}
          </Button>
        </form>
      )}
      <section aria-labelledby="phone-log" className="grid gap-2">
        <h2 id="phone-log" className="text-sm font-medium">
          {t("Calls")}
        </h2>
        {log.isPending ? (
          <StatePanel kind="loading" />
        ) : log.isError ? (
          <Failure error={log.error} onRetry={() => void log.refetch()} />
        ) : log.data.rows.length === 0 ? (
          <p className="text-sm text-muted-foreground">{t("No calls yet.")}</p>
        ) : (
          <table className="w-full text-sm">
            <thead>
              <tr className="text-start text-muted-foreground">
                <th className="text-start font-normal">{t("When")}</th>
                <th className="text-start font-normal">{t("Number")}</th>
                <th className="text-start font-normal">{t("State")}</th>
                <th className="text-end font-normal">{t("Length")}</th>
              </tr>
            </thead>
            <tbody>
              {log.data.rows.map((c) => (
                <tr key={c.id}>
                  <td>{c.started_at ? new Date(c.started_at).toLocaleString() : ""}</td>
                  <td>
                    <Link to={`/phone/c/${c.id}`}>
                      {c.direction === "Inbound" ? "← " : "→ "}
                      {isolate(c.other_number ?? "")}
                    </Link>
                  </td>
                  <td>
                    <Badge tone={TONES[c.state] ?? "neutral"}>{stateWord(c.state)}</Badge>
                  </td>
                  <td className="text-end">{seconds(c.duration_seconds)}</td>
                </tr>
              ))}
            </tbody>
          </table>
        )}
      </section>
    </div>
  );
}

/** The call's sound, where the browser can carry it (a test's document cannot). */
function Sound({ pass, onLeft }: { pass: Pass; onLeft: () => void }) {
  if (!("RTCPeerConnection" in globalThis)) return null;
  return (
    <LiveKitRoom serverUrl={pass.url} token={pass.token} connect audio video={false} onDisconnected={onLeft}>
      <RoomAudioRenderer />
    </LiveKitRoom>
  );
}

/** /phone/c/{id}: one call. Ringing for you: Answer (someone else may be first: they are named). In it: hang up, record.
 *  After it: how long it was and, when it was recorded, the recording. */
export function CallPage() {
  const { id = "" } = useParams();
  const qc = useQueryClient();
  const status = useStatus();
  const placed = (useLocation().state as { pass?: Pass } | null)?.pass;
  const [pass, setPass] = useState<Pass | null>(placed ?? null);
  const [taken, setTaken] = useState<string | null>(null);
  const [told, setTold] = useState(false);
  const [busy, setBusy] = useState(false);
  const call = useQuery({
    queryKey: ["phone", "call", id],
    queryFn: ({ signal }) => api.get<Call>(docPath("PhoneCall", id), undefined, signal),
    refetchInterval: (q) => (q.state.data && OPEN.includes(q.state.data.state) ? 3_000 : false),
  });
  const refresh = () => void qc.invalidateQueries({ queryKey: ["phone", "call", id] });
  const run = async (action: string, params?: Record<string, unknown>) => {
    setBusy(true);
    try {
      const answer = await act<Partial<Pass>>("PhoneCall", id, action, params);
      if (action === "answer" && answer.url && answer.token) setPass({ url: answer.url, token: answer.token });
    } catch (err) {
      if (action === "answer" && err instanceof ApiError && err.status === 409) setTaken(err.message);
      else toast(errorMessage(err), "error");
    } finally {
      setBusy(false);
      refresh();
    }
  };
  const ended = useRef(false);
  useEffect(() => {
    if (call.data && !OPEN.includes(call.data.state) && !ended.current) {
      ended.current = true;
      setPass(null);
    }
  }, [call.data]);

  if (call.isPending) return <StatePanel kind="loading" />;
  if (call.isError) return <Failure error={call.error} onRetry={() => void call.refetch()} />;
  const c = call.data;
  const number = isolate(c.other_number ?? t("Unknown number"));
  return (
    <div className="mx-auto grid max-w-md gap-4 px-4 py-6">
      <PageHeader title={c.direction === "Inbound" ? t("Call from {number}", { number: c.other_number ?? "" }) : t("Call to {number}", { number: c.other_number ?? "" })} back={{ to: "/phone", label: t("Phone") }} />
      <p className="flex items-center gap-2">
        <span className="text-lg">{number}</span>
        <Badge tone={TONES[c.state] ?? "neutral"}>{stateWord(c.state)}</Badge>
      </p>
      {taken && (
        <StatePanel kind="denied" title={t("Answered by another")}>
          {isolate(taken)}
        </StatePanel>
      )}
      {c.state === "Ringing" && !pass && !taken && (
        <Button disabled={busy} onClick={() => void run("answer")}>
          {t("Answer")}
        </Button>
      )}
      {pass && OPEN.includes(c.state) && (
        <div className="grid gap-2">
          <Sound pass={pass} onLeft={refresh} />
          <Button variant="destructive" disabled={busy} onClick={() => void run("hang_up")}>
            {t("Hang up")}
          </Button>
          {status.data?.recordings &&
            (c.recording === "Recording" ? (
              <Button variant="outline" disabled={busy} onClick={() => void run("stop_recording")}>
                {t("Stop recording")}
              </Button>
            ) : (
              <div className="flex items-center gap-2">
                <input id="phone-told" type="checkbox" checked={told} onChange={(e) => setTold(e.target.checked)} />
                <Label htmlFor="phone-told">{t("I told them the call is recorded")}</Label>
                <Button variant="outline" disabled={busy} onClick={() => void run("record", { told })}>
                  {t("Record")}
                </Button>
              </div>
            ))}
        </div>
      )}
      {!OPEN.includes(c.state) && (
        <div className="grid gap-2 text-sm">
          <p>{t("Length: {length}", { length: seconds(c.duration_seconds) })}</p>
          {c.error && <p className="text-muted-foreground">{isolate(c.error)}</p>}
          {c.recording === "Kept" && (
            <audio controls preload="none" src={`${PHONE}/calls/${encodeURIComponent(c.id)}/recording`} aria-label={t("Recording")}>
              <track kind="captions" />
            </audio>
          )}
          {c.recording === "Deleted" && <p className="text-muted-foreground">{t("The recording was deleted when its time was over.")}</p>}
        </div>
      )}
    </div>
  );
}

/** /phone/_intent/call?number=&entity=&id=: another app's Call button. A line to call from: the call is placed at once;
 *  none: a link the device's own phone opens. */
export function CallIntentPage() {
  const [params] = useSearchParams();
  const navigate = useNavigate();
  const status = useStatus();
  const number = params.get("number") ?? "";
  const started = useRef(false);
  const [failed, setFailed] = useState<unknown>(null);
  const line = status.data?.lines[0]?.id;
  useEffect(() => {
    if (!line || !number || started.current) return;
    started.current = true;
    act<{ call: string; url: string; token: string }>("PhoneLine", line, "dial", { to: number, entity: params.get("entity") ?? undefined, record: params.get("id") ?? undefined })
      .then((placed) => void navigate(`/phone/c/${placed.call}`, { replace: true, state: { pass: { url: placed.url, token: placed.token } } }))
      .catch(setFailed);
  }, [line, number, params, navigate]);
  if (status.isPending) return <StatePanel kind="loading" />;
  if (status.isError) return <Failure error={status.error} />;
  if (failed) return <Failure error={failed} />;
  if (!status.data.available)
    return (
      <EmptyState title={t("No phone line is set up")}>
        <a href={`tel:${number.replace(/[^+0-9]/g, "")}`}>{t("Call {number} from this device", { number })}</a>
      </EmptyState>
    );
  return <StatePanel kind="loading" />;
}
