// A person's own tasks beside the calendar (CalendarTask; Comms' /calendar/tasks): a quick-add line, the open tasks
// with a checkbox, the done ones folded away with Reopen, and a dialog for one task. Only their owner sees them.

import { useQuery, useQueryClient } from "@tanstack/react-query";
import { useState, type FormEvent } from "react";
import { Button, Input, Label, Skeleton, Textarea } from "@ferrum/kit/primitives";
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle } from "@ferrum/kit/primitives";
import { ApiError, api, docPath, errorMessage, isolate, newKey, t } from "@ferrum/client";
import { cn, confirmDialog, toast } from "@ferrum/kit";
import { CALENDAR, TASK_REMINDERS, dueFrom, overdue, taskOrder, type Task } from "./lib/calendar";

const key = (status: string) => ["calendar", "tasks", status];

function useTasks(status: "Open" | "Done", enabled = true) {
  return useQuery({ queryKey: key(status), queryFn: ({ signal }) => api.get<{ tasks: Task[] }>(`${CALENDAR}/tasks`, { status }, signal).then((r) => r.tasks), enabled });
}

/** Sets a task's status through its own operation; a 409 says it changed meanwhile. */
async function change(task: Task, values: Record<string, unknown>): Promise<void> {
  await api.patch(docPath("CalendarTask", task.id), values, task.version !== undefined ? { ifMatch: task.version } : undefined);
}

export function TasksPanel({ onOpen }: { onOpen: (id: string) => void }) {
  const qc = useQueryClient();
  const open = useTasks("Open");
  const [showDone, setShowDone] = useState(false);
  const done = useTasks("Done", showDone);
  const [subject, setSubject] = useState("");
  const [busy, setBusy] = useState(false);
  const refresh = () => void qc.invalidateQueries({ queryKey: ["calendar", "tasks"] });
  const now = new Date();

  const add = async (e: FormEvent) => {
    e.preventDefault();
    const text = subject.trim();
    if (!text || busy) return;
    setBusy(true);
    try {
      await api.post(docPath("CalendarTask"), { subject: text }, { idempotencyKey: newKey() });
      setSubject("");
      refresh();
    } catch (err) {
      toast(errorMessage(err), "error");
    } finally {
      setBusy(false);
    }
  };
  const flip = async (task: Task) => {
    try {
      await change(task, { status: task.status === "Open" ? "Done" : "Open" });
    } catch (err) {
      toast(err instanceof ApiError && err.status === 409 ? t("This task changed meanwhile; it is shown as it is now.") : errorMessage(err), "error");
    }
    refresh();
  };

  const rows = taskOrder(open.data ?? []);
  return (
    <section className="grid gap-2" aria-labelledby="tasks-title">
      <h2 id="tasks-title" className="text-sm font-medium">
        {t("Tasks")}
      </h2>
      <form onSubmit={(e) => void add(e)} className="flex gap-1">
        <Label htmlFor="task-new" className="sr-only">
          {t("New task")}
        </Label>
        <Input id="task-new" value={subject} maxLength={200} placeholder={t("Add a task")} onChange={(e) => setSubject(e.target.value)} />
        <Button type="submit" size="sm" disabled={busy || !subject.trim()}>
          {t("Add")}
        </Button>
      </form>
      {open.isPending ? (
        <Skeleton className="h-16" />
      ) : open.isError ? (
        <p className="text-sm">
          {isolate(errorMessage(open.error))}{" "}
          <Button size="xs" variant="outline" onClick={() => void open.refetch()}>
            {t("Retry")}
          </Button>
        </p>
      ) : rows.length === 0 ? (
        <p className="text-sm text-muted-foreground">{done.data?.length ? t("All done.") : t("No tasks yet. Type one above.")}</p>
      ) : (
        <ul className="grid gap-1" aria-label={t("Open tasks")}>
          {rows.map((task) => (
            <TaskRow key={task.id} task={task} late={overdue(task, now)} onFlip={() => void flip(task)} onOpen={() => onOpen(task.id)} />
          ))}
        </ul>
      )}
      <Button variant="ghost" size="xs" className="justify-self-start" aria-expanded={showDone} onClick={() => setShowDone(!showDone)}>
        {showDone ? t("Hide done") : t("Done")}
      </Button>
      {showDone &&
        (done.isPending ? (
          <Skeleton className="h-10" />
        ) : (
          <ul className="grid gap-1" aria-label={t("Done tasks")}>
            {taskOrder(done.data ?? []).map((task) => (
              <TaskRow key={task.id} task={task} late={false} onFlip={() => void flip(task)} onOpen={() => onOpen(task.id)} reopen />
            ))}
          </ul>
        ))}
    </section>
  );
}

function TaskRow({ task, late, onFlip, onOpen, reopen }: { task: Task; late: boolean; onFlip: () => void; onOpen: () => void; reopen?: boolean }) {
  return (
    <li className="flex items-center gap-2 text-sm">
      {reopen ? (
        <Button size="xs" variant="outline" aria-label={t("Reopen {subject}", { subject: task.subject })} onClick={onFlip}>
          {t("Reopen")}
        </Button>
      ) : (
        <input type="checkbox" checked={false} aria-label={t("Complete {subject}", { subject: task.subject })} onChange={onFlip} />
      )}
      <button type="button" className={cn("min-w-0 flex-1 truncate text-start hover:underline", reopen && "text-muted-foreground line-through")} onClick={onOpen}>
        {isolate(task.subject)}
      </button>
      {task.due_at && !reopen && (
        <span className={cn("shrink-0 text-xs", late ? "font-medium text-destructive" : "text-muted-foreground")}>
          {late && <span className="sr-only">{t("Overdue: ")}</span>}
          {task.all_day ? new Date(task.due_at).toLocaleDateString(undefined, { timeZone: "UTC", day: "numeric", month: "short" }) : new Date(task.due_at).toLocaleString(undefined, { day: "numeric", month: "short", hour: "numeric", minute: "2-digit" })}
        </span>
      )}
    </li>
  );
}

/** One task: its words, due day and time, reminder, priority, and Delete. A 409 reloads it and says it changed. */
export function TaskDialog({ id, onClose }: { id: string; onClose: () => void }) {
  const qc = useQueryClient();
  const q = useQuery({ queryKey: ["calendar", "task", id], queryFn: ({ signal }) => api.get<Task>(docPath("CalendarTask", id), undefined, signal), retry: false });
  const [draft, setDraft] = useState<{ subject: string; notes: string; day: string; time: string; reminder: string; priority: string } | null>(null);
  const [busy, setBusy] = useState(false);
  const task = q.data;
  const form =
    draft ??
    (task
      ? {
          subject: task.subject,
          notes: task.notes ?? "",
          day: task.due_at ? (task.all_day ? task.due_at.slice(0, 10) : localDay(task.due_at)) : "",
          time: task.due_at && !task.all_day ? localTime(task.due_at) : "",
          reminder: task.remind_minutes_before === null || task.remind_minutes_before === undefined ? "" : String(task.remind_minutes_before),
          priority: task.priority ?? "Normal",
        }
      : null);
  const refresh = () => void qc.invalidateQueries({ queryKey: ["calendar"] });

  const save = async (e: FormEvent) => {
    e.preventDefault();
    if (!task || !form) return;
    setBusy(true);
    try {
      const due = dueFrom(form.day, form.time);
      await change(task, {
        subject: form.subject.trim(),
        notes: form.notes.trim() || null,
        ...due,
        remind_minutes_before: due.due_at && form.reminder !== "" ? Number(form.reminder) : null,
        priority: form.priority,
      });
      refresh();
      onClose();
    } catch (err) {
      if (err instanceof ApiError && err.status === 409) {
        setDraft(null);
        void q.refetch();
        toast(t("This task changed meanwhile; it is shown as it is now."), "error");
      } else toast(errorMessage(err), "error");
    } finally {
      setBusy(false);
    }
  };
  const remove = async () => {
    if (!task || !(await confirmDialog({ title: t("Delete this task?"), message: isolate(task.subject), confirmLabel: t("Delete") }))) return;
    try {
      await api.del(docPath("CalendarTask", task.id));
      refresh();
      onClose();
    } catch (err) {
      toast(errorMessage(err), "error");
    }
  };

  return (
    <Dialog open onOpenChange={(o) => !o && onClose()}>
      <DialogContent className="max-h-[92dvh] overflow-y-auto sm:max-w-md">
        <DialogHeader>
          <DialogTitle>{t("Task")}</DialogTitle>
          <DialogDescription>{t("Only you see your tasks.")}</DialogDescription>
        </DialogHeader>
        {q.isPending ? (
          <Skeleton className="h-40" />
        ) : q.isError || !form ? (
          <p className="text-sm">{isolate(errorMessage(q.error ?? new Error(t("This task is not there any more."))))}</p>
        ) : (
          <form id="task-form" onSubmit={(e) => void save(e)} className="grid gap-3">
            <div className="grid gap-1">
              <Label htmlFor="task-subject">{t("What to do")}</Label>
              <Input id="task-subject" required maxLength={200} value={form.subject} onChange={(e) => setDraft({ ...form, subject: e.target.value })} />
            </div>
            <div className="grid gap-1">
              <Label htmlFor="task-notes">{t("Notes")}</Label>
              <Textarea id="task-notes" rows={3} maxLength={5000} value={form.notes} onChange={(e) => setDraft({ ...form, notes: e.target.value })} />
            </div>
            <div className="grid grid-cols-2 gap-2">
              <div className="grid gap-1">
                <Label htmlFor="task-day">{t("Due day")}</Label>
                <Input id="task-day" type="date" value={form.day} onChange={(e) => setDraft({ ...form, day: e.target.value })} />
              </div>
              <div className="grid gap-1">
                <Label htmlFor="task-time">{t("Due time (optional)")}</Label>
                <Input id="task-time" type="time" value={form.time} disabled={!form.day} onChange={(e) => setDraft({ ...form, time: e.target.value })} />
              </div>
            </div>
            <div className="grid grid-cols-2 gap-2">
              <div className="grid gap-1">
                <Label htmlFor="task-reminder">{t("Reminder")}</Label>
                <select id="task-reminder" className="rounded border bg-background px-2 py-1 text-sm" disabled={!form.day} value={form.reminder} onChange={(e) => setDraft({ ...form, reminder: e.target.value })}>
                  {TASK_REMINDERS.map((r) => (
                    <option key={String(r.minutes)} value={r.minutes === null ? "" : String(r.minutes)}>
                      {r.label}
                    </option>
                  ))}
                </select>
              </div>
              <div className="grid gap-1">
                <Label htmlFor="task-priority">{t("Priority")}</Label>
                <select id="task-priority" className="rounded border bg-background px-2 py-1 text-sm" value={form.priority} onChange={(e) => setDraft({ ...form, priority: e.target.value })}>
                  <option value="Normal">{t("Normal")}</option>
                  <option value="High">{t("High")}</option>
                  <option value="Low">{t("Low")}</option>
                </select>
              </div>
            </div>
          </form>
        )}
        <DialogFooter className="gap-2 sm:justify-between">
          <Button type="button" variant="outline" disabled={!task} onClick={() => void remove()}>
            {t("Delete")}
          </Button>
          <span className="flex gap-2">
            <Button type="button" variant="ghost" onClick={onClose}>
              {t("Cancel")}
            </Button>
            <Button type="submit" form="task-form" disabled={busy || !task}>
              {t("Save")}
            </Button>
          </span>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  );
}

const pad = (n: number) => String(n).padStart(2, "0");
const localDay = (iso: string) => {
  const d = new Date(iso);
  return `${d.getFullYear()}-${pad(d.getMonth() + 1)}-${pad(d.getDate())}`;
};
const localTime = (iso: string) => {
  const d = new Date(iso);
  return `${pad(d.getHours())}:${pad(d.getMinutes())}`;
};
