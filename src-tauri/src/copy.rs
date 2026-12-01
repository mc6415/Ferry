//! Copies game folders + manifests from a source `steamapps` into a local library.

use crate::steam::{self, Manifest};
use filetime::FileTime;
use serde::Serialize;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const BUF_SIZE: usize = 4 * 1024 * 1024;
/// Files copied at once when the caller doesn't say. More helps games with lots of small
/// files over SMB; fewer is kinder to hard drives.
pub const DEFAULT_WORKERS: usize = 4;
/// Upper bound on parallel file copies, whatever the caller asks for.
pub const MAX_WORKERS: usize = 32;
/// Files at least this big count as "big". Big files are never copied more than
/// `BIG_FILE_WORKERS` at a time (more just floods the write cache), and are the ones written
/// unbuffered when that's turned on. The other workers stick to smaller files.
const BIG_FILE: u64 = 64 * 1024 * 1024;
const BIG_FILE_WORKERS: usize = 4;
/// Unbuffered writes must line up with the disk's sectors. 4 KiB covers 512 B and 4 KiB sectors.
const ALIGN: usize = 4096;

#[derive(Debug, Clone, Copy)]
pub struct CopyOptions {
    /// Files copied at once (clamped to 1..=MAX_WORKERS). Ignored when `dynamic` is on.
    pub workers: usize,
    /// Write big files straight to disk, bypassing the OS write cache.
    pub unbuffered: bool,
    /// Pick the number of workers as the copy runs, by watching the speed (see [`Tuner`]).
    pub dynamic: bool,
    pub mode: Mode,
}

/// Copy a game, or move it: copy then remove the original (or just rename it on the same drive).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Mode {
    #[default]
    Copy,
    Move,
}

impl Default for CopyOptions {
    fn default() -> Self {
        Self { workers: DEFAULT_WORKERS, unbuffered: false, dynamic: false, mode: Mode::Copy }
    }
}

/// Worker counts dynamic mode moves between. It starts at the default (4) and never goes lower.
const DYNAMIC_LEVELS: [usize; 5] = [4, 6, 8, 12, 16];
/// How often dynamic mode measures the speed and decides.
const TUNE_WINDOW: Duration = Duration::from_secs(2);
/// A step up has to beat the speed before it by this much to be kept.
const TUNE_GAIN: f64 = 1.05;
/// Windows to wait after a step up didn't help before trying again.
const TUNE_HOLD: u32 = 5;

/// Hill-climbing worker count for dynamic mode. Fed the copy speed once per window, it tries
/// one step up the ladder at a time, keeps the step if the speed improved, and otherwise steps
/// back down and waits a while before trying again (what helps changes as a game moves from big
/// files to small ones).
#[derive(Debug)]
struct Tuner {
    level: usize,
    /// Speed at the current level, from the last window that wasn't a trial.
    baseline: f64,
    /// The current level is a trial step up, judged at the end of this window.
    trying: bool,
    hold: u32,
}

impl Tuner {
    fn new() -> Self {
        // Measure the starting level for one window before trying anything.
        Self { level: 0, baseline: 0.0, trying: false, hold: 1 }
    }

    fn workers(&self) -> usize {
        DYNAMIC_LEVELS[self.level]
    }

    /// Takes the speed (bytes/s) over the last window and returns the worker count for the next.
    fn update(&mut self, rate: f64) -> usize {
        if rate <= 0.0 {
            // Nothing moved (e.g. opening a burst of files): no information.
            return self.workers();
        }
        if self.trying {
            self.trying = false;
            if rate >= self.baseline * TUNE_GAIN {
                // That step helped: keep it and try the next one straight away.
                self.baseline = rate;
                self.try_step_up();
            } else {
                self.level -= 1;
                self.hold = TUNE_HOLD;
            }
        } else {
            self.baseline = rate;
            if self.hold > 0 {
                self.hold -= 1;
            } else {
                self.try_step_up();
            }
        }
        self.workers()
    }

    fn try_step_up(&mut self) {
        if self.level + 1 < DYNAMIC_LEVELS.len() {
            self.level += 1;
            self.trying = true;
        } else {
            // At the top: re-check from time to time that it's still worth it.
            self.hold = TUNE_HOLD;
        }
    }
}
const PARTIAL_SUFFIX: &str = ".sscopy-partial";
/// SMB and FAT round timestamps, so allow some slack when deciding a file is unchanged.
const MTIME_SLACK_SECS: i64 = 2;

#[derive(Debug, Clone, Serialize)]
// rename_all only renames the variant tags; rename_all_fields is needed for the fields the UI reads.
#[serde(rename_all = "camelCase", rename_all_fields = "camelCase", tag = "kind")]
pub enum Event {
    Progress {
        game_index: usize,
        game_count: usize,
        appid: String,
        name: String,
        phase: &'static str,
        bytes_done: u64,
        bytes_total: u64,
        files_done: usize,
        files_total: usize,
        skipped_files: usize,
        current_file: String,
        /// Files being copied at once right now (changes over time with dynamic workers).
        workers: usize,
    },
    GameDone {
        appid: String,
        name: String,
        ok: bool,
        message: String,
    },
    Finished {
        cancelled: bool,
        succeeded: usize,
        failed: usize,
    },
}

#[derive(Debug)]
enum CopyError {
    Cancelled,
    Failed(String),
}

impl From<String> for CopyError {
    fn from(s: String) -> Self {
        CopyError::Failed(s)
    }
}

fn io_err(path: &Path, e: std::io::Error) -> CopyError {
    CopyError::Failed(format!("{}: {e}", path.display()))
}

struct FileItem {
    rel: PathBuf,
    size: u64,
    mtime: FileTime,
    #[cfg(unix)]
    mode: u32,
}

pub fn run(
    source_steamapps: &Path,
    target_library: &Path,
    appids: &[String],
    opts: CopyOptions,
    cancel: &AtomicBool,
    report: &(dyn Fn(Event) + Sync),
) {
    let opts = CopyOptions { workers: opts.workers.clamp(1, MAX_WORKERS), ..opts };
    let dst_apps = target_library.join("steamapps");
    let (mut ok, mut failed) = (0, 0);
    for (i, appid) in appids.iter().enumerate() {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        let ctx = GameCtx { index: i, count: appids.len(), appid: appid.clone(), name: appid.clone() };
        let (name, result) = match opts.mode {
            Mode::Copy => copy_game(source_steamapps, &dst_apps, ctx, opts, cancel, report),
            Mode::Move => move_game(source_steamapps, &dst_apps, ctx, opts, cancel, report, true),
        };
        let (good, message) = match result {
            Ok(msg) => (true, msg),
            Err(CopyError::Cancelled) => (false, "Cancelled".into()),
            Err(CopyError::Failed(e)) => (false, e),
        };
        if good { ok += 1 } else { failed += 1 }
        report(Event::GameDone { appid: appid.clone(), name, ok: good, message });
    }
    report(Event::Finished { cancelled: cancel.load(Ordering::Relaxed), succeeded: ok, failed });
}

struct GameCtx {
    index: usize,
    count: usize,
    appid: String,
    name: String,
}

fn copy_game(
    src_apps: &Path,
    dst_apps: &Path,
    mut ctx: GameCtx,
    opts: CopyOptions,
    cancel: &AtomicBool,
    report: &(dyn Fn(Event) + Sync),
) -> (String, Result<String, CopyError>) {
    let manifest_name = format!("appmanifest_{}.acf", ctx.appid);
    let manifest = match steam::read_manifest(&src_apps.join(&manifest_name)) {
        Ok(m) => m,
        Err(e) => return (ctx.name, Err(e.into())),
    };
    ctx.name = manifest.name.clone();
    let name = ctx.name.clone();
    (name, copy_game_inner(src_apps, dst_apps, &manifest, &manifest_name, &ctx, opts, cancel, report))
}

#[allow(clippy::too_many_arguments)]
fn copy_game_inner(
    src_apps: &Path,
    dst_apps: &Path,
    manifest: &Manifest,
    manifest_name: &str,
    ctx: &GameCtx,
    opts: CopyOptions,
    cancel: &AtomicBool,
    report: &(dyn Fn(Event) + Sync),
) -> Result<String, CopyError> {
    let progress = |phase: &'static str, bytes_done, bytes_total, files_done, files_total, skipped_files, current_file: String, workers| {
        report(Event::Progress {
            game_index: ctx.index,
            game_count: ctx.count,
            appid: ctx.appid.clone(),
            name: ctx.name.clone(),
            phase,
            bytes_done,
            bytes_total,
            files_done,
            files_total,
            skipped_files,
            current_file,
            workers,
        })
    };

    let src_dir = src_apps.join("common").join(&manifest.installdir);
    let dst_dir = dst_apps.join("common").join(&manifest.installdir);
    if !src_dir.is_dir() {
        return Err(format!("Game folder not found on source: {}", src_dir.display()).into());
    }
    if let (Ok(a), Ok(b)) = (fs::canonicalize(&src_dir), fs::canonicalize(&dst_dir))
        && a == b {
            return Err("Source and destination are the same folder".to_string().into());
        }

    // 1. Scan source and work out what actually needs copying.
    progress("scanning", 0, 0, 0, 0, 0, String::new(), 0);
    let mut dirs = Vec::new();
    let mut links = Vec::new();
    let mut to_copy = Vec::new();
    let mut skipped = 0usize;
    for entry in walkdir::WalkDir::new(&src_dir).follow_links(false) {
        if cancel.load(Ordering::Relaxed) {
            return Err(CopyError::Cancelled);
        }
        let entry = entry.map_err(|e| e.to_string())?;
        let rel = entry.path().strip_prefix(&src_dir).unwrap().to_path_buf();
        let ft = entry.file_type();
        if ft.is_dir() {
            dirs.push(rel);
        } else if ft.is_symlink() {
            links.push(rel);
        } else if ft.is_file() {
            let meta = entry.metadata().map_err(|e| e.to_string())?;
            let item = FileItem {
                size: meta.len(),
                mtime: FileTime::from_last_modification_time(&meta),
                #[cfg(unix)]
                mode: std::os::unix::fs::PermissionsExt::mode(&meta.permissions()),
                rel,
            };
            if is_up_to_date(&dst_dir.join(&item.rel), &item) {
                skipped += 1;
            } else {
                to_copy.push(item);
            }
            if (to_copy.len() + skipped).is_multiple_of(500) {
                progress("scanning", 0, 0, 0, to_copy.len() + skipped, skipped, String::new(), 0);
            }
        }
    }
    let bytes_total: u64 = to_copy.iter().map(|f| f.size).sum();
    let files_total = to_copy.len() + skipped;

    // 2. Make sure it fits (keep 1 GiB spare).
    fs::create_dir_all(&dst_dir).map_err(|e| io_err(&dst_dir, e))?;
    if let Ok(free) = fs4::available_space(&dst_dir) {
        let needed = bytes_total + (1 << 30);
        if free < needed {
            return Err(format!(
                "Not enough disk space: need {:.1} GB, {:.1} GB free",
                needed as f64 / 1e9,
                free as f64 / 1e9
            )
            .into());
        }
    }

    // 3. Directories and symlinks.
    for d in &dirs {
        let p = dst_dir.join(d);
        fs::create_dir_all(&p).map_err(|e| io_err(&p, e))?;
    }
    for l in &links {
        copy_symlink(&src_dir.join(l), &dst_dir.join(l))?;
    }

    // 4. Files, several at a time, biggest first so the tail end isn't one huge file on one
    //    worker. Big files go to at most BIG_FILE_WORKERS workers; the rest only take small ones.
    to_copy.sort_by_key(|f| std::cmp::Reverse(f.size));
    let (big, small) = to_copy.split_at(to_copy.partition_point(|f| f.size >= BIG_FILE));
    // Dynamic mode starts every thread it might want and lets `limit` of them copy at a time.
    let mut tuner = opts.dynamic.then(Tuner::new);
    let workers = if opts.dynamic { DYNAMIC_LEVELS[DYNAMIC_LEVELS.len() - 1] } else { opts.workers };
    let limit = AtomicUsize::new(tuner.as_ref().map_or(workers, Tuner::workers));
    let big_workers = workers.min(BIG_FILE_WORKERS);
    let next_big = AtomicUsize::new(0);
    let next_small = AtomicUsize::new(0);
    let files_done = AtomicUsize::new(0);
    let bytes_done = AtomicU64::new(0);
    let current = Mutex::new(String::new());
    let first_err: Mutex<Option<CopyError>> = Mutex::new(None);
    let stop = AtomicBool::new(false);
    let workers_left = AtomicUsize::new(workers);

    let worker = |index: usize| {
        let takes_big = index < big_workers;
        // Aligned so it can be used for unbuffered writes.
        let mut store = vec![0u8; BUF_SIZE + ALIGN];
        let off = store.as_ptr().align_offset(ALIGN);
        let buf = &mut store[off..off + BUF_SIZE];
        loop {
            if stop.load(Ordering::Relaxed) || cancel.load(Ordering::Relaxed) {
                break;
            }
            if index >= limit.load(Ordering::Relaxed) {
                // Parked by dynamic mode: wait to be let back in, or leave once the work's all taken.
                let small_gone = next_small.load(Ordering::Relaxed) >= small.len();
                let big_gone = !takes_big || next_big.load(Ordering::Relaxed) >= big.len();
                if small_gone && big_gone {
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
                continue;
            }
            let item = takes_big
                .then(|| big.get(next_big.fetch_add(1, Ordering::Relaxed)))
                .flatten()
                .or_else(|| small.get(next_small.fetch_add(1, Ordering::Relaxed)));
            let Some(item) = item else { break };
            *current.lock().unwrap() = item.rel.display().to_string();
            let unbuffered = opts.unbuffered && item.size >= BIG_FILE;
            let r = copy_file(&src_dir.join(&item.rel), &dst_dir.join(&item.rel), item, buf, unbuffered, &bytes_done, cancel, &stop);
            match r {
                Ok(()) => {
                    files_done.fetch_add(1, Ordering::Relaxed);
                }
                Err(e) => {
                    stop.store(true, Ordering::Relaxed);
                    first_err.lock().unwrap().get_or_insert(e);
                    break;
                }
            }
        }
        workers_left.fetch_sub(1, Ordering::Relaxed);
    };

    std::thread::scope(|s| {
        for w in 0..workers {
            let worker = &worker;
            s.spawn(move || worker(w));
        }
        // Progress reporter, and the dynamic mode's tuner.
        let mut window_start = (Instant::now(), 0u64);
        loop {
            let done = workers_left.load(Ordering::Relaxed) == 0;
            let bytes = bytes_done.load(Ordering::Relaxed);
            if let Some(t) = tuner.as_mut() {
                let elapsed = window_start.0.elapsed();
                if elapsed >= TUNE_WINDOW {
                    let rate = (bytes - window_start.1) as f64 / elapsed.as_secs_f64();
                    limit.store(t.update(rate), Ordering::Relaxed);
                    window_start = (Instant::now(), bytes);
                }
            }
            progress(
                "copying",
                bytes,
                bytes_total,
                files_done.load(Ordering::Relaxed) + skipped,
                files_total,
                skipped,
                current.lock().unwrap().clone(),
                limit.load(Ordering::Relaxed).min(workers),
            );
            if done {
                break;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    });

    if let Some(e) = first_err.into_inner().unwrap() {
        return Err(e);
    }
    if cancel.load(Ordering::Relaxed) {
        return Err(CopyError::Cancelled);
    }

    // 5. Depot manifests (lets Steam validate/patch without a full verify), then the app manifest
    //    last so Steam never sees a half-copied game as installed.
    progress("finishing", bytes_total, bytes_total, files_total, files_total, skipped, manifest_name.to_string(), 0);
    copy_depot_manifests(src_apps, dst_apps, manifest);
    atomic_copy_small(&src_apps.join(manifest_name), &dst_apps.join(manifest_name))?;

    let copied_gb = bytes_total as f64 / 1e9;
    Ok(if skipped > 0 {
        format!("Copied {copied_gb:.2} GB ({skipped} unchanged files skipped)")
    } else {
        format!("Copied {copied_gb:.2} GB")
    })
}

/// Copies a game's depot manifests, which let Steam validate or patch it without a full verify.
/// Best effort: Steam copes without them.
fn copy_depot_manifests(src_apps: &Path, dst_apps: &Path, manifest: &Manifest) {
    let dst_cache = dst_apps.join("depotcache");
    for (depot, mid) in &manifest.depots {
        let fname = format!("{depot}_{mid}.manifest");
        let src = src_apps.join("depotcache").join(&fname);
        if src.is_file() {
            let _ = fs::create_dir_all(&dst_cache);
            let _ = atomic_copy_small(&src, &dst_cache.join(&fname));
        }
    }
}

/// Moves a game between two Steam libraries on this PC.
///
/// On the same drive the install folder is simply renamed, which is instant. Otherwise (or if
/// part of the game is already at the destination) it's copied like any other game, and the
/// original is removed only once the copy has fully succeeded. Its Proton prefix moves with it.
///
/// `try_rename` is only turned off by tests, to exercise the copy path on one drive.
fn move_game(
    src_apps: &Path,
    dst_apps: &Path,
    mut ctx: GameCtx,
    opts: CopyOptions,
    cancel: &AtomicBool,
    report: &(dyn Fn(Event) + Sync),
    try_rename: bool,
) -> (String, Result<String, CopyError>) {
    let manifest_name = format!("appmanifest_{}.acf", ctx.appid);
    let manifest = match steam::read_manifest(&src_apps.join(&manifest_name)) {
        Ok(m) => m,
        Err(e) => return (ctx.name, Err(e.into())),
    };
    ctx.name = manifest.name.clone();
    let name = ctx.name.clone();
    (name, move_game_inner(src_apps, dst_apps, &manifest, &manifest_name, &ctx, opts, cancel, report, try_rename))
}

#[allow(clippy::too_many_arguments)]
fn move_game_inner(
    src_apps: &Path,
    dst_apps: &Path,
    manifest: &Manifest,
    manifest_name: &str,
    ctx: &GameCtx,
    opts: CopyOptions,
    cancel: &AtomicBool,
    report: &(dyn Fn(Event) + Sync),
    try_rename: bool,
) -> Result<String, CopyError> {
    if let (Ok(a), Ok(b)) = (fs::canonicalize(src_apps), fs::canonicalize(dst_apps))
        && a == b
    {
        return Err("The game is already in that library".to_string().into());
    }
    let src_dir = src_apps.join("common").join(&manifest.installdir);
    let dst_dir = dst_apps.join("common").join(&manifest.installdir);
    if !src_dir.is_dir() {
        return Err(format!("Game folder not found: {}", src_dir.display()).into());
    }
    let finishing = |what: &str| {
        let size = manifest.size_on_disk;
        report(Event::Progress {
            game_index: ctx.index,
            game_count: ctx.count,
            appid: ctx.appid.clone(),
            name: ctx.name.clone(),
            phase: "finishing",
            bytes_done: size,
            bytes_total: size,
            files_done: 0,
            files_total: 0,
            skipped_files: 0,
            current_file: what.to_string(),
            workers: 0,
        })
    };

    // Same drive: rename the folder. Only into an empty spot, so an existing folder at the
    // destination is never merged into or replaced.
    if try_rename && fs::symlink_metadata(&dst_dir).is_err() {
        let common = dst_apps.join("common");
        fs::create_dir_all(&common).map_err(|e| io_err(&common, e))?;
        if fs::rename(&src_dir, &dst_dir).is_ok() {
            finishing("Moving manifests");
            let undo_folder = || {
                let _ = fs::rename(&dst_dir, &src_dir);
            };
            let prefix = match move_prefix(src_apps, dst_apps, &ctx.appid, true) {
                Ok(p) => p,
                Err(e) => {
                    undo_folder();
                    return Err(e);
                }
            };
            if let Err(e) = move_manifests(src_apps, dst_apps, manifest, manifest_name) {
                undo_folder();
                prefix.undo(src_apps, dst_apps, &ctx.appid);
                return Err(e);
            }
            return Ok(format!("Moved instantly (same drive){}", prefix.note()));
        }
    }

    // Another drive: copy it (resuming anything already there), then remove the original.
    let copied = copy_game_inner(src_apps, dst_apps, manifest, manifest_name, ctx, opts, cancel, report)?;
    finishing("Removing the original");
    let prefix = move_prefix(src_apps, dst_apps, &ctx.appid, try_rename).map_err(|e| match e {
        CopyError::Failed(e) => CopyError::Failed(format!(
            "Copied, but couldn't move its Proton prefix, so the original was kept: {e}"
        )),
        other => other,
    })?;
    steam::remove_game(src_apps, &ctx.appid)
        .map_err(|e| format!("Copied, but couldn't remove the original: {e}"))?;
    Ok(format!("{copied}, original removed{}", prefix.note()))
}

/// After a same-drive rename: puts the depot and app manifests in the new library and removes
/// them from the old one. On failure the old library's app manifest is left in place.
fn move_manifests(src_apps: &Path, dst_apps: &Path, manifest: &Manifest, manifest_name: &str) -> Result<(), CopyError> {
    copy_depot_manifests(src_apps, dst_apps, manifest);
    let (src, dst) = (src_apps.join(manifest_name), dst_apps.join(manifest_name));
    atomic_copy_small(&src, &dst)?;
    if let Err(e) = fs::remove_file(&src) {
        let _ = fs::remove_file(&dst);
        return Err(io_err(&src, e));
    }
    for (depot, mid) in &manifest.depots {
        let _ = fs::remove_file(src_apps.join("depotcache").join(format!("{depot}_{mid}.manifest")));
    }
    Ok(())
}

/// What happened to a game's Proton prefix during a move.
#[derive(Debug, PartialEq)]
enum PrefixMove {
    /// There wasn't one (e.g. a native game, or on Windows).
    None,
    Moved { renamed: bool },
    /// The new library already had one, so the old one was left alone.
    KeptOld,
}

impl PrefixMove {
    fn note(&self) -> &'static str {
        match self {
            PrefixMove::KeptOld => ". Its Proton prefix stayed in the old library, as the new one already had one",
            _ => "",
        }
    }

    /// Best-effort undo, for when a same-drive move has to be rolled back.
    fn undo(&self, src_apps: &Path, dst_apps: &Path, appid: &str) {
        if *self == (PrefixMove::Moved { renamed: true }) {
            let _ = fs::rename(dst_apps.join("compatdata").join(appid), src_apps.join("compatdata").join(appid));
        }
    }
}

/// Moves a game's Proton prefix (`compatdata/<appid>`, where many games keep their saves) to
/// the new library, since Steam looks for it in the library the game is installed in.
fn move_prefix(src_apps: &Path, dst_apps: &Path, appid: &str, try_rename: bool) -> Result<PrefixMove, CopyError> {
    let src = src_apps.join("compatdata").join(appid);
    if !fs::symlink_metadata(&src).is_ok_and(|m| m.is_dir()) {
        return Ok(PrefixMove::None);
    }
    let dst = dst_apps.join("compatdata").join(appid);
    if fs::symlink_metadata(&dst).is_ok() {
        return Ok(PrefixMove::KeptOld);
    }
    let parent = dst_apps.join("compatdata");
    fs::create_dir_all(&parent).map_err(|e| io_err(&parent, e))?;
    if try_rename && fs::rename(&src, &dst).is_ok() {
        return Ok(PrefixMove::Moved { renamed: true });
    }
    if let Err(e) = copy_tree(&src, &dst) {
        let _ = fs::remove_dir_all(&dst);
        return Err(e);
    }
    fs::remove_dir_all(&src).map_err(|e| io_err(&src, e))?;
    Ok(PrefixMove::Moved { renamed: false })
}

/// Plain recursive copy that keeps symlinks as symlinks (Proton prefixes are full of them).
fn copy_tree(src: &Path, dst: &Path) -> Result<(), CopyError> {
    for entry in walkdir::WalkDir::new(src).follow_links(false) {
        let entry = entry.map_err(|e| e.to_string())?;
        let target = dst.join(entry.path().strip_prefix(src).unwrap());
        let ft = entry.file_type();
        if ft.is_dir() {
            fs::create_dir_all(&target).map_err(|e| io_err(&target, e))?;
        } else if ft.is_symlink() {
            copy_symlink(entry.path(), &target)?;
        } else {
            fs::copy(entry.path(), &target).map_err(|e| io_err(&target, e))?;
        }
    }
    Ok(())
}

fn is_up_to_date(dst: &Path, item: &FileItem) -> bool {
    let Ok(meta) = fs::metadata(dst) else { return false };
    let mtime = FileTime::from_last_modification_time(&meta);
    meta.len() == item.size && (mtime.unix_seconds() - item.mtime.unix_seconds()).abs() <= MTIME_SLACK_SECS
}

fn partial_path(dst: &Path) -> PathBuf {
    let mut name = dst.file_name().unwrap_or_default().to_os_string();
    name.push(PARTIAL_SUFFIX);
    dst.with_file_name(name)
}

#[allow(clippy::too_many_arguments)]
fn copy_file(
    src: &Path,
    dst: &Path,
    item: &FileItem,
    buf: &mut [u8],
    unbuffered: bool,
    bytes_done: &AtomicU64,
    cancel: &AtomicBool,
    stop: &AtomicBool,
) -> Result<(), CopyError> {
    let tmp = partial_path(dst);
    let result = (|| {
        let mut input = File::open(src).map_err(|e| io_err(src, e))?;
        // Unbuffered if asked and the destination supports it, otherwise a normal write.
        let (mut output, mut direct) = match unbuffered.then(|| open_unbuffered(&tmp)) {
            Some(Ok(f)) => (f, true),
            _ => (File::create(&tmp).map_err(|e| io_err(&tmp, e))?, false),
        };
        let mut written = 0u64;
        #[cfg(unix)]
        let mut first_bytes: Option<[u8; 4]> = None;
        loop {
            if cancel.load(Ordering::Relaxed) || stop.load(Ordering::Relaxed) {
                return Err(CopyError::Cancelled);
            }
            // Unbuffered writes need whole sectors, so fill the buffer; only the last chunk is short.
            let n = if direct { read_full(&mut input, buf) } else { input.read(buf) }.map_err(|e| io_err(src, e))?;
            if n == 0 {
                break;
            }
            #[cfg(unix)]
            if first_bytes.is_none() && n >= 4 {
                first_bytes = Some([buf[0], buf[1], buf[2], buf[3]]);
            }
            if direct {
                let aligned = n - n % ALIGN;
                match output.write_all(&buf[..aligned]) {
                    Ok(()) => {}
                    // Some filesystems accept the unbuffered open but not the writes: start over normally.
                    Err(_) if written == 0 => {
                        output = File::create(&tmp).map_err(|e| io_err(&tmp, e))?;
                        direct = false;
                        output.write_all(&buf[..n]).map_err(|e| io_err(&tmp, e))?;
                    }
                    Err(e) => return Err(io_err(&tmp, e)),
                }
                if direct && aligned < n {
                    // The final partial sector goes through a normal handle.
                    drop(output);
                    output = OpenOptions::new().append(true).open(&tmp).map_err(|e| io_err(&tmp, e))?;
                    direct = false;
                    output.write_all(&buf[aligned..n]).map_err(|e| io_err(&tmp, e))?;
                }
            } else {
                output.write_all(&buf[..n]).map_err(|e| io_err(&tmp, e))?;
            }
            written += n as u64;
            bytes_done.fetch_add(n as u64, Ordering::Relaxed);
        }
        drop(output);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            // SMB mounts often lose the executable bit, so restore it for ELF binaries and scripts.
            let looks_executable = matches!(first_bytes, Some([0x7f, b'E', b'L', b'F']) | Some([b'#', b'!', _, _]));
            let mut mode = (item.mode & 0o777) | 0o600;
            if looks_executable {
                mode |= (mode & 0o444) >> 2; // +x wherever readable
            }
            fs::set_permissions(&tmp, fs::Permissions::from_mode(mode)).map_err(|e| io_err(&tmp, e))?;
        }

        filetime::set_file_mtime(&tmp, item.mtime).map_err(|e| io_err(&tmp, e))?;
        fs::rename(&tmp, dst).map_err(|e| io_err(dst, e))?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

/// Reads until `buf` is full or the file ends (network reads often return less than asked).
fn read_full(input: &mut impl Read, buf: &mut [u8]) -> io::Result<usize> {
    let mut filled = 0;
    while filled < buf.len() {
        match input.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(filled)
}

/// Opens `path` for writing without the OS write cache: FILE_FLAG_NO_BUFFERING on Windows (like
/// robocopy /J), O_DIRECT on Linux. Writes must then be whole, aligned sectors.
fn open_unbuffered(path: &Path) -> io::Result<File> {
    let mut o = OpenOptions::new();
    o.write(true).create(true).truncate(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_NO_BUFFERING: u32 = 0x2000_0000;
        o.custom_flags(FILE_FLAG_NO_BUFFERING);
    }
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.custom_flags(libc::O_DIRECT);
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    return Err(io::Error::other("unbuffered writes aren't supported here"));
    #[cfg(any(windows, target_os = "linux"))]
    o.open(path)
}

fn copy_symlink(src: &Path, dst: &Path) -> Result<(), CopyError> {
    #[cfg(unix)]
    {
        let target = fs::read_link(src).map_err(|e| io_err(src, e))?;
        if fs::read_link(dst).ok().as_ref() == Some(&target) {
            return Ok(());
        }
        let _ = fs::remove_file(dst);
        std::os::unix::fs::symlink(&target, dst).map_err(|e| io_err(dst, e))?;
    }
    #[cfg(not(unix))]
    {
        // Creating symlinks on Windows needs admin/dev mode, so copy what it points at instead.
        let meta = fs::metadata(src).map_err(|e| io_err(src, e))?;
        if meta.is_file() {
            fs::copy(src, dst).map_err(|e| io_err(dst, e))?;
        }
    }
    Ok(())
}

fn atomic_copy_small(src: &Path, dst: &Path) -> Result<(), CopyError> {
    let tmp = partial_path(dst);
    fs::copy(src, &tmp).map_err(|e| io_err(&tmp, e))?;
    fs::rename(&tmp, dst).map_err(|e| io_err(dst, e))?;
    Ok(())
}

/// Shared handle so a running job can be cancelled from another command.
#[derive(Default)]
pub struct JobState(pub Mutex<Option<Arc<AtomicBool>>>);

#[cfg(test)]
mod tests {
    use super::*;

    fn write(p: &Path, content: &[u8]) {
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, content).unwrap();
    }

    #[test]
    fn events_serialize_with_camel_case_fields() {
        let e = Event::Progress {
            game_index: 0,
            game_count: 2,
            appid: "42".into(),
            name: "Test".into(),
            phase: "copying",
            bytes_done: 1,
            bytes_total: 2,
            files_done: 3,
            files_total: 4,
            skipped_files: 0,
            current_file: "a".into(),
            workers: 4,
        };
        let v = serde_json::to_value(&e).unwrap();
        assert_eq!(v["kind"], "progress");
        for key in ["gameIndex", "gameCount", "bytesDone", "bytesTotal", "filesDone", "filesTotal", "skippedFiles", "currentFile"] {
            assert!(v.get(key).is_some(), "missing {key} in {v}");
        }
    }

    /// A temp dir on a real disk: /tmp is often tmpfs, which doesn't support O_DIRECT.
    fn disk_tempdir() -> tempfile::TempDir {
        let base = Path::new(env!("CARGO_MANIFEST_DIR")).join("target");
        fs::create_dir_all(&base).unwrap();
        tempfile::tempdir_in(base).unwrap()
    }

    fn pattern(len: usize) -> Vec<u8> {
        (0..len).map(|i| (i * 31 % 251) as u8).collect()
    }

    fn item_for(path: &Path) -> FileItem {
        let meta = fs::metadata(path).unwrap();
        FileItem {
            rel: PathBuf::new(),
            size: meta.len(),
            mtime: FileTime::from_last_modification_time(&meta),
            #[cfg(unix)]
            mode: 0o644,
        }
    }

    #[cfg(any(windows, target_os = "linux"))]
    #[test]
    fn unbuffered_open_and_aligned_write_work_on_disk() {
        let dir = disk_tempdir();
        let path = dir.path().join("direct");
        let mut f = open_unbuffered(&path).expect("unbuffered open");
        let store = vec![7u8; ALIGN * 3];
        let off = store.as_ptr().align_offset(ALIGN);
        f.write_all(&store[off..off + ALIGN * 2]).expect("aligned unbuffered write");
        drop(f);
        assert_eq!(fs::metadata(&path).unwrap().len(), (ALIGN * 2) as u64);
    }

    #[test]
    fn unbuffered_copy_handles_any_size() {
        let dir = disk_tempdir();
        let mut store = vec![0u8; BUF_SIZE + ALIGN];
        let off = store.as_ptr().align_offset(ALIGN);
        let buf = &mut store[off..off + BUF_SIZE];
        // Empty, under a sector, exactly aligned, and several buffers plus an odd tail.
        for len in [0, 100, ALIGN * 3, BUF_SIZE, 2 * BUF_SIZE + 12345] {
            let src = dir.path().join(format!("src-{len}"));
            let dst = dir.path().join(format!("dst-{len}"));
            let data = pattern(len);
            fs::write(&src, &data).unwrap();
            let done = AtomicU64::new(0);
            let flag = AtomicBool::new(false);
            copy_file(&src, &dst, &item_for(&src), buf, true, &done, &flag, &flag).unwrap();
            assert_eq!(fs::read(&dst).unwrap(), data, "contents differ for {len} bytes");
            assert_eq!(done.load(Ordering::Relaxed), len as u64);
            assert!(!partial_path(&dst).exists());
        }
    }

    #[test]
    fn copies_mixed_sizes_with_many_workers_unbuffered() {
        let src = disk_tempdir();
        let dst = disk_tempdir();
        let apps = src.path().join("steamapps");
        write(&apps.join("appmanifest_7.acf"), br#""AppState" { "appid" "7" "name" "Mixed" "installdir" "Mixed" }"#);
        let big = pattern(BIG_FILE as usize + 5000);
        write(&apps.join("common/Mixed/big1.pak"), &big);
        write(&apps.join("common/Mixed/big2.pak"), &big[..BIG_FILE as usize]);
        for i in 0..200 {
            write(&apps.join(format!("common/Mixed/small/{i}.dat")), &pattern(i * 97));
        }
        fs::create_dir_all(dst.path().join("steamapps")).unwrap();

        let events = Mutex::new(Vec::new());
        let report = |e: Event| events.lock().unwrap().push(e);
        let opts = CopyOptions { workers: 16, unbuffered: true, ..CopyOptions::default() };
        run(&apps, dst.path(), &["7".into()], opts, &AtomicBool::new(false), &report);

        let out = dst.path().join("steamapps/common/Mixed");
        assert_eq!(fs::read(out.join("big1.pak")).unwrap(), big);
        assert_eq!(fs::read(out.join("big2.pak")).unwrap(), &big[..BIG_FILE as usize]);
        for i in 0..200 {
            assert_eq!(fs::read(out.join(format!("small/{i}.dat"))).unwrap(), pattern(i * 97));
        }
        assert!(events.lock().unwrap().iter().any(|e| matches!(e, Event::GameDone { ok: true, .. })));
    }

    /// Runs the tuner against a made-up "speed for N workers" curve and returns the worker
    /// count it used in each window.
    fn simulate(windows: usize, speed: impl Fn(usize) -> f64) -> Vec<usize> {
        let mut t = Tuner::new();
        let mut used = Vec::new();
        let mut w = t.workers();
        for _ in 0..windows {
            used.push(w);
            w = t.update(speed(w));
        }
        used
    }

    fn share_at(used: &[usize], n: usize) -> f64 {
        used.iter().filter(|&&w| w == n).count() as f64 / used.len() as f64
    }

    #[test]
    fn tuner_climbs_to_where_speed_stops_improving() {
        // Faster with every worker up to 8, flat after that.
        let used = simulate(200, |w| w.min(8) as f64 * 100.0);
        assert!(share_at(&used, 8) > 0.6, "should mostly sit at 8: {used:?}");
        assert!(used.iter().all(|&w| w <= 12), "never needs 16: {used:?}");
    }

    #[test]
    fn tuner_stays_low_when_more_workers_dont_help() {
        let used = simulate(200, |_| 500.0);
        assert!(share_at(&used, 4) > 0.75, "{used:?}");
        assert!(used.iter().all(|&w| w <= 6), "only ever tries one step up: {used:?}");
    }

    #[test]
    fn tuner_backs_off_when_more_workers_hurt() {
        let used = simulate(200, |w| 1000.0 / w as f64);
        assert!(share_at(&used, 4) > 0.75, "{used:?}");
    }

    #[test]
    fn tuner_reaches_the_top_when_it_keeps_helping() {
        let used = simulate(50, |w| w as f64 * 100.0);
        assert_eq!(*used.last().unwrap(), 16);
    }

    #[test]
    fn tuner_ignores_windows_with_no_progress() {
        let mut t = Tuner::new();
        let before = format!("{t:?}");
        assert_eq!(t.update(0.0), 4);
        assert_eq!(format!("{t:?}"), before);
    }

    #[test]
    fn dynamic_copy_finishes_and_parked_workers_exit() {
        let src = disk_tempdir();
        let dst = disk_tempdir();
        let apps = src.path().join("steamapps");
        write(&apps.join("appmanifest_8.acf"), br#""AppState" { "appid" "8" "name" "Dyn" "installdir" "Dyn" }"#);
        for i in 0..300 {
            write(&apps.join(format!("common/Dyn/{i}.dat")), &pattern(i * 53));
        }
        fs::create_dir_all(dst.path().join("steamapps")).unwrap();

        let events = Mutex::new(Vec::new());
        let report = |e: Event| events.lock().unwrap().push(e);
        let opts = CopyOptions { dynamic: true, ..CopyOptions::default() };
        // Would hang here if parked workers never left.
        run(&apps, dst.path(), &["8".into()], opts, &AtomicBool::new(false), &report);

        for i in 0..300 {
            assert_eq!(fs::read(dst.path().join(format!("steamapps/common/Dyn/{i}.dat"))).unwrap(), pattern(i * 53));
        }
        let ev = events.lock().unwrap();
        assert!(ev.iter().any(|e| matches!(e, Event::GameDone { ok: true, .. })));
        // Starts with 4 copying, not all 16 threads.
        assert!(ev.iter().any(|e| matches!(e, Event::Progress { phase: "copying", workers: 4, .. })));
    }

    /// Two Steam libraries on the same disk, with game 42 installed in the first.
    struct Libs {
        _dir: tempfile::TempDir,
        a: PathBuf,
        b: PathBuf,
    }

    fn two_libraries() -> Libs {
        let dir = disk_tempdir();
        let a = dir.path().join("A/steamapps");
        let b = dir.path().join("B/steamapps");
        write(
            &a.join("appmanifest_42.acf"),
            br#""AppState" { "appid" "42" "name" "Test Game" "installdir" "Test Game"
               "InstalledDepots" { "43" { "manifest" "999" } } }"#,
        );
        write(&a.join("depotcache/43_999.manifest"), b"depot");
        write(&a.join("common/Test Game/game.bin"), &pattern(3 * 1024 * 1024 + 7));
        write(&a.join("common/Test Game/data/a.txt"), b"hello");
        write(&a.join("compatdata/42/pfx/user.reg"), b"saves live here");
        #[cfg(unix)]
        std::os::unix::fs::symlink("pfx", a.join("compatdata/42/link")).unwrap();
        fs::create_dir_all(&b).unwrap();
        Libs { _dir: dir, a, b }
    }

    /// Checks game 42 ended up fully in `to` and is completely gone from `from`.
    fn assert_moved(from: &Path, to: &Path) {
        assert_eq!(fs::read(to.join("common/Test Game/game.bin")).unwrap(), pattern(3 * 1024 * 1024 + 7));
        assert_eq!(fs::read(to.join("common/Test Game/data/a.txt")).unwrap(), b"hello");
        assert!(to.join("appmanifest_42.acf").is_file());
        assert!(to.join("depotcache/43_999.manifest").is_file());
        assert!(!from.join("appmanifest_42.acf").exists());
        assert!(!from.join("common/Test Game").exists());
        assert!(!from.join("depotcache/43_999.manifest").exists());
    }

    fn move_42(libs: &Libs, try_rename: bool) -> Result<String, CopyError> {
        let ctx = GameCtx { index: 0, count: 1, appid: "42".into(), name: "42".into() };
        let opts = CopyOptions { mode: Mode::Move, ..CopyOptions::default() };
        move_game(&libs.a, &libs.b, ctx, opts, &AtomicBool::new(false), &|_| {}, try_rename).1
    }

    #[test]
    fn move_on_the_same_drive_renames_everything_across() {
        let libs = two_libraries();
        let events = Mutex::new(Vec::new());
        let report = |e: Event| events.lock().unwrap().push(e);
        let opts = CopyOptions { mode: Mode::Move, ..CopyOptions::default() };
        run(&libs.a, libs.b.parent().unwrap(), &["42".into()], opts, &AtomicBool::new(false), &report);

        assert_moved(&libs.a, &libs.b);
        assert_eq!(fs::read(libs.b.join("compatdata/42/pfx/user.reg")).unwrap(), b"saves live here");
        assert!(!libs.a.join("compatdata/42").exists());
        let ev = events.lock().unwrap();
        let msg = ev.iter().find_map(|e| match e {
            Event::GameDone { ok: true, message, .. } => Some(message.clone()),
            _ => None,
        });
        assert!(msg.as_deref().is_some_and(|m| m.contains("instantly")), "{msg:?}");
    }

    #[test]
    fn move_to_another_drive_copies_then_removes_the_original() {
        let libs = two_libraries();
        let msg = move_42(&libs, false).unwrap();
        assert!(msg.contains("original removed"), "{msg}");
        assert_moved(&libs.a, &libs.b);
        assert_eq!(fs::read(libs.b.join("compatdata/42/pfx/user.reg")).unwrap(), b"saves live here");
        #[cfg(unix)]
        assert_eq!(fs::read_link(libs.b.join("compatdata/42/link")).unwrap(), Path::new("pfx"));
        assert!(!libs.a.join("compatdata/42").exists());
    }

    #[test]
    fn move_finishes_a_partial_copy_already_at_the_destination() {
        let libs = two_libraries();
        // An earlier, interrupted copy left part of the game behind.
        write(&libs.b.join("common/Test Game/data/a.txt"), b"hello");
        let msg = move_42(&libs, true).unwrap();
        assert!(msg.contains("original removed"), "never merges by renaming: {msg}");
        assert_moved(&libs.a, &libs.b);
    }

    #[test]
    fn move_keeps_the_old_prefix_if_the_new_library_has_one() {
        let libs = two_libraries();
        write(&libs.b.join("compatdata/42/pfx/user.reg"), b"newer saves");
        let msg = move_42(&libs, true).unwrap();
        assert!(msg.contains("Proton prefix stayed"), "{msg}");
        assert_moved(&libs.a, &libs.b);
        assert_eq!(fs::read(libs.a.join("compatdata/42/pfx/user.reg")).unwrap(), b"saves live here");
        assert_eq!(fs::read(libs.b.join("compatdata/42/pfx/user.reg")).unwrap(), b"newer saves");
    }

    #[test]
    fn move_refuses_the_same_library() {
        let libs = two_libraries();
        let ctx = GameCtx { index: 0, count: 1, appid: "42".into(), name: "42".into() };
        let (_, r) = move_game(&libs.a, &libs.a, ctx, CopyOptions::default(), &AtomicBool::new(false), &|_| {}, true);
        assert!(r.is_err());
        assert!(libs.a.join("appmanifest_42.acf").is_file());
        assert!(libs.a.join("common/Test Game/game.bin").is_file());
    }

    #[test]
    fn cancelled_move_leaves_the_original_alone() {
        let libs = two_libraries();
        let ctx = GameCtx { index: 0, count: 1, appid: "42".into(), name: "42".into() };
        let (_, r) = move_game(&libs.a, &libs.b, ctx, CopyOptions::default(), &AtomicBool::new(true), &|_| {}, false);
        assert!(matches!(r, Err(CopyError::Cancelled)), "{r:?}");
        assert!(libs.a.join("appmanifest_42.acf").is_file());
        assert!(libs.a.join("common/Test Game/game.bin").is_file());
        assert!(libs.a.join("compatdata/42/pfx/user.reg").is_file());
        assert!(!libs.b.join("appmanifest_42.acf").exists());
    }

    #[test]
    fn copies_game_then_skips_unchanged() {
        let src = tempfile::tempdir().unwrap();
        let dst = tempfile::tempdir().unwrap();
        let apps = src.path().join("steamapps");
        write(
            &apps.join("appmanifest_42.acf"),
            br#""AppState" { "appid" "42" "name" "Test Game" "installdir" "Test Game" "StateFlags" "4"
               "InstalledDepots" { "43" { "manifest" "999" } } }"#,
        );
        write(&apps.join("depotcache/43_999.manifest"), b"depot");
        write(&apps.join("common/Test Game/game.bin"), &vec![7u8; 10 * 1024 * 1024]);
        write(&apps.join("common/Test Game/data/a.txt"), b"hello");
        write(&apps.join("common/Test Game/run.sh"), b"#!/bin/sh\necho hi\n");
        fs::create_dir_all(dst.path().join("steamapps")).unwrap();

        let events = Mutex::new(Vec::new());
        let report = |e: Event| events.lock().unwrap().push(e);
        let cancel = AtomicBool::new(false);
        run(&apps, dst.path(), &["42".into()], CopyOptions::default(), &cancel, &report);

        let out = dst.path().join("steamapps");
        assert_eq!(fs::read(out.join("common/Test Game/data/a.txt")).unwrap(), b"hello");
        assert_eq!(fs::metadata(out.join("common/Test Game/game.bin")).unwrap().len(), 10 * 1024 * 1024);
        assert!(out.join("appmanifest_42.acf").is_file());
        assert!(out.join("depotcache/43_999.manifest").is_file());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(out.join("common/Test Game/run.sh")).unwrap().permissions().mode();
            assert!(mode & 0o100 != 0, "script should be executable");
        }
        assert!(events.lock().unwrap().iter().any(|e| matches!(e, Event::GameDone { ok: true, .. })));

        // Second run: everything is unchanged so nothing should be copied.
        events.lock().unwrap().clear();
        run(&apps, dst.path(), &["42".into()], CopyOptions::default(), &cancel, &report);
        let ev = events.lock().unwrap();
        let msg = ev.iter().find_map(|e| match e {
            Event::GameDone { ok: true, message, .. } => Some(message.clone()),
            _ => None,
        });
        assert_eq!(msg.as_deref(), Some("Copied 0.00 GB (3 unchanged files skipped)"));
    }
}
