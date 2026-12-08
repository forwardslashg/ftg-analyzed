import { defineConfig } from "vite";
import react from "@vitejs/plugin-react";

// Dev: `npm run dev` proxies /api to the Rust server.
// Security (L4): the Origin header is passed through unchanged and the dev
// server sends no CORS headers (`cors: false`), so the backend's same-origin
// check and the browser's CORS rules both apply in dev, as in production.
export default defineConfig({
  plugins: [react()],
  server: {
    host: "127.0.0.1",
    cors: false,
    proxy: {
      "/api": {
        target: "http://127.0.0.1:8484",
        configure: (proxy) => {
          // Keep the browser's Host header (127.0.0.1:5173) so Origin == Host.
          proxy.on("proxyReq", (proxyReq, req) => {
            if (req.headers.host) proxyReq.setHeader("host", req.headers.host);
          });
        },
      },
    },
  },
  build: { outDir: "dist", sourcemap: false },
  test: { environment: "jsdom" },
});
