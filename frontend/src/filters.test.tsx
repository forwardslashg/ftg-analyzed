// @vitest-environment jsdom
import { afterEach, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { FilterBar, reversedRange, swapRange } from "./components/Filters";

afterEach(() => { cleanup(); vi.unstubAllGlobals(); });

describe("reversed date range", () => {
  const day = 86400000;
  const d = (s: string) => new Date(`${s}T00:00:00`).getTime();
  it("detects From after To and swaps them", () => {
    const f = { from: d("2024-02-10"), to: d("2024-02-05") + day };
    expect(reversedRange(f)).toBe(true);
    const s = swapRange(f);
    expect(s.from).toBe(d("2024-02-05"));
    expect(s.to).toBe(d("2024-02-10") + day);
    expect(reversedRange({ from: d("2024-02-05"), to: d("2024-02-05") + day })).toBe(false);
  });
  it("shows a note with a Swap dates button", () => {
    vi.stubGlobal("fetch", vi.fn(async () => new Response("[]", { status: 200 })));
    const onChange = vi.fn();
    render(<FilterBar guilds={[]} value={{ from: d("2024-02-10"), to: d("2024-02-05") + day }} onChange={onChange} />);
    screen.getByText(/From is after To/);
    fireEvent.click(screen.getByText("Swap dates"));
    expect(onChange).toHaveBeenCalledWith({ from: d("2024-02-05"), to: d("2024-02-10") + day });
  });
});
