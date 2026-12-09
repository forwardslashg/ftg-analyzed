import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { AtSign, BarChart3, CalendarDays, Cloud, FileText, Hash, Keyboard, MessageSquare, MessagesSquare, Search, Settings, Users } from "lucide-react";
import { api, dayStartMs, type CloudStatus, type Conversation, type Filters, type Guild, type Health } from "./api";
import { AskHistory, AskPanel } from "./components/AskPanel";
import { Avatar, MessageList, type DateTarget, type JumpTarget } from "./components/MessageList";
import { SearchPanel } from "./components/SearchPanel";
import { SettingsPanel } from "./components/SettingsPanel";
import { StatsPanel } from "./components/StatsPanel";
import { SummariesPanel } from "./components/SummariesPanel";
import { MdCtxProvider } from "./mdctx";
import { MemberList } from "./components/MemberList";
import { MOD, QuickSwitcher, ShortcutHelp, typing, type SwitchItem } from "./components/Overlays";

/// Keep tab panels mounted (hidden) so their state (Ask answer, date filters,
/// search results) survives switching tabs.
function KeepMounted({ show, children }: { show: boolean; children: React.ReactNode }) {
  return <div className="tab-pane" hidden={!show} style={show ? { display: "contents" } : undefined}>{children}</div>;
}

type Tab = "chat" | "search" | "analysis" | "summaries" | "stats";
const TABS: [Tab, string, typeof Hash][] = [["chat", "Chat", MessageSquare], ["search", "Search", Search], ["analysis", "Ask", MessagesSquare], ["summaries", "Summaries", FileText], ["stats", "Stats", BarChart3]];
const I = { size: 16, strokeWidth: 1.5 } as const;

export default function App() {
  const [guilds, setGuilds] = useState<Guild[]>([]);
  const [health, setHealth] = useState<Health | null>(null);
  const [cloud, setCloud] = useState<CloudStatus | null>(null);
  const [gid, setGid] = useState<string | null>(null);
  const [cid, setCidState] = useState<string | null>(null);
  const initialTab = (location.hash.match(/tab=(\w+)/)?.[1] ?? "chat") as Tab;
  const [tab, setTabState] = useState<Tab>(TABS.some(([t]) => t === initialTab) ? initialTab : "chat");
  const setTab = (t: Tab) => { setTabState(t); history.replaceState(null, "", `#tab=${t}`); };
  const [jump, setJump] = useState<JumpTarget | null>(null);
  const [jumpDate, setJumpDate] = useState<DateTarget | null>(null);
  const nonce = useRef(0);
  const [openSum, setOpenSum] = useState<{ level: string; period: string; n: number } | null>(null);
  const [settings, setSettings] = useState(false);
  const [switcher, setSwitcher] = useState(false);
  const [help, setHelp] = useState(false);
  const [searchFocus, setSearchFocus] = useState(0);
  const [convs, setConvs] = useState<Conversation[]>([]);
  const [conv, setConv] = useState<number | null>(null);
  const [newChat, setNewChat] = useState(0);
  const [membersOpen, setMembersOpen] = useState(() => { try { return localStorage.getItem("da.members") !== "0"; } catch { return true; } });
  const toggleMembers = () => setMembersOpen((v) => { try { localStorage.setItem("da.members", v ? "0" : "1"); } catch { /* ignore */ } return !v; });
  const [err, setErr] = useState<string | null>(null);
  const setCid = (c: string | null) => { setCidState(c); setJumpDate(null); };
  useEffect(() => {
    const label = TABS.find(([t]) => t === tab)?.[1] ?? "";
    document.title = `${label} · Discord Analyzer (local)`;
  }, [tab]);

  const reload = useCallback(() => {
    api.guilds().then((g) => {
      setGuilds(g);
      setGid((cur) => cur && g.some((x) => x.id === cur) ? cur : g[0]?.id ?? null);
    }).catch((e) => setErr(e.message));
    api.health().then(setHealth).catch(() => {});
    api.cloud().then(setCloud).catch(() => {});
  }, []);
  useEffect(reload, [reload]);
  const reloadConvs = useCallback(() => { api.conversations().then((r) => setConvs(r.conversations)).catch(() => {}); }, []);
  useEffect(reloadConvs, [reloadConvs]);

  const guild = guilds.find((g) => g.id === gid);
  const channel = guilds.flatMap((g) => g.channels).find((c) => c.id === cid);
  useEffect(() => {
    if (guild && (!cid || !guild.channels.some((c) => c.id === cid))) setCid(guild.channels[0]?.id ?? null);
  }, [gid, guilds]);

  const loadRemote = !!health?.media.load_remote;
  const filters: Filters = useMemo(() => ({ channel: cid ?? undefined }), [cid]);

  /** Opens the chat that holds `rowid` and scrolls to it, also if that part of the chat is not loaded yet. */
  const jumpTo = useCallback(async (rowid: number, channelId?: string) => {
    let ch = channelId;
    try { if (!ch) ch = (await api.context(rowid)).channel_id; } catch (e: any) { setErr(e.message); return; }
    const g = guilds.find((x) => x.channels.some((c) => c.id === ch));
    if (g) setGid(g.id);
    setCid(ch!);
    setJump({ rowid, n: ++nonce.current });
    setTab("chat");
  }, [guilds]);

  const openChannel = (id: string, g?: string) => {
    if (g) setGid(g);
    setCid(id); setJump(null);
    if (tab !== "chat" && tab !== "summaries" && tab !== "stats") setTab("chat");
  };

  const categories = useMemo(() => {
    const m = new Map<string, NonNullable<typeof guild>["channels"]>();
    for (const c of guild?.channels ?? []) {
      const k = c.category || (guild?.id === "0" ? "Direct messages" : "Channels");
      if (!m.has(k)) m.set(k, []);
      m.get(k)!.push(c);
    }
    return [...m.entries()];
  }, [guild]);

  const pick = (it: SwitchItem) => {
    setSwitcher(false);
    if (it.kind === "channel") { setGid(it.gid); setCid(it.id); setJump(null); setTab("chat"); }
    else setTab(it.tab as Tab);
  };

  // Global shortcuts.
  const kb = useRef({ tab, cid, guild, switcher, help, settings });
  kb.current = { tab, cid, guild, switcher, help, settings };
  useEffect(() => {
    const on = (e: KeyboardEvent) => {
      const s = kb.current;
      if ((e.ctrlKey || e.metaKey) && !e.shiftKey && !e.altKey && e.key.toLowerCase() === "k") {
        e.preventDefault(); setHelp(false); setSwitcher((v) => !v); return;
      }
      if (e.key === "Escape") {
        if (s.switcher) { setSwitcher(false); return; }
        if (s.help) { setHelp(false); return; }
        return;
      }
      if (e.altKey && (e.key === "ArrowUp" || e.key === "ArrowDown") && s.guild) {
        e.preventDefault();
        const list = s.guild.channels;
        const i = list.findIndex((c) => c.id === s.cid);
        const next = list[(i + (e.key === "ArrowDown" ? 1 : -1) + list.length) % list.length];
        if (next) { setCid(next.id); setJump(null); }
        return;
      }
      if (typing(e) || e.ctrlKey || e.metaKey || e.altKey) return;
      if (e.key === "/") { e.preventDefault(); setTab("search"); setSearchFocus((n) => n + 1); }
      else if (e.key === "?") { e.preventDefault(); setSwitcher(false); setHelp((v) => !v); }
    };
    window.addEventListener("keydown", on);
    return () => window.removeEventListener("keydown", on);
  }, []);

  const iso = (ms?: number) => (ms ? new Date(ms - new Date(ms).getTimezoneOffset() * 60000).toISOString().slice(0, 10) : "");
  const dm = guild?.id === "0";
  const ChanIcon = dm ? AtSign : Hash;

  return (
    <MdCtxProvider guilds={guilds}>
    <div className="app">
      <nav className="servers" aria-label="Servers">
        {guilds.map((g) => (
          <button key={g.id} className={`server ${g.id === gid ? "active" : ""}`} title={g.name} aria-label={g.name} onClick={() => { setGid(g.id); setJump(null); }}>
            {g.id === "0" ? <span className="server-dm">DM</span> : <Avatar name={g.name} url={g.icon_url} loadRemote={loadRemote} size={40} />}
          </button>
        ))}
        <div className="servers-spacer" />
        <button className="server" title="Keyboard shortcuts (?)" aria-label="Keyboard shortcuts" onClick={() => setHelp(true)}><Keyboard {...I} /></button>
        <button className="server settings-btn" title="Settings & status" aria-label="Settings & status" onClick={() => setSettings(true)}><Settings {...I} /></button>
      </nav>
      <aside className="channels">
        <div className="guild-name">{tab === "analysis" ? "Ask" : guild?.name ?? "No data yet"}</div>
        <button type="button" className="switcher-btn" onClick={() => setSwitcher(true)} title="Jump to a chat or view">
          <Search {...I} aria-hidden /><span className="grow">Find a chat</span><kbd>{MOD}</kbd><kbd>K</kbd>
        </button>
        {tab === "analysis" ? (
          <AskHistory items={convs} active={conv} onOpen={(id) => setConv(id)} onNew={() => { setConv(null); setNewChat((n) => n + 1); }} onChanged={reloadConvs} onDeleted={(id) => { if (id === conv) setConv(null); reloadConvs(); }} />
        ) : (
          <div className="channel-scroll">
            {categories.map(([cat, chans]) => (
              <div key={cat}>
                <div className="category">{cat}</div>
                {chans.map((c) => (
                  <button key={c.id} className={`channel ${c.id === cid ? "active" : ""}`} onClick={() => openChannel(c.id)}>
                    <span className="hash"><ChanIcon {...I} aria-hidden /></span><span className="name">{c.name}</span>
                    {c.cloud_opt_in && <span className="cloud-dot" title="Opted in to cloud AI"><Cloud size={12} strokeWidth={1.5} /></span>}
                    <span className="count">{c.message_count}</span>
                  </button>
                ))}
              </div>
            ))}
          </div>
        )}
        <div className="status-bar">
          <span className="status" title={health?.ollama.url}><span className={`sdot ${health ? (health.ollama.ok ? "on" : "off") : ""}`} />Ollama</span>
          <span className="status" title={health?.qdrant.url}><span className={`sdot ${health ? (health.qdrant.ok ? "on" : "off") : ""}`} />Qdrant</span>
          <span className="grow" />
          <span className={cloud?.enabled ? "badge badge-cloud" : "badge badge-local"} title="Cloud AI master switch">{cloud?.enabled ? "Cloud allowed" : "Local only"}</span>
        </div>
      </aside>
      <main className="main">
        <header className="topbar">
          <div className="title">
            {tab === "analysis" ? <><MessagesSquare {...I} aria-hidden /> {convs.find((c) => c.id === conv)?.title ?? "New question"}</> : <><span className="hash"><ChanIcon {...I} aria-hidden /></span>{channel?.name ?? "—"}{channel?.topic && <span className="topic">{channel.topic}</span>}</>}
          </div>
          {tab === "chat" && cid && (
            <label className="date-jump" title="Jump to a date in this chat">
              <CalendarDays {...I} aria-hidden />
              <input type="date" aria-label="Jump to date" value={jumpDate ? iso(jumpDate.ts) : ""} onChange={(e) => { const t = dayStartMs(e.target.value); if (t) { setJump(null); setJumpDate({ ts: t, n: ++nonce.current }); } }} />
            </label>
          )}
          <div className="tabs" role="tablist">
            {TABS.map(([t, label, Icon]) => <button key={t} role="tab" aria-selected={tab === t} className={tab === t ? "active" : ""} onClick={() => setTab(t)}><Icon {...I} aria-hidden />{label}</button>)}
          </div>
          {tab === "chat" && cid && (
            <button type="button" className={`icon-btn ${membersOpen ? "active" : ""}`} title={membersOpen ? "Hide member list" : "Show member list"} aria-label="Member list" aria-pressed={membersOpen} onClick={toggleMembers}><Users {...I} /></button>
          )}
        </header>
        {err && <div className="error" role="alert">{err}</div>}
        {!guilds.length && !err && <div className="empty">No chats imported yet. Run <code>./run.sh import /path/to/exports</code>, then reload.</div>}
        <div className="main-body">
        <KeepMounted show={tab === "chat"}>{cid && <MessageList channelId={cid} jump={jump && jump.rowid ? jump : null} jumpDate={jumpDate} loadRemote={loadRemote} onJump={(r) => jumpTo(r, cid)} />}</KeepMounted>
        <KeepMounted show={tab === "search"}><SearchPanel guilds={guilds} initial={{}} loadRemote={loadRemote} onJump={jumpTo} focus={searchFocus} tz={health?.timezone?.name} /></KeepMounted>
        <KeepMounted show={tab === "analysis"}><AskPanel guilds={guilds} initial={filters} openChannel={channel ? { id: channel.id, name: channel.name, dm } : undefined} cloud={cloud} onJump={jumpTo} conversation={conv} newChat={newChat} onConversation={(id) => { setConv(id); reloadConvs(); }} onOpenSummary={(ch, level, period) => { setCid(ch); setOpenSum({ level, period, n: ++nonce.current }); setTab("summaries"); }} active={tab === "analysis"} /></KeepMounted>
        <KeepMounted show={tab === "summaries"}><SummariesPanel channelId={cid ?? undefined} guildId={gid ?? undefined} open={openSum} onJump={jumpTo} /></KeepMounted>
        <KeepMounted show={tab === "stats"}><StatsPanel key={cid} guilds={guilds} initial={filters} cloud={cloud} /></KeepMounted>
        {tab === "chat" && cid && membersOpen && <MemberList channelId={cid} loadRemote={loadRemote} />}
        </div>
      </main>
      {settings && <SettingsPanel health={health} cloud={cloud} channel={channel} onChanged={reload} onClose={() => setSettings(false)} />}
      {switcher && <QuickSwitcher guilds={guilds} onPick={pick} onClose={() => setSwitcher(false)} />}
      {help && <ShortcutHelp onClose={() => setHelp(false)} />}
    </div>
    </MdCtxProvider>
  );
}
