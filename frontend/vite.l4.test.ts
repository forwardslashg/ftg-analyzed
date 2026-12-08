import { describe, expect, it } from "vitest";
import config from "./vite.config";

// L4: the dev server must not open CORS, and the proxy must not strip Origin
// or rewrite Host, so the backend's same-origin check holds in dev too.
describe("vite dev server security (L4)", () => {
  it("disables CORS and forwards Origin/Host unchanged", () => {
    const c: any = config;
    expect(c.server.cors).toBe(false);
    const p = c.server.proxy["/api"];
    expect(p.changeOrigin).not.toBe(true);
    const handlers: Record<string, Function> = {};
    const proxy = { on: (ev: string, fn: Function) => { handlers[ev] = fn; } };
    p.configure?.(proxy, p);
    const removed: string[] = [];
    const set: Record<string, string> = {};
    const proxyReq = { removeHeader: (h: string) => removed.push(h), setHeader: (h: string, v: string) => { set[h] = v; } };
    handlers["proxyReq"]?.(proxyReq, { headers: { host: "127.0.0.1:5173", origin: "http://127.0.0.1:5173" } });
    expect(removed).not.toContain("origin");
    expect(set["host"]).toBe("127.0.0.1:5173");
  });
});
