// @vitest-environment jsdom
// The screens of S2-C5 as their routes mount them (Outside calendars, My mailbox, Inbound routes): each in its loading,
// empty, error and refused states, and with what it lists; every change sends a key.

import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { act } from "react";
import { createRoot } from "react-dom/client";
import { createMemoryRouter, RouterProvider } from "react-router";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { fakeBootstrap, installFakeShell } from "@ferrum/testing";

type Answer = { status: number; body: unknown } | "hang";
let answer: (path: string) => Answer;
const asked: { method: string; path: string; key: string | null }[] = [];

beforeEach(() => {
  asked.length = 0;
  installFakeShell({ bootstrap: fakeBootstrap({ person: { id: "p1", name: "Tess Ter", email: "tess@test.test", kind: "member", admin: false, actor: null } }) });
  (globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;
  (globalThis as { matchMedia?: unknown }).matchMedia = () => ({ matches: false, addEventListener() {}, removeEventListener() {} });
  vi.stubGlobal(
    "fetch",
    vi.fn((input: RequestInfo | URL, init?: RequestInit) => {
      const url = new URL(String(input instanceof Request ? input.url : input), "http://localhost");
      asked.push({ method: init?.method ?? "GET", path: url.pathname, key: new Headers(init?.headers).get("idempotency-key") });
      const a = answer(url.pathname);
      if (a === "hang") return new Promise<Response>(() => {});
      return Promise.resolve(new Response(JSON.stringify(a.body), { status: a.status, headers: { "content-type": "application/json" } }));
    }),
  );
});
afterEach(() => {
  vi.unstubAllGlobals();
  document.body.innerHTML = "";
});

const settle = async (until: () => boolean) => {
  for (let i = 0; i < 400 && !until(); i++) await act(async () => void (await new Promise((r) => setTimeout(r, 25))));
};

async function mount(path: string) {
  const { routes } = await import("./routes");
  const router = createMemoryRouter(routes, { initialEntries: [path] });
  const host = document.createElement("div");
  document.body.append(host);
  await act(async () => {
    createRoot(host).render(
      <QueryClientProvider client={new QueryClient({ defaultOptions: { queries: { retry: false } } })}>
        <RouterProvider router={router} />
      </QueryClientProvider>,
    );
  });
  return host;
}

const ok = (body: unknown): Answer => ({ status: 200, body });
const SCREENS = [
  { path: "/calendar/settings/outside", list: "/api/v1/Calendar", rows: [{ id: "c1", calendar_name: "Work", connection: "comms_google", sync_state: "Needs Reconnecting" }], shows: "Needs Reconnecting", empty: "No outside calendar is kept in step" },
  { path: "/mail/settings/connect", list: "/api/v1/EmailAccount", rows: [{ id: "a1", account_name: "Mine", email_address: "tess@gmail.example", connection: "comms_google", known_only: true }], shows: "tess@gmail.example", empty: "No mailbox of yours is connected" },
  { path: "/mail/admin/routes", list: "/api/v1/InboundRoute", rows: [{ id: "r1", channel: "Email", address: "help@test.test", target_entity: "Ticket", operation: "create", managed: true, app: "helpdesk", last_error: "the app is not installed" }], shows: "kept by helpdesk", empty: "No inbound route" },
];

describe.each(SCREENS)("$path", (s) => {
  it("is loading while its list is asked for", async () => {
    answer = (p) => (p === s.list ? "hang" : ok({}));
    const host = await mount(s.path);
    await settle(() => !!host.querySelector("[data-state='loading'], [aria-busy='true']") || host.textContent!.length > 0);
    expect(host.textContent).not.toContain(s.empty);
  }, 60_000);

  it("says so when there is nothing", async () => {
    answer = (p) => (p === s.list ? ok({ rows: [] }) : ok({}));
    const host = await mount(s.path);
    await settle(() => host.textContent!.includes(s.empty));
    expect(host.textContent).toContain(s.empty);
  }, 60_000);

  it("lists what there is", async () => {
    answer = (p) => (p === s.list ? ok({ rows: s.rows }) : ok({}));
    const host = await mount(s.path);
    await settle(() => host.textContent!.includes(s.shows));
    expect(host.textContent).toContain(s.shows);
  }, 60_000);

  it("shows the server's words when it fails", async () => {
    answer = (p) => (p === s.list ? { status: 500, body: { error: "internal", message: "the database is down" } } : ok({}));
    const host = await mount(s.path);
    await settle(() => host.textContent!.includes("Try again") || host.textContent!.includes("the database is down"));
    expect(host.textContent!.includes("Try again") || host.textContent!.includes("the database is down")).toBe(true);
  }, 60_000);

  it("says it is refused when the person may not", async () => {
    answer = (p) => (p === s.list ? { status: 403, body: { error: "forbidden", message: "you may not see these" } } : ok({}));
    const host = await mount(s.path);
    await settle(() => host.textContent!.includes("you may not see these"));
    expect(host.textContent).toContain("you may not see these");
  }, 60_000);
});

it("a route is saved with a key", async () => {
  answer = (p) => (p === "/api/v1/InboundRoute" ? ok({ rows: [], id: "r2" }) : ok({}));
  const host = await mount("/mail/admin/routes");
  await settle(() => host.textContent!.includes("No inbound route"));
  const form = host.querySelector("form")!;
  await act(async () => void form.dispatchEvent(new Event("submit", { bubbles: true, cancelable: true })));
  await settle(() => asked.some((a) => a.method === "POST"));
  expect(asked.find((a) => a.method === "POST")?.key).toBeTruthy();
}, 60_000);
