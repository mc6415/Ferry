//! Copies game folders + manifests from a source `steamapps` into a local library.

use crate::joblog::{self, FileTiming, JobLog, Stats, Summary, WaitingOn};
use crate::net;
use crate::readahead::{self, AlignedBuf};
use crate::steam::{self, Manifest};
use filetime::FileTime;
use serde::Serialize;
use serde_json::json;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Mutex, mpsc};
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
/// Files at least this big count when parallel reads share out their readers. Smaller ones are
/// over too quickly to matter.
const STREAM_FILE: u64 = 4 * 1024 * 1024;
/// Big files are all logged. For smaller ones, only this many of each game's slowest are.
const LOG_SMALL_FILES: usize = 20;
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
    /// Read different parts of a big file at once when there's little else being copied.
    pub parallel_reads: bool,
    pub mode: Mode,
}

/// A running batch: how to stop it, and how it's going.
#[derive(Default)]
pub struct Job {
    pub cancel: AtomicBool,
    /// Finish the current game, then stop. Can be turned back off until then.
    pub stop_after_game: AtomicBool,
    pub stats: Stats,
    pub log: Option<JobLog>,
}

impl Job {
    fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }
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
        Self {
            workers: DEFAULT_WORKERS,
            unbuffered: false,
            dynamic: false,
            parallel_reads: false,
            mode: Mode::Copy,
        }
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
        /// Files actually being copied.
        active: usize,
        /// What the last few seconds were mostly spent waiting on, once that's clear.
        waiting_on: Option<WaitingOn>,
    },
    GameDone {
        appid: String,
        name: String,
        ok: bool,
        message: String,
        /// Left out if nothing needed copying.
        summary: Option<Summary>,
    },
    Finished {
        cancelled: bool,
        /// Stopped early by "Stop after this game", with games left to do.
        stopped: bool,
        succeeded: usize,
        failed: usize,
        /// Left out if nothing needed copying.
        summary: Option<Summary>,
        /// This PC's network links at the end.
        links: Vec<net::Link>,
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
    job: &Job,
    report: &(dyn Fn(Event) + Sync),
) {
    let opts = CopyOptions { workers: opts.workers.clamp(1, MAX_WORKERS), ..opts };
    let dst_apps = target_library.join("steamapps");
    if let Some(log) = &job.log {
        log.add_start(json!({
            "mode": if opts.mode == Mode::Move { "move" } else { "copy" },
            "workers": if opts.dynamic { json!("dynamic") } else { json!(opts.workers) },
            "unbuffered": opts.unbuffered,
            "parallelReads": opts.parallel_reads,
            "source": source_steamapps.display().to_string(),
            "destination": target_library.display().to_string(),
            "freeBytes": fs4::available_space(target_library).ok(),
            "games": appids.len(),
            "links": net::links(),
        }));
    }
    let (mut ok, mut failed, mut stopped) = (0, 0, false);
    let mut longest_write = Duration::ZERO;
    let (sampling, stop_sampling) = mpsc::channel::<()>();
    std::thread::scope(|s| {
        s.spawn(move || joblog::sample_until(&stop_sampling, &job.stats, job.log.as_ref()));
        // Dropped when this closure ends, however it ends, which stops the sampler.
        let _sampling = sampling;
        for (i, appid) in appids.iter().enumerate() {
            if job.cancelled() {
                break;
            }
            if i > 0 && job.stop_after_game.load(Ordering::Relaxed) {
                stopped = true;
                break;
            }
            let ctx = GameCtx { index: i, count: appids.len(), appid: appid.clone(), name: appid.clone() };
            if let Some(log) = &job.log {
                log.add("game", json!({ "appid": appid }));
            }
            let before = job.stats.totals();
            let (name, result) = match opts.mode {
                Mode::Copy => copy_game(source_steamapps, &dst_apps, ctx, opts, job, report),
                Mode::Move => move_game(source_steamapps, &dst_apps, ctx, opts, job, report, true),
            };
            let (good, message) = match result {
                Ok(msg) => (true, msg),
                Err(CopyError::Cancelled) => (false, "Cancelled".into()),
                Err(CopyError::Failed(e)) => (false, e),
            };
            if good { ok += 1 } else { failed += 1 }
            let totals = job.stats.totals().since(&before);
            let game_longest_write = job.stats.take_longest_write();
            longest_write = longest_write.max(game_longest_write);
            let summary = totals.summary(game_longest_write);
            if let Some(log) = &job.log {
                let fields = json!({ "appid": appid, "name": name, "ok": good, "message": message });
                log.add_game_done(totals, &summary, fields);
            }
            report(Event::GameDone { appid: appid.clone(), name, ok: good, message, summary });
        }
    });
    let cancelled = job.cancelled();
    // After the sampler has stopped, so its last sample is included.
    let totals = job.stats.totals();
    let summary = totals.summary(longest_write);
    if let Some(log) = &job.log {
        log.add_end(totals, &summary, json!({
            "cancelled": cancelled,
            "stopped": stopped,
            "succeeded": ok,
            "failed": failed,
            "freeBytes": fs4::available_space(target_library).ok(),
        }));
    }
    report(Event::Finished {
        cancelled,
        stopped,
        succeeded: ok,
        failed,
        summary,
        links: net::links(),
    });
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
    job: &Job,
    report: &(dyn Fn(Event) + Sync),
) -> (String, Result<String, CopyError>) {
    let manifest_name = format!("appmanifest_{}.acf", ctx.appid);
    let manifest = match steam::read_manifest(&src_apps.join(&manifest_name)) {
        Ok(m) => m,
        Err(e) => return (ctx.name, Err(e.into())),
    };
    ctx.name = manifest.name.clone();
    let name = ctx.name.clone();
    (name, copy_game_inner(src_apps, dst_apps, &manifest, &manifest_name, &ctx, opts, job, report))
}

#[allow(clippy::too_many_arguments)]
fn copy_game_inner(
    src_apps: &Path,
    dst_apps: &Path,
    manifest: &Manifest,
    manifest_name: &str,
    ctx: &GameCtx,
    opts: CopyOptions,
    job: &Job,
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
            active: job.stats.active.load(Ordering::Relaxed),
            waiting_on: job.stats.live_waiting_on(),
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
        if job.cancelled() {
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
    // Files of at least STREAM_FILE being copied right now, which parallel reads make room for.
    let streams = AtomicUsize::new(0);
    let files_done = AtomicUsize::new(0);
    let bytes_done = AtomicU64::new(0);
    let current = Mutex::new(String::new());
    let first_err: Mutex<Option<CopyError>> = Mutex::new(None);
    let stop = AtomicBool::new(false);
    let workers_left = AtomicUsize::new(workers);
    let slowest_small: Mutex<Vec<(Duration, Instant, &FileItem, FileTiming)>> = Mutex::new(Vec::new());

    let worker = |index: usize| {
        let takes_big = index < big_workers;
        // Aligned so it can be used for unbuffered writes.
        let mut buf = AlignedBuf::new(BUF_SIZE, ALIGN);
        loop {
            if stop.load(Ordering::Relaxed) || job.cancelled() {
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
            let is_stream = item.size >= STREAM_FILE;
            if is_stream {
                streams.fetch_add(1, Ordering::Relaxed);
            }
            job.stats.active.fetch_add(1, Ordering::Relaxed);
            let share_reads = (opts.parallel_reads && item.size >= BIG_FILE).then_some(&streams);
            let started = Instant::now();
            let r = copy_file(&src_dir.join(&item.rel), &dst_dir.join(&item.rel), item, &mut buf, unbuffered, share_reads, &bytes_done, job, &stop);
            job.stats.active.fetch_sub(1, Ordering::Relaxed);
            if is_stream {
                streams.fetch_sub(1, Ordering::Relaxed);
            }
            match r {
                Ok(timing) => {
                    files_done.fetch_add(1, Ordering::Relaxed);
                    job.stats.file_done();
                    if let Some(log) = &job.log {
                        let took = started.elapsed();
                        if item.size >= BIG_FILE {
                            log.add_file(&ctx.appid, &item.rel, item.size, started, took, &timing);
                        } else {
                            keep_slowest(&mut slowest_small.lock().unwrap(), (took, started, item, timing));
                        }
                    }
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

    let copy_started = Instant::now();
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
            let at_once = limit.load(Ordering::Relaxed).min(workers);
            job.stats.workers.store(if done { 0 } else { at_once }, Ordering::Relaxed);
            progress(
                "copying",
                bytes,
                bytes_total,
                files_done.load(Ordering::Relaxed) + skipped,
                files_total,
                skipped,
                current.lock().unwrap().clone(),
                at_once,
            );
            if done {
                break;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    });

    job.stats.copied_for(copy_started.elapsed());
    if let Some(log) = &job.log {
        for (took, started, item, timing) in slowest_small.into_inner().unwrap() {
            log.add_file(&ctx.appid, &item.rel, item.size, started, took, &timing);
        }
    }

    if let Some(e) = first_err.into_inner().unwrap() {
        return Err(e);
    }
    if job.cancelled() {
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

/// Adds to a list of a game's slowest small files, dropping the quickest once it's full.
fn keep_slowest<T>(list: &mut Vec<(Duration, Instant, T, FileTiming)>, file: (Duration, Instant, T, FileTiming)) {
    let at = list.partition_point(|f| f.0 >= file.0);
    if at < LOG_SMALL_FILES {
        list.insert(at, file);
        list.truncate(LOG_SMALL_FILES);
    }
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
    job: &Job,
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
    (name, move_game_inner(src_apps, dst_apps, &manifest, &manifest_name, &ctx, opts, job, report, try_rename))
}

#[allow(clippy::too_many_arguments)]
fn move_game_inner(
    src_apps: &Path,
    dst_apps: &Path,
    manifest: &Manifest,
    manifest_name: &str,
    ctx: &GameCtx,
    opts: CopyOptions,
    job: &Job,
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
            active: 0,
            waiting_on: None,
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
    let copied = copy_game_inner(src_apps, dst_apps, manifest, manifest_name, ctx, opts, job, report)?;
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
    share_reads: Option<&AtomicUsize>,
    bytes_done: &AtomicU64,
    job: &Job,
    stop: &AtomicBool,
) -> Result<FileTiming, CopyError> {
    let tmp = partial_path(dst);
    let stats = &job.stats;
    let mut timing = FileTiming::default();
    let result = (|| {
        // Opened here even for parallel reads, so a missing file fails before anything's created.
        let t = Instant::now();
        let input = File::open(src);
        stats.opened(&mut timing, t.elapsed());
        let mut input = input.map_err(|e| io_err(src, e))?;
        let t = Instant::now();
        let mut output = Output::create(&tmp, unbuffered)?;
        stats.finish(&mut timing, t.elapsed());
        #[cfg(unix)]
        let mut first_bytes: Option<[u8; 4]> = None;
        #[cfg_attr(not(unix), allow(unused_mut))]
        let mut write = |data: &[u8], output: &mut Output, timing: &mut FileTiming| {
            #[cfg(unix)]
            if first_bytes.is_none() && data.len() >= 4 {
                first_bytes = Some([data[0], data[1], data[2], data[3]]);
            }
            output.write(data, stats, timing)?;
            bytes_done.fetch_add(data.len() as u64, Ordering::Relaxed);
            Ok::<(), CopyError>(())
        };
        let check_stop = || {
            if job.cancelled() || stop.load(Ordering::Relaxed) { Err(CopyError::Cancelled) } else { Ok(()) }
        };

        if let Some(streams) = share_reads {
            drop(input);
            // Share out as many reads as there'd be with a full set of big files.
            let allowed = || BIG_FILE_WORKERS / streams.load(Ordering::Relaxed).max(1);
            readahead::read_in_order(src, item.size, BUF_SIZE, ALIGN, &allowed, |chunks| {
                loop {
                    check_stop()?;
                    let t = Instant::now();
                    let chunk = chunks.next();
                    stats.read(&mut timing, t.elapsed());
                    let Some((data, len)) = chunk.map_err(|e| io_err(src, e))? else {
                        return Ok::<(), CopyError>(());
                    };
                    write(&data[..len], &mut output, &mut timing)?;
                    chunks.recycle(data);
                }
            })?;
        } else {
            loop {
                check_stop()?;
                // Unbuffered writes need whole sectors, so fill the buffer; only the last chunk is short.
                let t = Instant::now();
                let n = if output.direct { read_full(&mut input, buf) } else { input.read(buf) };
                stats.read(&mut timing, t.elapsed());
                let n = n.map_err(|e| io_err(src, e))?;
                if n == 0 {
                    break;
                }
                write(&buf[..n], &mut output, &mut timing)?;
            }
        }
        let t = Instant::now();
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
        stats.finish(&mut timing, t.elapsed());
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result.map(|()| timing)
}

/// A destination file being written from start to end.
struct Output<'a> {
    path: &'a Path,
    /// Only `None` while it's being reopened.
    file: Option<File>,
    /// Writing unbuffered.
    direct: bool,
    written: u64,
}

impl<'a> Output<'a> {
    /// Unbuffered if asked and the destination supports it, otherwise a normal write.
    fn create(path: &'a Path, unbuffered: bool) -> Result<Self, CopyError> {
        let (file, direct) = match unbuffered.then(|| open_unbuffered(path)) {
            Some(Ok(f)) => (f, true),
            _ => (File::create(path).map_err(|e| io_err(path, e))?, false),
        };
        Ok(Self { path, file: Some(file), direct, written: 0 })
    }

    fn write_all(&mut self, data: &[u8]) -> io::Result<()> {
        self.file.as_mut().ok_or_else(|| io::Error::other("the file isn't open"))?.write_all(data)
    }

    /// Adds `data` to the end. While `direct`, it has to be aligned, and whole sectors long
    /// unless it's the last of the file.
    fn write(&mut self, data: &[u8], stats: &Stats, timing: &mut FileTiming) -> Result<(), CopyError> {
        let path = self.path;
        let err = |e| io_err(path, e);
        let t = Instant::now();
        if self.direct {
            let aligned = data.len() - data.len() % ALIGN;
            match self.write_all(&data[..aligned]) {
                Ok(()) => stats.wrote(timing, true, aligned, t.elapsed()),
                // Some filesystems accept the unbuffered open but not the writes: start over normally.
                Err(_) if self.written == 0 => {
                    self.file = Some(File::create(path).map_err(err)?);
                    self.direct = false;
                    self.write_all(data).map_err(err)?;
                    stats.wrote(timing, false, data.len(), t.elapsed());
                }
                Err(e) => return Err(err(e)),
            }
            if self.direct && aligned < data.len() {
                // The final partial sector goes through a normal handle.
                let t = Instant::now();
                // Closed first, so it's never open both ways at once.
                self.file = None;
                self.file = Some(OpenOptions::new().append(true).open(path).map_err(err)?);
                self.direct = false;
                self.write_all(&data[aligned..]).map_err(err)?;
                stats.wrote(timing, false, data.len() - aligned, t.elapsed());
            }
        } else {
            self.write_all(data).map_err(err)?;
            stats.wrote(timing, false, data.len(), t.elapsed());
        }
        self.written += data.len() as u64;
        Ok(())
    }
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
            active: 1,
            waiting_on: Some(WaitingOn::Destination),
        };
        let v = serde_json::to_value(&e).unwrap();
        assert_eq!(v["kind"], "progress");
        for key in ["gameIndex", "gameCount", "bytesDone", "bytesTotal", "filesDone", "filesTotal", "skippedFiles", "currentFile"] {
            assert!(v.get(key).is_some(), "missing {key} in {v}");
        }
        assert_eq!(v["waitingOn"], "destination");

        let summary = Summary {
            bytes: 1,
            files: 3,
            seconds: 2.0,
            bytes_per_sec: 0.5,
            waiting_on: Some(WaitingOn::Source),
            destination_seconds: 18.0,
            longest_write_ms: 2187.0,
        };
        let links = vec![net::Link { name: "eth0".into(), wifi: false, mbps: Some(2500) }];
        let e = Event::Finished { cancelled: false, stopped: true, succeeded: 1, failed: 0, summary: Some(summary), links };
        let v = serde_json::to_value(&e).unwrap();
        assert_eq!((&v["kind"], &v["stopped"]), (&json!("finished"), &json!(true)));
        assert_eq!((&v["summary"]["bytesPerSec"], &v["summary"]["waitingOn"]), (&json!(0.5), &json!("source")));
        assert_eq!((&v["summary"]["destinationSeconds"], &v["summary"]["longestWriteMs"]), (&json!(18.0), &json!(2187.0)));
        assert_eq!(v["links"][0], json!({ "name": "eth0", "wifi": false, "mbps": 2500 }));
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

    /// Copies one file every way Ferry can, and checks the copy is identical each time.
    #[test]
    fn every_way_of_copying_handles_any_size() {
        let dir = disk_tempdir();
        let mut buf = AlignedBuf::new(BUF_SIZE, ALIGN);
        // Empty, under a sector, exactly aligned, and several buffers with and without an odd tail.
        for len in [0, 100, ALIGN * 3, BUF_SIZE, 2 * BUF_SIZE + 12345, 9 * BUF_SIZE, 9 * BUF_SIZE + 1] {
            let src = dir.path().join(format!("src-{len}"));
            let dst = dir.path().join(format!("dst-{len}"));
            let data = pattern(len);
            fs::write(&src, &data).unwrap();
            for unbuffered in [false, true] {
                // One read at a time, then parallel reads with the file to itself and with company.
                for streams in [None, Some(1), Some(2), Some(50)] {
                    let what = format!("{len} bytes, unbuffered {unbuffered}, streams {streams:?}");
                    let _ = fs::remove_file(&dst);
                    let (done, job, streams) = (AtomicU64::new(0), Job::default(), streams.map(AtomicUsize::new));
                    let stop = AtomicBool::new(false);
                    let f = copy_file(&src, &dst, &item_for(&src), &mut buf, unbuffered, streams.as_ref(), &done, &job, &stop)
                        .unwrap();
                    assert!(fs::read(&dst).unwrap() == data, "contents differ: {what}");
                    assert_eq!(done.load(Ordering::Relaxed), len as u64, "{what}");
                    assert_eq!(f.direct_bytes + f.buffered_bytes, len as u64, "every byte is counted once: {what}");
                    assert!(!partial_path(&dst).exists(), "{what}");
                }
            }
        }
    }

    #[test]
    fn parallel_reads_leave_nothing_behind_when_they_fail_or_stop() {
        let dir = disk_tempdir();
        let (src, dst) = (dir.path().join("src"), dir.path().join("dst"));
        fs::write(&src, pattern(3 * BUF_SIZE)).unwrap();
        let mut buf = AlignedBuf::new(BUF_SIZE, ALIGN);
        let mut copy = |size: u64, job: &Job| {
            let item = FileItem { size, ..item_for(&src) };
            let (streams, stop) = (AtomicUsize::new(1), AtomicBool::new(false));
            copy_file(&src, &dst, &item, &mut buf, true, Some(&streams), &AtomicU64::new(0), job, &stop)
        };
        // Shorter than it was when it was scanned.
        assert!(matches!(copy(3 * BUF_SIZE as u64 + 1, &Job::default()), Err(CopyError::Failed(e)) if e.contains("shorter")));
        let cancelled = Job { cancel: true.into(), ..Job::default() };
        assert!(matches!(copy(3 * BUF_SIZE as u64, &cancelled), Err(CopyError::Cancelled)));
        assert!(!dst.exists() && !partial_path(&dst).exists());
    }

    /// A game (9) with big, medium and lots of small files. Returns each file and its contents.
    fn mixed_game(apps: &Path) -> Vec<(String, Vec<u8>)> {
        write(&apps.join("appmanifest_9.acf"), br#""AppState" { "appid" "9" "name" "Mix" "installdir" "Mix" }"#);
        let game = apps.join("common/Mix");
        let mut files = vec![("big1".to_string(), BIG_FILE as usize + 5), ("big2".into(), BIG_FILE as usize)];
        files.extend((0..6).map(|n| (format!("medium{n}"), STREAM_FILE as usize + n)));
        files.extend((0..300).map(|n| (format!("small/{n}"), n * 37)));
        let files: Vec<_> = files.into_iter().map(|(name, len)| (name, pattern(len))).collect();
        for (name, data) in &files {
            write(&game.join(name), data);
        }
        files
    }

    /// Copies [`mixed_game`], checks every file, and returns the most that were being copied at once.
    fn copy_mixed(apps: &Path, files: &[(String, Vec<u8>)], opts: CopyOptions) -> usize {
        let dst = disk_tempdir();
        let job = Job::default();
        let most = AtomicUsize::new(0);
        let done = AtomicBool::new(false);
        let finished = Mutex::new(None);
        std::thread::scope(|s| {
            s.spawn(|| {
                while !done.load(Ordering::Relaxed) {
                    most.fetch_max(job.stats.active.load(Ordering::Relaxed), Ordering::Relaxed);
                    std::thread::yield_now();
                }
            });
            run(apps, dst.path(), &["9".into()], opts, &job, &|e| {
                if let Event::Finished { succeeded, summary, .. } = e {
                    *finished.lock().unwrap() = Some((succeeded, summary.unwrap().files));
                }
            });
            done.store(true, Ordering::Relaxed);
        });
        assert_eq!(*finished.lock().unwrap(), Some((1, files.len() as u64)), "{opts:?}");
        assert_eq!(job.stats.active.load(Ordering::Relaxed), 0);
        let out = dst.path().join("steamapps/common/Mix");
        for (name, data) in files {
            assert!(fs::read(out.join(name)).unwrap() == *data, "{name} differs with {opts:?}");
        }
        most.into_inner()
    }

    #[test]
    fn every_mix_of_options_copies_everything() {
        let src = tempfile::tempdir().unwrap();
        let apps = src.path().join("steamapps");
        let files = mixed_game(&apps);
        for dynamic in [false, true] {
            for unbuffered in [false, true] {
                for parallel_reads in [false, true] {
                    let opts = CopyOptions { dynamic, unbuffered, parallel_reads, ..CopyOptions::default() };
                    let most = copy_mixed(&apps, &files, opts);
                    let limit = if dynamic { DYNAMIC_LEVELS[DYNAMIC_LEVELS.len() - 1] } else { DEFAULT_WORKERS };
                    assert!(most <= limit, "{most} at once with {opts:?}");
                }
            }
        }
        // The most workers, and the fewest.
        copy_mixed(&apps, &files, CopyOptions { workers: 32, ..CopyOptions::default() });
        copy_mixed(&apps, &files, CopyOptions { workers: 1, parallel_reads: true, ..CopyOptions::default() });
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
        run(&apps, dst.path(), &["7".into()], opts, &Job::default(), &report);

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
        run(&apps, dst.path(), &["8".into()], opts, &Job::default(), &report);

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
        move_game(&libs.a, &libs.b, ctx, opts, &Job::default(), &|_| {}, try_rename).1
    }

    #[test]
    fn move_on_the_same_drive_renames_everything_across() {
        let libs = two_libraries();
        let events = Mutex::new(Vec::new());
        let report = |e: Event| events.lock().unwrap().push(e);
        let opts = CopyOptions { mode: Mode::Move, ..CopyOptions::default() };
        run(&libs.a, libs.b.parent().unwrap(), &["42".into()], opts, &Job::default(), &report);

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
        let (_, r) = move_game(&libs.a, &libs.a, ctx, CopyOptions::default(), &Job::default(), &|_| {}, true);
        assert!(r.is_err());
        assert!(libs.a.join("appmanifest_42.acf").is_file());
        assert!(libs.a.join("common/Test Game/game.bin").is_file());
    }

    #[test]
    fn cancelled_move_leaves_the_original_alone() {
        let libs = two_libraries();
        let ctx = GameCtx { index: 0, count: 1, appid: "42".into(), name: "42".into() };
        let (_, r) = move_game(&libs.a, &libs.b, ctx, CopyOptions::default(), &Job { cancel: true.into(), ..Job::default() }, &|_| {}, false);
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
        let job = Job::default();
        run(&apps, dst.path(), &["42".into()], CopyOptions::default(), &job, &report);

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
        run(&apps, dst.path(), &["42".into()], CopyOptions::default(), &job, &report);
        let ev = events.lock().unwrap();
        let msg = ev.iter().find_map(|e| match e {
            Event::GameDone { ok: true, message, .. } => Some(message.clone()),
            _ => None,
        });
        assert_eq!(msg.as_deref(), Some("Copied 0.00 GB (3 unchanged files skipped)"));
    }

    /// Two small games (1 and 2) to copy from `apps`.
    fn two_games(apps: &Path) {
        for id in ["1", "2"] {
            let acf = format!(r#""AppState" {{ "appid" "{id}" "name" "Game {id}" "installdir" "Game {id}" }}"#);
            write(&apps.join(format!("appmanifest_{id}.acf")), acf.as_bytes());
            write(&apps.join(format!("common/Game {id}/a.bin")), &pattern(1000));
        }
    }

    #[test]
    fn stops_after_the_current_game() {
        let (src, dst) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let apps = src.path().join("steamapps");
        two_games(&apps);
        let job = Job::default();
        let events = Mutex::new(Vec::new());
        // Asked for while the first game is copying.
        let report = |e: Event| {
            if matches!(e, Event::Progress { game_index: 0, .. }) {
                job.stop_after_game.store(true, Ordering::Relaxed);
            }
            events.lock().unwrap().push(e);
        };
        run(&apps, dst.path(), &["1".into(), "2".into()], CopyOptions::default(), &job, &report);

        assert!(dst.path().join("steamapps/appmanifest_1.acf").is_file(), "the first game is finished off");
        assert!(!dst.path().join("steamapps/common/Game 2").exists());
        let ev = events.lock().unwrap();
        assert!(matches!(
            ev.last(),
            Some(Event::Finished { cancelled: false, stopped: true, succeeded: 1, failed: 0, summary: Some(_), .. })
        ));
    }

    #[test]
    fn stopping_after_the_last_game_changes_nothing() {
        let (src, dst) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let apps = src.path().join("steamapps");
        two_games(&apps);
        let job = Job { stop_after_game: true.into(), ..Job::default() };
        let events = Mutex::new(Vec::new());
        run(&apps, dst.path(), &["2".into()], CopyOptions::default(), &job, &|e| events.lock().unwrap().push(e));
        assert!(matches!(events.lock().unwrap().last(), Some(Event::Finished { stopped: false, succeeded: 1, .. })));
    }

    #[test]
    fn logs_a_whole_batch() {
        let (src, dst, logs) = (tempfile::tempdir().unwrap(), disk_tempdir(), tempfile::tempdir().unwrap());
        let apps = src.path().join("steamapps");
        two_games(&apps);
        write(&apps.join("common/Game 1/big.bin"), &pattern(BIG_FILE as usize + 5));
        let job = Job { log: Some(JobLog::start(logs.path().to_path_buf(), "copy")), ..Job::default() };
        let opts = CopyOptions { unbuffered: true, ..CopyOptions::default() };
        let ids = ["1".to_string(), "2".into(), "404".into()];
        run(&apps, dst.path(), &ids, opts, &job, &|_| {});
        drop(job);

        let path = fs::read_dir(logs.path()).unwrap().next().unwrap().unwrap().path();
        let text = fs::read_to_string(path).unwrap();
        let lines: Vec<serde_json::Value> = text.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        let of = |kind: &str| lines.iter().filter(|l| l["type"] == kind).cloned().collect::<Vec<_>>();

        let start = &lines[0];
        assert_eq!((&start["type"], &start["mode"]), (&json!("start"), &json!("copy")));
        assert_eq!((&start["unbuffered"], &start["workers"]), (&json!(true), &json!(4)));
        assert!(start["links"].is_array());

        let files = of("file");
        assert_eq!(files.len(), 3);
        let big = files.iter().find(|f| f["file"] == "big.bin").unwrap();
        let counted = big["directBytes"].as_u64().unwrap() + big["bufferedBytes"].as_u64().unwrap();
        assert_eq!(counted, BIG_FILE + 5);
        assert!(big["to"].as_f64() >= big["from"].as_f64());

        let done = of("gameDone");
        assert_eq!(done.iter().map(|g| g["ok"].as_bool().unwrap()).collect::<Vec<_>>(), [true, true, false]);
        assert!(!done[2]["message"].as_str().unwrap().is_empty(), "errors are logged");

        let sampled: u64 =
            of("sample").iter().map(|s| s["directBytes"].as_u64().unwrap() + s["bufferedBytes"].as_u64().unwrap()).sum();
        assert_eq!(sampled, BIG_FILE + 5 + 2000, "the samples add up to everything copied");

        let end = lines.last().unwrap();
        assert_eq!(end["type"], "end");
        assert_eq!((&end["succeeded"], &end["failed"]), (&json!(2), &json!(1)));
        assert_eq!(end["summary"]["bytes"], BIG_FILE + 5 + 2000);
    }

    #[test]
    fn keeps_only_the_slowest_small_files() {
        let mut list = Vec::new();
        for n in (0..50u64).rev().chain(50..100) {
            keep_slowest(&mut list, (Duration::from_millis(n), Instant::now(), n, FileTiming::default()));
        }
        let kept: Vec<u64> = list.iter().map(|f| f.2).collect();
        assert_eq!(kept, (80..100).rev().collect::<Vec<_>>());
    }
}
