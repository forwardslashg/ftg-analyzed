// Thin API client. Every write carries x-da-client (the backend's CSRF guard).

export type Author = { id: string; name: string; nickname?: string | null; color?: string | null; avatar_url?: string | null; is_bot: boolean };
export type Reply = { id: string; rowid: number; author_name: string; content: string };
export type Message = {
  rowid: number; id: string; channel_id: string; channel_name: string; guild_id: string;
  author: Author; ts: number; ts_edited?: number | null; kind?: string | null; is_pinned: boolean; content: string;
  reply_to?: Reply | null; reply_to_id?: string | null;
  attachments: any[]; embeds: any[]; stickers: any[]; reactions: any[]; mentions: any[]; inline_emojis: any[];
};
export type Channel = { id: string; name: string; type?: string; category?: string | null; topic?: string | null; message_count: number; last_ts?: number | null; cloud_opt_in: boolean };
export type Guild = { id: string; name: string; icon_url?: string | null; channels: Channel[] };
export type Filters = { guild?: string; channel?: string; author?: string; from?: number; to?: number; has_attachment?: boolean };
export type SearchHit = { score: number; matched_by: string[]; chunk_id?: number | null; anchor: Message; context: Message[] };
export type SearchResponse = { hits: SearchHit[]; warnings: string[]; keyword_count: number; semantic_count: number };
export type Source = { n: number; kind: string; channel_id: string; channel_name: string; ts_from: number; ts_to: number; anchor_rowid?: number | null; message_rowids: number[]; level?: string | null; period?: string | null; preview: string };
export type AskResponse = { answer: string; provider: string; left_machine: boolean; sources: Source[]; warnings: string[] };
export type Count = { key: string; label: string; count: number };
export type Stats = {
  totals: { messages: number; authors: number; channels: number; attachments: number; first_ts?: number; last_ts?: number; avg_length: number; active_days: number };
  bucket: string; activity: Count[]; heatmap: number[][];
  top_authors: { id: string; name: string; messages: number; avg_length: number; attachments: number; share: number }[];
  top_channels: Count[]; words: Count[]; emojis: Count[]; reaction_emojis: Count[];
  reply_pairs: { from_id: string; from: string; to_id: string; to: string; count: number }[];
  response_times: { buckets: Count[]; median_secs?: number | null; by_author: { id: string; name: string; median_secs: number; samples: number }[]; conversation_starts: Count[] };
};
export type Health = {
  messages: number; channels: number;
  ollama: { ok: boolean; url: string; models: string[]; chat_model: string; embed_model: string; summarizer_model: string };
  qdrant: { ok: boolean; url: string; collections: string[] };
  media: { load_remote: boolean }; timezone?: { name: string; offset_secs_now: number };
};
export type CloudStatus = { enabled: boolean; providers: { name: string; model: string; base_url: string; key_configured: boolean }[]; opted_in_channels: string[] };

export class ApiError extends Error {
  constructor(public status: number, message: string) { super(message); }
}

async function req<T>(method: string, path: string, body?: unknown): Promise<T> {
  const headers: Record<string, string> = {};
  if (method !== "GET") headers["x-da-client"] = "1";
  if (body !== undefined) headers["content-type"] = "application/json";
  const r = await fetch(path, { method, headers, body: body === undefined ? undefined : JSON.stringify(body), credentials: "same-origin", referrerPolicy: "no-referrer" });
  const text = await r.text();
  let data: any = null;
  try { data = text ? JSON.parse(text) : null; } catch { data = text; }
  if (!r.ok) throw new ApiError(r.status, (data && data.error) || text || r.statusText);
  return data as T;
}

export function qs(o: Record<string, unknown>): string {
  const p = new URLSearchParams();
  for (const [k, v] of Object.entries(o)) if (v !== undefined && v !== null && v !== "") p.set(k, String(v));
  const s = p.toString();
  return s ? `?${s}` : "";
}

export const api = {
  health: () => req<Health>("GET", "/api/health"),
  guilds: () => req<Guild[]>("GET", "/api/guilds"),
  messages: (ch: string, q: Record<string, unknown>) => req<Message[]>("GET", `/api/channels/${encodeURIComponent(ch)}/messages${qs(q)}`),
  context: (rowid: number) => req<{ channel_id: string; messages: Message[] }>("GET", `/api/messages/${rowid}`),
  authors: (channel?: string) => req<{ id: string; name: string; nickname?: string; messages: number }[]>("GET", `/api/authors${qs({ channel })}`),
  search: (q: string, f: Filters, mode: string) => req<SearchResponse>("GET", `/api/search${qs({ q, mode, ...f })}`),
  stats: (f: Filters, bucket?: string) => req<Stats>("GET", `/api/stats${qs({ ...f, bucket })}`),
  narrative: (filters: Filters, provider: string, confirm_cloud: boolean) => req<{ narrative: string; provider: string; left_machine: boolean }>("POST", "/api/stats/narrative", { filters, provider, confirm_cloud }),
  ask: (question: string, filters: Filters, provider: string, confirm_cloud: boolean) => req<AskResponse>("POST", "/api/ask", { question, filters, provider, confirm_cloud }),
  summaries: (q: { channel?: string; level?: string; guild?: string }) => req<any[]>("GET", `/api/summaries${qs(q)}`),
  summary: (channel: string, level: string, period: string) => req<{ content: string; path: string; model?: string }>("GET", `/api/summaries/item${qs({ channel, level, period })}`),
  sumStatus: () => req<any>("GET", "/api/summarizer/status"),
  sumPause: () => req<any>("POST", "/api/summarizer/pause"),
  sumResume: () => req<any>("POST", "/api/summarizer/resume"),
  sumPlan: () => req<any>("POST", "/api/summarizer/plan"),
  embedStatus: () => req<any>("GET", "/api/embed/status"),
  embedStart: (rebuild = false) => req<any>("POST", "/api/embed/start", { rebuild }),
  cloud: () => req<CloudStatus>("GET", "/api/cloud"),
  optIn: (ch: string, enabled: boolean) => req<any>("POST", `/api/cloud/optin/${encodeURIComponent(ch)}`, { enabled }),
  deleteChat: (ch: string) => req<any>("DELETE", `/api/channels/${encodeURIComponent(ch)}`),
  prunePreview: () => req<PruneReport>("GET", "/api/qdrant/prune"),
  pruneApply: () => req<PruneReport>("POST", "/api/qdrant/prune", { confirm: true }),
  settings: () => req<Settings>("GET", "/api/settings"),
  saveSettings: (patch: SettingsPatch) => req<Settings>("POST", "/api/settings", patch),
  cloudModels: (q: { provider?: string; q?: string; refresh?: boolean }) => req<CatalogResponse>("GET", `/api/cloud/models${qs(q)}`),
};

export type SettingsProvider = { name: string; kind: string; model: string; base_url: string; api_key_env: string; key_configured: boolean };
export type Settings = {
  timezone: { value: string; source: string; default: string };
  summaries_timezone: string;
  summaries_timezone_mismatch: boolean;
  chat_model: { value: string; config: string; options: string[] };
  embed: { model: string; dimensions: number | null; config_dimensions: number | null; tag: string };
  cloud: { enabled: boolean; default_provider: string; providers: SettingsProvider[] };
  timezone_change?: { rebuilt?: boolean; jobs_changed?: number; summaries_removed?: number; files_removed?: number } | null;
};
export type PruneReport = { current: string[]; unused: string[]; dropped: string[]; dry_run: boolean };
export type SettingsPatch = {
  timezone?: string;
  rebuild_summaries?: boolean;
  chat_model?: string;
  embed_dimensions?: string;
  cloud_default_provider?: string;
  cloud_models?: Record<string, string>;
};
export type CatalogModel = { id: string; name?: string | null; context_length?: number | null; model_class?: string | null; available_on_current_plan?: boolean | null };
export type CatalogResponse = { provider: string; cloud_enabled: boolean; source: string; fetched_at: number | null; stale: boolean; total: number; models: CatalogModel[]; note?: string | null };

export const displayName = (a: { name: string; nickname?: string | null }) => a.nickname || a.name;
export const fmtDate = (ts: number) => new Date(ts).toLocaleDateString(undefined, { year: "numeric", month: "short", day: "numeric" });
/** Discord date divider: "January 5, 2024". */
export const fmtDayHeader = (ts: number) => new Date(ts).toLocaleDateString("en-US", { year: "numeric", month: "long", day: "numeric" });
const sameDay = (a: Date, b: Date) => a.getFullYear() === b.getFullYear() && a.getMonth() === b.getMonth() && a.getDate() === b.getDate();
/** Discord style: "Today at 4:06 PM", "Yesterday at 4:06 PM", otherwise "12/31/2023 4:06 PM". */
export const fmtDiscord = (ts: number, now: Date = new Date()) => {
  const d = new Date(ts);
  const y = new Date(now); y.setDate(now.getDate() - 1);
  if (sameDay(d, now)) return `Today at ${fmtTime(ts)}`;
  if (sameDay(d, y)) return `Yesterday at ${fmtTime(ts)}`;
  // Older dates: same long form as the day dividers, e.g. "January 24, 2024 2:18 AM".
  const time = d.toLocaleTimeString("en-US", { hour: "numeric", minute: "2-digit" });
  return `${fmtDayHeader(ts)} ${time}`;
};
export const fmtTime = (ts: number) => new Date(ts).toLocaleTimeString(undefined, { hour: "2-digit", minute: "2-digit" });
export const fmtFull = (ts: number) => new Date(ts).toLocaleString();
export const dayStartMs = (iso: string) => (iso ? new Date(`${iso}T00:00:00`).getTime() : undefined);
