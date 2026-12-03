// Mail → Settings → My mailbox (S2-C5): a person's own Google or Microsoft mailbox, read and sent through their sign-in
// (`comms.email_account.create` with `transport: Connection`), "Only mail with my contacts" by default.

import { useQuery, useQueryClient } from "@tanstack/react-query";
import { useState } from "react";
import { Badge, Button, Input, Label } from "@ferrum/kit/primitives";
import { EmptyState, PageHeader, StatePanel, toast } from "@ferrum/kit";
import { api, docPath, errorMessage, newKey, t } from "@ferrum/client";
import { PROVIDERS } from "./CalendarConnect";
import { Failure } from "./States";

type Mailbox = { id: string; account_name: string; email_address: string; connection?: string | null; known_only?: boolean; last_poll_error?: string | null };

export function MailConnectPage() {
  const qc = useQueryClient();
  const mine = useQuery({
    queryKey: ["comms", "my-mailboxes"],
    queryFn: ({ signal }) =>
      api
        .get<{ rows: Mailbox[] }>(docPath("EmailAccount"), { filters: JSON.stringify([["transport", "=", "Connection"]]), fields: "id,account_name,email_address,connection,known_only,last_poll_error", limit: 50 }, signal)
        .then((r) => r.rows),
  });
  const [connection, setConnection] = useState<string>(PROVIDERS[0].connection);
  const [address, setAddress] = useState("");
  const [knownOnly, setKnownOnly] = useState(true);
  const [error, setError] = useState<string | null>(null);
  const connect = async () => {
    setError(null);
    try {
      const values = { account_name: address, email_address: address, transport: "Connection", connection, known_only: knownOnly };
      await api.post(docPath("EmailAccount"), values, { idempotencyKey: newKey() });
      toast(t("Your mailbox is connected: its mail arrives within minutes"));
      setAddress("");
      void qc.invalidateQueries({ queryKey: ["comms", "my-mailboxes"] });
    } catch (e) {
      setError(errorMessage(e));
    }
  };
  return (
    <div>
      <PageHeader title={t("My mailbox")} description={t("Your Google or Microsoft mailbox, read and sent through your own sign-in")} />
      <form
        onSubmit={(e) => {
          e.preventDefault();
          void connect();
        }}
      >
        <Label htmlFor="mc-provider">{t("Provider")}</Label>
        <select id="mc-provider" value={connection} onChange={(e) => setConnection(e.target.value)}>
          {PROVIDERS.map((p) => (
            <option key={p.connection} value={p.connection}>
              {p.label}
            </option>
          ))}
        </select>
        <Label htmlFor="mc-address">{t("Address")}</Label>
        <Input id="mc-address" type="email" required value={address} onChange={(e) => setAddress(e.target.value)} />
        <label>
          <input type="checkbox" checked={knownOnly} onChange={(e) => setKnownOnly(e.target.checked)} /> {t("Only mail with my contacts")}
        </label>
        {error && <StatePanel kind="denied">{error}</StatePanel>}
        <Button type="submit" disabled={!address.includes("@")}>
          {t("Connect")}
        </Button>
      </form>
      {mine.isPending ? (
        <StatePanel kind="loading" />
      ) : mine.error ? (
        <Failure error={mine.error} onRetry={() => void mine.refetch()} />
      ) : mine.data.length === 0 ? (
        <EmptyState title={t("No mailbox of yours is connected")} />
      ) : (
        <ul>
          {mine.data.map((m) => (
            <li key={m.id}>
              {m.email_address} {m.last_poll_error ? <Badge variant="secondary">{t("Needs Reconnecting")}</Badge> : <Badge>{t("Active")}</Badge>}
              {m.known_only && <span> {t("Only mail with my contacts")}</span>}
            </li>
          ))}
        </ul>
      )}
    </div>
  );
}
