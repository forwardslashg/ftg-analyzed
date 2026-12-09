import { useEffect, useState } from "react";
import { api, fmtDate, type CloudStatus, type Count, type Filters, type Guild, type Stats } from "../api";
import { Markdown } from "../markdown";
import { Badge, CloudWarning, ProviderSelect, useCloudConfirm } from "./Cloud";
import { FilterBar } from "./Filters";

const DAYS = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
const secs = (s?: number | null) => (s == null ? "–" : s < 90 ? `${Math.round(s)}s` : s < 5400 ? `${Math.round(s / 60)}m` : `${(s / 3600).toFixed(1)}h`);

function Bars({ data, max = 20 }: { data: Count[]; max?: number }) {
  const top = data.slice(0, max);
  const m = Math.max(1, ...top.map((d) => d.count));
  return (
    <div className="bars">
      {top.map((d) => (
        <div key={d.key} className="bar-row"><span className="bar-label" title={d.label}>{d.label}</span><div className="bar"><div style={{ width: `${(100 * d.count) / m}%` }} /></div><span className="bar-n">{d.count}</span></div>
      ))}
    </div>
  );
}

function Activity({ data }: { data: Count[] }) {
  const m = Math.max(1, ...data.map((d) => d.count));
  const w = 900, h = 160, bw = Math.max(1, w / Math.max(1, data.length));
  return (
    <svg className="chart" viewBox={`0 0 ${w} ${h + 20}`} preserveAspectRatio="none" role="img" aria-label="Activity over time">
      {data.map((d, i) => {
        const bh = (h * d.count) / m;
        return <rect key={d.key} x={i * bw} y={h - bh} width={Math.max(1, bw - 1)} height={bh} className="chart-bar"><title>{d.label}: {d.count}</title></rect>;
      })}
      {data.length > 0 && <><text x={0} y={h + 15} className="chart-axis">{data[0].label}</text><text x={w} y={h + 15} textAnchor="end" className="chart-axis">{data[data.length - 1].label}</text></>}
    </svg>
  );
}

function Heatmap({ hm }: { hm: number[][] }) {
  const m = Math.max(1, ...hm.flat());
  return (
    <table className="heatmap">
      <thead><tr><th />{Array.from({ length: 24 }, (_, h) => <th key={h}>{h % 3 === 0 ? h : ""}</th>)}</tr></thead>
      <tbody>
        {hm.map((row, d) => (
          <tr key={d}><th>{DAYS[d]}</th>{row.map((n, h) => <td key={h} title={`${DAYS[d]} ${h}:00 — ${n}`} style={{ background: n ? `rgba(155,148,232,${0.12 + (0.78 * n) / m})` : undefined }} />)}</tr>
        ))}
      </tbody>
    </table>
  );
}

export function StatsPanel({ guilds, initial, cloud }: { guilds: Guild[]; initial: Filters; cloud: CloudStatus | null }) {
  const [f, setF] = useState<Filters>(initial);
  const [bucket, setBucket] = useState("");
  const [s, setS] = useState<Stats | null>(null);
  const [err, setErr] = useState<string | null>(null);
  const [provider, setProvider] = useState("local");
  const [narr, setNarr] = useState<{ text: string; provider: string; left: boolean } | null>(null);
  const [busy, setBusy] = useState(false);
  const { confirm, modal } = useCloudConfirm();
  // Keep showing the last good stats if a new request fails; the error is a
  // small inline note, not a replacement for the whole page.
  useEffect(() => {
    let stale = false;
    setErr(null);
    api.stats(f, bucket || undefined).then((v) => { if (!stale) setS(v); }).catch((e) => { if (!stale) setErr(e.message); });
    return () => { stale = true; };
  }, [JSON.stringify(f), bucket]);
  const narrate = async () => {
    if (!(await confirm(provider, "The statistics digest for this scope will be sent to write a narrative. It contains counts, activity by period, peak hours, response times, the names of the top authors and reply pairs, and the top 25 words and emojis. It contains no message text."))) return;
    setBusy(true);
    try { const r = await api.narrative(f, provider, provider !== "local"); setNarr({ text: r.narrative, provider: r.provider, left: r.left_machine }); }
    catch (e: any) { setErr(e.message); } finally { setBusy(false); }
  };
  return (
    <div className="panel">
      {modal}
      <FilterBar guilds={guilds} value={f} onChange={setF} showAttach />
      <div className="row">
        <label>Bucket <select value={bucket} onChange={(e) => setBucket(e.target.value)}><option value="">auto</option><option value="day">day</option><option value="week">week</option><option value="month">month</option></select></label>
        <span className="grow" />
        <ProviderSelect cloud={cloud} value={provider} onChange={setProvider} /><Badge provider={provider} />
        <button onClick={narrate} disabled={busy || !s}>{busy ? "Writing…" : "Write a narrative"}</button>
      </div>
      <CloudWarning provider={provider} />
      {err && <div className="error inline-error">Couldn't update stats: {err}{s ? " Showing the previous results." : ""}</div>}
      {!s && !err && <div className="muted center">Counting…</div>}
      {narr && <div className="card"><div className="row"><Badge provider={narr.left ? narr.provider.replace(/^cloud:([^:]+).*/, "cloud:$1") : "local"} /><span className="muted small">{narr.provider}</span></div><Markdown text={narr.text} /></div>}
      {s && (
        <div className="stats-grid">
          <div className="card kpis">
            <div><b>{s.totals.messages.toLocaleString()}</b><span>messages</span></div>
            <div><b>{s.totals.authors}</b><span>people</span></div>
            <div><b>{s.totals.channels}</b><span>chats</span></div>
            <div><b>{s.totals.active_days}</b><span>active days</span></div>
            <div><b>{s.totals.attachments}</b><span>attachments</span></div>
            <div><b>{Math.round(s.totals.avg_length)}</b><span>avg chars</span></div>
            <div><b>{secs(s.response_times.median_secs)}</b><span>median reply</span></div>
            {s.totals.first_ts && <div><b>{fmtDate(s.totals.first_ts)}</b><span>→ {s.totals.last_ts ? fmtDate(s.totals.last_ts) : ""}</span></div>}
          </div>
          <div className="card wide"><h4>Activity per {s.bucket}</h4><Activity data={s.activity} /></div>
          <div className="card wide"><h4>When people talk (your local time)</h4><Heatmap hm={s.heatmap} /></div>
          <div className="card"><h4>Top authors</h4><Bars data={s.top_authors.map((a) => ({ key: a.id, label: `${a.name} (${(a.share * 100).toFixed(0)}%)`, count: a.messages }))} /></div>
          <div className="card"><h4>Top chats</h4><Bars data={s.top_channels} /></div>
          <div className="card"><h4>Top words</h4><Bars data={s.words} max={25} /></div>
          <div className="card"><h4>Emojis in messages</h4><Bars data={s.emojis} /></div>
          <div className="card"><h4>Reaction emojis</h4><Bars data={s.reaction_emojis} /></div>
          <div className="card"><h4>Who replies to whom</h4><Bars data={s.reply_pairs.map((p) => ({ key: `${p.from_id}-${p.to_id}`, label: `${p.from} → ${p.to}`, count: p.count }))} /></div>
          <div className="card"><h4>Response times</h4><Bars data={s.response_times.buckets} /></div>
          <div className="card"><h4>Median response by person</h4><Bars data={s.response_times.by_author.map((a) => ({ key: a.id, label: `${a.name} · ${secs(a.median_secs)}`, count: a.samples }))} /><div className="muted small">bar = number of replies measured</div></div>
          <div className="card"><h4>Conversation starters (after 6h quiet)</h4><Bars data={s.response_times.conversation_starts} /></div>
        </div>
      )}
    </div>
  );
}
