import { useEffect, useRef, useState } from "react";
import { Paperclip, Search, X } from "lucide-react";
import { api, dayStartInTz, nextMonthStartInTz, fmtDate, fmtDiscord, type Filters, type Guild, type SearchResponse } from "../api";
import { FilterBar } from "./Filters";
import { MessageRow } from "./MessageList";

export type ParsedQuery = { text: string; from?: string; in?: string; has_attachment?: boolean; after?: number; before?: number };

const DAY = 86400000;

/** Discord-style operators: from:name in:#chat has:attachment after:/before:/on:YYYY-MM-DD during:YYYY-MM.
 *  Quoted values work (from:"Ann Lee"). The rest is the search text. */
export function parseQuery(q: string, tz?: string): ParsedQuery {
  const out: ParsedQuery = { text: "" };
  const rest: string[] = [];
  const re = /(\w+):("([^"]*)"|\S+)|("[^"]*")|(\S+)/g;
  let m: RegExpExecArray | null;
  while ((m = re.exec(q))) {
    if (m[1]) {
      const key = m[1].toLowerCase();
      const val = (m[3] ?? m[2]).trim();
      const day = dayStartInTz(val.length === 7 ? `${val}-01` : val, tz);
      if (key === "from" && val) out.from = val.replace(/^@/, "");
      else if (key === "in" && val) out.in = val.replace(/^#/, "");
      else if (key === "has" && /^(attachment|file|image|media|link)s?$/i.test(val)) out.has_attachment = true;
      else if (key === "after" && day) out.after = day + DAY;
      else if (key === "before" && day) out.before = day;
      else if (key === "on" && day) { out.after = day; out.before = day + DAY; }
      else if (key === "during" && day && val.length === 7) { out.after = day; out.before = nextMonthStartInTz(val, tz); }
      else rest.push(m[0]);
    } else rest.push(m[0]);
  }
  out.text = rest.join(" ");
  return out;
}

export function SearchPanel({ guilds, initial, loadRemote, onJump, focus, tz }: { guilds: Guild[]; initial: Filters; loadRemote: boolean; onJump: (rowid: number, channel: string) => void; focus?: number; tz?: string }) {
  const [q, setQ] = useState("");
  const [mode, setMode] = useState("hybrid");
  const [f, setF] = useState<Filters>(initial);
  const [authorName, setAuthorName] = useState<string | null>(null);
  const [res, setRes] = useState<SearchResponse | null>(null);
  const [busy, setBusy] = useState(false);
  const [err, setErr] = useState<string | null>(null);
  const [note, setNote] = useState<string | null>(null);
  const input = useRef<HTMLInputElement>(null);
  useEffect(() => { if (focus) { input.current?.focus(); input.current?.select(); } }, [focus]);
  const channels = guilds.flatMap((g) => g.channels.map((c) => ({ ...c, gid: g.id })));

  /** Turns operators in the box into filters (shown as chips), then searches. */
  const resolve = async (raw: string, base: Filters): Promise<{ text: string; f: Filters; notes: string[] }> => {
    const p = parseQuery(raw, tz);
    const nf: Filters = { ...base };
    const notes: string[] = [];
    if (p.in) {
      const c = channels.find((c) => c.name.toLowerCase() === p.in!.toLowerCase()) ?? channels.find((c) => c.name.toLowerCase().includes(p.in!.toLowerCase()));
      if (c) { nf.channel = c.id; nf.guild = undefined; } else notes.push(`No chat named #${p.in}`);
    }
    if (p.from) {
      const list = await api.authors(nf.channel).catch(() => []);
      const low = p.from.toLowerCase();
      const a = list.find((a) => a.name.toLowerCase() === low || a.nickname?.toLowerCase() === low) ?? list.find((a) => a.name.toLowerCase().includes(low) || a.nickname?.toLowerCase().includes(low));
      if (a) { nf.author = a.id; setAuthorName(a.nickname || a.name); } else notes.push(`No one named ${p.from}`);
    }
    if (p.has_attachment) nf.has_attachment = true;
    if (p.after) nf.from = p.after;
    if (p.before) nf.to = p.before;
    return { text: p.text, f: nf, notes };
  };

  const run = async (e?: React.FormEvent, override?: Filters) => {
    e?.preventDefault();
    if (!q.trim()) return;
    searched.current = true;
    setBusy(true); setErr(null);
    try {
      // A new search from the box starts from the filters set in the filter
      // bar only: operator chips of the previous search are replaced by the
      // operators in this query (a plain query clears them).
      const r = await resolve(q, override ?? bar.current);
      // The active filters are exactly what this search used.
      setF(r.f);
      if (r.text !== q.trim()) setQ(r.text);
      setNote(r.notes.length ? r.notes.join(" · ") : null);
      if (!r.text.trim()) { setRes(null); return; }
      setRes(await api.search(r.text, r.f, mode));
    } catch (x: any) { setRes(null); setErr(x.message); } finally { setBusy(false); }
  };
  // "Swap dates" on reversed From/To reruns the last search with the fixed range.
  const searched = useRef(false);
  const bar = useRef<Filters>({});
  const clearAll = () => {
    bar.current = {};
    setF({});
    setAuthorName(null);
    if (searched.current) run(undefined, {});
  };
  const chName = (id: string) => channels.find((c) => c.id === id)?.name ?? id;
  const chips: [string, () => Filters][] = [];
  if (f.channel) chips.push([`in #${chName(f.channel)}`, () => ({ ...f, channel: undefined })]);
  if (f.author) chips.push([`from ${authorName ?? "person"}`, () => ({ ...f, author: undefined })]);
  if (f.has_attachment) chips.push(["has attachment", () => ({ ...f, has_attachment: undefined })]);
  if (f.from) chips.push([`since ${fmtDate(f.from)}`, () => ({ ...f, from: undefined })]);
  if (f.to) chips.push([`until ${fmtDate(f.to - DAY)}`, () => ({ ...f, to: undefined })]);
  return (
    <div className="panel">
      <form className="row" onSubmit={run}>
        <div className="search-box">
          <Search size={16} strokeWidth={1.5} className="faint" aria-hidden />
          <input id="search-input" ref={input} placeholder='Search messages… ("exact phrase", from:name, in:#chat, has:attachment, before:2024-05-01)' value={q} onChange={(e) => setQ(e.target.value)} autoFocus />
        </div>
        <select value={mode} onChange={(e) => setMode(e.target.value)} aria-label="Search mode">
          <option value="hybrid">Hybrid</option><option value="keyword">Keyword</option><option value="semantic">Semantic</option>
        </select>
        <button type="submit" className="primary" disabled={busy}>{busy ? "…" : "Search"}</button>
      </form>
      {chips.length > 0 && (
        <div className="chips" aria-label="Active filters">
          {chips.map(([label, clear]) => (
            <button key={label} type="button" className="chip active" onClick={() => { const nf = clear(); bar.current = nf; setF(nf); if (searched.current) run(undefined, nf); }} title="Remove filter">
              {label}<span className="x"><X size={12} strokeWidth={1.5} /></span>
            </button>
          ))}
          <button type="button" className="chip clear-all" onClick={clearAll}>Clear all</button>
        </div>
      )}
      <FilterBar guilds={guilds} value={f} onChange={(nf) => { bar.current = nf; setF(nf); if (nf.author !== f.author) setAuthorName(null); }} onSwap={(nf) => { bar.current = nf; if (searched.current) run(undefined, nf); }} />
      <div className="hint">Runs on this machine (SQLite FTS5 + Qdrant). Operators: <code>from:</code> <code>in:</code> <code>has:attachment</code> <code>on:</code> <code>after:</code> <code>before:</code> <code>during:2024-05</code></div>
      {note && <div className="warn small">{note}</div>}
      {err && <div className="error">{err}</div>}
      {res && (
        <>
          {res.warnings.map((w, i) => <div key={i} className="warn">{w}</div>)}
          <div className="muted small" style={{ margin: "12px 0 4px" }}>Showing {res.hits.length} {res.hits.length === 1 ? "result" : "results"}, ranked from {res.keyword_count} keyword {res.keyword_count === 1 ? "match" : "matches"} and {res.semantic_count} semantic {res.semantic_count === 1 ? "match" : "matches"} (a message can match both)</div>
          {res.hits.map((h, i) => (
            <div key={i} className="hit" role="button" tabIndex={0} onClick={() => onJump(h.anchor.rowid, h.anchor.channel_id)} onKeyDown={(e) => { if (e.key === "Enter") onJump(h.anchor.rowid, h.anchor.channel_id); }} title="Open in the chat">
              <div className="hit-head">
                <b>#{h.anchor.channel_name}</b> <span className="muted">{fmtDiscord(h.anchor.ts)}</span>
                {h.anchor.attachments?.length > 0 && <Paperclip size={12} strokeWidth={1.5} className="faint" aria-label="has attachment" />}
                {h.matched_by.map((m) => <span key={m} className={`tag tag-${m}`}>{m}</span>)}
                <span className="grow" />
                <span className="faint small num">{h.score.toFixed(4)}</span>
              </div>
              {(h.context.length ? h.context : [h.anchor]).slice(0, 6).map((m) => (
                <MessageRow key={m.rowid} m={m} grouped={false} highlight={m.rowid === h.anchor.rowid} loadRemote={loadRemote} />
              ))}
            </div>
          ))}
        </>
      )}
    </div>
  );
}
