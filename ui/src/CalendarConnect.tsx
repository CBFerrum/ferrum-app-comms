// Calendar → Settings → Outside calendars (S2-C5): a person's Google or Microsoft calendars kept in step through their own
// sign-in. Choose a provider, tick the calendars to keep, one of them receiving Ferrum's events; each kept calendar shows
// its state (Active, Needs Reconnecting, Failing with its note), Sync now and Disconnect. Every change is an operation of
// Comms' (`comms.calendar.create`, `.sync_now`, `.disconnect`) sent with a key per press.

import { useQuery, useQueryClient } from "@tanstack/react-query";
import { useState } from "react";
import { Badge, Button } from "@ferrum/kit/primitives";
import { confirmDialog, EmptyState, PageHeader, StatePanel, toast } from "@ferrum/kit";
import { api, docPath, errorMessage, newKey, t } from "@ferrum/client";
import { Failure } from "./States";

export const PROVIDERS = [
  { connection: "comms_google", label: "Google" },
  { connection: "comms_microsoft", label: "Microsoft" },
] as const;

export type Synced = { id: string; calendar_name: string; connection?: string | null; sync_out?: boolean; sync_state?: string | null; sync_note?: string | null };
type Outside = { id: string; name: string; primary: boolean };

/** The badge of a kept calendar's state, by its status id. */
export function stateBadge(state?: string | null) {
  if (state === "Needs Reconnecting") return <Badge variant="secondary">{t("Needs Reconnecting")}</Badge>;
  if (state === "Failing") return <Badge variant="destructive">{t("Failing")}</Badge>;
  return <Badge>{t("Active")}</Badge>;
}

function Choose({ connection, kept, onDone }: { connection: string; kept: Synced[]; onDone: () => void }) {
  const outside = useQuery({
    queryKey: ["comms", "outside", connection],
    queryFn: ({ signal }) => api.get<{ calendars: Outside[] }>("/api/app/comms/calendar/outside", { connection }, signal).then((r) => r.calendars),
  });
  const [ticked, setTicked] = useState<Record<string, boolean>>({});
  const [out, setOut] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  if (outside.isPending) return <StatePanel kind="loading" />;
  if (outside.error) return <Failure error={outside.error} title={t("Your calendars there could not be read")} onRetry={() => void outside.refetch()} />;
  const list = outside.data.filter((c) => !kept.some((k) => k.connection === connection && k.id === c.id));
  if (list.length === 0) return <EmptyState title={t("Every calendar there is kept in step already")} />;
  const receiving = out ?? list.find((c) => c.primary)?.id ?? null;
  const keep = async () => {
    setBusy(true);
    try {
      for (const c of list.filter((c) => ticked[c.id])) {
        const values = { calendar_name: c.name, connection, remote_id: c.id, sync_out: c.id === receiving && !kept.some((k) => k.sync_out), counts_busy: true };
        await api.post(docPath("Calendar"), values, { idempotencyKey: newKey() });
      }
      toast(t("Kept in step: the first sync is on its way"));
      onDone();
    } catch (e) {
      toast(errorMessage(e), "error");
    } finally {
      setBusy(false);
    }
  };
  return (
    <fieldset>
      <legend>{t("Calendars to keep in step")}</legend>
      {list.map((c) => (
        <div key={c.id}>
          <label>
            <input type="checkbox" checked={!!ticked[c.id]} onChange={(e) => setTicked({ ...ticked, [c.id]: e.target.checked })} /> {c.name}
          </label>
          <label>
            <input type="radio" name="receives" checked={receiving === c.id} onChange={() => setOut(c.id)} /> {t("Receives my events")}
          </label>
        </div>
      ))}
      <Button disabled={busy || !list.some((c) => ticked[c.id])} onClick={() => void keep()}>
        {t("Keep in step")}
      </Button>
    </fieldset>
  );
}

export function CalendarConnectPage() {
  const qc = useQueryClient();
  const [connection, setConnection] = useState<string | null>(null);
  const kept = useQuery({
    queryKey: ["comms", "synced-calendars"],
    queryFn: ({ signal }) => api.get<{ rows: Synced[] }>(docPath("Calendar"), { fields: "id,calendar_name,connection,sync_out,sync_state,sync_note", limit: 200 }, signal).then((r) => r.rows.filter((c) => !!c.connection)),
  });
  const refresh = () => void qc.invalidateQueries({ queryKey: ["comms", "synced-calendars"] });
  const act = async (c: Synced, action: "sync_now" | "disconnect") => {
    if (action === "disconnect" && !(await confirmDialog({ title: t("Disconnect {name}?", { name: c.calendar_name }), message: t("The copies of its outside events leave Ferrum. Nothing changes at the provider."), confirmLabel: t("Disconnect"), danger: true })))
      return;
    try {
      await api.post(docPath("Calendar", c.id, "actions", action), {}, { idempotencyKey: newKey() });
      toast(action === "sync_now" ? t("A sync is on its way") : t("Disconnected"));
      refresh();
    } catch (e) {
      toast(errorMessage(e), "error");
    }
  };
  return (
    <div>
      <PageHeader title={t("Outside calendars")} description={t("Your Google or Microsoft calendars, kept in step through your own sign-in")} />
      <div role="group" aria-label={t("Connect")}>
        {PROVIDERS.map((p) => (
          <Button key={p.connection} variant={connection === p.connection ? "default" : "outline"} onClick={() => setConnection(p.connection)}>
            {t("Connect {provider}", { provider: p.label })}
          </Button>
        ))}
      </div>
      {connection && kept.data && <Choose connection={connection} kept={kept.data} onDone={refresh} />}
      {kept.isPending ? (
        <StatePanel kind="loading" />
      ) : kept.error ? (
        <Failure error={kept.error} onRetry={() => void kept.refetch()} />
      ) : kept.data.length === 0 ? (
        <EmptyState title={t("No outside calendar is kept in step")}>{t("Connect Google or Microsoft to see your calendars there.")}</EmptyState>
      ) : (
        <table>
          <thead>
            <tr>
              <th>{t("Calendar")}</th>
              <th>{t("State")}</th>
              <th />
            </tr>
          </thead>
          <tbody>
            {kept.data.map((c) => (
              <tr key={c.id}>
                <td>{c.calendar_name}</td>
                <td>
                  {stateBadge(c.sync_state)} {c.sync_state === "Failing" && c.sync_note}
                </td>
                <td>
                  <Button variant="outline" onClick={() => void act(c, "sync_now")}>
                    {t("Sync now")}
                  </Button>
                  <Button variant="outline" onClick={() => void act(c, "disconnect")}>
                    {t("Disconnect")}
                  </Button>
                </td>
              </tr>
            ))}
          </tbody>
        </table>
      )}
    </div>
  );
}
