// @vitest-environment jsdom
import { afterEach, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { ModelSettings } from "./components/ModelSettings";

const settings = {
  timezone: { value: "America/Chicago", source: "default", default: "America/Chicago" },
  summaries_timezone: "America/Chicago",
  summaries_timezone_mismatch: false,
  chat_model: { value: "qwen3.5:4b", config: "qwen3.5:4b", options: ["qwen3.5:4b", "qwen3.5:9b"] },
  embed: { model: "embeddinggemma-2:270m", dimensions: 768, config_dimensions: 768, tag: "embeddinggemma-2:270m@768" },
  cloud: {
    enabled: false, default_provider: "featherless",
    providers: [
      { name: "featherless", kind: "openai", model: "Qwen/Qwen3-8B", base_url: "https://api.featherless.ai/v1", api_key_env: "FEATHERLESS_API_KEY", key_configured: false },
      { name: "openai", kind: "openai", model: "gpt-4o-mini", base_url: "https://api.openai.com/v1", api_key_env: "OPENAI_API_KEY", key_configured: false },
    ],
  },
};

function mockFetch(handler: (url: string, init?: RequestInit) => { status: number; body: any }) {
  const calls: { url: string; body?: any }[] = [];
  vi.stubGlobal("fetch", vi.fn(async (url: string, init?: RequestInit) => {
    calls.push({ url, body: init?.body ? JSON.parse(String(init.body)) : undefined });
    const r = handler(url, init);
    return new Response(JSON.stringify(r.body), { status: r.status, headers: { "content-type": "application/json" } });
  }));
  return calls;
}

afterEach(() => { cleanup(); vi.unstubAllGlobals(); });

describe("Settings: models, timezone, cloud catalog", () => {
  it("shows the defaults and asks before rebuilding summaries on a timezone change", async () => {
    const calls = mockFetch((url, init) => {
      if (url.startsWith("/api/settings") && init?.method === "POST") {
        const b = JSON.parse(String(init.body));
        if (b.timezone === "UTC" && !b.rebuild_summaries) return { status: 409, body: { error: "Changing the timezone to UTC would make the existing day/week/month summaries (planned in America/Chicago) use different day boundaries. Confirm \"rebuild summaries\" to re-plan them, or keep America/Chicago." } };
        return { status: 200, body: { ...settings, timezone: { ...settings.timezone, value: b.timezone }, timezone_change: { rebuilt: true, summaries_removed: 3 } } };
      }
      if (url.startsWith("/api/cloud/models")) return { status: 200, body: { provider: "featherless", cloud_enabled: false, source: "none", fetched_at: null, stale: false, total: 0, models: [] } };
      return { status: 200, body: settings };
    });
    render(<ModelSettings />);
    await screen.findByText(/Current:/);
    expect((screen.getByLabelText("Local chat model") as HTMLSelectElement).value).toBe("qwen3.5:4b");
    expect((screen.getByLabelText("Embedding dimensions") as HTMLSelectElement).value).toBe("768");
    expect((screen.getByLabelText("Timezone") as HTMLSelectElement).value).toBe("America/Chicago");
    fireEvent.change(screen.getByLabelText("Timezone"), { target: { value: "UTC" } });
    fireEvent.click(screen.getByText("Save timezone"));
    await screen.findByRole("alertdialog");
    fireEvent.click(screen.getByText("Change to UTC and rebuild summaries"));
    await screen.findByText(/Summaries re-planned for UTC: 3 old summaries removed/);
    const posts = calls.filter((c) => c.body?.timezone);
    expect(posts.map((c) => c.body.rebuild_summaries ?? false)).toEqual([false, true]);
  });

  it("filters the cached cloud catalog and allows a manual model id", async () => {
    const calls = mockFetch((url) => {
      if (url.startsWith("/api/cloud/models")) {
        const q = new URL(url, "http://x").searchParams.get("q") ?? "";
        const all = [{ id: "Qwen/Qwen3-8B", context_length: 32768 }, { id: "meta-llama/Llama-3.1-8B-Instruct" }];
        return { status: 200, body: { provider: "featherless", cloud_enabled: true, source: "cache", fetched_at: 1, stale: false, total: 2, models: all.filter((m) => m.id.toLowerCase().includes(q.toLowerCase())) } };
      }
      if (url.startsWith("/api/settings")) return { status: 200, body: settings };
      return { status: 200, body: settings };
    });
    render(<ModelSettings />);
    await screen.findByText("Qwen/Qwen3-8B", { selector: ".model-list code" });
    fireEvent.change(screen.getByLabelText("Search cloud models"), { target: { value: "llama" } });
    await waitFor(() => expect(screen.queryByText("Qwen/Qwen3-8B", { selector: ".model-list code" })).toBeNull());
    fireEvent.click(screen.getByText("meta-llama/Llama-3.1-8B-Instruct"));
    await waitFor(() => expect(calls.some((c) => c.body?.cloud_models?.featherless === "meta-llama/Llama-3.1-8B-Instruct")).toBe(true));
    fireEvent.change(screen.getByLabelText("Manual cloud model id"), { target: { value: "org/custom-model" } });
    fireEvent.click(screen.getByText("Use this model id"));
    await waitFor(() => expect(calls.some((c) => c.body?.cloud_models?.featherless === "org/custom-model")).toBe(true));
  });
});

describe("Settings: cloud catalog button", () => {
  it("disables 'Load model list' while cloud AI is off and says why", async () => {
    mockFetch((url) => {
      if (url.startsWith("/api/cloud/models")) return { status: 200, body: { provider: "featherless", cloud_enabled: false, source: "none", fetched_at: null, stale: false, total: 0, models: [] } };
      return { status: 200, body: settings };
    });
    render(<ModelSettings />);
    const btn = (await screen.findByText("Load model list from featherless")) as HTMLButtonElement;
    expect(btn.disabled).toBe(true);
    expect(screen.getByTestId("catalog-disabled").textContent).toMatch(/cloud AI is off/);
  });
});
