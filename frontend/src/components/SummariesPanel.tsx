import { useEffect, useRef, useState } from "react";

export function retryFailedText(n: number, paused: boolean): string {
  const base = `${n} failed ${n === 1 ? "job" : "jobs"} re-queued`;
  return paused ? `${base}; the summarizer is paused, resume to run them` : base;
}
import { ArrowUp, ChevronsUp, CirclePause, CirclePlay, ListOrdered, RotateCcw, Pause, Play, RefreshCw, Square } from "lucide-react";
import { api, fmtDayHeader, fmtDiscord, type QueueRow, type SumData } from "../api";
import { Markdown } from "../markdown";
import { useMdCtx } from "../mdctx";

const I = { size: 16, strokeWidth: 1.5 } as const;

export const fmtEta = (s?: number | null) => (s == null ? "" : s < 90 ? `${Math.max(1, Math.round(s))}s` : s < 5400 ? `${Math.round(s / 60)} min` : `${(s / 3600).toFixed(1)} h`);

const refCache = new Map<number, Promise<{ author: string; ts: number; content: string } | null>>();
function lookupRef(m: number) {
  let p = refCache.get(m);
  if (!p) {
    p = api.context(m).then((r) => {
      const x = r.messages.find((y) => y.rowid === m);
      return x ? { author: x.author.nickname || x.author.name, ts: x.ts, content: x.content } : null;
    }).catch(() => { refCache.delete(m); return null; });
    refCache.set(m, p);
  }
  return p;
}

/** Citation chip: author and time of the cited message (raw id only until loaded). */
function MsgRef({ m, onJump }: { m: number; onJump?: (rowid: number) => void }) {
  const [info, setInfo] = useState<{ author: string; ts: number; content: string } | null>(null);
  useEffect(() => { let live = true; lookupRef(m).then((x) => { if (live) setInfo(x); }); return () => { live = false; }; }, [m]);
  const snippet = info?.content ? (info.content.length > 60 ? info.content.slice(0, 59) + "…" : info.content) : "";
  const label = info ? `${info.author}, ${fmtDayHeader(info.ts)}` : "message";
  const title = info ? `${info.author} · ${fmtDiscord(info.ts)}${snippet ? ` · “${snippet}”` : ""}` : `Message ${m}`;
  if (!onJump) return <span className="ref" title={title}>{label}</span>;
  return <button type="button" className="ref" title={title} onClick={() => onJump(m)}>{label}</button>;
}

/** Structured summary: overview, topics, key events, who said what, quotes (with jumps to the message), tone. */
export function SummaryView({ data, title, meta, onJump }: { data: SumData; title: string; meta?: string; onJump?: (rowid: number) => void }) {
  const md = useMdCtx();
  const Ref = ({ m }: { m?: number | null }) => (m ? <MsgRef m={m} onJump={onJump} /> : null);
  return (
    <article className="sum-view" data-testid="summary-view">
      <h2>{title}</h2>
      {meta && <div className="faint small num">{meta}</div>}
      <p className="sum-overview"><Markdown text={data.overview} ctx={md} /></p>
      {data.fallback && <div className="warn small">The model did not return structured output for this period; this is its plain text.</div>}
      {data.topics.length > 0 && (
        <section><h4>Topics</h4>
          <div className="sum-topics">{data.topics.map((t, i) => <div key={i} className="sum-topic"><b>{t.title}</b>{t.detail && <span className="muted small"><Markdown text={t.detail} ctx={md} /></span>}</div>)}</div>
        </section>
      )}
      {data.events.length > 0 && (
        <section><h4>Key events</h4>
          <ul className="sum-events">{data.events.map((e, i) => <li key={i}><span className="grow"><Markdown text={e.what} ctx={md} /></span><Ref m={e.msg} /></li>)}</ul>
        </section>
      )}
      {data.people.length > 0 && (
        <section><h4>Who said what</h4>
          <ul className="sum-people">{data.people.map((p, i) => <li key={i}><b>{p.name}</b>{p.said && <span className="muted"><Markdown text={p.said} ctx={md} /></span>}</li>)}</ul>
        </section>
      )}
      {data.quotes.length > 0 && (
        <section><h4>Notable quotes</h4>
          {data.quotes.map((q, i) => (
            <blockquote key={i} className="sum-quote">“<Markdown text={q.text} ctx={md} />”<footer>{q.author}<Ref m={q.msg} /></footer></blockquote>
          ))}
        </section>
      )}
      {data.tone && <section><h4>Tone</h4><div className="muted"><Markdown text={data.tone} ctx={md} /></div></section>}
    </article>
  );
}

function Queue({ rows, onChange }: { rows: QueueRow[]; onChange: () => void }) {
  const ids = rows.map((r) => r.channel_id);
  const move = (i: number, to: number) => {
    const next = ids.slice();
    const [x] = next.splice(i, 1);
    next.splice(to, 0, x);
    api.sumQueueOrder(next).then(onChange);
  };
  const open = rows.filter((r) => r.done < r.total);
  if (!open.length) return <div className="faint small" style={{ marginTop: 8 }}>Every chat is summarized.</div>;
  return (
    <ol className="queue" aria-label="Summary queue">
      {rows.map((r, i) => r.done >= r.total ? null : (
        <li key={r.channel_id} className={r.held ? "held" : ""}>
          <span>#{r.channel_name} <span className="faint">{r.guild_name}</span></span>
          <span className="q-actions">
            <button type="button" className="icon-btn" title="Move to the front" aria-label={`Move #${r.channel_name} to the front`} disabled={i === 0} onClick={() => move(i, 0)}><ChevronsUp {...I} /></button>
            <button type="button" className="icon-btn" title="Move up" aria-label={`Move #${r.channel_name} up`} disabled={i === 0} onClick={() => move(i, i - 1)}><ArrowUp {...I} /></button>
            <button type="button" className="icon-btn" title={r.held ? "Resume this chat" : "Hold this chat"} aria-label={r.held ? `Resume #${r.channel_name}` : `Hold #${r.channel_name}`} onClick={() => api.sumQueueHold(r.channel_id, !r.held).then(onChange)}>{r.held ? <CirclePlay {...I} /> : <CirclePause {...I} />}</button>
          </span>
          <span className="faint num">{r.done}/{r.total}{r.running ? " · working" : ""}{r.errors ? ` · ${r.errors} errors` : ""}{r.held ? " · held" : r.eta_secs ? ` · about ${fmtEta(r.eta_secs)}` : ""}</span>
          <div className="progress" style={{ gridColumn: "1 / 2" }}><div style={{ width: `${r.total ? (100 * r.done) / r.total : 0}%` }} /></div>
        </li>
      ))}
    </ol>
  );
}

export function SummariesPanel({ channelId, guildId, open, onJump }: { channelId?: string; guildId?: string; open?: { level: string; period: string; n?: number } | null; onJump?: (rowid: number) => void }) {
  const [level, setLevel] = useState("month");
  const [items, setItems] = useState<any[]>([]);
  const [status, setStatus] = useState<any>(null);
  const [sel, setSel] = useState<{ channel: string; level: string; period: string } | null>(null);
  const [item, setItem] = useState<{ content: string; data?: SumData | null; model?: string } | null>(null);
  const [msg, setMsg] = useState<string | null>(null);
  // "Retry failed" result: cleared when the queue has drained, or after 8 s.
  const [retryMsg, setRetryMsg] = useState<{ text: string; seq: number; seenPending: boolean; id: number } | null>(null);
  // Counts completed status fetches, so the drain check ignores statuses
  // fetched before "Retry failed".
  const statusSeqRef = useRef(0);
  const retryId = useRef(0);
  const refresh = () => {
    api.summaries({ channel: channelId, guild: channelId ? undefined : guildId, level }).then(setItems).catch(() => setItems([]));
    api.sumStatus().then((st) => { statusSeqRef.current += 1; setStatus(st); }).catch(() => {});
  };
  useEffect(refresh, [channelId, guildId, level]);
  useEffect(() => { const t = setInterval(() => api.sumStatus().then((st) => { statusSeqRef.current += 1; setStatus(st); }).catch(() => {}), 4000); return () => clearInterval(t); }, []);
  useEffect(() => { if (open && channelId) { setLevel(open.level); setSel({ channel: channelId, level: open.level, period: open.period }); } }, [open?.n, open?.period, channelId]);
  useEffect(() => {
    if (!sel) return;
    api.summary(sel.channel, sel.level, sel.period).then((s: any) => setItem(s)).catch((e) => setItem({ content: `_${e.message}_` }));
  }, [sel]);
  const c = status?.status?.counts ?? {};
  const tot = (st: string) => Object.entries(c).filter(([k]) => k.endsWith(`:${st}`)).reduce((a, [, v]) => a + (v as number), 0);
  const done = tot("done"), all = Object.values(c).reduce((a: number, v) => a + (v as number), 0) as number;
  // 8 s timer, started once per message (not restarted by status polls).
  useEffect(() => {
    if (!retryMsg) return;
    const t = setTimeout(() => setRetryMsg(null), 8000);
    return () => clearTimeout(t);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [retryMsg?.id]);
  // Drain: clear only after a fresh status (fetched after the retry) showed
  // pending/running jobs and a later one shows none. Jobs that finish before
  // any poll shows them pending are covered by the timer above.
  useEffect(() => {
    if (!retryMsg || !status || statusSeqRef.current <= retryMsg.seq) return;
    const left = tot("pending") + tot("running");
    if (left > 0) {
      if (!retryMsg.seenPending) setRetryMsg({ ...retryMsg, seenPending: true });
    } else if (retryMsg.seenPending) {
      setRetryMsg(null);
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [retryMsg, status]);
  const paused = !!status?.status?.paused;
  const running = (status?.status?.in_flight?.length ?? 0) > 0;
  const queue: QueueRow[] = status?.queue ?? [];
  const act = (p: Promise<any>, note?: string) => p.then(() => { if (note) setMsg(note); refresh(); }).catch((e) => setMsg(e.message));
  const title = sel ? `#${items.find((i) => i.channel_id === sel.channel)?.channel_name ?? ""} · ${sel.period}` : "";
  return (
    <div className="panel split">
      <div className="split-left">
        <div className="sum-status">
          <div className="row" style={{ marginTop: 0 }}>
            <b className="grow">Summarizer</b>
            <span className={`status small`}><span className={`sdot ${paused ? "" : running ? "busy" : "on"}`} />{paused ? (status?.cancelled ? "Cancelled" : "Paused") : running ? "Working" : "Idle"}</span>
            <span className={status?.local_only === false ? "badge badge-cloud" : "badge badge-local"}>{status?.local_only === false ? "Cloud for opted-in chats" : "Local only"}</span>
          </div>
          <div className="progress"><div style={{ width: `${all ? (100 * done) / all : 0}%` }} /></div>
          <div className="muted small num">{done}/{all} periods · {tot("pending")} pending · {tot("error")} errors{status?.eta_secs ? ` · about ${fmtEta(status.eta_secs)} left` : ""}</div>
          <div className="faint small num">{status?.model} · {status?.concurrency ?? 1} at once{status?.stats ? ` · ${status.stats.llm_calls} model calls, ${status.stats.cache_hits} cached, ${status.stats.trivial + status.stats.reused} skipped` : ""}</div>
          {status?.status?.in_flight?.length > 0 && <div className="faint small">Working on {status.status.in_flight.length} {status.status.in_flight.length === 1 ? "period" : "periods"}</div>}
          {status?.status?.last_error && <div className="warn small">Last error: {status.status.last_error}</div>}
          <div className="row wrap">
            {paused ? <button type="button" onClick={() => act(api.sumResume())}><Play {...I} />Resume</button> : <button type="button" disabled={!running} onClick={() => act(api.sumPause())}><Pause {...I} />Pause</button>}
            <button type="button" disabled={!running} title="Stop the requests in flight now and pause" onClick={() => act(api.sumCancel(), "Stopped. Finished pieces are kept; resume to continue.")}><Square {...I} />Cancel</button>
            <button type="button" title="Queue every chat, most recent first" onClick={() => act(api.sumQueueAll(), "Every chat is queued")}><ListOrdered {...I} />Summarize all</button>
            {tot("error") > 0 && (
              <button type="button" title="Re-queue jobs that ended in error (attempts reset; loop escalation kept)" onClick={() => act(api.sumRetryFailed().then((r) => setRetryMsg({ text: retryFailedText(r.requeued, !!r.paused), seq: statusSeqRef.current, seenPending: false, id: ++retryId.current })))}>
                <RotateCcw {...I} />Retry failed ({tot("error")})
              </button>
            )}
            <button type="button" className="icon-btn" title="Refresh" aria-label="Refresh" onClick={() => act(api.sumPlan())}><RefreshCw {...I} /></button>
          </div>
          {msg && <div className="faint small">{msg}</div>}
          {retryMsg && <div className="faint small" data-testid="retry-msg">{retryMsg.text}</div>}
          <Queue rows={queue} onChange={refresh} />
        </div>
        <div className="row tabs-small">
          {["month", "week", "day"].map((l) => <button key={l} type="button" className={l === level ? "active" : ""} onClick={() => setLevel(l)}>{l === "month" ? "Months" : l === "week" ? "Weeks" : "Days"}</button>)}
        </div>
        {!channelId && <div className="muted small">Pick a chat to see only its summaries.</div>}
        <ul className="sum-list">
          {items.map((it) => (
            <li key={`${it.channel_id}-${it.level}-${it.period}`} className={sel?.period === it.period && sel?.channel === it.channel_id ? "active" : ""}
              onClick={() => it.status === "done" && setSel({ channel: it.channel_id, level: it.level, period: it.period })}>
              <span className={`dot dot-${it.status}`} /> <b className="num">{it.period}</b> {!channelId && <span className="muted">#{it.channel_name}</span>}
              <span className="faint small">{it.status === "done" ? "" : it.status}</span>
            </li>
          ))}
          {!items.length && <li className="muted">No summaries yet. Import, then let the summarizer run.</li>}
        </ul>
      </div>
      <div className="split-right">
        {sel && item ? (
          item.data ? <SummaryView data={item.data} title={title} meta={`${sel.level} · ${item.model ?? ""}${item.data.messages ? ` · ${item.data.messages} messages` : ""}`} onJump={onJump} />
            : <div>
                <div className="row upgrade-note">
                  <span className="muted small grow">Written by the older summarizer, so there are no citations to jump to.</span>
                  <button type="button" title="Queue every older summary to be redone with the structured format" onClick={() => act(api.sumUpgrade().then((r) => setMsg(`${r.requeued} older summaries queued`)))}>Redo older summaries</button>
                </div>
                <Markdown text={item.content} />
              </div>
        ) : <div className="muted center">Select a finished period.</div>}
      </div>
    </div>
  );
}
