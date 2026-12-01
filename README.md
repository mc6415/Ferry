<p align="center">
  <img src="static/logo.svg" width="96" height="96" alt="Ferry icon">
</p>

<h1 align="center">Ferry</h1>

<p align="center">
  Ferry your Steam games across from another PC on your network, straight into your local Steam<br>
  library: uncompressed, over SMB, and much faster than Steam's own network transfer.
</p>

<p align="center">
  <img alt="Linux" src="https://img.shields.io/badge/Linux-supported-4cc38a?logo=linux&logoColor=white">
  <img alt="Windows" src="https://img.shields.io/badge/Windows-supported-4cc38a?logo=windows&logoColor=white">
  <img alt="Built with Tauri" src="https://img.shields.io/badge/Tauri_2-24C8DB?logo=tauri&logoColor=white">
  <img alt="Rust" src="https://img.shields.io/badge/Rust-000000?logo=rust&logoColor=white">
  <img alt="Svelte" src="https://img.shields.io/badge/Svelte_5-FF3E00?logo=svelte&logoColor=white">
</p>

<p align="center">
  <img src="docs/screenshots/list.webp" alt="Ferry showing a shared library with a banner for the selected game" width="840">
</p>

## Features

- **See what's on the other PC.** Every game on the share with its art, size and status:
  installed, update available, not installed, or new since your last visit.
- **Copy at full network speed.** Straight file copies over SMB, 4 files at a time, no
  compression, no Steam download queue.
- **Safe and resumable.** Steam never sees a half-copied game, interrupted copies pick up
  where they left off, and updates only copy what changed.
- **See what's slowing a copy down.** Ferry shows whether it's mostly waiting on the source (or
  network) or the destination drive, along with this PC's network speed, and keeps a log of
  each copy.
- **Stop after this game** finishes the current game and leaves the rest for later.
- **Optimise an SSD (TRIM)** from Settings on Windows.
- **Live progress.** Speed graph, time left, a per-game queue, and progress on your taskbar.
- **Restart Steam in one click** when the copy finishes, so the new games show up straight away.
- **Move games between libraries** on the same PC, much faster than Steam's own move: pick one
  of your libraries as the source and press **Move**. Instant on the same drive.
- **Delete local copies** of installed games from the app, e.g. to copy one again. Only the
  copy on the PC running Ferry is removed, never the share.
- **Tunable** in Settings: parallel file copies (4, 8, 16, or Dynamic to tune itself as it
  copies) for games made of lots of small files, and unbuffered writes for a steadier speed on
  big files.
- **Driven entirely from the keyboard** if you like (see below).
- **List or grid view,** filters for missing, outdated and new games, and a review of your
  selection before you copy.
- **Fits small screens:** hide the stats and the game banner to give the list more room, e.g.
  on a handheld with high display scaling.

<table>
  <tr>
    <td><img src="docs/screenshots/grid.webp" alt="Grid view with cover art cards"></td>
    <td><img src="docs/screenshots/copy.webp" alt="A copy in progress with a speed graph and queue"></td>
  </tr>
  <tr>
    <td align="center"><sub>Grid view</sub></td>
    <td align="center"><sub>Copy in progress</sub></td>
  </tr>
</table>

<sub>Screenshots use a sample library.</sub>

## Getting started

1. **Share the Steam folder** on the PC that has the games (e.g. as an SMB share called
   `SteamShare`). The Steam root, a library root or the `steamapps` folder all work.
2. **Download Ferry** for the other PC from [Releases](../../releases/latest):
   - **Windows:** `-setup.exe`
   - **Linux:** `.AppImage` (any distro), `.deb` (Debian/Ubuntu) or `.rpm` (Fedora)
3. **Connect to the share:**
   - **Windows:** enter the network path, e.g. `\\MY-PC\SteamShare`
   - **Linux:** mount the share first (file manager, or `/etc/fstab` with `cifs`), then pick the
     mounted folder
4. **Pick games, copy, and restart Steam.** The games show up as installed.

> **Coming from Steam Sharing?** Ferry is the same app, renamed in v0.4.0. It installs as a
> separate app, so uninstall Steam Sharing afterwards. You'll need to pick your share again once.

## Keyboard shortcuts

| Key | Action |
|---|---|
| `↑` `↓` | Move through games (`←` `→` too in grid view) |
| `←` `→` | Jump to the next / previous letter (`Shift` + `←` `→` in grid view) |
| `Page Up` `Page Down` `Home` `End` | Jump a page / to the start or end |
| `Space` | Select or deselect the highlighted game |
| `/` | Search. Press `↓` or `Enter` to jump into the results |
| `S` | Review only the selected games |
| `Ctrl` + `A` | Select every game shown |
| `Ctrl` + `Enter` | Start copying |
| `Esc` | Clear the search, leave the review, or clear the selection |

## How it works

1. The app reads every `appmanifest_*.acf` on the share to list the games, their size, build and
   platform.
2. Selected games are copied into `steamapps/common/<installdir>` in the chosen local library,
   followed by their depot manifests and **the app manifest last**, so Steam never sees a
   half-copied game.
3. On its next start, Steam picks the games up as installed.

Details:

- Files are written as `*.sscopy-partial` and renamed when complete. Re-running a copy skips
  files whose size and modified time already match, so interrupted copies resume and updates
  are quick.
- There's a free-space check before each game.
- On Linux the executable bit is restored for ELF binaries and scripts (SMB often drops it).
- Native Linux builds are flagged when running on Windows, since they won't run there.
- When re-copying an updated game, files the update removed on the share are left in the local
  copy.
- Cover art comes from Steam's art cache on the share, falling back to the Steam CDN.

Moving games:

- **Move** appears when the source is one of the PC's own Steam libraries. It needs Steam to
  be closed, so Steam can't rewrite a manifest mid-move (the dialog can quit it for you).
- On the same drive the game's folder is renamed, which is instant. To another drive it's copied
  like any other game, and the original is removed only once the copy has fully succeeded.
- The game's Proton prefix (`compatdata/<appid>`, where many games keep their saves) moves with
  it. If the new library already has one, the old one is left where it is.

Slow copies:

- **Waiting on** is based on how long Ferry spends reading (the source drive or the network,
  which it can't tell apart) and writing, closing and renaming files (the destination drive).
  Short copies don't show it. It can't see an SSD's cache, or say why a drive is slow. A fast
  copy is always waiting on something, so it doesn't mean there's a problem.
- **Held up by the destination drive** adds up the time when writing, closing and renaming files
  took most of the workers' time, to the nearest second or so. It shows slow spells that the
  overall result can hide. Times under 3 seconds aren't shown.
- Games with lots of small files are slow because each file has to be opened and finished
  separately, and antivirus scanning can add a lot to that. Setting **Parallel file copies** to
  8 may help.
- **Parallel reads for big files** shares 4 reads between the files of 4 MB or more being
  copied, so one big file on its own gets all 4. Each file is still written from start to
  end. It's experimental: compare the logs with it on and off. With it on, `read` in the logs
  is the time spent waiting for the next part of a big file, including opening it again.
- Without unbuffered writes, the system can hold writes in memory, which hides a slow drive for
  a while. Files under 64 MB are always written that way. The logs keep the two kinds apart.
- The network speeds shown are this PC's links. The other PC's link, or one between switches,
  could be slower.
- Logs are JSON Lines files: `%LOCALAPPDATA%\dev.mcoombes.ferry\logs` on Windows, and
  `~/.local/share/dev.mcoombes.ferry/logs` on Linux. Ferry keeps the latest 50 at most, up to about
  20 MB. Times under `timesMs` are added up over all the files being copied at once, so they
  can be longer than the copy took.
- TRIM runs `defrag <drive>: /L` as admin, after Windows asks. Ferry itself never runs as admin.

## Develop

```sh
npm install
npm run tauri dev
cd src-tauri && cargo test
```

Building needs Rust, Node.js and the [Tauri prerequisites](https://v2.tauri.app/start/prerequisites/)
for your OS. Windows also needs the WebView2 runtime (preinstalled on Windows 10/11) and the MSVC
build tools.

```sh
npm run tauri build
```

Build on each OS you want a binary for: Linux produces `.deb`, `.rpm` and AppImage; Windows
produces a `-setup.exe` (NSIS) installer.

> **Windows installer:** `src-tauri/windows/installer.nsi` is a copy of Tauri's NSIS template,
> changed so upgrading installs straight over the older version instead of asking to uninstall
> it first. When upgrading `@tauri-apps/cli`, replace it with that version's template and
> re-apply the change marked `Ferry:`.

> **Linux note:** the window is opaque with square corners on Linux
> (`src-tauri/tauri.linux.conf.json`). WebKitGTK 2.54 only draws a transparent window properly if
> the whole window is redrawn every frame, which cost about a CPU core and made the app sluggish.
> Windows keeps the rounded, transparent window. The Linux file replaces the whole window entry
> in `tauri.conf.json`, so keep the two in sync.

## Releases

GitHub Actions (`.github/workflows/release.yml`) builds the Linux and Windows installers and
publishes them as a release for the version in `src-tauri/tauri.conf.json`.

- **To publish a release,** bump `version` in `src-tauri/tauri.conf.json` (and `package.json` /
  `src-tauri/Cargo.toml` to match), add a section for it to [`CHANGELOG.md`](CHANGELOG.md), and
  merge to `main`.
- **Release notes** come from that version's `CHANGELOG.md` section. If there isn't one, they
  list the PRs merged since the last release instead.
- Merges that don't change the version don't build anything.
- **To rebuild the current release** (e.g. after a failed build), run the workflow manually from
  the Actions tab.
