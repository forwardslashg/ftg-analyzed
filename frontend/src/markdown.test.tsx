import { render } from "@testing-library/react";
import { describe, expect, it } from "vitest";
import { Markdown } from "./markdown";
import { MessageRow } from "./components/MessageList";
import type { Message } from "./api";

describe("untrusted content renders inert", () => {
  it("escapes HTML and refuses javascript: links", () => {
    const evil = '<img src=x onerror=alert(1)> <script>alert(1)</script> [x](javascript:alert(1)) <svg onload=alert(1)> \u202Eevil';
    const { container } = render(<Markdown text={evil} />);
    expect(container.querySelector("img")).toBeNull();
    expect(container.querySelector("script")).toBeNull();
    expect(container.querySelector("svg")).toBeNull();
    for (const a of container.querySelectorAll("a")) expect(a.getAttribute("href")).toMatch(/^https?:/);
    expect(container.textContent).toContain("<img src=x onerror=alert(1)>");
  });
  it("renders discord markdown", () => {
    const { container } = render(<Markdown text={"**bold** `code` ||spoiler|| <:pog:1> https://example.com\n```rust\nfn x() {}\n```"} />);
    expect(container.querySelector("strong")?.textContent).toBe("bold");
    expect(container.querySelector("code.md-code")?.textContent).toBe("code");
    expect(container.querySelector(".md-spoiler")).not.toBeNull();
    expect(container.querySelector("a")?.getAttribute("rel")).toContain("noreferrer");
    expect(container.querySelector("pre")?.getAttribute("data-lang")).toBe("rust");
  });
  it("does not load remote avatars/attachments by default and escapes names", () => {
    const m: Message = {
      rowid: 1, id: "1", channel_id: "c", channel_name: "c", guild_id: "g", ts: 0, is_pinned: false,
      author: { id: "a", name: "<b>x</b>", avatar_url: "https://cdn.discordapp.com/a.png", is_bot: false },
      content: "hi", attachments: [{ url: "https://cdn.discordapp.com/x.png", fileName: "x.png" }],
      embeds: [{ title: "<i>t</i>", url: "javascript:alert(1)", description: "d", images: [{ url: "https://evil/x.png" }] }],
      stickers: [], reactions: [{ emoji: { name: "<img>" }, count: 1 }], mentions: [], inline_emojis: [],
    };
    const { container } = render(<MessageRow m={m} grouped={false} loadRemote={false} />);
    expect(container.querySelector("img")).toBeNull();
    expect(container.querySelector("b")?.textContent).not.toBe("x");
    expect(container.textContent).toContain("<b>x</b>");
    expect(container.querySelector("a.embed-title")).toBeNull();
  });
});

describe("QA: citations, mentions and custom emoji", () => {
  it("makes every citation a link, including [1, 2] and [1-3]", () => {
    const clicked: number[] = [];
    const { container } = render(<Markdown text="Alpha [1]. Beta [2][3]. Gamma [4, 5]. Delta [6-8]." ctx={{ onCite: (n) => clicked.push(n) }} />);
    const btns = [...container.querySelectorAll("button.cite")];
    expect(btns.map((b) => b.textContent)).toEqual(["1", "2", "3", "4", "5", "6", "7", "8"]);
    // The original citation text is kept as written; a range's middle numbers
    // sit in a closed <details> behind the dash and are clickable once opened.
    const written = [...container.querySelectorAll(".cite-group")].map((g) => {
      const c = g.cloneNode(true) as HTMLElement;
      c.querySelectorAll(".cite-range-more").forEach((e) => e.remove());
      return c.textContent;
    });
    expect(written).toEqual(["[1]", "[2]", "[3]", "[4, 5]", "[6-8]"]);
    const mid = container.querySelector("details.cite-range button") as HTMLButtonElement;
    mid.click();
    expect(clicked).toEqual([7]);
    (btns[5] as HTMLButtonElement).click();
    expect(clicked).toEqual([7, 6]);
  });
  it("renders mentions and channel links as names", () => {
    const ctx = { mention: (id: string) => (id === "111" ? "Alice" : undefined), channel: (id: string) => (id === "333" ? "general" : undefined) };
    const { container } = render(<Markdown text="hi <@111> <@!222> in <#333> <#444> @everyone <:pog:9>" ctx={ctx} />);
    const t = container.textContent ?? "";
    expect(t).toContain("@Alice");
    expect(t).toContain("@unknown-user");
    expect(t).toContain("#general");
    expect(t).toContain("#unknown-channel");
    expect(t).toContain("@everyone");
    expect(t).not.toMatch(/<@/);
    expect(container.querySelector("img")).toBeNull(); // custom emoji not stored locally: styled placeholder
    expect(container.querySelector(".md-emoji")?.textContent).toBe(":pog:");
  });
});
