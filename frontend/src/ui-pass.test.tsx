// @vitest-environment jsdom
import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { SearchPanel } from "./components/SearchPanel";
import { readableOn } from "./components/MessageList";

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
