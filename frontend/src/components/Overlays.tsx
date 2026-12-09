import { useEffect, useMemo, useRef, useState } from "react";
import { AtSign, BarChart3, CornerDownLeft, FileText, Hash, MessageSquare, MessagesSquare, Search, ArrowUp, ArrowDown } from "lucide-react";
import type { Guild } from "../api";

export const isMac = typeof navigator !== "undefined" && /Mac|iPhone|iPad/.test(navigator.platform || navigator.userAgent || "");
export const MOD = isMac ? "⌘" : "Ctrl";

export function Keys({ keys }: { keys: string[] }) {
  return <>{keys.map((k, i) => <kbd key={i}>{k}</kbd>)}</>;
}

export type SwitchItem =
  | { kind: "channel"; id: string; name: string; guild: string; gid: string; dm: boolean; count: number }
  | { kind: "tab"; tab: string; label: string };

const TAB_ITEMS: SwitchItem[] = [
  { kind: "tab", tab: "chat", label: "Chat" },
  { kind: "tab", tab: "search", label: "Search" },
  { kind: "tab", tab: "analysis", label: "Ask" },
  { kind: "tab", tab: "summaries", label: "Summaries" },
  { kind: "tab", tab: "stats", label: "Stats" },
];

/** Subsequence match with a score: earlier and contiguous hits rank higher. */
export function fuzzyScore(q: string, text: string): number {
  const a = q.toLowerCase().replace(/^[#@]/, ""), b = text.toLowerCase();
  if (!a) return 1;
  const i = b.indexOf(a);
  if (i >= 0) return 100 - i + (i === 0 ? 50 : 0);
  let j = 0, score = 0, last = -2;
  for (const ch of a) {
    const k = b.indexOf(ch, j);
    if (k < 0) return 0;
    score += k === last + 1 ? 3 : 1;
    last = k; j = k + 1;
  }
  return score;
}

export function switcherItems(guilds: Guild[], q: string): SwitchItem[] {
  const chans: SwitchItem[] = guilds.flatMap((g) => g.channels.map((c) => ({ kind: "channel" as const, id: c.id, name: c.name, guild: g.name, gid: g.id, dm: g.id === "0", count: c.message_count })));
  const all = [...chans, ...TAB_ITEMS];
  if (!q.trim()) return [...chans.slice().sort((a: any, b: any) => b.count - a.count).slice(0, 8), ...TAB_ITEMS];
  return all
    .map((it) => ({ it, s: it.kind === "channel" ? Math.max(fuzzyScore(q, it.name), fuzzyScore(q, `${it.guild} ${it.name}`) * 0.8) : fuzzyScore(q, it.label) * 0.9 }))
    .filter((x) => x.s > 0)
    .sort((a, b) => b.s - a.s)
    .slice(0, 12)
    .map((x) => x.it);
}

const tabIcon = (t: string) => ({ chat: MessageSquare, search: Search, analysis: MessagesSquare, summaries: FileText, stats: BarChart3 } as any)[t] ?? Hash;

export function QuickSwitcher({ guilds, onPick, onClose }: { guilds: Guild[]; onPick: (it: SwitchItem) => void; onClose: () => void }) {
  const [q, setQ] = useState("");
  const [sel, setSel] = useState(0);
  const input = useRef<HTMLInputElement>(null);
  const items = useMemo(() => switcherItems(guilds, q), [guilds, q]);
  useEffect(() => { input.current?.focus(); }, []);
  useEffect(() => setSel(0), [q]);
  const key = (e: React.KeyboardEvent) => {
    if (e.key === "ArrowDown") { e.preventDefault(); setSel((s) => Math.min(items.length - 1, s + 1)); }
    else if (e.key === "ArrowUp") { e.preventDefault(); setSel((s) => Math.max(0, s - 1)); }
    else if (e.key === "Enter") { e.preventDefault(); if (items[sel]) onPick(items[sel]); }
    else if (e.key === "Escape") { e.preventDefault(); onClose(); }
  };
  return (
    <div className="overlay" onMouseDown={(e) => { if (e.target === e.currentTarget) onClose(); }}>
      <div className="palette" role="dialog" aria-modal="true" aria-label="Quick switcher">
        <div className="palette-input">
          <Search size={16} strokeWidth={1.5} aria-hidden />
          <input ref={input} value={q} onChange={(e) => setQ(e.target.value)} onKeyDown={key} placeholder="Where to? Type a chat or a view" aria-label="Jump to a chat or view" />
        </div>
        <ul role="listbox">
          {items.map((it, i) => {
            const Icon = it.kind === "channel" ? (it.dm ? AtSign : Hash) : tabIcon(it.tab);
            return (
              <li key={it.kind === "channel" ? `c${it.id}` : `t${it.tab}`} role="option" aria-selected={i === sel}>
                <button type="button" className={i === sel ? "sel" : ""} onMouseEnter={() => setSel(i)} onClick={() => onPick(it)}>
                  <Icon size={16} strokeWidth={1.5} aria-hidden />
                  <span className="grow">{it.kind === "channel" ? it.name : it.label}</span>
                  <span className="faint small">{it.kind === "channel" ? it.guild : "View"}</span>
                </button>
              </li>
            );
          })}
          {!items.length && <li className="faint small" style={{ padding: 10 }}>No chat matches</li>}
        </ul>
        <div className="palette-foot">
          <span><kbd><ArrowUp size={12} strokeWidth={1.5} /></kbd><kbd><ArrowDown size={12} strokeWidth={1.5} /></kbd> move</span>
          <span><kbd><CornerDownLeft size={12} strokeWidth={1.5} /></kbd> open</span>
          <span><kbd>Esc</kbd> close</span>
        </div>
      </div>
    </div>
  );
}

export const SHORTCUTS: [string, string[]][] = [
  ["Jump to a chat or view", [MOD, "K"]],
  ["Search messages", ["/"]],
  ["Previous or next chat", ["Alt", "↑ ↓"]],
  ["Send a question (Ask)", ["Enter"]],
  ["New line in a question", ["Shift", "Enter"]],
  ["Stop the answer", ["Esc"]],
  ["Close a dialog", ["Esc"]],
  ["Show these shortcuts", ["?"]],
];

export function ShortcutHelp({ onClose }: { onClose: () => void }) {
  const ref = useRef<HTMLDivElement>(null);
  useEffect(() => { ref.current?.focus(); }, []);
  return (
    <div className="overlay" onMouseDown={(e) => { if (e.target === e.currentTarget) onClose(); }}>
      <div className="shortcuts" role="dialog" aria-modal="true" aria-label="Keyboard shortcuts" tabIndex={-1} ref={ref} onKeyDown={(e) => { if (e.key === "Escape") onClose(); }}>
        <div className="row" style={{ margin: 0 }}><h3 className="grow">Keyboard shortcuts</h3><kbd>Esc</kbd></div>
        <dl>
          {SHORTCUTS.map(([what, keys]) => (
            <div key={what} style={{ display: "contents" }}><dt>{what}</dt><dd><Keys keys={keys} /></dd></div>
          ))}
        </dl>
      </div>
    </div>
  );
}

/** True when a key press is typing into a field (shortcuts like / and ? stay out of the way). */
export function typing(e: KeyboardEvent): boolean {
  const t = e.target as HTMLElement | null;
  if (!t) return false;
  const tag = t.tagName;
  return tag === "INPUT" || tag === "TEXTAREA" || tag === "SELECT" || t.isContentEditable;
}
