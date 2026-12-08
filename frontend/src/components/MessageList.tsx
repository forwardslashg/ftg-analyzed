import { useCallback, useEffect, useLayoutEffect, useRef, useState } from "react";
import { api, displayName, fmtDayHeader, fmtDiscord, fmtFull, fmtTime, type Message } from "../api";
import { Markdown } from "../markdown";
import { useMdCtx } from "../mdctx";

const GROUP_MS = 7 * 60 * 1000;

/** Discord default avatar colours, indexed by (user_id >> 22) % 6. */
export const DISCORD_DEFAULT_AVATARS = ["#5865F2", "#747F8D", "#57F287", "#FEE75C", "#ED4245", "#EB459E"];

export function defaultAvatarColor(userId: string): string {
  try {
    return DISCORD_DEFAULT_AVATARS[Number((BigInt(userId) >> 22n) % 6n)];
  } catch {
    let h = 0;
    for (const c of userId) h = (h * 31 + c.charCodeAt(0)) >>> 0;
    return DISCORD_DEFAULT_AVATARS[h % 6];
  }
}

export function Avatar({ name, url, color, userId, loadRemote, size = 40 }: { name: string; url?: string | null; color?: string | null; userId?: string; loadRemote: boolean; size?: number }) {
  const [broken, setBroken] = useState(false);
  // Discord's own default avatars (cdn .../embed/avatars/N.png) are just a
  // coloured circle; draw that locally instead of fetching it.
  const def = url ? /\/embed\/avatars\/([0-5])\.png/.exec(url) : null;
  const isDefault = !!def;
  if (loadRemote && url && !isDefault && !broken) return <img className="avatar" src={url} width={size} height={size} alt="" referrerPolicy="no-referrer" onError={() => setBroken(true)} />;
  let h = 0;
  for (const c of name) h = (h * 31 + c.charCodeAt(0)) >>> 0;
  // Prefer the default-avatar index the export recorded (Discord's own choice
  // for that user); otherwise Discord's rule (user_id >> 22) % 6.
  const bg = def ? DISCORD_DEFAULT_AVATARS[Number(def[1])] : userId ? defaultAvatarColor(userId) : color && /^#[0-9a-f]{6}$/i.test(color) ? color : DISCORD_DEFAULT_AVATARS[h % 6];
  return <div className="avatar avatar-fallback" style={{ width: size, height: size, background: bg }}>{(name[0] || "?").toUpperCase()}</div>;
}

function Attachment({ a, m, idx, loadRemote }: { a: any; m: Message; idx: number; loadRemote: boolean }) {
  const name: string = String(a.fileName || "file");
  const isImg = /\.(png|jpe?g|gif|webp)$/i.test(name);
  if (isImg && a.localPath) return <img className="att-img" src={`/api/media/${m.rowid}/${idx}`} alt={name} loading="lazy" />;
  if (isImg && loadRemote && /^https:\/\//.test(String(a.url))) return <img className="att-img" src={a.url} alt={name} loading="lazy" referrerPolicy="no-referrer" />;
  const kb = a.fileSizeBytes ? ` · ${Math.round(a.fileSizeBytes / 1024)} KB` : "";
  return (
    <div className="att-file" title={loadRemote ? "" : "Remote media is not loaded (privacy). Enable media.load_remote to show it."}>
      📎 <span>{name}</span><span className="muted">{kb}{!a.localPath && !loadRemote ? " · not loaded" : ""}</span>
    </div>
  );
}

function Embed({ e }: { e: any }) {
  const ctx = useMdCtx();
  const color = typeof e.color === "string" && /^#[0-9a-f]{6}$/i.test(e.color) ? e.color : "#4e5058";
  const href = typeof e.url === "string" && /^https?:\/\//.test(e.url) ? e.url : undefined;
  return (
    <div className="embed" style={{ borderLeftColor: color }}>
      {e.author?.name && <div className="embed-author">{String(e.author.name)}</div>}
      {e.title && (href ? <a className="embed-title" href={href} target="_blank" rel="noreferrer noopener">{String(e.title)}</a> : <div className="embed-title">{String(e.title)}</div>)}
      {e.description && <div className="embed-desc"><Markdown text={String(e.description)} ctx={ctx} /></div>}
      {Array.isArray(e.fields) && e.fields.map((f: any, i: number) => (
        <div key={i} className="embed-field"><b>{String(f.name ?? "")}</b><div>{String(f.value ?? "")}</div></div>
      ))}
      {e.images?.length || e.thumbnail ? <div className="muted small">[embed image not loaded]</div> : null}
    </div>
  );
}

export function MessageRow({ m, grouped, highlight, loadRemote, onJump }: { m: Message; grouped: boolean; highlight?: boolean; loadRemote: boolean; onJump?: (rowid: number) => void }) {
  const name = displayName(m.author);
  const ctx = useMdCtx();
  return (
    <div className={`msg ${grouped ? "grouped" : ""} ${highlight ? "highlight" : ""}`} id={`m-${m.rowid}`} data-rowid={m.rowid}>
      {m.reply_to && (
        <div className="reply-bar" onClick={() => onJump?.(m.reply_to!.rowid)}>
          <span className="reply-curve" /> <b>@{m.reply_to.author_name}</b> <span className="muted reply-preview"><Markdown text={m.reply_to.content.slice(0, 120) || "(attachment)"} ctx={ctx} /></span>
        </div>
      )}
      <div className="msg-toolbar" role="toolbar" aria-label="Message actions">
        <button type="button" title="Copy text" onClick={() => navigator.clipboard?.writeText(m.content).catch(() => {})}>⧉</button>
        {onJump && <button type="button" title="Jump to message" onClick={() => onJump(m.rowid)}>↪</button>}
      </div>
      <div className="msg-main">
        <div className="msg-gutter">
          {grouped ? <span className="hover-time" title={fmtFull(m.ts)}>{fmtTime(m.ts)}</span> : <Avatar name={name} url={m.author.avatar_url} userId={m.author.id} loadRemote={loadRemote} />}
        </div>
        <div className="msg-body">
          {!grouped && (
            <div className="msg-head">
              <span className="author" style={{ color: m.author.color && /^#[0-9a-f]{6}$/i.test(m.author.color) ? m.author.color : undefined }}>{name}</span>
              {m.author.is_bot && <span className="bot-tag">BOT</span>}
              <span className="ts" title={fmtFull(m.ts)}>{fmtDiscord(m.ts)}</span>
              {m.is_pinned && <span className="pin" title="Pinned">📌</span>}
            </div>
          )}
          {m.content && <div className="content"><Markdown text={m.content} ctx={ctx} />{m.ts_edited ? <span className="edited" title={fmtFull(m.ts_edited)}> (edited)</span> : null}</div>}
          {!m.content && m.kind && !["Default", "Reply"].includes(m.kind) && <div className="system muted">{m.kind}</div>}
          {m.attachments.map((a, i) => <Attachment key={i} a={a} m={m} idx={i} loadRemote={loadRemote} />)}
          {m.embeds.map((e, i) => <Embed key={i} e={e} />)}
          {m.stickers.length > 0 && <div className="muted small">[sticker: {m.stickers.map((s: any) => String(s.name ?? "")).join(", ")}]</div>}
          {m.reactions.length > 0 && (
            <div className="reactions">
              {m.reactions.map((r: any, i: number) => (
                <span key={i} className="reaction" title={String(r.emoji?.name ?? "")}>{r.emoji?.id ? <span className="md-emoji" title="Custom emoji (image not stored locally)">:{String(r.emoji?.name ?? "")}:</span> : String(r.emoji?.name ?? "")} <b>{Number(r.count) || 0}</b></span>
              ))}
            </div>
          )}
        </div>
      </div>
    </div>
  );
}

export function groupedFlags(ms: Message[]): boolean[] {
  return ms.map((m, i) => {
    const p = ms[i - 1];
    return !!p && p.author.id === m.author.id && !m.reply_to && m.ts - p.ts < GROUP_MS && new Date(p.ts).toDateString() === new Date(m.ts).toDateString();
  });
}

export function MessageList({ channelId, jumpTo, loadRemote, onJump }: { channelId: string; jumpTo?: number | null; loadRemote: boolean; onJump: (rowid: number) => void }) {
  const [msgs, setMsgs] = useState<Message[]>([]);
  const [loading, setLoading] = useState(false);
  const [atStart, setAtStart] = useState(false);
  const [atEnd, setAtEnd] = useState(true);
  const [err, setErr] = useState<string | null>(null);
  const box = useRef<HTMLDivElement>(null);
  const keep = useRef<{ h: number; top: number } | null>(null);

  useEffect(() => {
    let dead = false;
    setMsgs([]); setErr(null); setAtStart(false);
    const q = jumpTo ? { around: jumpTo, limit: 100 } : { limit: 100 };
    api.messages(channelId, q).then((m) => {
      if (dead) return;
      setMsgs(m); setAtStart(m.length < (jumpTo ? 50 : 100)); setAtEnd(!jumpTo);
      requestAnimationFrame(() => {
        const el = jumpTo ? document.getElementById(`m-${jumpTo}`) : null;
        if (el) el.scrollIntoView({ block: "center" });
        else if (box.current) box.current.scrollTop = box.current.scrollHeight;
      });
    }).catch((e) => setErr(String(e.message || e)));
    return () => { dead = true; };
  }, [channelId, jumpTo]);

  const loadOlder = useCallback(async () => {
    if (loading || atStart || !msgs.length) return;
    setLoading(true);
    const first = msgs[0];
    const older = await api.messages(channelId, { before_ts: first.ts, before_rowid: first.rowid, limit: 100 });
    if (box.current) keep.current = { h: box.current.scrollHeight, top: box.current.scrollTop };
    setMsgs((cur) => [...older, ...cur]);
    setAtStart(older.length < 100);
    setLoading(false);
  }, [loading, atStart, msgs, channelId]);

  const loadNewer = useCallback(async () => {
    if (loading || atEnd || !msgs.length) return;
    setLoading(true);
    const last = msgs[msgs.length - 1];
    const newer = await api.messages(channelId, { after_ts: last.ts, after_rowid: last.rowid, limit: 100 });
    setMsgs((cur) => [...cur, ...newer]);
    setAtEnd(newer.length < 100);
    setLoading(false);
  }, [loading, atEnd, msgs, channelId]);

  useLayoutEffect(() => {
    if (keep.current && box.current) {
      box.current.scrollTop = box.current.scrollHeight - keep.current.h + keep.current.top;
      keep.current = null;
    }
  }, [msgs]);

  const onScroll = () => {
    const el = box.current;
    if (!el) return;
    if (el.scrollTop < 200) loadOlder();
    if (el.scrollHeight - el.scrollTop - el.clientHeight < 200) loadNewer();
  };

  const flags = groupedFlags(msgs);
  let lastDay = "";
  return (
    <div className="messages" ref={box} onScroll={onScroll}>
      {err && <div className="error">{err}</div>}
      {atStart && msgs.length > 0 && <div className="channel-start">This is the start of the exported history.</div>}
      {loading && <div className="muted center">Loading…</div>}
      {msgs.map((m, i) => {
        const day = new Date(m.ts).toDateString();
        const divider = day !== lastDay;
        lastDay = day;
        return (
          <div key={m.rowid}>
            {divider && <div className="day-divider"><span>{fmtDayHeader(m.ts)}</span></div>}
            <MessageRow m={m} grouped={flags[i] && !divider} highlight={m.rowid === jumpTo} loadRemote={loadRemote} onJump={onJump} />
          </div>
        );
      })}
      {!msgs.length && !err && <div className="muted center">No messages.</div>}
    </div>
  );
}
