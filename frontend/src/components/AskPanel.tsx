import { useEffect, useRef, useState } from "react";
import { ArrowUp, Check, ChevronRight, Copy, Loader2, MessageSquarePlus, Pencil, RotateCcw, SlidersHorizontal, Square, ThumbsDown, ThumbsUp, Trash2, X } from "lucide-react";
import { api, fmtDate, streamAsk, type AskEvent, type CloudStatus, type Conversation, type ConvMessage, type Filters, type Guild, type Source, type Step } from "../api";
import { Markdown } from "../markdown";
import { Badge, CloudWarning, ProviderSelect, useCloudConfirm } from "./Cloud";
import { FilterBar } from "./Filters";
import { useMdCtx } from "../mdctx";

const I = { size: 16, strokeWidth: 1.5 } as const;
type Mode = "fast" | "smart";

export type Turn = {
  key: string; role: "user" | "assistant"; content: string;
  id?: number | null; mode?: Mode; provider?: string; left?: boolean; model?: string;
  plan?: string; steps: Step[]; thinking: string; sources: Source[]; warnings: string[];
  streaming?: boolean; stopped?: boolean; error?: string; elapsed?: number | null; feedback?: number | null; started?: number;
};

let seq = 0;
const k = () => `t${++seq}`;
const blank = (role: Turn["role"], content = ""): Turn => ({ key: k(), role, content, steps: [], thinking: "", sources: [], warnings: [] });

export function fromMessages(ms: ConvMessage[]): Turn[] {
  return ms.map((m) => ({
    ...blank(m.role, m.content), id: m.id, mode: (m.mode as Mode) ?? "fast", provider: m.provider ?? undefined, left: m.provider?.startsWith("cloud:"),
    steps: m.steps ?? [], sources: m.sources ?? [], thinking: m.thinking ?? "", feedback: m.feedback, stopped: m.stopped, elapsed: m.elapsed_ms,
    warnings: m.warnings ?? [], plan: m.plan ?? undefined,
  }));
}

/** Applies one streamed event to the answer being written. */
export function applyEvent(t: Turn, e: AskEvent): Turn {
  switch (e.type) {
    case "meta": return { ...t, mode: e.mode as Mode, provider: e.provider, left: e.left_machine, model: e.model };
    case "plan": return { ...t, plan: e.text };
    case "step": {
      const i = t.steps.findIndex((s) => s.n === e.step.n);
      const steps = i >= 0 ? t.steps.map((s, j) => (j === i ? e.step : s)) : [...t.steps, e.step];
      return { ...t, steps };
    }
    case "thinking": return { ...t, thinking: t.thinking + e.text };
    case "token": return { ...t, content: t.content + e.text };
    case "sources": return { ...t, sources: e.sources };
    case "warning": return { ...t, warnings: [...t.warnings, e.text] };
    case "done": {
      // A stopped answer can arrive empty (nothing streamed, or an older
      // server): keep what is already on screen instead of wiping it.
      const keep = e.stopped && !e.answer.trim();
      return {
        ...t,
        content: keep ? t.content : e.answer,
        sources: e.stopped && !e.sources.length ? t.sources : e.sources,
        steps: e.steps.length ? e.steps : t.steps,
        elapsed: e.elapsed_ms, id: e.message_id, stopped: e.stopped, streaming: false,
      };
    }
    case "error": return { ...t, error: e.message, streaming: false };
  }
}

export function ThinkingBlock({ t }: { t: Turn }) {
  const live = !!t.streaming;
  const [open, setOpen] = useState<boolean | null>(null);
  const isOpen = open ?? live;
  const doneSteps = t.steps.filter((s) => s.done && s.action !== "answer").length;
  const secs = t.elapsed ? (t.elapsed / 1000).toFixed(1) : null;
  const label = live ? "Thinking…" : `Thought${secs ? ` for ${secs}s` : ""}${doneSteps ? ` · ${doneSteps} ${doneSteps === 1 ? "step" : "steps"}` : ""}`;
  // Nothing to show (e.g. Smart stopped before its first step): no block.
  if (!t.plan && !t.steps.length && !t.thinking.trim()) return null;
  return (
    <div className="thinking" data-testid="thinking">
      <button type="button" className={`thinking-toggle ${isOpen ? "open" : ""}`} aria-expanded={isOpen} onClick={() => setOpen(!isOpen)}>
        {live ? <Loader2 {...I} className="spin" aria-hidden /> : <ChevronRight {...I} className="chev" aria-hidden />}{label}
      </button>
      {isOpen && (
        <div>
          <ul className="steps">
            {t.plan && <li className="plan">Plan: {t.plan}</li>}
            {t.steps.map((s) => (
              <li key={s.n} data-testid="step">
                {s.done ? <Check {...I} aria-label="done" /> : <Loader2 {...I} className="spin" aria-label="running" />}
                <span>{s.label}{s.done ? "" : "…"}</span>
                {s.result && <span className="res">{s.result}</span>}
              </li>
            ))}
          </ul>
          {t.thinking.trim() && <div className="thought-text" data-testid="thought">{t.thinking.trim()}</div>}
        </div>
      )}
    </div>
  );
}

function SourceChips({ sources, onCite }: { sources: Source[]; onCite: (n: number) => void }) {
  if (!sources.length) return null;
  return (
    <div className="src-chips" aria-label="Sources">
      {sources.map((s) => (
        <button key={s.n} type="button" className="src-chip" title={s.preview} onClick={() => onCite(s.n)}>
          <span className="n">{s.n}</span>
          <span className="t">#{s.channel_name} · {s.kind === "summary" ? `${s.level} ${s.period}` : fmtDate(s.ts_from)}</span>
        </button>
      ))}
    </div>
  );
}

export function AskHistory({ items, active, onOpen, onNew, onChanged, onDeleted }: { items: Conversation[]; active: number | null; onOpen: (id: number) => void; onNew: () => void; onChanged: () => void; onDeleted: (id: number) => void }) {
  const [edit, setEdit] = useState<{ id: number; title: string } | null>(null);
  const [del, setDel] = useState<number | null>(null);
  const save = async () => { if (!edit) return; await api.renameConversation(edit.id, edit.title).catch(() => {}); setEdit(null); onChanged(); };
  return (
    <>
      <button type="button" className="new-chat" onClick={onNew}><MessageSquarePlus {...I} aria-hidden />New question</button>
      <div className="channel-scroll ask-history" aria-label="Conversations">
        <div className="category">History</div>
        {items.map((c) => edit?.id === c.id ? (
          <input key={c.id} autoFocus aria-label="Conversation title" value={edit.title} onChange={(e) => setEdit({ ...edit, title: e.target.value })} onBlur={save}
            onKeyDown={(e) => { if (e.key === "Enter") save(); if (e.key === "Escape") { e.stopPropagation(); setEdit(null); } }} />
        ) : (
          <div key={c.id} className={`conv ${c.id === active ? "active" : ""}`}>
            <button type="button" className="open" onClick={() => onOpen(c.id)} title={c.title}><span>{c.title}</span></button>
            <span className="acts">
              {del === c.id ? (
                <>
                  <button type="button" className="icon-btn" aria-label="Confirm delete" title="Delete for good" onClick={async () => { await api.deleteConversation(c.id).catch(() => {}); setDel(null); onDeleted(c.id); }}><Check {...I} /></button>
                  <button type="button" className="icon-btn" aria-label="Keep" title="Keep" onClick={() => setDel(null)}><X {...I} /></button>
                </>
              ) : (
                <>
                  <button type="button" className="icon-btn" aria-label="Rename" title="Rename" onClick={() => setEdit({ id: c.id, title: c.title })}><Pencil {...I} /></button>
                  <button type="button" className="icon-btn" aria-label="Delete" title="Delete" onClick={() => setDel(c.id)}><Trash2 {...I} /></button>
                </>
              )}
            </span>
          </div>
        ))}
        {!items.length && <div className="faint small" style={{ padding: "4px 8px" }}>Questions you ask are kept here, on this machine</div>}
      </div>
    </>
  );
}

const PRESETS = ["What were the main topics in this chat?", "What plans or decisions were made?", "Who talks about food the most?", "Summarize the biggest disagreements"];

/** Copy button with brief "Copied" feedback. */
export function CopyButton({ text }: { text: string }) {
  const [copied, setCopied] = useState(false);
  const copy = async () => {
    try { await navigator.clipboard?.writeText(text); setCopied(true); setTimeout(() => setCopied(false), 1500); } catch { /* ignore */ }
  };
  return (
    <button type="button" title={copied ? "Copied" : "Copy"} aria-label={copied ? "Copied" : "Copy answer"} className={copied ? "copied" : ""} onClick={copy}>
      {copied ? <Check {...I} /> : <Copy {...I} />}{copied && <span className="small">Copied</span>}
    </button>
  );
}

export function AskPanel({ guilds, initial, openChannel, cloud, onJump, onOpenSummary, conversation = null, newChat = 0, onConversation, active = true }: {
  guilds: Guild[]; initial: Filters; openChannel?: { id: string; name: string; dm: boolean }; cloud: CloudStatus | null;
  onJump: (rowid: number, channel: string) => void; onOpenSummary: (ch: string, level: string, period: string) => void;
  conversation?: number | null; newChat?: number; onConversation?: (id: number) => void; active?: boolean;
}) {
  const [turns, setTurns] = useState<Turn[]>([]);
  const [q, setQ] = useState("");
  const [mode, setModeState] = useState<Mode>(() => { try { return localStorage.getItem("da.askMode") === "smart" ? "smart" : "fast"; } catch { return "fast"; } });
  const setMode = (m: Mode) => { setModeState(m); try { localStorage.setItem("da.askMode", m); } catch { /* ignore */ } };
  const [f, setF] = useState<Filters>(initial);
  const [provider, setProvider] = useState("local");
  const [pop, setPop] = useState(false);
  const [busy, setBusy] = useState(false);
  const [err, setErr] = useState<string | null>(null);
  const { confirm, modal } = useCloudConfirm();
  const md = useMdCtx();
  const conv = useRef<number | null>(conversation);
  const run = useRef<string | null>(null);
  const abort = useRef<AbortController | null>(null);
  const scroller = useRef<HTMLDivElement>(null);
  const ta = useRef<HTMLTextAreaElement>(null);
  const stick = useRef(true);

  // Follow the chat that is open until the user picks a scope.
  useEffect(() => { if (!turns.length) setF(initial); }, [initial.channel]);
  // Open a saved conversation (not the one being written right now).
  useEffect(() => {
    if (conversation === conv.current) return;
    conv.current = conversation;
    if (conversation == null) { setTurns([]); return; }
    api.conversation(conversation).then((r) => { if (conv.current === conversation) setTurns(fromMessages(r.messages)); }).catch((e) => setErr(e.message));
  }, [conversation]);
  useEffect(() => { if (newChat) { stop(); conv.current = null; setTurns([]); setErr(null); setF(initial); ta.current?.focus(); } }, [newChat]);
  useEffect(() => { if (active) ta.current?.focus(); }, [active]);
  useEffect(() => {
    const el = scroller.current;
    if (el && stick.current) el.scrollTop = el.scrollHeight;
  }, [turns]);
  useEffect(() => {
    if (!active) return;
    const esc = (e: KeyboardEvent) => { if (e.key === "Escape" && busy) { e.preventDefault(); stop(); } };
    window.addEventListener("keydown", esc);
    return () => window.removeEventListener("keydown", esc);
  }, [active, busy]);

  const patchLast = (fn: (t: Turn) => Turn) => setTurns((ts) => { const i = ts.length - 1; return i >= 0 && ts[i].role === "assistant" ? [...ts.slice(0, i), fn(ts[i])] : ts; });

  const send = async (question: string, regenerate = false) => {
    if (busy || (!regenerate && !question.trim())) return;
    const ok = await confirm(provider, `Your question and the retrieved messages/summaries from opted-in chats will be sent to answer: “${question.slice(0, 200)}”.`);
    if (!ok) return;
    setErr(null); setBusy(true); stick.current = true;
    const ai: Turn = { ...blank("assistant"), mode, streaming: true, started: Date.now() };
    // Regenerate: the server keeps the old answer until the new one is saved;
    // keep a copy so the screen can show it again if this run fails.
    const prevAnswer = regenerate ? turns.filter((t) => t.role === "assistant").slice(-1)[0] : undefined;
    let runError: string | undefined;
    const restorePrev = () => {
      if (prevAnswer) setTurns((ts) => {
        const last = ts[ts.length - 1];
        if (last?.role !== "assistant" || last.content.trim()) return ts;
        return [...ts.slice(0, -1), { ...prevAnswer, streaming: false, error: runError ?? last.error }];
      });
    };
    setTurns((ts) => {
      const base = regenerate && ts[ts.length - 1]?.role === "assistant" ? ts.slice(0, -1) : ts;
      return regenerate ? [...base, ai] : [...base, blank("user", question), ai];
    });
    if (!regenerate) setQ("");
    const ac = new AbortController();
    abort.current = ac;
    run.current = null;
    try {
      await streamAsk({ question: regenerate ? "" : question, mode, filters: f, provider, confirm_cloud: provider !== "local", conversation_id: conv.current, regenerate }, (e) => {
        if (e.type === "meta") {
          run.current = e.run_id;
          if (e.conversation_id && conv.current !== e.conversation_id) { conv.current = e.conversation_id; onConversation?.(e.conversation_id); }
        }
        patchLast((t) => applyEvent(t, e));
        if (e.type === "error") { runError = e.message; restorePrev(); }
        // Stopped regenerate with nothing streamed: the old answer stays.
        if (e.type === "done" && e.stopped && regenerate && !e.answer.trim()) restorePrev();
      }, ac.signal);
    } catch (x: any) {
      if (x?.name === "AbortError") { patchLast((t) => ({ ...t, streaming: false, stopped: true })); if (regenerate) restorePrev(); }
      else {
        if (regenerate) restorePrev();
        patchLast((t) => ({ ...t, streaming: false, error: x.message }));
        // Refused before anything was saved (e.g. cloud not allowed): drop the empty turn.
        if (!regenerate) setTurns((ts) => (ts.length >= 2 && !ts[ts.length - 1].content ? ts.slice(0, -2) : ts));
        if (!regenerate) setQ(question);
        setErr(x.message);
      }
    } finally {
      patchLast((t) => (t.streaming ? { ...t, streaming: false } : t));
      setBusy(false); abort.current = null; run.current = null;
      if (conv.current) onConversation?.(conv.current);
    }
  };

  function stop() {
    const r = run.current;
    if (r) api.askCancel(r).catch(() => abort.current?.abort());
    else abort.current?.abort();
    // If the server does not end the stream quickly, close it (that cancels too).
    const ac = abort.current;
    setTimeout(() => ac?.abort(), 2000);
  }

  const cite = (t: Turn) => (n: number) => {
    const s = t.sources.find((x) => x.n === n);
    if (!s) return;
    if (s.kind === "summary" && s.level && s.period) onOpenSummary(s.channel_id, s.level, s.period);
    else if (s.anchor_rowid) onJump(s.anchor_rowid, s.channel_id);
  };

  const feedback = async (t: Turn, v: number) => {
    if (!t.id) return;
    const nv = t.feedback === v ? 0 : v;
    setTurns((ts) => ts.map((x) => (x.key === t.key ? { ...x, feedback: nv } : x)));
    api.feedback(t.id, nv).catch(() => {});
  };

  const chName = (id: string) => { for (const g of guilds) for (const c of g.channels) if (c.id === id) return c.name; return id; };
  const scope: string[] = [];
  if (f.channel) scope.push(`#${chName(f.channel)}`);
  if (f.author) scope.push("one person");
  if (f.from) scope.push(`since ${fmtDate(f.from)}`);
  if (f.to) scope.push(`until ${fmtDate(f.to - 86400000)}`);
  const lastAi = [...turns].reverse().find((t) => t.role === "assistant");
  const empty = !turns.length;

  return (
    <div className="ask">
      {modal}
      <div className="ask-scroll" ref={scroller} onScroll={(e) => { const el = e.currentTarget; stick.current = el.scrollHeight - el.scrollTop - el.clientHeight < 80; }}>
        <div className="ask-col">
          {empty && (
            <div className="ask-empty">
              <h2>Ask about your chats</h2>
              <div className="muted">Fast answers from one search. Smart researches step by step: searches, summaries, counts.</div>
              <div className="chips">{PRESETS.map((p) => <button key={p} type="button" className="chip" onClick={() => send(p)}>{p}</button>)}</div>
            </div>
          )}
          {turns.map((t) => t.role === "user" ? (
            <div key={t.key} className="turn-user"><div className="bubble">{t.content}</div></div>
          ) : (
            <div key={t.key} className="turn-ai" data-testid="answer">
              {(t.mode === "smart" || t.steps.length > 1 || t.thinking) && <ThinkingBlock t={t} />}
              {t.warnings.map((w, i) => <div key={i} className="warn small">{w}</div>)}
              {t.content ? (
                <div className="answer-text"><Markdown text={t.content} ctx={{ ...md, onCite: cite(t) }} />{t.streaming && <span className="caret" aria-hidden />}</div>
              ) : t.streaming ? (
                <div className="faint small">{t.mode === "smart" ? "Researching…" : "Searching your chats…"}</div>
              ) : null}
              {t.error && <div className="error" style={{ margin: "8px 0" }}>{t.error}</div>}
              {!t.streaming && <SourceChips sources={t.sources} onCite={cite(t)} />}
              {!t.streaming && (t.content || t.stopped) && (
                <div className="ai-actions">
                  <CopyButton text={t.content} />
                  {t === lastAi && <button type="button" title="Regenerate" aria-label="Regenerate" disabled={busy} onClick={() => send("", true)}><RotateCcw {...I} /></button>}
                  <button type="button" title="Good answer" aria-label="Good answer" aria-pressed={t.feedback === 1} className={t.feedback === 1 ? "on" : ""} disabled={!t.id} onClick={() => feedback(t, 1)}><ThumbsUp {...I} /></button>
                  <button type="button" title="Bad answer" aria-label="Bad answer" aria-pressed={t.feedback === -1} className={t.feedback === -1 ? "on" : ""} disabled={!t.id} onClick={() => feedback(t, -1)}><ThumbsDown {...I} /></button>
                  <span className="meta num">
                    {t.mode === "smart" ? "Smart" : "Fast"}{t.provider ? ` · ${t.left ? t.provider : t.provider.replace(/^local:/, "local ")}` : ""}{t.elapsed ? ` · ${(t.elapsed / 1000).toFixed(1)} s` : ""}{t.stopped ? " · stopped" : ""}
                  </span>
                </div>
              )}
            </div>
          ))}
        </div>
      </div>
      <div className="composer-wrap">
        <div className="composer-col" style={{ position: "relative" }}>
          {err && !turns.length && <div className="error" style={{ margin: "0 0 8px" }}>{err}</div>}
          <CloudWarning provider={provider} />
          {pop && (
            <div className="filter-pop" role="dialog" aria-label="Ask filters">
              <div className="row" style={{ marginTop: 0 }}><b className="grow">Answer from</b><button type="button" className="icon-btn" aria-label="Close filters" onClick={() => setPop(false)}><X {...I} /></button></div>
              <div className="scope-row" role="group" aria-label="Ask scope">
                {openChannel && (
                  <button type="button" className={`chip ${f.channel === openChannel.id ? "active" : ""}`} onClick={() => setF({ ...f, channel: openChannel.id })}>
                    {openChannel.dm ? "@" : "#"}{openChannel.name} (this chat)
                  </button>
                )}
                <button type="button" className={`chip ${!f.channel ? "active" : ""}`} onClick={() => setF({ ...f, channel: undefined })}>All chats</button>
              </div>
              <FilterBar guilds={guilds} value={f} onChange={setF} />
              <div className="row"><span className="muted small">Model</span><ProviderSelect cloud={cloud} value={provider} onChange={setProvider} /><Badge provider={provider} /></div>
            </div>
          )}
          <p className="disclaimer">{provider === "local" ? "Answers are drafted from your imported chats on this machine and can be wrong. Check the cited messages." : "Cloud answers send the matching text from opted-in chats to the provider. Check the cited messages."}</p>
          <form className="composer" onSubmit={(e) => { e.preventDefault(); send(q); }}>
            {scope.length > 0 && (
              <div className="composer-chips">
                {scope.map((s) => <span key={s} className="chip active">{s}</span>)}
                <button type="button" className="chip" onClick={() => setF({})}>Clear</button>
              </div>
            )}
            <textarea ref={ta} rows={1} value={q} placeholder={empty ? "Ask a question about your chats…" : "Ask a follow-up…"} aria-label="Question"
              onChange={(e) => { setQ(e.target.value); e.target.style.height = "auto"; e.target.style.height = `${Math.min(200, e.target.scrollHeight)}px`; }}
              onKeyDown={(e) => { if (e.key === "Enter" && !e.shiftKey && !e.nativeEvent.isComposing) { e.preventDefault(); send(q); } }} />
            <div className="composer-bar">
              <button type="button" className={`icon-btn ${pop || scope.length ? "active" : ""}`} title="Filter by chat, person or dates" aria-label="Filters" aria-expanded={pop} onClick={() => setPop(!pop)}><SlidersHorizontal {...I} /></button>
              <Badge provider={provider} />
              <span className="grow" />
              <div className="seg" role="radiogroup" aria-label="Answer mode">
                <button type="button" role="radio" aria-checked={mode === "fast"} className={mode === "fast" ? "on" : ""} onClick={() => setMode("fast")} title="One search, quick answer">Fast</button>
                <button type="button" role="radio" aria-checked={mode === "smart"} className={mode === "smart" ? "on" : ""} onClick={() => setMode("smart")} title="Researches step by step with a bigger model">Smart</button>
              </div>
              {busy ? (
                <button type="button" className="send stop" aria-label="Stop" title="Stop (Esc)" onClick={stop}><Square size={14} strokeWidth={1.5} fill="currentColor" /></button>
              ) : (
                <button type="submit" className="send" aria-label="Send" title="Send (Enter)" disabled={!q.trim()}><ArrowUp {...I} /></button>
              )}
            </div>
          </form>
        </div>
      </div>
    </div>
  );
}
