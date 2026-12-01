import { convertFileSrc, invoke } from "@tauri-apps/api/core";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";

export type Platform = "windows" | "linux" | "unknown";

export interface Game {
  appid: string;
  name: string;
  installdir: string;
  sizeOnDisk: number;
  buildid: string;
  complete: boolean;
  isTool: boolean;
  local: { library: string; buildid: string } | null;
}

export interface Library {
  path: string;
  label: string;
  free_bytes: number | null;
  total_bytes: number | null;
}

/** What a copy spends most of its time waiting for. "source" also covers the network. */
export type WaitingOn = "source" | "destination" | "mixed";

/** One of this PC's network links. */
export interface Link {
  name: string;
  wifi: boolean;
  mbps: number | null;
}

/** How a whole batch, or one game in it, went. */
export interface CopySummary {
  bytes: number;
  files: number;
  seconds: number;
  bytesPerSec: number;
  /** Null when the copy was too short to tell. */
  waitingOn: WaitingOn | null;
  /** How long it was mostly waiting on the destination drive, which `waitingOn` can hide. */
  destinationSeconds: number;
  longestWriteMs: number;
}

export type CopyEvent =
  | {
      kind: "progress";
      gameIndex: number;
      gameCount: number;
      appid: string;
      name: string;
      phase: "scanning" | "copying" | "finishing";
      bytesDone: number;
      bytesTotal: number;
      filesDone: number;
      filesTotal: number;
      skippedFiles: number;
      currentFile: string;
      /** The most files that can be copied at once right now. */
      workers: number;
      /** Files actually being copied. */
      active: number;
      /** What the last few seconds were mostly spent waiting on. */
      waitingOn: WaitingOn | null;
    }
  | { kind: "gameDone"; appid: string; name: string; ok: boolean; message: string; summary: CopySummary | null }
  | {
      kind: "finished";
      cancelled: boolean;
      /** Stopped early by "Stop after this game". */
      stopped: boolean;
      succeeded: number;
      failed: number;
      summary: CopySummary | null;
      links: Link[];
    };

export const api = {
  /** `localLibrary` is set when the source is one of this PC's own Steam libraries (games can then be moved). */
  listGames: (source: string) =>
    invoke<{ steamapps: string; games: Game[]; localLibrary: string | null }>("list_games", { source }),
  localLibraries: () => invoke<Library[]>("local_libraries"),
  detectPlatforms: (steamapps: string, installdirs: Record<string, string>) =>
    invoke<Record<string, Platform>>("detect_platforms", { steamapps, installdirs }),
  steamRunning: () => invoke<boolean>("steam_running"),
  restartSteam: () => invoke<void>("restart_steam"),
  quitSteam: () => invoke<void>("quit_steam"),
  hostOs: () => invoke<string>("host_os"),
  startCopy: (
    steamapps: string,
    targetLibrary: string,
    appids: string[],
    workers: number,
    unbuffered: boolean,
    dynamic: boolean,
    parallelReads: boolean,
    mode: "copy" | "move" = "copy",
  ) => invoke<void>("start_copy", { steamapps, targetLibrary, appids, workers, unbuffered, dynamic, parallelReads, mode }),
  cancelCopy: () => invoke<void>("cancel_copy"),
  /** Turns "Stop after this game" on or off for the running copy. */
  stopAfterGame: (on: boolean) => invoke<void>("stop_after_game", { on }),
  /** The drive a library is on (e.g. "C:") if it can be TRIMmed from here. Windows only. */
  trimmableDrive: (library: string) => invoke<string | null>("trimmable_drive", { library }),
  /** TRIMs the drive a library is on. Windows asks for admin permission first. */
  trimDrive: (library: string) => invoke<"done" | "declined">("trim_drive", { library }),
  openLogs: () => invoke<void>("open_logs"),
  /** Deletes local copies; `games` is [appid, library] pairs. Resolves to per-game error messages. */
  deleteLocal: (source: string, games: [string, string][]) => invoke<string[]>("delete_local", { source, games }),
  onCopyEvent: (cb: (e: CopyEvent) => void): Promise<UnlistenFn> =>
    listen<CopyEvent>("copy-event", (e) => cb(e.payload)),
};

export function formatBytes(n: number | null | undefined): string {
  if (n == null) return "?";
  const units = ["B", "KB", "MB", "GB", "TB"];
  let i = 0;
  while (n >= 1000 && i < units.length - 1) {
    n /= 1000;
    i++;
  }
  return `${n.toFixed(i >= 3 ? 1 : 0)} ${units[i]}`;
}

/** e.g. "Ethernet: 2.5 Gbps" */
export function formatLink(l: Link): string {
  if (l.mbps == null) return `${l.name}: speed unknown`;
  return `${l.name}: ${l.mbps >= 1000 ? `${+(l.mbps / 1000).toFixed(1)} Gbps` : `${l.mbps} Mbps`}`;
}

export function formatDuration(secs: number): string {
  if (!isFinite(secs) || secs < 0) return "–";
  const s = Math.round(secs);
  const h = Math.floor(s / 3600);
  const m = Math.floor((s % 3600) / 60);
  if (h) return `${h}h ${m}m`;
  if (m) return `${m}m ${s % 60}s`;
  return `${s}s`;
}

/** Art from Steam's cache on the share (served by the Rust `ssimg` protocol). */
export const localImageUrl = (appid: string) => convertFileSrc(appid, "ssimg");

/** Fallback when the share has no cached art. */
export const cdnImageUrl = (appid: string) =>
  `https://cdn.cloudflare.steamstatic.com/steam/apps/${appid}/header.jpg`;

/** Wide library banner from the share's art cache. */
export const localHeroUrl = (appid: string) => convertFileSrc(`hero-${appid}`, "ssimg");

/** Fallback banner from the Steam CDN. */
export const cdnHeroUrl = (appid: string) =>
  `https://cdn.cloudflare.steamstatic.com/steam/apps/${appid}/library_hero.jpg`;
