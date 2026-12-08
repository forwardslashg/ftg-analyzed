// Shared lookup tables so Discord markup (<@id>, <#id>) renders as names.
import { createContext, useContext, useEffect, useMemo, useState, type ReactNode } from "react";
import { api, type Guild } from "./api";
import type { MdCtx } from "./markdown";

const Ctx = createContext<MdCtx>({});

export function MdCtxProvider({ guilds, children }: { guilds: Guild[]; children: ReactNode }) {
  const [authors, setAuthors] = useState<Record<string, string>>({});
  useEffect(() => {
    api.authors().then((list) => {
      const m: Record<string, string> = {};
      for (const a of list) m[a.id] = a.nickname || a.name;
      setAuthors(m);
    }).catch(() => setAuthors({}));
  }, [guilds]);
  const value = useMemo<MdCtx>(() => {
    const channels: Record<string, string> = {};
    for (const g of guilds) for (const c of g.channels) channels[c.id] = c.name;
    return {
      mention: (id) => authors[id],
      channel: (id) => channels[id],
      // No local custom-emoji store yet: always the styled placeholder.
      emojiUrl: undefined,
    };
  }, [authors, guilds]);
  return <Ctx.Provider value={value}>{children}</Ctx.Provider>;
}

export function useMdCtx(extra: Partial<MdCtx> = {}): MdCtx {
  const base = useContext(Ctx);
  return { ...base, ...extra };
}
