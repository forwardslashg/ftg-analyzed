import { render, screen, fireEvent, waitFor } from "@testing-library/react";
import { describe, it, expect, vi, beforeEach } from "vitest";
import { SearchPanel } from "./components/SearchPanel";
import { Avatar, defaultAvatarColor } from "./components/MessageList";
import { fmtDayHeader } from "./api";
import { api } from "./api";

vi.mock("./api", async (orig) => {
  const m = await orig<typeof import("./api")>();
  return { ...m, api: { ...m.api, search: vi.fn(), authors: vi.fn() } };
});

describe("Round 4", () => {
  beforeEach(() => {
    (api.search as any).mockReset().mockResolvedValue({ hits: [], warnings: [], keyword_count: 0, semantic_count: 0 });
    (api.authors as any).mockReset().mockResolvedValue([]);
  });

  it("Swap dates reruns the search with the swapped range", async () => {
    render(<SearchPanel guilds={[]} initial={{}} loadRemote={false} onJump={() => {}} />);
    fireEvent.change(screen.getByPlaceholderText(/Search messages/), { target: { value: "hello" } });
    const from = screen.getByLabelText(/From/) as HTMLInputElement;
    const to = screen.getByLabelText(/To/) as HTMLInputElement;
    fireEvent.change(from, { target: { value: "2024-03-10" } });
    fireEvent.change(to, { target: { value: "2024-03-01" } });
    fireEvent.click(screen.getByText("Search"));
    await waitFor(() => expect(api.search).toHaveBeenCalledTimes(1));
    const first = (api.search as any).mock.calls[0][1];
    expect(first.from).toBeGreaterThan(first.to);
    fireEvent.click(screen.getByText("Swap dates"));
    await waitFor(() => expect(api.search).toHaveBeenCalledTimes(2));
    const second = (api.search as any).mock.calls[1][1];
    expect(second.from).toBeLessThan(second.to);
    expect(second.from).toBe(first.to - 86400000);
  });

  it("default avatars use Discord's six colours by user id", () => {
    // (id >> 22) % 6
    const id = (1n << 22n) * 5n + 7n;
    expect(defaultAvatarColor(id.toString())).toBe("#EB459E");
    const { container } = render(<Avatar name="Ann" userId={id.toString()} loadRemote={false} />);
    expect((container.firstChild as HTMLElement).style.background).toContain("rgb(235, 69, 158)");
  });

  it("date headers use Discord's format", () => {
    expect(fmtDayHeader(new Date(2024, 0, 5, 12).getTime())).toBe("January 5, 2024");
  });
});
