import { useEffect, useState } from "react";
import { api } from "../api";
import { Markdown } from "../markdown";

export function SummariesPanel({ channelId, guildId, open }: { channelId?: string; guildId?: string; open?: { level: string; period: string } | null }) {
  const [level, setLevel] = useState("month");
  const [items, setItems] = useState<any[]>([]);
  const [status, setStatus] = useState<any>(null);
  const [sel, setSel] = useState<{ channel: string; level: string; period: string } | null>(null);
  const [content, setContent] = useState<string>("");
  const [path, setPath] = useState("");
  const refresh = () => {
    api.summaries({ channel: channelId, guild: channelId ? undefined : guildId, level }).then(setItems).catch(() => setItems([]));
    api.sumStatus().then(setStatus).catch(() => {});
  };
  useEffect(refresh, [channelId, guildId, level]);
  useEffect(() => { const t = setInterval(() => api.sumStatus().then(setStatus).catch(() => {}), 5000); return () => clearInterval(t); }, []);
  useEffect(() => { if (open && channelId) { setLevel(open.level); setSel({ channel: channelId, ...open }); } }, [open, channelId]);
  useEffect(() => {
    if (!sel) return;
    api.summary(sel.channel, sel.level, sel.period).then((s) => { setContent(s.content); setPath(s.path); }).catch((e) => { setContent(`_${e.message}_`); setPath(""); });
  }, [sel]);
  const c = status?.status?.counts ?? {};
  const tot = (st: string) => Object.entries(c).filter(([k]) => k.endsWith(`:${st}`)).reduce((a, [, v]) => a + (v as number), 0);
  const done = tot("done"), all = Object.values(c).reduce((a: number, v) => a + (v as number), 0) as number;
  return (
    <div className="panel split">
      <div className="split-left">
        <div className="sum-status">
          <div className="row"><b className="grow">Summarizer</b><span className="badge badge-local">LOCAL ONLY</span></div>
          <div className="progress"><div style={{ width: `${all ? (100 * done) / all : 0}%` }} /></div>
          <div className="muted small">{done}/{all} periods · {tot("pending")} pending · {tot("error")} errors · model {status?.model} · {status?.delay_ms} ms between jobs</div>
          {status?.status?.current && <div className="muted small">Working on: {status.status.current}</div>}
          {status?.status?.last_error && <div className="warn small">Last error: {status.status.last_error}</div>}
          <div className="row">
            {status?.status?.paused ? <button onClick={() => api.sumResume().then(refresh)}>▶ Resume</button> : <button onClick={() => api.sumPause().then(refresh)}>⏸ Pause</button>}
            <button onClick={() => api.sumPlan().then(refresh)}>Re-plan</button>
            <button onClick={refresh}>Refresh</button>
          </div>
        </div>
        <div className="row tabs-small">
          {["month", "week", "day"].map((l) => <button key={l} className={l === level ? "active" : ""} onClick={() => setLevel(l)}>{l}s</button>)}
        </div>
        {!channelId && <div className="muted small">Pick a chat to see only its summaries.</div>}
        <ul className="sum-list">
          {items.map((it) => (
            <li key={`${it.channel_id}-${it.level}-${it.period}`} className={sel?.period === it.period && sel?.channel === it.channel_id ? "active" : ""}
              onClick={() => it.status === "done" && setSel({ channel: it.channel_id, level: it.level, period: it.period })}>
              <span className={`dot dot-${it.status}`} /> <b>{it.period}</b> {!channelId && <span className="muted">#{it.channel_name}</span>}
              <span className="muted small"> {it.status}</span>
            </li>
          ))}
          {!items.length && <li className="muted">No summaries yet. Import, then let the summarizer run.</li>}
        </ul>
      </div>
      <div className="split-right">
        {sel ? <><div className="muted small">{path}</div><Markdown text={content} /></> : <div className="muted center">Select a finished period.</div>}
      </div>
    </div>
  );
}
