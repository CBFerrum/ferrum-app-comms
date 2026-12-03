// @vitest-environment jsdom
// Tasks as the page mounts them (the real route table at /calendar/t/t1): the task's dialog opens from the address, the
// panel lists the person's open tasks with a checkbox named by the subject, and completing one patches it with the
// version it was read at.

import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { act } from "react";
import { createRoot } from "react-dom/client";
import { createMemoryRouter, RouterProvider } from "react-router";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { fakeBootstrap, installFakeShell } from "@ferrum/testing";

const ME = "tess@test.test";
const task = { id: "t1", version: 3, subject: "Ring the printer", notes: "before noon", status: "Open", due_at: "2020-01-02T09:00:00Z", all_day: false, priority: "Normal" };
const answers: Record<string, unknown> = {
  "/api/auth/me": { user: { id: "p1", email: ME, full_name: "Tess Ter", is_admin: false, roles: [] }, timezone: "UTC", packages: ["comms"] },
  "/api/app/comms/calendar/tasks": { tasks: [task] },
  "/api/v1/CalendarTask/t1": task,
  "/api/app/comms/calendar/events": { occurrences: [] },
  "/api/app/comms/calendar/calendars": { calendars: [] },
  "/api/app/comms/calendar/hours": { saved: false, hours: {} },
};
const asked: { method: string; path: string; ifMatch: string | null; body?: string }[] = [];

beforeEach(() => {
  asked.length = 0;
  installFakeShell({ bootstrap: fakeBootstrap({ person: { id: "p1", name: "Tess Ter", email: ME, kind: "member", admin: false, actor: null } }) });
  (globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;
  Element.prototype.scrollTo ??= () => {};
  (globalThis as { matchMedia?: unknown }).matchMedia = () => ({ matches: false, addEventListener() {}, removeEventListener() {} });
  vi.stubGlobal(
    "fetch",
    vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
      const url = new URL(String(input instanceof Request ? input.url : input), "http://localhost");
      const headers = new Headers(init?.headers);
      asked.push({ method: init?.method ?? "GET", path: url.pathname, ifMatch: headers.get("if-match"), body: typeof init?.body === "string" ? init.body : undefined });
      const body = answers[url.pathname] ?? (init?.method === "PATCH" ? { ...task, status: "Done" } : undefined);
      return new Response(JSON.stringify(body ?? { error: "not found" }), { status: body === undefined ? 404 : 200, headers: { "content-type": "application/json" } });
    }),
  );
});
afterEach(() => vi.unstubAllGlobals());

const settle = async (ready: () => boolean = () => false) => {
  for (let i = 0; i < 800 && !(i >= 40 && ready()); i++) await act(async () => void (await new Promise((r) => setTimeout(r, 25))));
};

async function mount(path: string) {
  const { routes } = await import("./routes");
  const host = document.createElement("div");
  document.body.append(host);
  const qc = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  const root = createRoot(host);
  await act(async () => {
    root.render(
      <QueryClientProvider client={qc}>
        <RouterProvider router={createMemoryRouter(routes, { initialEntries: [path] })} />
      </QueryClientProvider>,
    );
  });
  await settle(() => document.body.textContent?.includes("Ring the printer") ?? false);
  return { host, close: async () => (await act(async () => root.unmount()), host.remove()) };
}

describe("tasks, mounted", { timeout: 60_000 }, () => {
  it("opens a task's dialog from its address and lists the open ones with a named checkbox", async () => {
    const { close } = await mount("/calendar/t/t1");
    const text = document.body.textContent ?? "";
    expect(text).toContain("Only you see your tasks.");
    expect((document.querySelector("#task-subject") as HTMLInputElement | null)?.value).toBe("Ring the printer");
    expect(document.querySelector('input[type="checkbox"][aria-label="Complete Ring the printer"]')).not.toBeNull();
    await close();
  });

  it("completes a task with the version it was read at", async () => {
    const { close } = await mount("/calendar");
    const box = document.querySelector<HTMLInputElement>('input[type="checkbox"][aria-label="Complete Ring the printer"]');
    expect(box).not.toBeNull();
    await act(async () => box!.click());
    await settle(() => asked.some((a) => a.method === "PATCH"));
    const call = asked.find((a) => a.method === "PATCH");
    expect(call?.path).toBe("/api/v1/CalendarTask/t1");
    expect(call?.ifMatch).toBe('"v3"');
    expect(JSON.parse(call?.body ?? "{}")).toEqual({ status: "Done" });
    await close();
  });
});
