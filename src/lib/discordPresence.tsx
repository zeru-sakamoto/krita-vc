import { createContext, useCallback, useContext, useEffect, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { inTauri } from "./tauri";

/**
 * Global "show Krita Version Control as my Discord status" preference. Same shape as
 * cpuBudget.tsx: a localStorage-backed value plus one live side effect, pushing it to the Rust
 * side (src-tauri/src/discord.rs), which talks to the local Discord client.
 *
 * Off by default: the app otherwise never lets anything leave the computer, and Discord shows
 * this status to the user's friends. App-global, not per-repo, since there's one Discord status.
 */

const STORAGE_KEY = "krita-vc:discord-presence";

interface DiscordPresenceValue {
  enabled: boolean;
  toggle: () => void;
}

const DiscordPresenceContext = createContext<DiscordPresenceValue | null>(null);

function readInitial(): boolean {
  if (typeof localStorage === "undefined") return false;
  return localStorage.getItem(STORAGE_KEY) === "true";
}

export function DiscordPresenceProvider({ children }: { children: React.ReactNode }) {
  const [enabled, setEnabled] = useState<boolean>(readInitial);

  useEffect(() => {
    try {
      localStorage.setItem(STORAGE_KEY, String(enabled));
    } catch {
      // ignore (e.g. private mode) — state still works for the session
    }
    if (!inTauri()) return;
    invoke("set_discord_presence", { enabled }).catch(() => {});
  }, [enabled]);

  const toggle = useCallback(() => setEnabled((v) => !v), []);

  return (
    <DiscordPresenceContext.Provider value={{ enabled, toggle }}>
      {children}
    </DiscordPresenceContext.Provider>
  );
}

export function useDiscordPresence(): DiscordPresenceValue {
  const ctx = useContext(DiscordPresenceContext);
  if (!ctx) throw new Error("useDiscordPresence must be used within a DiscordPresenceProvider");
  return ctx;
}
