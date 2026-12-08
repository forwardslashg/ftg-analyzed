import { render, screen } from "@testing-library/react";
import { describe, it, expect, vi } from "vitest";
import { Avatar } from "./components/MessageList";
import { MemberList } from "./components/MemberList";
import { api, fmtDiscord } from "./api";

vi.mock("./api", async (o) => { const m = await o<any>(); return { ...m, api: { ...m.api, authors: vi.fn() } }; });

describe("Round 5", () => {
  it("uses the default-avatar index recorded in the export", () => {
    const { container } = render(<Avatar name="Dune" url="https://cdn.discordapp.com/embed/avatars/3.png" userId="100000000000000004" loadRemote={false} />);
    expect((container.firstChild as HTMLElement).style.background).toContain("rgb(254, 231, 92)"); // yellow
  });

  it("older header timestamps use the long divider form", () => {
    const ts = new Date(2024, 0, 24, 2, 18).getTime();
    expect(fmtDiscord(ts, new Date(2026, 11, 7))).toBe("January 24, 2024 2:18 AM");
    const now = new Date(2024, 0, 24, 12, 0);
    expect(fmtDiscord(ts, now)).toBe("Today at 02:18 AM");
  });

  it("member list groups by top role, with MEMBER as fallback", async () => {
    (api.authors as any).mockResolvedValue([
      { id: "1", name: "cobalt", messages: 1, roles: [{ name: "Member", position: 1 }] },
      { id: "2", name: "aurora", messages: 1, roles: [{ name: "Member", position: 1 }, { name: "Admin", position: 10 }] },
      { id: "3", name: "basil", messages: 1, roles: [{ name: "Member", position: 1 }, { name: "Moderator", position: 5 }] },
      { id: "4", name: "noroles", messages: 1, roles: [] },
    ]);
    const { container } = render(<MemberList channelId="x" loadRemote={false} />);
    await screen.findByText("cobalt");
    expect([...container.querySelectorAll(".member-group")].map((e) => e.textContent)).toEqual(["ADMIN — 1", "MODERATOR — 1", "MEMBER — 2"]);
  });
});

describe("Round 6", () => {
  it("no avatar URL: falls back to (user_id >> 22) % 6 (fable -> pink)", () => {
    const { container } = render(<Avatar name="Fable" userId="100000000020971526" loadRemote={false} />);
    expect((container.firstChild as HTMLElement).style.background).toContain("rgb(235, 69, 158)");
  });
});
