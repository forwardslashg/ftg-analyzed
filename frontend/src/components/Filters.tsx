import { useEffect, useState } from "react";
import { api, dayStartMs, type Filters, type Guild } from "../api";

export type Scope = "channel" | "guild" | "all";

/** From is inclusive, To exclusive (start of the day after the chosen To date). */
export function reversedRange(f: Filters): boolean {
  return f.from != null && f.to != null && f.from >= f.to;
}

export function swapRange(f: Filters): Filters {
  if (f.from == null || f.to == null) return f;
  const day = 86400000;
  // from = start of From day; to = start of the day after To day.
  // Swapped: From = old To day, To = old From day.
  return { ...f, from: f.to - day, to: f.from + day };
}

export function FilterBar({ guilds, value, onChange, showAttach = true, onSwap }: { guilds: Guild[]; value: Filters; onChange: (f: Filters) => void; showAttach?: boolean; onSwap?: (f: Filters) => void }) {
  const [authors, setAuthors] = useState<{ id: string; name: string; nickname?: string; messages: number }[]>([]);
  useEffect(() => { api.authors(value.channel).then(setAuthors).catch(() => setAuthors([])); }, [value.channel]);
  const channels = guilds.flatMap((g) => g.channels.map((c) => ({ ...c, guild: g.name, gid: g.id })));
  const iso = (ms?: number) => (ms ? new Date(ms - new Date(ms).getTimezoneOffset() * 60000).toISOString().slice(0, 10) : "");
  return (
    <div className="filters">
      <select value={value.guild ?? ""} onChange={(e) => onChange({ ...value, guild: e.target.value || undefined, channel: undefined })} aria-label="Server">
        <option value="">All servers & DMs</option>
        {guilds.map((g) => <option key={g.id} value={g.id}>{g.name}</option>)}
      </select>
      <select value={value.channel ?? ""} onChange={(e) => onChange({ ...value, channel: e.target.value || undefined })} aria-label="Chat">
        <option value="">All chats</option>
        {channels.filter((c) => !value.guild || c.gid === value.guild).map((c) => <option key={c.id} value={c.id}>{c.guild} / {c.name}</option>)}
      </select>
      <select value={value.author ?? ""} onChange={(e) => onChange({ ...value, author: e.target.value || undefined })} aria-label="Author">
        <option value="">Anyone</option>
        {authors.map((a) => <option key={a.id} value={a.id}>{a.nickname || a.name} ({a.messages})</option>)}
      </select>
      <label>From <input type="date" value={iso(value.from)} onChange={(e) => onChange({ ...value, from: dayStartMs(e.target.value) })} /></label>
      <label>To <input type="date" value={iso(value.to ? value.to - 86400000 : undefined)} onChange={(e) => { const s = dayStartMs(e.target.value); onChange({ ...value, to: s ? s + 86400000 : undefined }); }} /></label>
      {reversedRange(value) && (
        <span className="warn small range-note" role="status">
          From is after To, so nothing can match.{" "}
          <button type="button" className="linklike" onClick={() => { const s = swapRange(value); onChange(s); onSwap?.(s); }}>Swap dates</button>
        </span>
      )}
      {showAttach && <label><input type="checkbox" checked={!!value.has_attachment} onChange={(e) => onChange({ ...value, has_attachment: e.target.checked || undefined })} /> has attachment</label>}
    </div>
  );
}
