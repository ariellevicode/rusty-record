import { invoke, convertFileSrc } from "@tauri-apps/api/core";

export interface Song {
  id: number;
  ytId: string | null;
  title: string;
  artist: string;
  duration: number;
  path: string;
  thumb: string | null;
  addedAt: number;
}

export interface Playlist {
  id: number;
  name: string;
  songCount: number;
  totalDuration: number;
  createdAt: number;
}

export type Repeat = "off" | "all" | "one";

/** One press of the repeat button: off → repeat all → repeat one (loop this song) → off.
 *  The number is what the `repeat` player command takes. */
export const nextRepeat = (r: Repeat | undefined): number => (r === "all" ? 2 : r === "one" ? 0 : 1);

/** Tooltip for the repeat button: what it does now, and what a press does. */
export const repeatTitle = (r: Repeat | undefined): string =>
  r === "one"
    ? "Looping this song. Click to turn repeat off (R)"
    : r === "all"
      ? "Repeating all. Click to loop this song (R)"
      : "Repeat is off. Click to repeat all (R)";

/** The repeat button, with a "1" badge while it loops the current song. */
export const repeatButtonAttrs = (r: Repeat | undefined): string => {
  const title = repeatTitle(r);
  const cls = `icon repeat${r && r !== "off" ? " on" : ""}${r === "one" ? " one" : ""}`;
  return `class="${cls}" title="${title}" aria-label="${title}"`;
};

export interface PlayerState {
  current: Song | null;
  playing: boolean;
  position: number;
  duration: number;
  volume: number;
  shuffle: boolean;
  repeat: Repeat;
  queue: Song[];
  index: number;
  error: string | null;
  queueVersion: number;
}

export interface Settings {
  volume: number;
  theme: "dark" | "light";
  accent: string;
  downloadDir: string;
  closeToTray: boolean;
  minimizeToTray: boolean;
  mediaKeys: boolean;
  miniOnTop: boolean;
  shuffle: boolean;
  repeat: Repeat;
  playlistFromDownload: boolean;
  autoUpdateDownloader: boolean;
  /** Seconds songs fade into each other; 0 = off (gapless). */
  crossfadeSecs: number;
  autoUpdate: boolean;
}

export interface Info {
  musicDir: string;
  dataDir: string;
  downloaderInstalled: boolean;
  version: string;
}

/** A download that was already running when this window opened. */
export interface RunningDownload {
  job: number;
  url: string;
  ok: number;
  last: DlEvent | null;
}

export type DlEvent =
  | { kind: "status"; job: number; msg: string }
  | { kind: "progress"; job: number; title: string; index: number; count: number; percent: number }
  | { kind: "item"; job: number; title: string }
  | { kind: "log"; job: number; text: string }
  | {
      kind: "done";
      job: number;
      ok: number;
      failed: number;
      cancelled: boolean;
      error: string | null;
      playlistTitle: string | null;
    };

export const normalizePlayer = (p: PlayerState): PlayerState => ({ ...p, queue: p.queue ?? [] });

export const api = {
  songs: (search?: string) => invoke<Song[]>("get_songs", { search }),
  playlists: () => invoke<Playlist[]>("get_playlists"),
  playlistSongs: (id: number) => invoke<Song[]>("get_playlist_songs", { id }),
  createPlaylist: (name: string, songIds?: number[]) => invoke<number>("create_playlist", { name, songIds }),
  renamePlaylist: (id: number, name: string) => invoke("rename_playlist", { id, name }),
  deletePlaylist: (id: number) => invoke("delete_playlist", { id }),
  addToPlaylist: (playlistId: number, songIds: number[]) => invoke<number>("add_to_playlist", { playlistId, songIds }),
  removeFromPlaylist: (playlistId: number, songId: number) => invoke("remove_from_playlist", { playlistId, songId }),
  reorderPlaylist: (playlistId: number, songIds: number[]) => invoke("reorder_playlist", { playlistId, songIds }),
  updateSong: (id: number, title: string, artist: string) => invoke("update_song", { id, title, artist }),
  deleteSongs: (ids: number[], deleteFiles: boolean) => invoke<number>("delete_songs", { ids, deleteFiles }),
  importFolder: (path: string) => invoke<number>("import_folder", { path }),

  play: (ids: number[], start: number) => invoke("play_songs", { ids, start }),
  playNext: (id: number) => invoke("play_next", { id }),
  enqueue: (ids: number[]) => invoke("enqueue", { ids }),
  cmd: (action: string, value?: number) => invoke("player_cmd", { action, value }),
  playerState: async () => normalizePlayer(await invoke<PlayerState>("get_player_state")),

  download: (url: string, playlist: boolean) => invoke<number>("start_download", { url, playlist }),
  cancelDownload: (job: number) => invoke("cancel_download", { job }),
  runningDownloads: () => invoke<RunningDownload[]>("get_downloads"),
  updateDownloader: () => invoke<string>("update_downloader"),
  reinstallDownloader: () => invoke<string>("reinstall_downloader"),
  checkForUpdates: () => invoke<string>("check_for_updates"),

  settings: () => invoke<Settings>("get_settings"),
  saveSettings: (settings: Settings) => invoke("save_settings", { settings }),
  info: () => invoke<Info>("get_info"),
  openFolder: (which: "music" | "data") => invoke("open_folder", { which }),
  toggleMini: () => invoke("toggle_mini"),
  takeSharedLink: () => invoke<string | null>("take_shared_link"),
  openMain: () => invoke("open_main_window"),
};

export const cover = (s: Song | null | undefined) => (s?.thumb ? convertFileSrc(s.thumb) : "");

export function fmtTime(sec: number): string {
  if (!isFinite(sec) || sec <= 0) return "0:00";
  sec = Math.floor(sec);
  const h = Math.floor(sec / 3600);
  const m = Math.floor((sec % 3600) / 60);
  const s = String(sec % 60).padStart(2, "0");
  return h ? `${h}:${String(m).padStart(2, "0")}:${s}` : `${m}:${s}`;
}

export function fmtLong(sec: number): string {
  const m = Math.round(sec / 60);
  if (m < 60) return `${m} min`;
  return `${Math.floor(m / 60)} h ${m % 60} min`;
}

export const esc = (s: string) =>
  s.replace(/[&<>"']/g, (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" })[c]!);
