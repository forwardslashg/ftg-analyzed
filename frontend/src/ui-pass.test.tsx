// @vitest-environment jsdom
import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { SearchPanel } from "./components/SearchPanel";
import { readableOn } from "./components/MessageList";
import type { Turn } from "./components/AskPanel";

afterEach(() => { cleanup(); vi.unstubAllGlobals(); });

const guilds = [
  { id: "1", name: "Synthetic Guild", channels: [{ id: "10", name: "general", message_count: 50, cloud_opt_in: false }, { id: "11", name: "gaming", message_count: 20, cloud_opt_in: false }] },
];

function stub() {
  const searches: URLSearchParams[] = [];
  vi.stubGlobal("fetch", vi.fn(async (url: string) => {
    const u = new URL(url, "http://x");
    if (u.pathname === "/api/search") searches.push(u.searchParams);
    const body = u.pathname === "/api/search" ? { hits: [], warnings: [], keyword_count: 0, semantic_count: 0 } : [];
    return new Response(JSON.stringify(body), { status: 200, headers: { "content-type": "application/json" } });
  }));
  return searches;
}

async function search(text: string) {
  fireEvent.change(screen.getByPlaceholderText(/Search messages/), { target: { value: text } });
  fireEvent.click(screen.getByRole("button", { name: "Search" }));
}

describe("search operator chips", () => {
  it("a new plain search replaces the previous operator chips", async () => {
    const searches = stub();
    render(<SearchPanel guilds={guilds as any} initial={{}} loadRemote={false} onJump={() => {}} />);
    await search("ramen in:#gaming");
    await waitFor(() => expect(searches.length).toBe(1));
    expect(searches[0].get("channel")).toBe("11");
    expect(screen.getByLabelText("Active filters").textContent).toContain("in #gaming");

    await search("noodles");
    await waitFor(() => expect(searches.length).toBe(2));
    expect(searches[1].get("channel")).toBeNull();
    expect(screen.queryByLabelText("Active filters")).toBeNull();
  });

  it("filters set in the filter bar stay across searches, and Clear all removes everything", async () => {
    const searches = stub();
    render(<SearchPanel guilds={guilds as any} initial={{}} loadRemote={false} onJump={() => {}} />);
    fireEvent.change(screen.getByLabelText("Chat"), { target: { value: "10" } });
    await search("ramen");
    await waitFor(() => expect(searches.length).toBe(1));
    expect(searches[0].get("channel")).toBe("10");
    fireEvent.click(screen.getByRole("button", { name: "Clear all" }));
    await waitFor(() => expect(searches.length).toBe(2));
    expect(searches[1].get("channel")).toBeNull();
    expect(screen.queryByLabelText("Active filters")).toBeNull();
    await search("noodles");
    await waitFor(() => expect(searches.length).toBe(3));
    expect(searches[2].get("channel")).toBeNull();
  });

  it("nothing about filters is kept across a reload", () => {
    expect(localStorage.length + sessionStorage.length).toBe(0);
  });
});

it("light avatar backgrounds get dark initials", () => {
  expect(readableOn("#FEE75C")).toBe("#1e1f22");
  expect(readableOn("#5865F2")).toBe("#fff");
});

import { ThinkingBlock } from "./components/AskPanel";
import { SummaryView } from "./components/SummariesPanel";
import { MdCtxProvider } from "./mdctx";

describe("thinking block", () => {
  const t = (x: Partial<Turn>): Turn => ({ key: "k", role: "assistant", content: "", steps: [], thinking: "", sources: [], warnings: [], ...x });
  it("is hidden when empty (Smart stopped before the first step)", () => {
    const { container } = render(<ThinkingBlock t={t({ mode: "smart", stopped: true, elapsed: 4300 })} />);
    expect(container.querySelector("[data-testid=thinking]")).toBeNull();
  });
  it("shows a saved plan", () => {
    render(<ThinkingBlock t={t({ mode: "smart", plan: "look at #food" })} />);
    fireEvent.click(screen.getByRole("button"));
    expect(screen.getByText("Plan: look at #food")).toBeTruthy();
  });
});

it("notable quotes render mentions as @names", async () => {
  vi.stubGlobal("fetch", vi.fn(async () => new Response(JSON.stringify([{ id: "10000000000000004", name: "basil", messages: 3 }]), { status: 200 })));
  render(<MdCtxProvider guilds={[]}><SummaryView title="t" data={{ overview: "", topics: [], events: [], people: [], quotes: [{ msg: 3, author: "alice", text: "thanks <@10000000000000004>" }], tone: "" }} /></MdCtxProvider>);
  await waitFor(() => expect(screen.getByText("@basil")).toBeTruthy());
  expect(screen.queryByText(/<@10000000000000004>/)).toBeNull();
});

import { retryFailedText } from "./components/SummariesPanel";

it("Retry failed says when the summarizer is paused", () => {
  expect(retryFailedText(2, false)).toBe("2 failed jobs re-queued");
  expect(retryFailedText(1, true)).toBe("1 failed job re-queued; the summarizer is paused, resume to run them");
});

import { SummariesPanel } from "./components/SummariesPanel";

describe("Retry failed message", () => {
  function stub(state: { pending: number; paused: boolean; requeued: number }) {
    vi.stubGlobal("fetch", vi.fn(async (url: string) => {
      const u = new URL(url, "http://x");
      let body: any = [];
      if (u.pathname === "/api/summarizer/status") {
        body = { status: { counts: { "day:pending": state.pending, "day:error": state.pending ? 0 : 1 }, paused: state.paused }, queue: [] };
      } else if (u.pathname === "/api/summarizer/retry-failed") {
        state.pending += state.requeued;
        body = { requeued: state.requeued, paused: state.paused };
      } else if (u.pathname === "/api/summaries") body = [];
      return new Response(JSON.stringify(body), { status: 200, headers: { "content-type": "application/json" } });
    }));
  }
  const flush = async () => { await act(async () => { await vi.advanceTimersByTimeAsync(0); }); };
  beforeEach(() => vi.useFakeTimers());
  afterEach(() => vi.useRealTimers());

  for (const paused of [false, true]) {
    it(`shows after retry, survives the stale status, clears after drain (${paused ? "paused" : "running"})`, async () => {
      const state = { pending: 0, paused, requeued: 2 };
      stub(state);
      render(<SummariesPanel />);
      await flush();
      fireEvent.click(screen.getByRole("button", { name: /Retry failed/ }));
      await flush();
      const line = () => screen.queryByTestId("retry-msg");
      expect(line()?.textContent).toBe(paused ? "2 failed jobs re-queued; the summarizer is paused, resume to run them" : "2 failed jobs re-queued");
      // Stale poll result (0 pending) arriving after the click must not clear it.
      await act(async () => { await vi.advanceTimersByTimeAsync(4000); });
      expect(line()).toBeTruthy();
      // Drained later.
      state.pending = 0;
      await act(async () => { await vi.advanceTimersByTimeAsync(4000); });
      expect(line()).toBeNull();
    });

    it(`clears after 8 s even while polls keep arriving and jobs stay pending (${paused ? "paused" : "running"})`, async () => {
      const state = { pending: 0, paused, requeued: 3 };
      stub(state);
      render(<SummariesPanel />);
      await flush();
      fireEvent.click(screen.getByRole("button", { name: /Retry failed/ }));
      await flush();
      expect(screen.queryByTestId("retry-msg")).toBeTruthy();
      await act(async () => { await vi.advanceTimersByTimeAsync(4000); });
      await act(async () => { await vi.advanceTimersByTimeAsync(3900); });
      expect(screen.queryByTestId("retry-msg")).toBeTruthy();
      await act(async () => { await vi.advanceTimersByTimeAsync(200); });
      expect(screen.queryByTestId("retry-msg")).toBeNull();
    });
  }
});
