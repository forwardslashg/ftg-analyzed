// @vitest-environment jsdom
import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { parseSse, type AskEvent } from "./api";
import { AskPanel, ThinkingBlock, applyEvent, type Turn } from "./components/AskPanel";
import { QuickSwitcher, fuzzyScore, switcherItems } from "./components/Overlays";
import { parseQuery } from "./components/SearchPanel";
import { SummaryView } from "./components/SummariesPanel";

afterEach(() => { cleanup(); vi.unstubAllGlobals(); });

const guilds = [
  { id: "1", name: "Synthetic Guild", channels: [{ id: "10", name: "general", message_count: 50, cloud_opt_in: false }, { id: "11", name: "gaming", message_count: 20, cloud_opt_in: false }] },
  { id: "0", name: "Direct Messages", channels: [{ id: "20", name: "Basil", message_count: 5, cloud_opt_in: false }] },
];
const sse = (e: object) => `event: x\ndata: ${JSON.stringify(e)}\n\n`;

/** A fetch stub: /api/ask/stream answers with the given SSE chunks, released one by one. */
function streamStub(chunks: string[]) {
  let release: (() => void) | null = null;
  const gate = () => new Promise<void>((r) => { release = r; });
  const calls: any[] = [];
  const fetchMock = vi.fn(async (url: string, init?: RequestInit) => {
    calls.push({ url, body: init?.body ? JSON.parse(String(init.body)) : null, headers: init?.headers });
    if (url === "/api/ask/stream") {
      const enc = new TextEncoder();
      const body = new ReadableStream({
        async start(c) {
          for (const ch of chunks) { await gate(); c.enqueue(enc.encode(ch)); }
          c.close();
        },
      });
      return new Response(body, { status: 200, headers: { "content-type": "text/event-stream", "x-da-conversation": "7", "x-da-run": "r1" } });
    }
    if (url.startsWith("/api/ask/cancel/")) return new Response(JSON.stringify({ cancelled: true }), { status: 200 });
    return new Response("[]", { status: 200 });
  });
  return { fetchMock, calls, next: async () => { await act(async () => { await new Promise((r) => setTimeout(r, 0)); release?.(); await new Promise((r) => setTimeout(r, 5)); }); } };
}

describe("Ask streaming", () => {
  it("parses SSE blocks across chunk boundaries", () => {
    const got: AskEvent[] = [];
    let rest = parseSse(`event: token\ndata: {"type":"token","te`, (e) => got.push(e));
    expect(got).toHaveLength(0);
    rest = parseSse(rest + `xt":"Hi"}\n\nevent: token\ndata: {"type":"token","text":" there"}\n\n`, (e) => got.push(e));
    expect(rest).toBe("");
    expect(got.map((e: any) => e.text)).toEqual(["Hi", " there"]);
  });

  it("builds the answer from events", () => {
    let t: Turn = { key: "a", role: "assistant", content: "", steps: [], thinking: "", sources: [], warnings: [], streaming: true };
    t = applyEvent(t, { type: "step", step: { n: 1, action: "search", label: "Searching 'ramen'", args: {}, done: false } });
    t = applyEvent(t, { type: "step", step: { n: 1, action: "search", label: "Searching 'ramen'", args: {}, done: true, result: "3 matches" } });
    t = applyEvent(t, { type: "thinking", text: "hmm " });
    t = applyEvent(t, { type: "thinking", text: "ok" });
    t = applyEvent(t, { type: "token", text: "A" });
    t = applyEvent(t, { type: "token", text: "B" });
    expect(t.steps).toHaveLength(1);
    expect(t.steps[0].done).toBe(true);
    expect(t.thinking).toBe("hmm ok");
    expect(t.content).toBe("AB");
    t = applyEvent(t, { type: "done", answer: "AB [1]", sources: [], steps: [], elapsed_ms: 1200, message_id: 5, stopped: false });
    expect(t.streaming).toBe(false);
    expect(t.id).toBe(5);
    expect(t.content).toBe("AB [1]");
  });

  it("streams tokens into the answer, shows Stop while generating, and the live thinking steps", async () => {
    const src = { n: 1, kind: "messages", channel_id: "10", channel_name: "general", ts_from: 0, ts_to: 0, anchor_rowid: 42, message_rowids: [42], preview: "ramen at 7" };
    const s = streamStub([
      sse({ type: "meta", mode: "smart", provider: "local:qwen3.5:9b", left_machine: false, model: "qwen3.5:9b", conversation_id: 7, run_id: "r1" }),
      sse({ type: "plan", text: "Search first" }),
      sse({ type: "step", step: { n: 1, action: "search", label: "Searching 'ramen' in #general", args: {}, done: false } }),
      sse({ type: "thinking", text: "Which messages mention ramen?" }),
      sse({ type: "step", step: { n: 1, action: "search", label: "Searching 'ramen' in #general", args: {}, done: true, result: "3 matches" } }),
      sse({ type: "token", text: "Ramen at " }),
      sse({ type: "token", text: "7pm [1]." }),
      sse({ type: "done", answer: "Ramen at 7pm [1].", sources: [src], steps: [], elapsed_ms: 2100, message_id: 9, stopped: false }),
    ]);
    vi.stubGlobal("fetch", s.fetchMock);
    const onJump = vi.fn();
    const onConversation = vi.fn();
    render(<AskPanel guilds={guilds as any} initial={{}} cloud={null} onJump={onJump} onOpenSummary={() => {}} onConversation={onConversation} />);
    fireEvent.click(screen.getByRole("radio", { name: "Smart" }));
    fireEvent.change(screen.getByLabelText("Question"), { target: { value: "where do we eat ramen?" } });
    fireEvent.keyDown(screen.getByLabelText("Question"), { key: "Enter" });
    await screen.findByText("where do we eat ramen?");
    for (let i = 0; i < 4; i++) await s.next();
    // Live: the thinking block is open, the step is running, Stop replaces Send.
    expect(screen.getByLabelText("Stop")).toBeTruthy();
    expect(screen.queryByLabelText("Send")).toBeNull();
    expect(screen.getByText(/Thinking…/)).toBeTruthy();
    expect(screen.getByText("Plan: Search first")).toBeTruthy();
    expect(screen.getByLabelText("running")).toBeTruthy();
    expect(screen.getByTestId("thought").textContent).toContain("Which messages mention ramen?");
    await s.next();
    expect(screen.getByLabelText("done")).toBeTruthy();
    await s.next();
    // Partial answer visible before the stream ends.
    expect(screen.getByTestId("answer").textContent).toContain("Ramen at");
    expect(screen.getByTestId("answer").textContent).not.toContain("7pm");
    await s.next();
    expect(screen.getByTestId("answer").textContent).toContain("7pm");
    await s.next();
    await s.next();
    await waitFor(() => expect(screen.getByLabelText("Send")).toBeTruthy());
    // Done: the thinking block collapses to a summary line and can be reopened.
    const toggle = screen.getByRole("button", { name: /Thought for 2.1s · 1 step/ });
    expect(toggle.getAttribute("aria-expanded")).toBe("false");
    fireEvent.click(toggle);
    expect(screen.getByText("Searching 'ramen' in #general")).toBeTruthy();
    // Citation chip jumps to the message.
    fireEvent.click(screen.getByRole("button", { name: /#general/ }));
    expect(onJump).toHaveBeenCalledWith(42, "10");
    fireEvent.click(screen.getByRole("button", { name: "1" }));
    expect(onJump).toHaveBeenCalledTimes(2);
    expect(onConversation).toHaveBeenCalledWith(7);
    // The request carried the write header, the mode and no cloud confirmation.
    const req = s.calls.find((c) => c.url === "/api/ask/stream");
    expect(req.headers["x-da-client"]).toBe("1");
    expect(req.body.mode).toBe("smart");
    expect(req.body.confirm_cloud).toBe(false);
  });

  it("Stop cancels the run on the server", async () => {
    const s = streamStub([
      sse({ type: "meta", mode: "fast", provider: "local:qwen3.5:4b", left_machine: false, model: "qwen3.5:4b", conversation_id: 7, run_id: "r1" }),
      sse({ type: "token", text: "Partial" }),
      sse({ type: "done", answer: "Partial", sources: [], steps: [], elapsed_ms: 300, message_id: 3, stopped: true }),
    ]);
    vi.stubGlobal("fetch", s.fetchMock);
    render(<AskPanel guilds={guilds as any} initial={{}} cloud={null} onJump={() => {}} onOpenSummary={() => {}} />);
    fireEvent.change(screen.getByLabelText("Question"), { target: { value: "q" } });
    fireEvent.click(screen.getByLabelText("Send"));
    await s.next();
    await s.next();
    fireEvent.click(screen.getByLabelText("Stop"));
    await waitFor(() => expect(s.calls.some((c) => c.url === "/api/ask/cancel/r1")).toBe(true));
    await s.next();
    await s.next();
    await screen.findByText(/stopped/);
  });

  it("thinking block toggles", () => {
    const t: Turn = { key: "a", role: "assistant", content: "x", steps: [{ n: 1, action: "stats", label: "Counting top posters", args: {}, done: true }], thinking: "", sources: [], warnings: [], elapsed: 900 };
    render(<ThinkingBlock t={t} />);
    const b = screen.getByRole("button");
    expect(screen.queryByText("Counting top posters")).toBeNull();
    fireEvent.click(b);
    expect(screen.getByText("Counting top posters")).toBeTruthy();
    fireEvent.click(b);
    expect(screen.queryByText("Counting top posters")).toBeNull();
  });
});

describe("Navigation and search", () => {
  it("search operators become filters", () => {
    const p = parseQuery('from:"Ann Lee" in:#general has:attachment before:2024-05-01 pizza "exact words"');
    expect(p.from).toBe("Ann Lee");
    expect(p.in).toBe("general");
    expect(p.has_attachment).toBe(true);
    expect(p.before).toBe(new Date("2024-05-01T00:00:00").getTime());
    expect(p.text).toBe('pizza "exact words"');
    const d = parseQuery("during:2024-02 x");
    expect(d.after).toBe(new Date("2024-02-01T00:00:00").getTime());
    expect(d.before).toBe(new Date("2024-03-01T00:00:00").getTime());
    expect(parseQuery("weird:thing ok").text).toBe("weird:thing ok");
  });

  it("quick switcher ranks matches and opens with Enter", () => {
    expect(fuzzyScore("gen", "general")).toBeGreaterThan(fuzzyScore("gen", "gaming"));
    expect(switcherItems(guilds as any, "gam")[0]).toMatchObject({ kind: "channel", id: "11" });
    expect(switcherItems(guilds as any, "stats")[0]).toMatchObject({ kind: "tab", tab: "stats" });
    const onPick = vi.fn();
    render(<QuickSwitcher guilds={guilds as any} onPick={onPick} onClose={() => {}} />);
    const input = screen.getByLabelText("Jump to a chat or view");
    fireEvent.change(input, { target: { value: "bas" } });
    fireEvent.keyDown(input, { key: "Enter" });
    expect(onPick).toHaveBeenCalledWith(expect.objectContaining({ id: "20", dm: true }));
  });

  it("structured summary renders sections and jumps from citations", () => {
    const onJump = vi.fn();
    render(<SummaryView title="#food · 2024-03" onJump={onJump} data={{
      overview: "Ramen plans and a CI fix", topics: [{ title: "Ramen", detail: "7pm at the usual place" }],
      events: [{ what: "Bob fixed the parser", msg: 6 }], people: [{ name: "alice", said: "organised dinner" }],
      quotes: [{ msg: 3, author: "alice", text: "cool, 7pm at the usual place" }], tone: "friendly",
    }} />);
    expect(screen.getByText("Key events")).toBeTruthy();
    expect(screen.getByText("Who said what")).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: "m6" }));
    fireEvent.click(screen.getByRole("button", { name: "m3" }));
    expect(onJump.mock.calls).toEqual([[6], [3]]);
  });
});
