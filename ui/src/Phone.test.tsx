// @vitest-environment jsdom
// The phone as the page mounts it (the real route table): no phone set up, a ringing call answered through its operation
// with a key, the same call answered by someone else first (409, their name), and an ended call with its recording.

import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { act } from "react";
import { createRoot } from "react-dom/client";
import { createMemoryRouter, RouterProvider } from "react-router";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { fakeBootstrap, installFakeShell } from "@ferrum/testing";

const ME = "ana@acme.test";
const ringing = { id: "c1", line: "l1", direction: "Inbound", other_number: "+14155550111", state: "Ringing", user: null, started_at: "2026-12-04T10:00:00Z", duration_seconds: null, recording: "None", error: null };
let answers: Record<string, { status: number; body: unknown }> = {};
const asked: { method: string; path: string; key: string | null }[] = [];

beforeEach(() => {
  asked.length = 0;
  answers = {
    "/api/auth/me": { status: 200, body: { user: { id: "p1", email: ME, full_name: "Ana Rao", is_admin: false, roles: [] }, timezone: "UTC", packages: ["comms"] } },
    "/api/app/comms/phone/status": { status: 200, body: { available: true, lines: [{ id: "l1", number: "+442079460000", label: "Sales" }], manager: false, recordings: true } },
    "/api/v1/PhoneCall": { status: 200, body: { rows: [] } },
    "/api/v1/PhoneCall/c1": { status: 200, body: ringing },
  };
  installFakeShell({ bootstrap: fakeBootstrap({ person: { id: "p1", name: "Ana Rao", email: ME, kind: "member", admin: false, actor: null } }) });
  (globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;
  Element.prototype.scrollTo ??= () => {};
  (globalThis as { matchMedia?: unknown }).matchMedia = () => ({ matches: false, addEventListener() {}, removeEventListener() {} });
  vi.stubGlobal(
    "fetch",
    vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
      const url = new URL(String(input instanceof Request ? input.url : input), "http://localhost");
      asked.push({ method: init?.method ?? "GET", path: url.pathname, key: new Headers(init?.headers).get("idempotency-key") });
      const a = answers[`${init?.method ?? "GET"} ${url.pathname}`] ?? answers[url.pathname] ?? { status: 404, body: { error: "not_found", message: "not found" } };
      return new Response(JSON.stringify(a.body), { status: a.status, headers: { "content-type": "application/json" } });
    }),
  );
});
afterEach(() => vi.unstubAllGlobals());

const settle = async (ready: () => boolean = () => false) => {
  for (let i = 0; i < 800 && !(i >= 40 && ready()); i++) await act(async () => void (await new Promise((r) => setTimeout(r, 25))));
};
const text = () => document.body.textContent ?? "";
const button = (name: string) => [...document.querySelectorAll("button")].find((b) => b.textContent?.trim() === name);

async function mount(path: string, ready: () => boolean) {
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
  await settle(ready);
  return { close: async () => (await act(async () => root.unmount()), host.remove()) };
}

describe("the phone, mounted", { timeout: 60_000 }, () => {
  it("says no phone line is set up, and offers no dial pad", async () => {
    answers["/api/app/comms/phone/status"] = { status: 200, body: { available: false, lines: [], manager: false, recordings: false } };
    const { close } = await mount("/phone", () => text().includes("No phone line is set up"));
    expect(text()).toContain("No phone line is set up");
    expect(text()).toContain("Ask an administrator for a phone line.");
    expect(document.querySelector("#phone-to")).toBeNull();
    await close();
  });

  it("answers a ringing call through its operation, with a key, and shows the call's controls", async () => {
    answers["POST /api/v1/PhoneCall/c1/actions/answer"] = { status: 200, body: { url: "wss://meet.test", token: "a.b.c", room: "r" } };
    const { close } = await mount("/phone/c/c1", () => !!button("Answer"));
    expect(text()).toContain("+14155550111");
    await act(async () => button("Answer")!.click());
    answers["/api/v1/PhoneCall/c1"] = { status: 200, body: { ...ringing, state: "Answered", user: ME } };
    await settle(() => !!button("Hang up"));
    const call = asked.find((a) => a.method === "POST" && a.path === "/api/v1/PhoneCall/c1/actions/answer");
    expect(call?.key).toBeTruthy();
    expect(button("Hang up")).toBeTruthy();
    expect(button("Record")).toBeTruthy();
    await close();
  });

  it("says who answered when someone else was first (409)", async () => {
    answers["POST /api/v1/PhoneCall/c1/actions/answer"] = { status: 409, body: { error: "conflict", message: "raj@acme.test answered it" } };
    const { close } = await mount("/phone/c/c1", () => !!button("Answer"));
    await act(async () => button("Answer")!.click());
    await settle(() => text().includes("Answered by another"));
    expect(text()).toContain("Answered by another");
    expect(text()).toContain("raj@acme.test answered it");
    expect(button("Answer")).toBeUndefined();
    expect(button("Hang up")).toBeUndefined();
    await close();
  });

  it("shows an ended call's length and its recording", async () => {
    answers["/api/v1/PhoneCall/c1"] = { status: 200, body: { ...ringing, state: "Ended", user: ME, duration_seconds: 75, recording: "Kept" } };
    const { close } = await mount("/phone/c/c1", () => text().includes("Length: 1:15"));
    expect(text()).toContain("Length: 1:15");
    expect(document.querySelector("audio")?.getAttribute("src")).toBe("/api/app/comms/phone/calls/c1/recording");
    expect(button("Answer")).toBeUndefined();
    await close();
  });
});
