import { useState } from "react";
import { api, fmtDate, type AskResponse, type CloudStatus, type Filters, type Guild } from "../api";
import { Markdown } from "../markdown";
import { Badge, CloudWarning, ProviderSelect, useCloudConfirm } from "./Cloud";
import { FilterBar } from "./Filters";
import { useMdCtx } from "../mdctx";

function channelName(guilds: Guild[], id: string): string {
  for (const g of guilds) for (const c of g.channels) if (c.id === id) return c.name;
  return id;
}

const PRESETS = ["What were the main topics in this chat?", "What plans or decisions were made?", "Who talks about food the most?", "Summarize the biggest disagreements."];

export function AskPanel({ guilds, initial, openChannel, cloud, onJump, onOpenSummary }: { guilds: Guild[]; initial: Filters; openChannel?: { id: string; name: string; dm: boolean }; cloud: CloudStatus | null; onJump: (rowid: number, channel: string) => void; onOpenSummary: (ch: string, level: string, period: string) => void }) {
  const [q, setQ] = useState("");
  const [f, setF] = useState<Filters>(initial);
  const [provider, setProvider] = useState("local");
  const [res, setRes] = useState<AskResponse | null>(null);
  const [busy, setBusy] = useState(false);
  const [err, setErr] = useState<string | null>(null);
  const { confirm, modal } = useCloudConfirm();
  const md = useMdCtx();
  const ask = async (question: string) => {
    if (!question.trim()) return;
    const ok = await confirm(provider, `Your question and the retrieved messages/summaries from opted-in chats will be sent to answer: “${question.slice(0, 200)}”.`);
    if (!ok) return;
    setBusy(true); setErr(null);
    try { setRes(await api.ask(question, f, provider, provider !== "local")); } catch (x: any) { setErr(x.message); } finally { setBusy(false); }
  };
  const cite = (n: number) => {
    const s = res?.sources.find((x) => x.n === n);
    if (!s) return;
    if (s.kind === "summary" && s.level && s.period) onOpenSummary(s.channel_id, s.level, s.period);
    else if (s.anchor_rowid) onJump(s.anchor_rowid, s.channel_id);
  };
  return (
    <div className="panel">
      {modal}
      <div className="row">
        <h2 className="grow">Ask your chats</h2>
        <ProviderSelect cloud={cloud} value={provider} onChange={setProvider} />
        <Badge provider={provider} />
      </div>
      <CloudWarning provider={provider} />
      <form className="row" onSubmit={(e) => { e.preventDefault(); ask(q); }}>
        <input className="grow" placeholder="Ask a question about your chats…" value={q} onChange={(e) => setQ(e.target.value)} />
        <button type="submit" disabled={busy}>{busy ? "Thinking…" : "Ask"}</button>
      </form>
      <div className="row wrap">{PRESETS.map((p) => <button key={p} className="chip" onClick={() => { setQ(p); ask(p); }}>{p}</button>)}</div>
      <div className="scope-row" role="group" aria-label="Ask scope">
        <span className="muted small">Answering from:</span>
        {openChannel && (
          <button type="button" className={`chip ${f.channel === openChannel.id ? "active" : ""}`} onClick={() => setF({ ...f, channel: openChannel.id })}>
            {openChannel.dm ? "@" : "#"}{openChannel.name} (this chat)
          </button>
        )}
        <button type="button" className={`chip ${!f.channel ? "active" : ""}`} onClick={() => setF({ ...f, channel: undefined })}>All chats</button>
        {f.channel && f.channel !== openChannel?.id && <span className="muted small">#{channelName(guilds, f.channel)}</span>}
      </div>
      <FilterBar guilds={guilds} value={f} onChange={setF} />
      {err && <div className="error">{err}</div>}
      {res && (
        <div className="answer">
          <div className="row"><Badge provider={res.left_machine ? `cloud:${res.provider.split(":")[1] ?? ""}` : "local"} /><span className="muted small">{res.provider}{res.left_machine ? " · this answer used a cloud provider" : " · stayed on this machine"}</span></div>
          {res.warnings.map((w, i) => <div key={i} className="warn">{w}</div>)}
          <Markdown text={res.answer} ctx={{ ...md, onCite: cite }} />
          <h4>Sources</h4>
          <ol className="sources">
            {res.sources.map((s) => (
              <li key={s.n} value={s.n} onClick={() => cite(s.n)}>
                <b>#{s.channel_name}</b> {s.kind === "summary" ? <span className="tag">summary {s.level} {s.period}</span> : <span className="muted">{fmtDate(s.ts_from)}</span>}
                <div className="muted small source-preview"><Markdown text={s.preview} ctx={md} /></div>
              </li>
            ))}
          </ol>
        </div>
      )}
    </div>
  );
}
