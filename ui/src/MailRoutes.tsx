// Mail administration → Inbound routes (S2-C5): what turns a message into another app's record (`comms.inbound_route.*`).
// The list shows each route's last error; a route an app keeps is read-only ("kept by {app}"); the form makes one.

import { useQuery, useQueryClient } from "@tanstack/react-query";
import { useState } from "react";
import { Badge, Button, Input, Label } from "@ferrum/kit/primitives";
import { EmptyState, PageHeader, StatePanel, toast } from "@ferrum/kit";
import { api, docPath, errorMessage, newKey, t } from "@ferrum/client";
import { Failure } from "./States";

type Route = {
  id: string;
  channel: string;
  address?: string | null;
  target_entity: string;
  operation: string;
  record?: string | null;
  enabled?: boolean;
  managed?: boolean;
  app?: string | null;
  last_error?: string | null;
};

const BLANK = { channel: "Email", address: "", target_entity: "", operation: "create", record: "", verified_only: false, keep_in_mailbox: false, enabled: true };

export function MailRoutesPage() {
  const qc = useQueryClient();
  const routes = useQuery({
    queryKey: ["comms", "inbound-routes"],
    queryFn: ({ signal }) => api.get<{ rows: Route[] }>(docPath("InboundRoute"), { limit: 200 }, signal).then((r) => r.rows),
  });
  const [form, setForm] = useState(BLANK);
  const [error, setError] = useState<string | null>(null);
  const save = async () => {
    setError(null);
    try {
      const values = { ...form, address: form.channel === "Email" ? form.address : null, record: form.record || null };
      await api.post(docPath("InboundRoute"), values, { idempotencyKey: newKey() });
      toast(t("Route saved"));
      setForm(BLANK);
      void qc.invalidateQueries({ queryKey: ["comms", "inbound-routes"] });
    } catch (e) {
      setError(errorMessage(e));
    }
  };
  const field = (name: keyof typeof BLANK, label: string) => (
    <>
      <Label htmlFor={`mr-${name}`}>{label}</Label>
      <Input id={`mr-${name}`} value={String(form[name] ?? "")} onChange={(e) => setForm({ ...form, [name]: e.target.value })} />
    </>
  );
  return (
    <div>
      <PageHeader title={t("Inbound routes")} description={t("Messages that become another app's records")} />
      {routes.isPending ? (
        <StatePanel kind="loading" />
      ) : routes.error ? (
        <Failure error={routes.error} onRetry={() => void routes.refetch()} />
      ) : routes.data.length === 0 ? (
        <EmptyState title={t("No inbound route")} />
      ) : (
        <table>
          <thead>
            <tr>
              <th>{t("Address")}</th>
              <th>{t("Makes")}</th>
              <th>{t("Last error")}</th>
            </tr>
          </thead>
          <tbody>
            {routes.data.map((r) => (
              <tr key={r.id}>
                <td>{r.address ?? r.channel}</td>
                <td>
                  {r.target_entity} · {r.operation} {r.managed && <Badge variant="secondary">{t("kept by {app}", { app: r.app ?? "" })}</Badge>}
                </td>
                <td>{r.last_error ?? ""}</td>
              </tr>
            ))}
          </tbody>
        </table>
      )}
      <form
        onSubmit={(e) => {
          e.preventDefault();
          void save();
        }}
      >
        <Label htmlFor="mr-channel">{t("Channel")}</Label>
        <select id="mr-channel" value={form.channel} onChange={(e) => setForm({ ...form, channel: e.target.value })}>
          <option value="Email">{t("Email")}</option>
          <option value="Text">{t("Text")}</option>
          <option value="Chat">{t("Chat")}</option>
        </select>
        {form.channel === "Email" && field("address", t("Address"))}
        {field("target_entity", t("Makes"))}
        {field("operation", t("Operation"))}
        {field("record", t("Record"))}
        {(["verified_only", "keep_in_mailbox", "enabled"] as const).map((k) => (
          <label key={k}>
            <input type="checkbox" checked={form[k]} onChange={(e) => setForm({ ...form, [k]: e.target.checked })} />{" "}
            {k === "verified_only" ? t("Verified senders only") : k === "keep_in_mailbox" ? t("Keep in the mailbox") : t("Enabled")}
          </label>
        ))}
        {error && <StatePanel kind="denied">{error}</StatePanel>}
        <Button type="submit">{t("Save route")}</Button>
      </form>
    </div>
  );
}
