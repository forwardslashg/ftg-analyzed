// Discord-flavoured markdown -> React nodes. No HTML strings are ever built,
// so React escapes everything; links are limited to http(s).
import type { ReactNode } from "react";

export type MdCtx = {
  mention?: (id: string) => string | undefined;
  channel?: (id: string) => string | undefined;
  onCite?: (n: number) => void;
  /** Render custom emoji <:name:id> as an image only when a local file exists. */
  emojiUrl?: (id: string, animated: boolean) => string | undefined;
};

const citeBtn = (label: string, n: number, ctx: MdCtx, key: string) => (
  <button key={key} className="cite cite-num" onClick={() => ctx.onCite!(n)}>{label}</button>
);

/// "[2]", "[1, 2]" or "[1-3]" keep their original text; each written number
/// is its own clickable citation button. Inside a range "[a-b]" the dash is
/// a <details> toggle that reveals the middle numbers (2 … b-1), each
/// clickable too, so "[1-3]" can reach source 2 without changing the text.
function citationButtons(t: string, ctx: MdCtx, key: string): ReactNode[] {
  if (!ctx.onCite) return [t];
  const inner = t.slice(1, -1);
  const toks = inner.match(/\d+|[^\d]+/g) ?? [];
  const parts: ReactNode[] = ["["];
  let i = 0;
  let k = 0;
  while (i < toks.length) {
    const tok = toks[i];
    if (/^\d+$/.test(tok)) {
      const sep = toks[i + 1] ?? "";
      const endTok = toks[i + 2];
      if (/^\s*[-–]\s*$/.test(sep) && endTok && /^\d+$/.test(endTok)) {
        const a = Number(tok), b = Number(endTok);
        parts.push(citeBtn(tok, a, ctx, `${key}-${k++}`));
        const middle: ReactNode[] = [];
        if (b > a + 1 && b - a < 50) {
          for (let n = a + 1; n < b; n++) {
            if (middle.length) middle.push(", ");
            middle.push(citeBtn(String(n), n, ctx, `${key}-${k++}`));
          }
        }
        if (middle.length) {
          parts.push(
            <details key={`${key}-${k++}`} className="cite-range">
              <summary title="Show the sources in this range">{sep}</summary>
              <span className="cite-range-more">{middle}</span>
            </details>,
          );
        } else {
          parts.push(sep);
        }
        parts.push(citeBtn(endTok, b, ctx, `${key}-${k++}`));
        i += 3;
        continue;
      }
      parts.push(citeBtn(tok, Number(tok), ctx, `${key}-${k++}`));
    } else {
      parts.push(tok);
    }
    i += 1;
  }
  parts.push("]");
  return [<span key={key} className="cite-group">{parts}</span>];
}

const safeHref = (u: string) => (/^https?:\/\//i.test(u) ? u : undefined);

function inline(text: string, ctx: MdCtx, key: string): ReactNode[] {
  const out: ReactNode[] = [];
  // Order matters: code first, then the rest.
  const re =
    /(`[^`\n]+`)|(\*\*[^*\n]+\*\*)|(__[^_\n]+__)|(\*[^*\n]+\*)|(_[^_\n]+_)|(~~[^~\n]+~~)|(\|\|[^|\n]+\|\|)|(<a?:\w+:\d+>)|(<@!?&?\d+>)|(<#\d+>)|(@everyone|@here)|(\[\d+(?:\s*[,\-–]\s*\d+)*\])|(\[[^\]\n]+\]\(https?:\/\/[^)\s]+\))|(https?:\/\/[^\s<]+[^\s<.,;:!?)\]'"])/g;
  let last = 0;
  let m: RegExpExecArray | null;
  let i = 0;
  while ((m = re.exec(text))) {
    if (m.index > last) out.push(text.slice(last, m.index));
    const t = m[0];
    const k = `${key}-${i++}`;
    if (m[1]) out.push(<code key={k} className="md-code">{t.slice(1, -1)}</code>);
    else if (m[2]) out.push(<strong key={k}>{inline(t.slice(2, -2), ctx, k)}</strong>);
    else if (m[3]) out.push(<u key={k}>{inline(t.slice(2, -2), ctx, k)}</u>);
    else if (m[4] || m[5]) out.push(<em key={k}>{inline(t.slice(1, -1), ctx, k)}</em>);
    else if (m[6]) out.push(<s key={k}>{inline(t.slice(2, -2), ctx, k)}</s>);
    else if (m[7]) out.push(<Spoiler key={k}>{inline(t.slice(2, -2), ctx, k)}</Spoiler>);
    else if (m[8]) {
      const em = /^<(a?):(\w+):(\d+)>$/.exec(t)!;
      const url = ctx.emojiUrl?.(em[3], em[1] === "a");
      out.push(url
        ? <img key={k} className="md-emoji-img" src={url} alt={`:${em[2]}:`} title={`:${em[2]}:`} loading="lazy" />
        : <span key={k} className="md-emoji" title="Custom emoji (image not stored locally)">:{em[2]}:</span>);
    }
    else if (m[9]) {
      const id = t.replace(/[<@!>]/g, "");
      const role = t.startsWith("<@&");
      out.push(<span key={k} className="md-mention">@{ctx.mention?.(id) ?? (role ? "role" : "unknown-user")}</span>);
    } else if (m[10]) {
      const id = t.replace(/[<#>]/g, "");
      out.push(<span key={k} className="md-mention">#{ctx.channel?.(id) ?? "unknown-channel"}</span>);
    } else if (m[11]) out.push(<span key={k} className="md-mention">{t}</span>);
    else if (m[12]) {
      out.push(...citationButtons(t, ctx, k));
    } else if (m[13]) {
      const mm = /^\[([^\]]+)\]\((.+)\)$/.exec(t)!;
      const href = safeHref(mm[2]);
      out.push(href ? <a key={k} href={href} target="_blank" rel="noreferrer noopener">{mm[1]}</a> : mm[1]);
    } else if (m[14]) {
      const href = safeHref(t);
      out.push(href ? <a key={k} href={href} target="_blank" rel="noreferrer noopener">{t}</a> : t);
    }
    last = m.index + t.length;
  }
  if (last < text.length) out.push(text.slice(last));
  return out;
}

import { useState } from "react";
function Spoiler({ children }: { children: ReactNode }) {
  const [open, setOpen] = useState(false);
  return <span className={open ? "md-spoiler open" : "md-spoiler"} onClick={() => setOpen(true)}>{children}</span>;
}

export function Markdown({ text, ctx = {} }: { text: string; ctx?: MdCtx }) {
  const blocks: ReactNode[] = [];
  const parts = text.split(/```/);
  parts.forEach((part, i) => {
    if (i % 2 === 1) {
      const nl = part.indexOf("\n");
      const lang = nl > 0 && /^[\w+-]{1,20}$/.test(part.slice(0, nl)) ? part.slice(0, nl) : "";
      const body = lang ? part.slice(nl + 1) : part;
      blocks.push(<pre key={i} className="md-pre" data-lang={lang}><code>{body.replace(/\n$/, "")}</code></pre>);
    } else {
      const lines = part.split("\n");
      lines.forEach((line, j) => {
        const k = `${i}-${j}`;
        if (/^#{1,3} /.test(line)) {
          const lvl = line.indexOf(" ");
          blocks.push(<div key={k} className={`md-h md-h${lvl}`}>{inline(line.slice(lvl + 1), ctx, k)}</div>);
        } else if (/^> /.test(line)) {
          blocks.push(<div key={k} className="md-quote">{inline(line.slice(2), ctx, k)}</div>);
        } else if (/^\s*[-*] /.test(line)) {
          blocks.push(<div key={k} className="md-li">• {inline(line.replace(/^\s*[-*] /, ""), ctx, k)}</div>);
        } else if (line.length) {
          blocks.push(<div key={k} className="md-line">{inline(line, ctx, k)}</div>);
        } else if (j > 0 && j < lines.length - 1) {
          blocks.push(<div key={k} className="md-gap" />);
        }
      });
    }
  });
  return <div className="md">{blocks}</div>;
}
