import { useEffect, useState } from "react";
import { api } from "../api";
import { Avatar } from "./MessageList";

type Member = { id: string; name: string; nickname?: string | null; color?: string | null; avatar_url?: string | null; messages: number; roles?: { name?: string; color?: string | null; position?: number }[] };

/** Collapsible right-hand list of the people who posted in this channel, grouped by their top role. */
export function MemberList({ channelId, loadRemote }: { channelId: string; loadRemote: boolean }) {
  const [members, setMembers] = useState<Member[]>([]);
  useEffect(() => {
    let dead = false;
    api.authors(channelId).then((l) => { if (!dead) setMembers(l as Member[]); }).catch(() => { if (!dead) setMembers([]); });
    return () => { dead = true; };
  }, [channelId]);
  const groups = new Map<string, { color?: string | null; pos: number; list: Member[] }>();
  for (const m of members) {
    const roles = (m.roles ?? []).filter((r) => r.name && r.name !== "@everyone");
    const top = roles.slice().sort((a, b) => (b.position ?? 0) - (a.position ?? 0))[0];
    // "Member" (and no roles at all) is the fallback group "MEMBER".
    const key = top?.name ?? "Member";
    if (!groups.has(key)) groups.set(key, { color: top?.color, pos: top?.position ?? -1, list: [] });
    groups.get(key)!.list.push(m);
  }
  const sorted = [...groups.entries()].sort((a, b) => b[1].pos - a[1].pos);
  return (
    <aside className="members" aria-label="Members">
      {sorted.map(([role, g]) => (
        <div key={role}>
          <div className="member-group">{role.toUpperCase()} — {g.list.length}</div>
          {g.list.map((m) => (
            <div key={m.id} className="member" title={`${m.messages} messages`}>
              <Avatar name={m.nickname || m.name} url={m.avatar_url} userId={m.id} loadRemote={loadRemote} size={32} />
              <span className="member-name" style={{ color: m.color && /^#[0-9a-f]{6}$/i.test(m.color) ? m.color : g.color && /^#[0-9a-f]{6}$/i.test(g.color) ? g.color : undefined }}>
                {m.nickname || m.name}
              </span>
            </div>
          ))}
        </div>
      ))}
      {!members.length && <div className="muted small center">No members.</div>}
    </aside>
  );
}
