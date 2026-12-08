import { useRef, useState } from "react";
import { api, fmtFull, type Filters, type Guild, type SearchResponse } from "../api";
import { FilterBar } from "./Filters";
import { MessageRow } from "./MessageList";

export function SearchPanel({ guilds, initial, loadRemote, onJump }: { guilds: Guild[]; initial: Filters; loadRemote: boolean; onJump: (rowid: number, channel: string) => void }) {
  const [q, setQ] = useState("");
  const [mode, setMode] = useState("hybrid");
  const [f, setF] = useState<Filters>(initial);
  const [res, setRes] = useState<SearchResponse | null>(null);
  const [busy, setBusy] = useState(false);
  const [err, setErr] = useState<string | null>(null);
  const run = async (e?: React.FormEvent, override?: Filters) => {
    e?.preventDefault();
    if (!q.trim()) return;
    searched.current = true;
    setBusy(true); setErr(null);
    try { setRes(await api.search(q, override ?? f, mode)); } catch (x: any) { setRes(null); setErr(x.message); } finally { setBusy(false); }
  };
  // "Swap dates" on reversed From/To reruns the last search with the fixed range.
  const searched = useRef(false);
  return (
    <div className="panel">
      <form className="row" onSubmit={run}>
        <input className="grow" placeholder='Search messages… ("exact phrase" works)' value={q} onChange={(e) => setQ(e.target.value)} autoFocus />
        <select value={mode} onChange={(e) => setMode(e.target.value)} aria-label="Search mode">
          <option value="hybrid">Hybrid</option><option value="keyword">Keyword</option><option value="semantic">Semantic</option>
        </select>
        <button type="submit" disabled={busy}>{busy ? "…" : "Search"}</button>
      </form>
      <FilterBar guilds={guilds} value={f} onChange={setF} onSwap={(nf) => { if (searched.current) run(undefined, nf); }} />
      <div className="muted small">Search runs locally (SQLite FTS5 + Qdrant). Nothing leaves this machine.</div>
      {err && <div className="error">{err}</div>}
      {res && (
        <>
          {res.warnings.map((w, i) => <div key={i} className="warn">{w}</div>)}
          <div className="muted small">{res.hits.length} results · {res.keyword_count} keyword · {res.semantic_count} semantic</div>
          {res.hits.map((h, i) => (
            <div key={i} className="hit" onClick={() => onJump(h.anchor.rowid, h.anchor.channel_id)}>
              <div className="hit-head">
                <b>#{h.anchor.channel_name}</b> <span className="muted">{fmtFull(h.anchor.ts)}</span>
                {h.matched_by.map((m) => <span key={m} className={`tag tag-${m}`}>{m}</span>)}
                <span className="muted small">score {h.score.toFixed(4)}</span>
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
