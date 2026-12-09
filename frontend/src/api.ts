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
  sumCancel: () => req<any>("POST", "/api/summarizer/cancel"),
  sumQueue: () => req<{ queue: QueueRow[] }>("GET", "/api/summarizer/queue"),
  sumQueueAll: () => req<{ added: number }>("POST", "/api/summarizer/queue/all"),
  sumQueueOrder: (channels: string[]) => req<any>("POST", "/api/summarizer/queue/order", { channels }),
  sumQueueHold: (channel: string, held: boolean) => req<any>("POST", "/api/summarizer/queue/hold", { channel, held }),
  sumUpgrade: () => req<{ requeued: number }>("POST", "/api/summarizer/upgrade"),
  sumRetryFailed: () => req<{ requeued: number; paused?: boolean }>("POST", "/api/summarizer/retry-failed"),
  conversations: () => req<{ conversations: Conversation[] }>("GET", "/api/conversations"),
  conversation: (id: number) => req<{ id: number; messages: ConvMessage[] }>("GET", `/api/conversations/${id}`),
  renameConversation: (id: number, title: string) => req<any>("POST", `/api/conversations/${id}`, { title }),
  deleteConversation: (id: number) => req<any>("DELETE", `/api/conversations/${id}`),
  feedback: (messageId: number, value: number) => req<any>("POST", `/api/conversations/messages/${messageId}/feedback`, { value }),
  askCancel: (run: string) => req<{ cancelled: boolean }>("POST", `/api/ask/cancel/${encodeURIComponent(run)}`),
};

export type QueueRow = { channel_id: string; channel_name: string; guild_name: string; position?: number | null; held: boolean; total: number; done: number; pending: number; running: number; errors: number; eta_secs?: number | null };
export type Conversation = { id: number; title: string; mode?: string | null; created_at: number; updated_at: number; messages: number };
export type Step = { n: number; action: string; label: string; args: any; thought?: string; result?: string; done: boolean };
export type ConvMessage = { id: number; role: "user" | "assistant"; content: string; mode?: string | null; provider?: string | null; sources: Source[]; steps: Step[]; thinking?: string | null; feedback?: number | null; stopped: boolean; elapsed_ms?: number | null; created_at: number; warnings?: string[]; plan?: string | null };
export type SumData = {
  overview: string; topics: { title: string; detail: string }[]; events: { what: string; msg?: number | null }[];
  people: { name: string; said: string }[]; quotes: { msg: number; author: string; text: string }[]; tone: string;
  fallback?: boolean; trivial?: boolean; messages?: number;
};
export type AskEvent =
  | { type: "meta"; mode: string; provider: string; left_machine: boolean; model: string; conversation_id?: number | null; run_id: string }
  | { type: "plan"; text: string }
  | { type: "step"; step: Step }
  | { type: "thinking"; text: string }
  | { type: "token"; text: string }
  | { type: "sources"; sources: Source[] }
  | { type: "warning"; text: string }
  | { type: "done"; answer: string; sources: Source[]; steps: Step[]; elapsed_ms: number; message_id?: number | null; stopped: boolean }
  | { type: "error"; message: string };
export type AskStreamBody = { question: string; mode: "fast" | "smart"; filters: Filters; provider: string; confirm_cloud: boolean; conversation_id?: number | null; regenerate?: boolean };

/** Parses server-sent events out of a growing text buffer; returns the unparsed rest. */
export function parseSse(buf: string, on: (e: AskEvent) => void): string {
  let i: number;
  while ((i = buf.indexOf("\n\n")) >= 0) {
    const block = buf.slice(0, i);
    buf = buf.slice(i + 2);
    let data = "";
    for (const line of block.split("\n")) if (line.startsWith("data:")) data += line.slice(5).trimStart();
    if (!data) continue;
    try { on(JSON.parse(data) as AskEvent); } catch { /* keep-alive or partial */ }
  }
  return buf;
}

/** Streams an Ask (POST + SSE). Resolves with the conversation and run ids once the stream ends. */
export async function streamAsk(body: AskStreamBody, on: (e: AskEvent) => void, signal?: AbortSignal): Promise<{ conversation?: number; run?: string }> {
  const r = await fetch("/api/ask/stream", {
    method: "POST", headers: { "x-da-client": "1", "content-type": "application/json" }, body: JSON.stringify(body),
    credentials: "same-origin", referrerPolicy: "no-referrer", signal,
  });
  if (!r.ok) {
    const t = await r.text();
    let msg = t;
    try { msg = JSON.parse(t).error ?? t; } catch { /* text */ }
    throw new ApiError(r.status, msg || r.statusText);
  }
  const ids = { conversation: Number(r.headers.get("x-da-conversation")) || undefined, run: r.headers.get("x-da-run") ?? undefined };
  const reader = r.body?.getReader();
  if (!reader) return ids;
  const dec = new TextDecoder();
  let buf = "";
  for (;;) {
    const { value, done } = await reader.read();
    if (done) break;
    buf = parseSse(buf + dec.decode(value, { stream: true }).replace(/\r\n/g, "\n"), on);
  }
  parseSse(buf + "\n\n", on);
  return ids;
}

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

/**
 * Midnight at the start of `iso` (YYYY-MM-DD) in the app's timezone `tz`
 * (IANA name), as Unix ms. Without `tz`, the browser's zone (legacy).
 * Two passes settle days that contain a DST change.
 */
export function dayStartInTz(iso: string, tz?: string): number | undefined {
  if (!iso) return undefined;
  if (!tz) return dayStartMs(iso);
  const m = /^(\d{4})-(\d{2})-(\d{2})$/.exec(iso);
  if (!m) return undefined;
  const [y, mo, d] = [Number(m[1]), Number(m[2]), Number(m[3])];
  const wall = Date.UTC(y, mo - 1, d);
  let fmt: Intl.DateTimeFormat;
  try {
    fmt = new Intl.DateTimeFormat("en-US", { timeZone: tz, hourCycle: "h23", year: "numeric", month: "2-digit", day: "2-digit", hour: "2-digit", minute: "2-digit", second: "2-digit" });
  } catch {
    return dayStartMs(iso);
  }
  const offsetAt = (t: number) => {
    const p = Object.fromEntries(fmt.formatToParts(new Date(t)).map((x) => [x.type, x.value]));
    return Date.UTC(+p.year, +p.month - 1, +p.day, +p.hour % 24, +p.minute, +p.second) - t;
  };
  let t = wall - offsetAt(wall);
  t = wall - offsetAt(t);
  return t;
}

/** First day of the month after `iso` (YYYY-MM), in the app's timezone. */
export function nextMonthStartInTz(ym: string, tz?: string): number | undefined {
  const m = /^(\d{4})-(\d{2})$/.exec(ym);
  if (!m) return undefined;
  const y = Number(m[1]) + (Number(m[2]) === 12 ? 1 : 0);
  const mo = Number(m[2]) === 12 ? 1 : Number(m[2]) + 1;
  return dayStartInTz(`${y}-${String(mo).padStart(2, "0")}-01`, tz);
}
