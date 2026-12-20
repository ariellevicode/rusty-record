import { listen } from "@tauri-apps/api/event";
import { ask, open as openDialog } from "@tauri-apps/plugin-dialog";
import { api, cover, esc, fmtLong, fmtTime, nextRepeat, normalizePlayer, repeatButtonAttrs } from "./api";
import type { DlEvent, Info, Playlist, PlayerState, Settings, Song } from "./api";
import { icon } from "./icons";

const IS_MINI = location.hash === "#mini";
/** The Android app: one full-screen window, touch instead of a mouse. */
const IS_PHONE = /Android/i.test(navigator.userAgent);
if (IS_PHONE) document.documentElement.classList.add("phone");
const $ = <T extends HTMLElement = HTMLElement>(sel: string, root: ParentNode = document) =>
  root.querySelector(sel) as T;

// ===================================================================
// Shared helpers
// ===================================================================

function applyTheme(s: Settings) {
  document.documentElement.dataset.theme = s.theme;
  document.documentElement.style.setProperty("--accent", s.accent || "#e2703a");
}

function toast(msg: string, ms = 2600) {
  document.querySelectorAll(".toast").forEach((t) => t.remove());
  const t = document.createElement("div");
  t.className = "toast";
  t.textContent = msg;
  document.body.append(t);
  setTimeout(() => t.remove(), ms);
}

const errMsg = (e: unknown) => (typeof e === "string" ? e : (e as Error)?.message ?? String(e));

async function safe<T>(p: Promise<T>): Promise<T | undefined> {
  try {
    return await p;
  } catch (e) {
    toast(errMsg(e), 4000);
    return undefined;
  }
}

const coverStyle = (s: Song | null | undefined) => {
  const u = cover(s);
  return u ? `style="background-image:url('${u.replace(/'/g, "%27")}')"` : "";
};

// ===================================================================
// Mini player window
// ===================================================================

async function mini() {
  const app = $("#app");
  const settings = await api.settings();
  applyTheme(settings);
  let st: PlayerState = await api.playerState();

  const draw = () => {
    const s = st.current;
    const pct = st.duration > 0 ? (st.position / st.duration) * 100 : 0;
    app.innerHTML = `
      <div class="mini" data-tauri-drag-region>
        <div class="c" data-tauri-drag-region ${coverStyle(s)}></div>
        <div class="info" data-tauri-drag-region>
          <div class="t" data-tauri-drag-region>${esc(s?.title ?? "Nothing playing")}</div>
          <div class="a" data-tauri-drag-region>${esc(s?.artist ?? "")}</div>
          <div class="ctrls">
            <button class="icon" data-a="prev" title="Previous">${icon("prev")}</button>
            <button class="icon play" data-a="toggle" title="Play/Pause">${icon(st.playing ? "pause" : "play")}</button>
            <button class="icon" data-a="next" title="Next">${icon("next")}</button>
            <button ${repeatButtonAttrs(st.repeat)} data-a="repeat">${icon("repeat")}</button>
          </div>
          <div class="pbar"><div style="width:${pct}%"></div></div>
        </div>
        <div class="win">
          <button class="icon" data-w="main" title="Open full player">${icon("expand")}</button>
          <button class="icon" data-w="close" title="Close mini player">${icon("close")}</button>
        </div>
      </div>`;
  };
  draw();

  app.addEventListener("click", (e) => {
    const b = (e.target as HTMLElement).closest("button");
    if (!b) return;
    if (b.dataset.a === "repeat") api.cmd("repeat", nextRepeat(st.repeat));
    else if (b.dataset.a) api.cmd(b.dataset.a);
    if (b.dataset.w === "main") api.openMain();
    if (b.dataset.w === "close") api.toggleMini();
  });

  let lastKey = "";
  await listen<PlayerState>("player-state", (ev) => {
    st = normalizePlayer(ev.payload);
    const key = `${st.current?.id}|${st.playing}|${st.repeat}`;
    if (key !== lastKey) {
      lastKey = key;
      draw();
    } else {
      const bar = $(".pbar div");
      if (bar) bar.style.width = `${st.duration > 0 ? (st.position / st.duration) * 100 : 0}%`;
    }
  });
  await listen<Settings>("settings-changed", (ev) => applyTheme(ev.payload));
}

// ===================================================================
// Main window
// ===================================================================

type View =
  | { kind: "library" }
  | { kind: "playlist"; id: number }
  | { kind: "queue" }
  | { kind: "downloads" }
  | { kind: "settings" };

interface Job {
  id: number;
  url: string;
  msg: string;
  percent: number;
  status: "running" | "done" | "failed" | "cancelled";
  ok: number;
  /** What yt-dlp printed, when the download failed. */
  log?: string;
}

const S = {
  view: { kind: "library" } as View,
  songs: [] as Song[],
  /** Songs currently on screen (library, playlist or queue). */
  list: [] as Song[],
  playlists: [] as Playlist[],
  search: "",
  sel: new Set<number>(),
  anchor: -1,
  player: null as PlayerState | null,
  settings: null as unknown as Settings,
  info: null as unknown as Info,
  jobs: new Map<number, Job>(),
  seeking: false,
};

async function main() {
  S.settings = await api.settings();
  applyTheme(S.settings);
  [S.songs, S.playlists, S.player, S.info] = await Promise.all([
    api.songs(),
    api.playlists(),
    api.playerState(),
    api.info(),
  ]);

  $("#app").innerHTML = `
    <div class="app">
      ${IS_PHONE ? `<button class="icon drawer-btn" data-act="drawer" title="Menu">${icon("menu")}</button><div class="scrim" data-act="drawer"></div>` : ""}
      <aside class="side"></aside>
      <main class="main"></main>
      <footer class="bar"></footer>
    </div>`;
  renderSide();
  renderMain();
  renderBar();
  wireEvents();

  let lastKey = "";
  let lastQueue = -1;
  await listen<PlayerState>("player-state", (ev) => {
    const prevId = S.player?.current?.id;
    S.player = normalizePlayer(ev.payload);
    const p = S.player;
    const key = [p.current?.id, p.playing, p.shuffle, p.repeat, p.volume, p.error].join("|");
    if (key !== lastKey) {
      lastKey = key;
      renderBar();
    } else {
      updateProgress();
    }
    if (S.view.kind === "queue" && (p.queueVersion !== lastQueue || prevId !== p.current?.id)) {
      lastQueue = p.queueVersion;
      renderMain();
    } else if (prevId !== p.current?.id) {
      markPlaying();
    }
  });

  let reloadTimer = 0;
  await listen("library-changed", () => {
    clearTimeout(reloadTimer);
    reloadTimer = window.setTimeout(reloadLibrary, 300);
  });
  await listen<DlEvent>("download-event", (ev) => onDownloadEvent(ev.payload));
  // Minimizing closes this window, so downloads started before it opened
  // only exist in the app; show them again so they can be followed or cancelled.
  for (const d of (await safe(api.runningDownloads())) ?? []) {
    if (S.jobs.has(d.job)) continue;
    S.jobs.set(d.job, { id: d.job, url: d.url, msg: "Downloading…", percent: 0, status: "running", ok: d.ok });
    if (d.last) onDownloadEvent(d.last);
  }
  if (S.jobs.size) {
    renderSide();
    if (S.view.kind === "downloads") renderMain();
  }
  await listen<Settings>("settings-changed", (ev) => {
    S.settings = ev.payload;
    applyTheme(S.settings);
  });

  if (IS_PHONE) {
    // A link shared from YouTube (Share → Rusty Record) opens the Download page.
    const openShared = async () => {
      const url = await api.takeSharedLink().catch(() => null);
      if (!url) return;
      S.view = { kind: "downloads" };
      renderSide();
      await renderMain();
      const inp = document.getElementById("url") as HTMLInputElement | null;
      if (inp) {
        inp.value = url;
        $("#dl-btns").innerHTML = dlButtons(url);
      }
    };
    await listen("shared-link", openShared);
    openShared();
  }
}

async function reloadLibrary() {
  [S.songs, S.playlists] = await Promise.all([api.songs(), api.playlists()]);
  renderSide();
  if (S.view.kind === "library" || S.view.kind === "playlist") renderMain(true);
}

// ---------------- sidebar ----------------

function renderSide() {
  const v = S.view;
  const running = [...S.jobs.values()].filter((j) => j.status === "running").length;
  const nav = (kind: string, label: string, ic: string, extra = "") =>
    `<div class="nav ${v.kind === kind ? "active" : ""}" data-nav="${kind}">${icon(ic)}<span>${label}</span>${extra}</div>`;
  $(".side").innerHTML = `
    <div class="brand"><img src="/icon.png" alt="" />Rusty Record</div>
    ${nav("library", "Library", "note")}
    ${nav("queue", "Playing queue", "queue")}
    ${nav("downloads", "Download", "download", running ? `<span class="badge">${running}</span>` : "")}
    ${nav("settings", "Settings", "settings")}
    <h4>Playlists <button class="icon" data-act="new-playlist" title="New playlist">${icon("plus")}</button></h4>
    <div class="lists">
      ${
        S.playlists
          .map(
            (p) =>
              `<div class="nav ${v.kind === "playlist" && v.id === p.id ? "active" : ""}" data-pl="${p.id}" title="${esc(p.name)} · ${p.songCount} songs">${icon("playlist")}<span>${esc(p.name)}</span></div>`,
          )
          .join("") || `<div class="nav" style="cursor:default;font-size:12px">No playlists yet</div>`
      }
    </div>`;
}

function go(view: View) {
  S.view = view;
  $(".app").classList.remove("drawer-open");
  S.sel.clear();
  S.anchor = -1;
  renderSide();
  renderMain();
}

// ---------------- main views ----------------

async function renderMain(keepScroll = false) {
  const main = $(".main");
  const prevScroll = $(".scroll", main)?.scrollTop ?? 0;
  const v = S.view;
  if (v.kind === "library") {
    S.list = S.search ? await api.songs(S.search) : S.songs;
    main.innerHTML = `
      <div class="head"><div>
        <h1>Library</h1>
        <div class="sub">${S.songs.length} songs · ${fmtLong(S.songs.reduce((a, s) => a + s.duration, 0))}</div>
      </div></div>
      <div class="toolbar">
        <input type="search" id="search" placeholder="Search songs or artists  (Ctrl+F)" value="${esc(S.search)}" />
        <button class="primary" data-act="play-all">${"Play all"}</button>
        <button data-act="shuffle-all">Shuffle</button>
        <span class="spacer"></span>
        <button data-act="import">Import folder…</button>
      </div>
      <div class="scroll">${songRows(S.list, false)}</div>`;
    if (S.search) {
      const inp = $<HTMLInputElement>("#search");
      inp.focus();
      inp.setSelectionRange(inp.value.length, inp.value.length);
    }
  } else if (v.kind === "playlist") {
    const pl = S.playlists.find((p) => p.id === v.id);
    if (!pl) return go({ kind: "library" });
    S.list = await api.playlistSongs(pl.id);
    main.innerHTML = `
      <div class="head">
        <div class="art" ${coverStyle(S.list.find((s) => s.thumb))}>${S.list.some((s) => s.thumb) ? "" : icon("playlist")}</div>
        <div>
          <div class="sub">Playlist</div>
          <h1>${esc(pl.name)}</h1>
          <div class="sub">${pl.songCount} songs · ${fmtLong(pl.totalDuration)}</div>
          <div class="actions">
            <button class="primary" data-act="play-all" ${S.list.length ? "" : "disabled"}>Play</button>
            <button data-act="shuffle-all" ${S.list.length ? "" : "disabled"}>Shuffle</button>
            <button data-act="rename-playlist">Rename</button>
            <button class="danger" data-act="delete-playlist">Delete</button>
          </div>
        </div>
      </div>
      <div class="scroll">${
        S.list.length
          ? songRows(S.list, true)
          : `<div class="empty">This playlist is empty.<br/>Right-click songs in your Library → <b>Add to playlist</b>, or drag them onto the playlist name.</div>`
      }</div>`;
  } else if (v.kind === "queue") {
    const p = S.player;
    S.list = p?.queue ?? [];
    main.innerHTML = `
      <div class="head"><div><h1>Playing queue</h1>
        <div class="sub">${S.list.length} songs${p?.shuffle ? " · shuffled" : ""}</div></div></div>
      <div class="scroll">${
        S.list.length
          ? songRows(S.list, false)
          : `<div class="empty">Nothing queued. Double-click a song to start playing.</div>`
      }</div>`;
  } else if (v.kind === "downloads") {
    main.innerHTML = downloadsView();
    $<HTMLInputElement>("#url")?.focus();
  } else if (v.kind === "settings") {
    S.info = await api.info();
    main.innerHTML = settingsView();
  }
  if (keepScroll) {
    const sc = $(".scroll", main);
    if (sc) sc.scrollTop = prevScroll;
  }
  markPlaying();
}

function songRows(list: Song[], draggableReorder: boolean): string {
  if (!list.length) {
    return S.search
      ? `<div class="empty">No songs match “${esc(S.search)}”.</div>`
      : `<div class="empty">Your library is empty.<br/>Go to <b>Download</b> and paste a YouTube link, or <b>Import folder…</b> with music you already have.</div>`;
  }
  const head = `<div class="row hdr"><span class="n">#</span><span></span><span>Title</span><span>Artist</span><span class="d">Time</span><span></span></div>`;
  return (
    head +
    list
      .map(
        (s, i) => `
      <div class="row ${S.sel.has(i) ? "sel" : ""}" data-i="${i}" draggable="${IS_PHONE ? "false" : "true"}" ${draggableReorder ? 'data-reorder="1"' : ""}>
        <span class="n">${i + 1}</span>
        <span class="c" ${coverStyle(s)}></span>
        <span class="t" title="${esc(s.title)}">${esc(s.title)}</span>
        <span class="a" title="${esc(s.artist)}">${esc(s.artist)}</span>
        <span class="d">${s.duration > 0 ? fmtTime(s.duration) : "—"}</span>
        <button class="icon more" data-more="${i}" title="More">${icon("more")}</button>
      </div>`,
      )
      .join("")
  );
}

function markPlaying() {
  const id = S.player?.current?.id;
  const inQueue = S.view.kind === "queue";
  document.querySelectorAll<HTMLElement>(".row[data-i]").forEach((r) => {
    const i = Number(r.dataset.i);
    const on = inQueue ? i === S.player?.index : S.list[i]?.id === id;
    r.classList.toggle("playing", !!id && on);
  });
}

function refreshSelection() {
  document.querySelectorAll<HTMLElement>(".row[data-i]").forEach((r) => {
    r.classList.toggle("sel", S.sel.has(Number(r.dataset.i)));
  });
}

/** Songs the user means: the selection if the row is in it, else just that row. */
function targetSongs(i: number): Song[] {
  if (S.sel.has(i) && S.sel.size > 1) return [...S.sel].sort((a, b) => a - b).map((k) => S.list[k]).filter(Boolean);
  return S.list[i] ? [S.list[i]] : [];
}

function playFromList(i: number) {
  if (S.view.kind === "queue") {
    api.cmd("jump", i);
    return;
  }
  if (!S.list.length) return;
  api.play(
    S.list.map((s) => s.id),
    i,
  );
}

// ---------------- downloads view ----------------

/** Songs taken from a YouTube Mix (same as MIX_BATCH in rr-core links.rs). */
const MIX_BATCH = 50;

const isPlaylistLink = (u: string) => /[?&]list=[\w-]/.test(u);
/** YouTube Mix (auto-generated, list id RD…). RDCLAK… are real YouTube Music playlists. */
const isMixLink = (u: string) => /[?&]list=RD/.test(u) && !/[?&]list=RDCLAK/.test(u);
/** Mix ids like RD<id>, RDAMVM<id> and RDMM<id> carry their starting song. */
const mixHasSong = (u: string) => /[?&]list=RD(?:AMVM|MM)?[\w-]{11}(?:[&#]|$)/.test(u);
const isPurePlaylist = (u: string) =>
  (/\/playlist\?/.test(u) || (isPlaylistLink(u) && !/[?&]v=|youtu\.be\//.test(u))) && !(isMixLink(u) && mixHasSong(u));

function downloadsView(): string {
  const jobs = [...S.jobs.values()].reverse();
  return `
    <div class="head"><div><h1>Download</h1>
      <div class="sub">Paste a YouTube (or YouTube Music) link to a song, a playlist or a Mix. Songs are saved as audio files and play offline.</div></div></div>
    <div class="scroll">
      <div class="card">
        <div class="dl-input">
          <input type="text" id="url" placeholder="https://www.youtube.com/watch?v=…   or   …/playlist?list=…" spellcheck="false" />
        </div>
        <div id="dl-btns" style="display:flex;gap:8px;margin-top:10px">${dlButtons("")}</div>
      </div>
      ${
        jobs.length
          ? `<div class="card"><h3>This session</h3>${jobs.map(jobRow).join("")}</div>`
          : `<div class="empty" style="padding-top:20px">Tip: unlisted playlists work too — anyone with the link can download them.<br/>Re-downloading the same playlist later adds only the new songs.</div>`
      }
    </div>`;
}

function dlButtons(url: string): string {
  if (isMixLink(url)) {
    return (
      `<button class="primary" data-dl="playlist" title="A Mix has no end, so this takes the first ${MIX_BATCH} songs. Songs you already have are skipped.">Download Mix (${MIX_BATCH} songs)</button>` +
      (isPurePlaylist(url) ? "" : `<button data-dl="single">Just this song</button>`)
    );
  }
  if (isPlaylistLink(url)) {
    return (
      `<button class="primary" data-dl="playlist">Download whole playlist</button>` +
      (isPurePlaylist(url) ? "" : `<button data-dl="single">Just this song</button>`)
    );
  }
  return `<button class="primary" data-dl="single" ${url ? "" : "disabled"}>Download</button>`;
}

function jobRow(j: Job): string {
  const cls = j.status === "done" ? "done" : j.status === "failed" ? "failed" : "";
  return `
    <div class="job ${cls}" data-job="${j.id}">
      <div style="min-width:0"><div class="msg">${esc(j.msg)}</div><div class="url">${esc(j.url)}</div></div>
      <div>${j.status === "running" ? `<button data-cancel="${j.id}">Cancel</button>` : ""}</div>
      <div class="progress"><div style="width:${j.status === "running" ? j.percent : 100}%"></div></div>
      ${
        j.status === "failed" && j.log
          ? `<details class="log"><summary>Details</summary><pre>${esc(j.log)}</pre>
             <button data-copylog="${j.id}">Copy details</button></details>`
          : ""
      }
    </div>`;
}

async function startDownload(playlist: boolean) {
  const inp = $<HTMLInputElement>("#url");
  const url = inp.value.trim();
  if (!url) return;
  const id = await safe(api.download(url, playlist));
  if (id === undefined) return;
  S.jobs.set(id, { id, url, msg: "Starting…", percent: 0, status: "running", ok: 0 });
  inp.value = "";
  renderSide();
  renderMain();
}

function onDownloadEvent(ev: DlEvent) {
  const j = S.jobs.get(ev.job);
  if (!j) return;
  switch (ev.kind) {
    case "status":
      j.msg = ev.msg;
      j.percent = Number(/(\d+)%$/.exec(ev.msg)?.[1] ?? j.percent);
      break;
    case "progress": {
      const of = ev.count > 1 ? ` (${ev.index}/${ev.count})` : "";
      j.msg = `Downloading${of}: ${ev.title}`;
      j.percent = ev.count > 1 ? ((ev.index - 1 + ev.percent / 100) / ev.count) * 100 : ev.percent;
      break;
    }
    case "item":
      j.ok++;
      break;
    case "log":
      j.log = ev.text;
      return;
    case "done":
      if (ev.cancelled) {
        j.status = "cancelled";
        j.msg = `Cancelled after ${ev.ok} song${ev.ok === 1 ? "" : "s"}.`;
      } else if (ev.error) {
        j.status = "failed";
        j.msg = ev.error;
        toast(ev.error, 5000);
      } else {
        j.status = "done";
        const fails = ev.failed ? ` · ${ev.failed} unavailable` : "";
        j.msg = `Done — ${ev.ok} song${ev.ok === 1 ? "" : "s"}${ev.playlistTitle ? ` from “${ev.playlistTitle}”` : ""}${fails}`;
        toast(j.msg);
      }
      renderSide();
      break;
  }
  const row = document.querySelector(`.job[data-job="${j.id}"]`);
  if (row) row.outerHTML = jobRow(j);
}

// ---------------- settings view ----------------

function settingsView(): string {
  const s = S.settings;
  const chk = (key: keyof Settings, label: string, hint: string, cls = "") => `
    <div class="field ${cls}"><div class="lbl">${label}<span class="hint">${hint}</span></div>
      <div class="val"><input type="checkbox" data-set="${key}" ${s[key] ? "checked" : ""} /></div></div>`;
  return `
    <div class="head"><div><h1>Settings</h1></div></div>
    <div class="scroll">
      <div class="card"><h3>Look</h3>
        <div class="field"><div class="lbl">Theme</div><div class="val">
          <select data-set="theme"><option value="dark" ${s.theme === "dark" ? "selected" : ""}>Dark</option>
          <option value="light" ${s.theme === "light" ? "selected" : ""}>Light</option></select></div></div>
        <div class="field"><div class="lbl">Accent colour</div><div class="val">
          <input type="color" data-set="accent" value="${esc(s.accent)}" />
          <button data-act="reset-accent">Reset</button></div></div>
      </div>

      <div class="card"><h3>Playback</h3>
        <div class="field"><div class="lbl">Crossfade<span class="hint">Fade each song into the next. When it's off, songs play back to back with no gap.</span></div>
          <div class="val"><select data-set="crossfadeSecs" data-num>
          ${[0, 2, 4, 6, 8, 10, 12].map((n) => `<option value="${n}" ${(s.crossfadeSecs ?? 0) === n ? "selected" : ""}>${n ? `${n} seconds` : "Off"}</option>`).join("")}
          </select></div></div>
      </div>

      <div class="card desk"><h3>Background &amp; memory</h3>
        ${chk("minimizeToTray", "Minimize to tray", "Minimizing closes the window completely and keeps only the music playing — uses the least RAM.")}
        ${chk("closeToTray", "Keep playing when closed", "Closing the window keeps music going in the tray. Use the tray icon → Quit to exit.")}
        ${chk("mediaKeys", "Media keys", "Use the keyboard's play/pause, next and previous keys, and show the song in the Windows media overlay.")}
        ${chk("miniOnTop", "Mini player stays on top", "Keep the mini player above other windows.")}
      </div>

      <div class="card"><h3>Downloads</h3>
        <div class="field"><div class="lbl">Download folder<span class="hint path" title="${esc(S.info.musicDir)}">${esc(S.info.musicDir)}</span></div>
          <div class="val desk"><button data-act="pick-dir">Change…</button>${s.downloadDir ? `<button data-act="reset-dir">Default</button>` : ""}<button data-act="open-music">Open</button></div></div>
        ${chk("playlistFromDownload", "Make a playlist from playlist downloads", "Downloading a YouTube playlist also creates a matching playlist here.")}
        ${chk("autoUpdateDownloader", "Keep the downloader up to date", "Before a download, checks once a day for a newer yt-dlp and updates it. Nothing runs in the background.", "desk")}
        <div class="field desk"><div class="lbl">Downloader (yt-dlp)<span class="hint">${S.info.downloaderInstalled ? "Installed. If downloads start failing, YouTube probably changed something — update it." : "Installed automatically the first time you download (~50 MB, one time)."}</span></div>
          <div class="val"><button data-act="update-dl" ${S.info.downloaderInstalled ? "" : "disabled"}>Update</button>
          <button data-act="reinstall-dl">Reinstall</button></div></div>
      </div>

      <div class="card desk"><h3>Library</h3>
        <div class="field"><div class="lbl">Import a folder<span class="hint">Add music files you already have (mp3, m4a, flac, wav, ogg).</span></div>
          <div class="val"><button data-act="import">Import folder…</button></div></div>
      </div>

      <div class="card desk"><h3>Updates</h3>
        ${chk("autoUpdate", "Check for updates automatically", "Looks for a new version shortly after the app starts and once a day, and asks before installing anything.")}
        <div class="field"><div class="lbl">Check now<span class="hint">You're on version ${esc(S.info.version)}.</span></div>
          <div class="val"><button data-act="check-update">Check now</button></div></div>
      </div>

      <div class="card"><h3>About</h3>
        <div class="field"><div class="lbl">Rusty Record ${esc(S.info.version)}<span class="hint">Downloading from YouTube is against YouTube's Terms of Service. Only download things for your own personal listening.</span></div>
          <div class="val desk"><button data-act="open-data">Data folder</button></div></div>
      </div>
    </div>`;
}

async function saveSettings(patch: Partial<Settings>) {
  S.settings = { ...S.settings, ...patch };
  applyTheme(S.settings);
  await safe(api.saveSettings(S.settings));
}

// ---------------- player bar ----------------

function renderBar() {
  const p = S.player;
  const s = p?.current;
  $(".bar").innerHTML = `
    <div class="now">
      <div class="c" ${coverStyle(s)}></div>
      <div class="meta">
        <div class="t" title="${esc(s?.title ?? "")}">${esc(s?.title ?? "Nothing playing")}</div>
        <div class="a">${p?.error ? `<span class="err">${esc(p.error)}</span>` : esc(s?.artist ?? "")}</div>
      </div>
    </div>
    <div class="center">
      <div class="ctrls">
        <button class="icon ${p?.shuffle ? "on" : ""}" data-p="shuffle" title="Shuffle">${icon("shuffle")}</button>
        <button class="icon" data-p="prev" title="Previous">${icon("prev")}</button>
        <button class="icon play" data-p="toggle" title="Play/Pause (Space)">${icon(p?.playing ? "pause" : "play")}</button>
        <button class="icon" data-p="next" title="Next">${icon("next")}</button>
        <button ${repeatButtonAttrs(p?.repeat)} data-p="repeat">${icon("repeat")}</button>
      </div>
      <div class="seek">
        <span id="pos">${fmtTime(p?.position ?? 0)}</span>
        <input type="range" id="seek" min="0" max="${Math.max(1, p?.duration ?? 1)}" step="0.5" value="${p?.position ?? 0}" ${s ? "" : "disabled"} />
        <span>${fmtTime(p?.duration ?? 0)}</span>
      </div>
    </div>
    <div class="right">
      <button class="icon ${S.view.kind === "queue" ? "on" : ""}" data-p="queue" title="Queue">${icon("queue")}</button>
      <button class="icon" data-p="mute" title="Mute">${icon((p?.volume ?? 1) > 0 ? "volume" : "mute")}</button>
      <input type="range" id="vol" min="0" max="1" step="0.01" value="${p?.volume ?? S.settings.volume}" title="Volume" />
      <button class="icon" data-p="mini" title="Mini player">${icon("mini")}</button>
    </div>`;
}

function updateProgress() {
  if (S.seeking || !S.player) return;
  const seek = document.getElementById("seek") as HTMLInputElement | null;
  if (seek) seek.value = String(S.player.position);
  const pos = document.getElementById("pos");
  if (pos) pos.textContent = fmtTime(S.player.position);
}

let lastVolume = 0.7;

// ---------------- menus & modals ----------------

interface MenuItem {
  label?: string;
  act?: () => void;
  danger?: boolean;
  sep?: boolean;
  header?: string;
}

function closeMenu() {
  document.querySelectorAll(".menu").forEach((m) => m.remove());
}

function showMenu(x: number, y: number, items: MenuItem[]) {
  closeMenu();
  const m = document.createElement("div");
  m.className = "menu";
  items.forEach((it) => {
    const d = document.createElement("div");
    if (it.sep) d.className = "sep";
    else if (it.header) {
      d.className = "lbl";
      d.textContent = it.header;
    } else {
      d.className = "mi" + (it.danger ? " danger" : "");
      d.textContent = it.label ?? "";
      d.onclick = () => {
        closeMenu();
        it.act?.();
      };
    }
    m.append(d);
  });
  document.body.append(m);
  const r = m.getBoundingClientRect();
  m.style.left = `${Math.min(x, innerWidth - r.width - 8)}px`;
  m.style.top = `${Math.min(y, innerHeight - r.height - 8)}px`;
}

function promptModal(title: string, fields: { label: string; value: string }[], okText = "Save"): Promise<string[] | null> {
  return new Promise((resolve) => {
    const bg = document.createElement("div");
    bg.className = "modal-bg";
    bg.innerHTML = `<form class="modal"><h3>${esc(title)}</h3>
      ${fields.map((f, i) => `<label>${esc(f.label)}<input type="text" name="f${i}" value="${esc(f.value)}" /></label>`).join("")}
      <div class="btns"><button type="button" data-x>Cancel</button><button class="primary" type="submit">${esc(okText)}</button></div></form>`;
    const done = (v: string[] | null) => {
      bg.remove();
      resolve(v);
    };
    bg.querySelector("form")!.onsubmit = (e) => {
      e.preventDefault();
      done(fields.map((_, i) => (bg.querySelector(`[name=f${i}]`) as HTMLInputElement).value));
    };
    bg.querySelector("[data-x]")!.addEventListener("click", () => done(null));
    bg.addEventListener("mousedown", (e) => e.target === bg && done(null));
    bg.addEventListener("keydown", (e) => e.key === "Escape" && done(null));
    document.body.append(bg);
    const first = bg.querySelector("input") as HTMLInputElement;
    first.focus();
    first.select();
  });
}

async function newPlaylist(songIds?: number[]) {
  const r = await promptModal("New playlist", [{ label: "Name", value: "" }], "Create");
  if (!r || !r[0].trim()) return;
  const id = await safe(api.createPlaylist(r[0], songIds));
  if (id === undefined) return;
  S.playlists = await api.playlists();
  if (songIds?.length) {
    renderSide();
    toast(`Created “${r[0].trim()}” with ${songIds.length} song${songIds.length === 1 ? "" : "s"}`);
  } else go({ kind: "playlist", id });
}

async function addTo(pl: Playlist, songs: Song[]) {
  const n = await safe(api.addToPlaylist(pl.id, songs.map((s) => s.id)));
  if (n === undefined) return;
  S.playlists = await api.playlists();
  renderSide();
  toast(n ? `Added ${n} to “${pl.name}”` : `Already in “${pl.name}”`);
}

function songMenu(x: number, y: number, i: number) {
  const songs = targetSongs(i);
  if (!songs.length) return;
  const one = songs.length === 1 ? songs[0] : null;
  const v = S.view;
  const items: MenuItem[] = [
    { label: one ? "Play" : `Play ${songs.length} songs`, act: () => (one ? playFromList(i) : api.play(songs.map((s) => s.id), 0)) },
  ];
  if (v.kind !== "queue") {
    if (one) items.push({ label: "Play next", act: () => api.playNext(one.id).then(() => toast("Playing next")) });
    items.push({ label: "Add to queue", act: () => api.enqueue(songs.map((s) => s.id)).then(() => toast("Added to queue")) });
  }
  items.push({ sep: true }, { header: "Add to playlist" }, { label: "+ New playlist…", act: () => newPlaylist(songs.map((s) => s.id)) });
  S.playlists
    .filter((p) => !(v.kind === "playlist" && v.id === p.id))
    .forEach((p) => items.push({ label: p.name, act: () => addTo(p, songs) }));
  items.push({ sep: true });
  if (one) items.push({ label: "Edit title / artist…", act: () => editSong(one) });
  if (v.kind === "playlist") {
    const pid = v.id;
    items.push({
      label: "Remove from this playlist",
      act: async () => {
        for (const s of songs) await api.removeFromPlaylist(pid, s.id);
        S.playlists = await api.playlists();
        renderSide();
        renderMain(true);
      },
    });
  }
  if (v.kind !== "queue") items.push({ label: "Delete from library…", danger: true, act: () => deleteSongs(songs) });
  showMenu(x, y, items);
}

async function editSong(s: Song) {
  const r = await promptModal("Edit song", [
    { label: "Title", value: s.title },
    { label: "Artist", value: s.artist },
  ]);
  if (!r) return;
  await safe(api.updateSong(s.id, r[0], r[1]));
  await reloadLibrary();
}

async function deleteSongs(songs: Song[]) {
  const what = songs.length === 1 ? `“${songs[0].title}”` : `${songs.length} songs`;
  const yes = await ask(`Delete ${what} from your library?\n\nThe audio file${songs.length === 1 ? " is" : "s are"} deleted from disk too.`, {
    title: "Delete songs",
    kind: "warning",
    okLabel: "Delete",
    cancelLabel: "Cancel",
  });
  if (!yes) return;
  const n = await safe(api.deleteSongs(songs.map((s) => s.id), true));
  S.sel.clear();
  await reloadLibrary();
  if (n) toast(`Deleted ${n} song${n === 1 ? "" : "s"}`);
}

async function importFolder() {
  const dir = await openDialog({ directory: true, title: "Import music from a folder" });
  if (!dir || Array.isArray(dir)) return;
  const n = await safe(api.importFolder(dir));
  if (n !== undefined) toast(n ? `Imported ${n} song${n === 1 ? "" : "s"}` : "No new music files found there");
}

// ---------------- events ----------------

function wireEvents() {
  const app = $(".app");

  app.addEventListener("click", async (e) => {
    const t = e.target as HTMLElement;
    closeMenu();

    const navEl = t.closest<HTMLElement>("[data-nav]");
    if (navEl) return go({ kind: navEl.dataset.nav as "library" });
    const plEl = t.closest<HTMLElement>("[data-pl]");
    if (plEl) return go({ kind: "playlist", id: Number(plEl.dataset.pl) });

    const more = t.closest<HTMLElement>("[data-more]");
    if (more) {
      const i = Number(more.dataset.more);
      const r = more.getBoundingClientRect();
      return songMenu(r.left, r.bottom, i);
    }

    const row = t.closest<HTMLElement>(".row[data-i]");
    if (row) {
      const i = Number(row.dataset.i);
      // Phones: tap plays, long-press opens the menu.
      if (IS_PHONE) return playFromList(i);
      if (e.shiftKey && S.anchor >= 0) {
        S.sel.clear();
        for (let k = Math.min(S.anchor, i); k <= Math.max(S.anchor, i); k++) S.sel.add(k);
      } else if (e.ctrlKey || e.metaKey) {
        S.sel.has(i) ? S.sel.delete(i) : S.sel.add(i);
        S.anchor = i;
      } else {
        S.sel.clear();
        S.sel.add(i);
        S.anchor = i;
      }
      return refreshSelection();
    }

    const p = t.closest<HTMLElement>("[data-p]")?.dataset.p;
    if (p) {
      const st = S.player;
      if (p === "shuffle") return api.cmd("shuffle", st?.shuffle ? 0 : 1);
      if (p === "repeat") return api.cmd("repeat", nextRepeat(st?.repeat));
      if (p === "queue") return go(S.view.kind === "queue" ? { kind: "library" } : { kind: "queue" });
      if (p === "mini") return api.toggleMini();
      if (p === "mute") {
        const v = st?.volume ?? 0;
        if (v > 0) lastVolume = v;
        return api.cmd("volume", v > 0 ? 0 : lastVolume || 0.7);
      }
      return api.cmd(p);
    }

    const dl = t.closest<HTMLElement>("[data-dl]")?.dataset.dl;
    if (dl) return startDownload(dl === "playlist");
    const cancel = t.closest<HTMLElement>("[data-cancel]")?.dataset.cancel;
    if (cancel) return api.cancelDownload(Number(cancel));
    const copyLog = t.closest<HTMLElement>("[data-copylog]")?.dataset.copylog;
    if (copyLog) {
      const j = S.jobs.get(Number(copyLog));
      return j?.log && navigator.clipboard.writeText(`${j.url}\n${j.msg}\n\n${j.log}`).then(() => toast("Copied"));
    }

    const act = t.closest<HTMLElement>("[data-act]")?.dataset.act;
    switch (act) {
      case "drawer":
        return app.classList.toggle("drawer-open");
      case "new-playlist":
        return newPlaylist();
      case "play-all":
        return S.list.length && api.play(S.list.map((s) => s.id), 0);
      case "shuffle-all":
        if (!S.list.length) return;
        await api.cmd("shuffle", 1);
        return api.play(S.list.map((s) => s.id), Math.floor(Math.random() * S.list.length));
      case "import":
        return importFolder();
      case "rename-playlist": {
        const pl = S.playlists.find((x) => S.view.kind === "playlist" && x.id === S.view.id);
        if (!pl) return;
        const r = await promptModal("Rename playlist", [{ label: "Name", value: pl.name }]);
        if (!r || !r[0].trim()) return;
        await safe(api.renamePlaylist(pl.id, r[0]));
        S.playlists = await api.playlists();
        renderSide();
        return renderMain(true);
      }
      case "delete-playlist": {
        const pl = S.playlists.find((x) => S.view.kind === "playlist" && x.id === S.view.id);
        if (!pl) return;
        const yes = await ask(`Delete the playlist “${pl.name}”?\n\nThe songs stay in your library.`, {
          title: "Delete playlist",
          kind: "warning",
          okLabel: "Delete",
          cancelLabel: "Cancel",
        });
        if (!yes) return;
        await safe(api.deletePlaylist(pl.id));
        S.playlists = await api.playlists();
        return go({ kind: "library" });
      }
      case "pick-dir": {
        const dir = await openDialog({ directory: true, title: "Where should downloads go?" });
        if (!dir || Array.isArray(dir)) return;
        await saveSettings({ downloadDir: dir });
        return renderMain(true);
      }
      case "reset-dir":
        await saveSettings({ downloadDir: "" });
        return renderMain(true);
      case "reset-accent":
        await saveSettings({ accent: "#e2703a" });
        return renderMain(true);
      case "open-music":
        return safe(api.openFolder("music"));
      case "open-data":
        return safe(api.openFolder("data"));
      case "update-dl":
      case "reinstall-dl": {
        const b = t.closest("button")!;
        b.disabled = true;
        b.textContent = act === "update-dl" ? "Updating…" : "Reinstalling…";
        const msg = await safe(act === "update-dl" ? api.updateDownloader() : api.reinstallDownloader());
        if (msg) toast(msg, 4000);
        return renderMain(true);
      }
      case "check-update": {
        const b = t.closest("button")!;
        b.disabled = true;
        b.textContent = "Checking…";
        const msg = await safe(api.checkForUpdates());
        if (msg) toast(msg, 4000);
        return renderMain(true);
      }
    }
  });

  app.addEventListener("dblclick", (e) => {
    const row = (e.target as HTMLElement).closest<HTMLElement>(".row[data-i]");
    if (row && !(e.target as HTMLElement).closest("button")) playFromList(Number(row.dataset.i));
  });

  app.addEventListener("contextmenu", (e) => {
    const row = (e.target as HTMLElement).closest<HTMLElement>(".row[data-i]");
    e.preventDefault();
    if (!row) return;
    const i = Number(row.dataset.i);
    if (!S.sel.has(i)) {
      S.sel.clear();
      S.sel.add(i);
      S.anchor = i;
      refreshSelection();
    }
    songMenu(e.clientX, e.clientY, i);
  });

  app.addEventListener("input", (e) => {
    const t = e.target as HTMLInputElement;
    if (t.id === "seek") {
      S.seeking = true;
      $("#pos").textContent = fmtTime(Number(t.value));
    } else if (t.id === "vol") {
      api.cmd("volume", Number(t.value));
    } else if (t.id === "search") {
      S.search = t.value;
      clearTimeout(searchTimer);
      searchTimer = window.setTimeout(() => renderMain(), 180);
    } else if (t.id === "url") {
      $("#dl-btns").innerHTML = dlButtons(t.value.trim());
    } else if (t.dataset.set === "accent") {
      document.documentElement.style.setProperty("--accent", t.value);
    }
  });

  app.addEventListener("change", (e) => {
    const t = e.target as HTMLInputElement;
    if (t.id === "seek") {
      api.cmd("seek", Number(t.value));
      setTimeout(() => (S.seeking = false), 300);
    }
    const key = t.dataset.set as keyof Settings | undefined;
    if (key) {
      const value = t.type === "checkbox" ? t.checked : "num" in t.dataset ? Number(t.value) : t.value;
      saveSettings({ [key]: value } as Partial<Settings>);
    }
  });

  app.addEventListener("keydown", (e) => {
    const t = e.target as HTMLInputElement;
    if (t.id === "url" && e.key === "Enter") {
      const u = t.value.trim();
      startDownload(isPlaylistLink(u));
    }
  });

  // ---- drag & drop: reorder playlists, drop songs onto sidebar playlists ----
  let dragFrom = -1;
  app.addEventListener("dragstart", (e) => {
    const row = (e.target as HTMLElement).closest<HTMLElement>(".row[data-i]");
    if (!row) return;
    dragFrom = Number(row.dataset.i);
    if (!S.sel.has(dragFrom)) {
      S.sel.clear();
      S.sel.add(dragFrom);
      refreshSelection();
    }
    row.classList.add("dragging");
    e.dataTransfer!.effectAllowed = "copyMove";
    e.dataTransfer!.setData("text/plain", JSON.stringify(targetSongs(dragFrom).map((s) => s.id)));
  });
  app.addEventListener("dragend", () => {
    document.querySelectorAll(".dragging,.over,.drop").forEach((el) => el.classList.remove("dragging", "over", "drop"));
    dragFrom = -1;
  });
  app.addEventListener("dragover", (e) => {
    const t = e.target as HTMLElement;
    const pl = t.closest<HTMLElement>("[data-pl]");
    const row = t.closest<HTMLElement>(".row[data-reorder]");
    if (pl || (row && dragFrom >= 0)) {
      e.preventDefault();
      document.querySelectorAll(".over,.drop").forEach((el) => el.classList.remove("over", "drop"));
      (pl ?? row)!.classList.add(pl ? "drop" : "over");
    }
  });
  app.addEventListener("drop", async (e) => {
    e.preventDefault();
    const t = e.target as HTMLElement;
    const plEl = t.closest<HTMLElement>("[data-pl]");
    const ids: number[] = JSON.parse(e.dataTransfer?.getData("text/plain") || "[]");
    if (plEl) {
      const pl = S.playlists.find((p) => p.id === Number(plEl.dataset.pl));
      const songs = S.list.filter((s) => ids.includes(s.id));
      if (pl && songs.length) await addTo(pl, songs);
      return;
    }
    const row = t.closest<HTMLElement>(".row[data-reorder]");
    if (row && dragFrom >= 0 && S.view.kind === "playlist") {
      const to = Number(row.dataset.i);
      const moving = S.list.filter((s) => ids.includes(s.id));
      const rest = S.list.filter((s) => !ids.includes(s.id));
      const target = S.list[to];
      let at = rest.indexOf(target);
      if (at < 0) at = rest.length;
      rest.splice(at, 0, ...moving);
      await safe(api.reorderPlaylist(S.view.id, rest.map((s) => s.id)));
      S.sel.clear();
      renderMain(true);
    }
  });

  // ---- keyboard ----
  document.addEventListener("keydown", (e) => {
    const typing = (e.target as HTMLElement).matches("input[type=text],input[type=search],select");
    if (e.key === "Escape") closeMenu();
    if (typing) return;
    if (e.code === "Space") {
      e.preventDefault();
      api.cmd("toggle");
    } else if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === "f") {
      e.preventDefault();
      if (S.view.kind !== "library") go({ kind: "library" });
      setTimeout(() => $<HTMLInputElement>("#search")?.focus(), 50);
    } else if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === "a" && S.list.length) {
      e.preventDefault();
      S.list.forEach((_, i) => S.sel.add(i));
      refreshSelection();
    } else if (e.key === "Delete" && S.sel.size && S.view.kind === "library") {
      deleteSongs([...S.sel].map((i) => S.list[i]).filter(Boolean));
    } else if (e.key === "Enter" && S.sel.size === 1) {
      playFromList([...S.sel][0]);
    } else if (e.key.toLowerCase() === "r" && !e.ctrlKey && !e.metaKey && !e.altKey) {
      // R: repeat off → repeat all → loop this song.
      api.cmd("repeat", nextRepeat(S.player?.repeat));
    } else if (e.ctrlKey && e.key === "ArrowRight") {
      api.cmd("next");
    } else if (e.ctrlKey && e.key === "ArrowLeft") {
      api.cmd("prev");
    }
  });
  document.addEventListener("mousedown", (e) => {
    if (!(e.target as HTMLElement).closest(".menu")) closeMenu();
  });
}

let searchTimer = 0;

(IS_MINI ? mini() : main()).catch((e) => {
  document.body.innerHTML = `<pre style="padding:20px;color:#e5484d;white-space:pre-wrap">Rusty Record failed to start:\n${esc(errMsg(e))}</pre>`;
});
