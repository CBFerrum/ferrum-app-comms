// @vitest-environment jsdom
// Add holidays as the calendar page mounts it: the workspace's list with an Add for each (one already added says so), and
// with none, the sentence and the way of one's own address.

import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { act } from "react";
import { createRoot } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { fakeBootstrap, installFakeShell } from "@ferrum/testing";
import type { Cal } from "./lib/calendar";

const ME = "tess@test.test";
let holidays: { id: string; region: string; publisher?: string }[] = [];
const answers = (path: string): unknown => {
  const fixed: Record<string, unknown> = {
    "/api/auth/me": { user: { id: "p1", email: ME, full_name: "Tess Ter", is_admin: false, roles: [] }, timezone: "UTC", packages: ["comms"] },
    "/api/app/comms/calendar/tasks": { tasks: [] },
    "/api/app/comms/calendar/events": { occurrences: [] },
    "/api/app/comms/calendar/hours": { saved: false, hours: {} },
    "/api/app/comms/calendar/calendars": {
      calendars: [{ id: "c9", name: "Utopia", tone: "purple", hidden: false, is_default: false, owner: ME, level: "owner", shares: [], subscription: { label: "h.example.org", holiday: "h1" } }],
    },
    "/api/v1/HolidayCalendar": { rows: holidays },
  };
  return fixed[path];
};
const asked: { method: string; path: string; key: string | null }[] = [];

beforeEach(() => {
  asked.length = 0;
  installFakeShell({ bootstrap: fakeBootstrap({ person: { id: "p1", name: "Tess Ter", email: ME, kind: "member", admin: false, actor: null } }) });
  (globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;
  (globalThis as { matchMedia?: unknown }).matchMedia = () => ({ matches: false, addEventListener() {}, removeEventListener() {} });
  vi.stubGlobal(
    "fetch",
    vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
      const url = new URL(String(input instanceof Request ? input.url : input), "http://localhost");
      asked.push({ method: init?.method ?? "GET", path: url.pathname, key: new Headers(init?.headers).get("idempotency-key") });
      const body = answers(url.pathname) ?? (init?.method === "POST" ? { entity: "Calendar", id: "c10", name: "Ruritania" } : undefined);
      return new Response(JSON.stringify(body ?? { error: "not found" }), { status: body === undefined ? 404 : 200, headers: { "content-type": "application/json" } });
    }),
  );
});
afterEach(() => vi.unstubAllGlobals());

const settle = async (ready: () => boolean = () => false) => {
  for (let i = 0; i < 800 && !(i >= 40 && ready()); i++) await act(async () => void (await new Promise((r) => setTimeout(r, 25))));
};

async function mount(mine: Cal[]) {
  const { HolidayPicker } = await import("./CalendarList");
  const host = document.createElement("div");
  document.body.append(host);
  const root = createRoot(host);
  await act(async () => {
    root.render(
      <QueryClientProvider client={new QueryClient({ defaultOptions: { queries: { retry: false } } })}>
        <HolidayPicker mine={mine} onAdded={() => void asked.push({ method: "DONE", path: "added", key: null })} onOther={() => {}} />
      </QueryClientProvider>,
    );
  });
  await settle(() => !(host.textContent ?? "").includes("Loading"));
  return { host, close: async () => (await act(async () => root.unmount()), host.remove()) };
}

const subscribed = [{ id: "c9", name: "Utopia", tone: "purple", hidden: false, is_default: false, owner: ME, level: "owner", shares: [], subscription: { holiday: "h1" } }] as unknown as Cal[];

describe("holiday calendars", { timeout: 60_000 }, () => {
  it("lists what the workspace offers, says which is added, and adds another with one key", async () => {
    holidays = [
      { id: "h1", region: "Utopia", publisher: "The Utopian Office" },
      { id: "h2", region: "Ruritania" },
    ];
    const { host, close } = await mount(subscribed);
    expect(host.textContent).toContain("Utopia");
    expect(host.querySelector('button[aria-label="Add Utopia"]')).toBeNull();
    expect(host.textContent).toContain("Added");
    const add = host.querySelector<HTMLButtonElement>('button[aria-label="Add Ruritania"]');
    expect(add).not.toBeNull();
    await act(async () => add!.click());
    await settle(() => asked.some((a) => a.method === "DONE"));
    const call = asked.find((a) => a.method === "POST");
    expect(call?.path).toBe("/api/v1/HolidayCalendar/h2/actions/subscribe");
    expect(call?.key).toBeTruthy();
    await close();
  });

  it("says so when the workspace offers none, and keeps the way of one's own address", async () => {
    holidays = [];
    const { host, close } = await mount([]);
    expect(host.textContent).toContain("Your workspace offers no holiday calendars yet.");
    expect(host.textContent).toContain("Use another address");
    await close();
  });
});
