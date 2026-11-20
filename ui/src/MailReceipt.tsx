// A sender asked to be told when a message was read (Disposition-Notification-To, RFC 8098): the reader is asked once,
// and a receipt is sent only on their press, never when a message is merely opened. "Send receipt" is one MDN/send that
// also marks the message `$mdnsent`; "Don't send" marks it `mdn_declined`, so they are not asked again.

import { useQueryClient } from "@tanstack/react-query";
import { AlertCircle, ArrowDown } from "lucide-react";
import { useState } from "react";
import { Button } from "@ferrum/kit/primitives";
import { errorMessage, isolate, t as tr } from "@ferrum/client";
import { toast } from "@ferrum/kit";
import { MDN, addressLabel, jmap, receiptAsked, receiptRequest, refusal, useMailSession, type EmailSummary, type Mailbox } from "./lib/mail";
import { useIdentities } from "./MailCompose";

export function ReceiptBanner({ account, summary, me, boxes }: { account: string; summary: EmailSummary; me: string; boxes: Mailbox[] }) {
  const session = useMailSession().data;
  const identities = useIdentities(account);
  const qc = useQueryClient();
  const [state, setState] = useState<"asking" | "sending" | "sent" | "declined">("asking");
  const roles = boxes.filter((b) => summary.mailboxIds?.[b.id]).map((b) => b.role);
  const role = ["sent", "drafts", "junk"].find((r) => roles.includes(r)) ?? roles[0] ?? undefined;
  if (state === "sent") return <p className="text-xs text-muted-foreground" role="status">{tr("Receipt sent")}</p>;
  if (state === "declined" || !receiptAsked(summary, session, me, role)) return null;
  const identity = identities.data?.find((i) => i.email.toLowerCase() === me.toLowerCase()) ?? identities.data?.[0];
  const who = addressLabel(summary.from?.[0]);
  const refresh = () => void qc.invalidateQueries({ queryKey: ["mail"] });
  const send = async () => {
    if (!identity) return;
    setState("sending");
    try {
      const r = await jmap(receiptRequest(account, summary.id, identity.id), [MDN]);
      const refused = (r["0"].notSent as Record<string, { type?: string; description?: string }> | undefined)?.r1;
      if (refused) throw new Error(refusal(refused));
      setState("sent");
      refresh();
    } catch (e) {
      setState("asking");
      toast(errorMessage(e), "error");
    }
  };
  const decline = async () => {
    try {
      await jmap([["Email/set", { accountId: account, update: { [summary.id]: { "keywords/mdn_declined": true } } }, "0"]]);
      setState("declined");
      refresh();
    } catch (e) {
      toast(errorMessage(e), "error");
    }
  };
  return (
    <div className="flex flex-wrap items-center gap-2 rounded-md border bg-muted px-3 py-2 text-sm" role="group" aria-label={tr("Read receipt")}>
      <span className="min-w-0 flex-1">{tr("{sender} asked to be told when you read this", { sender: isolate(who) })}</span>
      <Button size="xs" disabled={state === "sending" || !identity || !navigator.onLine} onClick={() => void send()}>
        {state === "sending" ? tr("Sending…") : tr("Send receipt")}
      </Button>
      <Button size="xs" variant="outline" disabled={state === "sending"} onClick={() => void decline()}>
        {tr("Don't send")}
      </Button>
    </div>
  );
}

/** A mark for mail that matters: "!" for high, a quiet arrow for low; none for normal mail. */
export function ImportanceMark({ of }: { of: "high" | "low" }) {
  return of === "high" ? (
    <AlertCircle className="size-3.5 shrink-0 text-destructive" role="img" aria-label={tr("High importance")} />
  ) : (
    <ArrowDown className="size-3.5 shrink-0 text-muted-foreground" role="img" aria-label={tr("Low importance")} />
  );
}
