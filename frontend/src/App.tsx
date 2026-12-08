import { useCallback, useEffect, useMemo, useState } from "react";
import { api, type CloudStatus, type Filters, type Guild, type Health } from "./api";
import { AskPanel } from "./components/AskPanel";
import { Avatar, MessageList } from "./components/MessageList";
import { SearchPanel } from "./components/SearchPanel";
import { SettingsPanel } from "./components/SettingsPanel";
import { StatsPanel } from "./components/StatsPanel";
import { SummariesPanel } from "./components/SummariesPanel";
import { MdCtxProvider } from "./mdctx";
import { MemberList } from "./components/MemberList";

/// Keep tab panels mounted (hidden) so their state (Ask answer, date filters,
/// search results) survives switching tabs.
function KeepMounted({ show, children }: { show: boolean; children: React.ReactNode }) {
  return <div className="tab-pane" hidden={!show} style={show ? { display: "contents" } : undefined}>{children}</div>;
}

type Tab = "chat" | "search" | "analysis" | "summaries" | "stats";
const TABS: [Tab, string][] = [["chat", "💬 Chat"], ["search", "🔎 Search"], ["analysis", "🧠 Ask"], ["summaries", "📝 Summaries"], ["stats", "📊 Stats"]];

export default function App() {
  const [guilds, setGuilds] = useState<Guild[]>([]);
  const [health, setHealth] = useState<Health | null>(null);
  const [cloud, setCloud] = useState<CloudStatus | null>(null);
  const [gid, setGid] = useState<string | null>(null);
  const [cid, setCid] = useState<string | null>(null);
  const initialTab = (location.hash.match(/tab=(\w+)/)?.[1] ?? "chat") as Tab;
  const [tab, setTabState] = useState<Tab>(TABS.some(([t]) => t === initialTab) ? initialTab : "chat");
  const setTab = (t: Tab) => { setTabState(t); history.replaceState(null, "", `#tab=${t}`); };
  const [jump, setJump] = useState<number | null>(null);
  const [openSum, setOpenSum] = useState<{ level: string; period: string } | null>(null);
  const [settings, setSettings] = useState(false);
  const [membersOpen, setMembersOpen] = useState(() => { try { return localStorage.getItem("da.members") !== "0"; } catch { return true; } });
  const toggleMembers = () => setMembersOpen((v) => { try { localStorage.setItem("da.members", v ? "0" : "1"); } catch { /* ignore */ } return !v; });
  const [err, setErr] = useState<string | null>(null);
  useEffect(() => {
    const label = (TABS.find(([t]) => t === tab)?.[1] ?? "").replace(/^\S+\s/, "");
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

  const guild = guilds.find((g) => g.id === gid);
  const channel = guilds.flatMap((g) => g.channels).find((c) => c.id === cid);
  useEffect(() => {
    if (guild && (!cid || !guild.channels.some((c) => c.id === cid))) setCid(guild.channels[0]?.id ?? null);
  }, [gid, guilds]);

  const loadRemote = !!health?.media.load_remote;
  const filters: Filters = useMemo(() => ({ channel: cid ?? undefined }), [cid]);

  const jumpTo = useCallback(async (rowid: number, channelId?: string) => {
    let ch = channelId;
    if (!ch) ch = (await api.context(rowid)).channel_id;
    const g = guilds.find((x) => x.channels.some((c) => c.id === ch));
    if (g) setGid(g.id);
    setCid(ch);
    setJump(rowid);
    setTab("chat");
  }, [guilds]);

  const categories = useMemo(() => {
    const m = new Map<string, typeof guild extends undefined ? never : NonNullable<typeof guild>["channels"]>();
    for (const c of guild?.channels ?? []) {
      const k = c.category || (guild?.id === "0" ? "Direct Messages" : "Channels");
      if (!m.has(k)) m.set(k, []);
      m.get(k)!.push(c);
    }
    return [...m.entries()];
  }, [guild]);

  return (
    <MdCtxProvider guilds={guilds}>
    <div className="app">
      <nav className="servers" aria-label="Servers">
        {guilds.map((g) => (
          <button key={g.id} className={`server ${g.id === gid ? "active" : ""}`} title={g.name} onClick={() => { setGid(g.id); setJump(null); }}>
            {g.id === "0" ? <span className="server-dm">DM</span> : <Avatar name={g.name} url={g.icon_url} loadRemote={loadRemote} size={48} />}
          </button>
        ))}
        <div className="servers-spacer" />
        <button className="server settings-btn" title="Settings & status" onClick={() => setSettings(true)}>⚙</button>
      </nav>
      <aside className="channels">
        <div className="guild-name">{guild?.name ?? "No data yet"}</div>
        <div className="channel-scroll">
          {categories.map(([cat, chans]) => (
            <div key={cat}>
              <div className="category">{cat}</div>
              {chans.map((c) => (
                <button key={c.id} className={`channel ${c.id === cid ? "active" : ""}`} onClick={() => { setCid(c.id); setJump(null); if (tab === "search") setTab("chat"); }}>
                  <span className="hash">{guild?.id === "0" ? "@" : "#"}</span>{c.name}
                  {c.cloud_opt_in && <span className="cloud-dot" title="Opted in to cloud AI">☁</span>}
                  <span className="count">{c.message_count}</span>
                </button>
              ))}
            </div>
          ))}
        </div>
        <div className="status-bar">
          <span title={health?.ollama.url}>{health?.ollama.ok ? "🟢" : "🔴"} Ollama</span>
          <span title={health?.qdrant.url}>{health?.qdrant.ok ? "🟢" : "🔴"} Qdrant</span>
          <span className={cloud?.enabled ? "badge badge-cloud" : "badge badge-local"} title="Cloud AI master switch">{cloud?.enabled ? "cloud allowed" : "local only"}</span>
        </div>
      </aside>
      <main className="main">
        <header className="topbar">
          <div className="title"><span className="hash">{guild?.id === "0" ? "@" : "#"}</span>{channel?.name ?? "—"}{channel?.topic && <span className="topic">{channel.topic}</span>}</div>
          <div className="tabs" role="tablist">
            {TABS.map(([t, label]) => <button key={t} role="tab" aria-selected={tab === t} className={tab === t ? "active" : ""} onClick={() => setTab(t)}>{label}</button>)}
          </div>
          {tab === "chat" && cid && (
            <button type="button" className={`icon-btn ${membersOpen ? "active" : ""}`} title={membersOpen ? "Hide member list" : "Show member list"} aria-pressed={membersOpen} onClick={toggleMembers}>👥</button>
          )}
        </header>
        {err && <div className="error">{err}</div>}
        {!guilds.length && !err && <div className="empty">No chats imported yet. Run <code>./run.sh import /path/to/exports</code>, then reload.</div>}
        <div className="main-body">
        <KeepMounted show={tab === "chat"}>{cid && <MessageList channelId={cid} jumpTo={jump} loadRemote={loadRemote} onJump={(r) => jumpTo(r, cid)} />}</KeepMounted>
        <KeepMounted show={tab === "search"}><SearchPanel guilds={guilds} initial={{}} loadRemote={loadRemote} onJump={jumpTo} /></KeepMounted>
        <KeepMounted show={tab === "analysis"}><AskPanel key={cid} guilds={guilds} initial={filters} openChannel={channel ? { id: channel.id, name: channel.name, dm: guild?.id === "0" } : undefined} cloud={cloud} onJump={jumpTo} onOpenSummary={(ch, level, period) => { setCid(ch); setOpenSum({ level, period }); setTab("summaries"); }} /></KeepMounted>
        <KeepMounted show={tab === "summaries"}><SummariesPanel channelId={cid ?? undefined} guildId={gid ?? undefined} open={openSum} /></KeepMounted>
        <KeepMounted show={tab === "stats"}><StatsPanel key={cid} guilds={guilds} initial={filters} cloud={cloud} /></KeepMounted>
        {tab === "chat" && cid && membersOpen && <MemberList channelId={cid} loadRemote={loadRemote} />}
        </div>
      </main>
      {settings && <SettingsPanel health={health} cloud={cloud} channel={channel} onChanged={reload} onClose={() => setSettings(false)} />}
    </div>
    </MdCtxProvider>
  );
}
