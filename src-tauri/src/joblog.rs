//! Timing and logging for copies: where the time goes, and a small log file per batch.
//!
//! Workers only bump the counters in [`Stats`]. One thread samples them, and another writes the
//! log, because the log may be on the same slow drive that's being copied to. Logging must never
//! slow down or fail a copy, so every error here is ignored.

use crate::net;
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU8, AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Oldest logs are deleted to stay within both of these.
const MAX_LOGS: usize = 50;
const MAX_LOG_BYTES: u64 = 20 * 1024 * 1024;
/// How often the log is pushed to disk. Release builds abort on a panic, so anything that isn't
/// written yet is lost in a crash.
const FLUSH_EVERY: Duration = Duration::from_secs(3);
const SAMPLE_EVERY: Duration = Duration::from_secs(1);
/// How many samples the live "waiting on" looks back over.
const LIVE_SAMPLES: usize = 10;
/// How many samples go by between checks for a changed network link.
const LINK_CHECK_SAMPLES: usize = 5;
/// A sample where workers spent less than this share of it on anything that finished says
/// nothing new, e.g. while they're all stuck in one long write.
const MIN_SAMPLE_BUSY: f64 = 0.25;
/// Copies shorter or smaller than this say too little to name what they were waiting on.
const MIN_VERDICT_TIME: Duration = Duration::from_secs(10);
const MIN_VERDICT_BYTES: u64 = 1 << 30;

// ---- Timing ----

/// What the workers spend most of their time waiting for. It can't tell the network from the
/// source drive, or say why a drive is slow (its cache can't be seen).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum WaitingOn {
    /// Reading: the source drive, or the network.
    Source,
    /// Writing, closing or renaming files on the destination drive.
    Destination,
    /// Neither stands out.
    Mixed,
}

/// Time spent in each kind of work, added up over all workers (so it can exceed real time).
#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub struct Times {
    /// Opening source files, which is most of the work for lots of small ones. With parallel
    /// reads it's part of `read` instead.
    pub open: Duration,
    /// Reading source files. With parallel reads, waiting for the next chunk to arrive.
    pub read: Duration,
    /// Unbuffered writes, which wait for the drive.
    pub direct_write: Duration,
    /// Normal writes. The OS can hold these in memory, which hides a slow drive for a while.
    pub buffered_write: Duration,
    /// Creating, closing, timestamping and renaming destination files.
    pub finish: Duration,
}

impl Times {
    pub fn total(&self) -> Duration {
        self.open + self.read + self.direct_write + self.buffered_write + self.finish
    }

    /// Whether workers were mostly waiting on the destination over a sample this long. `None`
    /// if too little finished to say.
    fn held_up_by_destination(&self, sample: Duration) -> Option<bool> {
        let enough = self.total().as_secs_f64() >= sample.as_secs_f64() * MIN_SAMPLE_BUSY;
        self.waiting_on().filter(|_| enough).map(|w| w == WaitingOn::Destination)
    }

    fn waiting_on(&self) -> Option<WaitingOn> {
        let total = self.total().as_secs_f64();
        if total <= 0.0 {
            return None;
        }
        let source = (self.open + self.read).as_secs_f64() / total;
        Some(if source >= 0.6 {
            WaitingOn::Source
        } else if source <= 0.4 {
            WaitingOn::Destination
        } else {
            WaitingOn::Mixed
        })
    }

    fn since(&self, earlier: &Times) -> Times {
        Times {
            open: self.open.saturating_sub(earlier.open),
            read: self.read.saturating_sub(earlier.read),
            direct_write: self.direct_write.saturating_sub(earlier.direct_write),
            buffered_write: self.buffered_write.saturating_sub(earlier.buffered_write),
            finish: self.finish.saturating_sub(earlier.finish),
        }
    }

    fn add(&mut self, o: &Times) {
        self.open += o.open;
        self.read += o.read;
        self.direct_write += o.direct_write;
        self.buffered_write += o.buffered_write;
        self.finish += o.finish;
    }

    fn to_json(self) -> Value {
        json!({
            "open": ms(self.open),
            "read": ms(self.read),
            "directWrite": ms(self.direct_write),
            "bufferedWrite": ms(self.buffered_write),
            "finish": ms(self.finish),
        })
    }
}

/// One file's timings, kept by the worker copying it.
#[derive(Debug, Default, Clone, Copy)]
pub struct FileTiming {
    pub times: Times,
    pub max_read: Duration,
    pub max_write: Duration,
    pub direct_bytes: u64,
    pub buffered_bytes: u64,
}

/// Counters for a whole batch, updated by the workers as they go.
#[derive(Default)]
pub struct Stats {
    open_ns: AtomicU64,
    read_ns: AtomicU64,
    direct_ns: AtomicU64,
    buffered_ns: AtomicU64,
    finish_ns: AtomicU64,
    direct_bytes: AtomicU64,
    buffered_bytes: AtomicU64,
    /// Slowest single read and write since the last sample.
    max_read_ns: AtomicU64,
    max_write_ns: AtomicU64,
    /// Slowest single write since [`Stats::take_longest_write`].
    longest_write_ns: AtomicU64,
    /// Files finished.
    files: AtomicU64,
    /// Real time mostly spent waiting on the destination, added up by the sampler.
    destination_ns: AtomicU64,
    /// Real time spent copying files, leaving out scanning and tidying up.
    copying_ns: AtomicU64,
    /// The most files that could be copied at once. Only used in the log.
    pub workers: AtomicUsize,
    /// How many files are being copied right now.
    pub active: AtomicUsize,
    /// The live [`WaitingOn`], as set by the sampler.
    live: AtomicU8,
}

fn ns(d: Duration) -> u64 {
    d.as_nanos().min(u64::MAX as u128) as u64
}

/// Everything [`Stats`] adds up, at one moment. The difference between two covers the time
/// between them, e.g. one game.
#[derive(Debug, Default, Clone, Copy)]
pub struct Totals {
    times: Times,
    direct_bytes: u64,
    buffered_bytes: u64,
    files: u64,
    copying: Duration,
    destination: Duration,
}

impl Totals {
    pub fn since(&self, earlier: &Totals) -> Totals {
        Totals {
            times: self.times.since(&earlier.times),
            direct_bytes: self.direct_bytes - earlier.direct_bytes,
            buffered_bytes: self.buffered_bytes - earlier.buffered_bytes,
            files: self.files - earlier.files,
            copying: self.copying - earlier.copying,
            destination: self.destination - earlier.destination,
        }
    }

    /// `None` if nothing was copied (e.g. it was all renames).
    pub fn summary(&self, longest_write: Duration) -> Option<Summary> {
        let bytes = self.direct_bytes + self.buffered_bytes;
        if bytes == 0 || self.copying.is_zero() {
            return None;
        }
        let long_enough = self.copying >= MIN_VERDICT_TIME && bytes >= MIN_VERDICT_BYTES;
        Some(Summary {
            bytes,
            files: self.files,
            seconds: self.copying.as_secs_f64(),
            bytes_per_sec: bytes as f64 / self.copying.as_secs_f64(),
            waiting_on: if long_enough { self.times.waiting_on() } else { None },
            destination_seconds: self.destination.min(self.copying).as_secs_f64(),
            longest_write_ms: ms(longest_write),
        })
    }

    pub fn to_json(self) -> Value {
        json!({
            "timesMs": self.times.to_json(),
            "directBytes": self.direct_bytes,
            "bufferedBytes": self.buffered_bytes,
            "files": self.files,
        })
    }
}

impl Stats {
    pub fn opened(&self, file: &mut FileTiming, took: Duration) {
        file.times.open += took;
        self.open_ns.fetch_add(ns(took), Relaxed);
    }

    pub fn file_done(&self) {
        self.files.fetch_add(1, Relaxed);
    }

    /// The slowest single write since this was last called.
    pub fn take_longest_write(&self) -> Duration {
        Duration::from_nanos(self.longest_write_ns.swap(0, Relaxed))
    }

    pub fn totals(&self) -> Totals {
        let (direct_bytes, buffered_bytes) = self.bytes();
        Totals {
            times: self.times(),
            direct_bytes,
            buffered_bytes,
            files: self.files.load(Relaxed),
            copying: Duration::from_nanos(self.copying_ns.load(Relaxed)),
            destination: Duration::from_nanos(self.destination_ns.load(Relaxed)),
        }
    }

    pub fn read(&self, file: &mut FileTiming, took: Duration) {
        file.times.read += took;
        file.max_read = file.max_read.max(took);
        self.read_ns.fetch_add(ns(took), Relaxed);
        self.max_read_ns.fetch_max(ns(took), Relaxed);
    }

    pub fn wrote(&self, file: &mut FileTiming, direct: bool, bytes: usize, took: Duration) {
        file.max_write = file.max_write.max(took);
        self.max_write_ns.fetch_max(ns(took), Relaxed);
        self.longest_write_ns.fetch_max(ns(took), Relaxed);
        if direct {
            file.times.direct_write += took;
            file.direct_bytes += bytes as u64;
            self.direct_ns.fetch_add(ns(took), Relaxed);
            self.direct_bytes.fetch_add(bytes as u64, Relaxed);
        } else {
            file.times.buffered_write += took;
            file.buffered_bytes += bytes as u64;
            self.buffered_ns.fetch_add(ns(took), Relaxed);
            self.buffered_bytes.fetch_add(bytes as u64, Relaxed);
        }
    }

    pub fn finish(&self, file: &mut FileTiming, took: Duration) {
        file.times.finish += took;
        self.finish_ns.fetch_add(ns(took), Relaxed);
    }

    pub fn copied_for(&self, took: Duration) {
        self.copying_ns.fetch_add(ns(took), Relaxed);
    }

    fn times(&self) -> Times {
        let get = |a: &AtomicU64| Duration::from_nanos(a.load(Relaxed));
        Times {
            open: get(&self.open_ns),
            read: get(&self.read_ns),
            direct_write: get(&self.direct_ns),
            buffered_write: get(&self.buffered_ns),
            finish: get(&self.finish_ns),
        }
    }

    fn bytes(&self) -> (u64, u64) {
        (self.direct_bytes.load(Relaxed), self.buffered_bytes.load(Relaxed))
    }

    /// What the last few seconds were mostly spent waiting on.
    pub fn live_waiting_on(&self) -> Option<WaitingOn> {
        match self.live.load(Relaxed) {
            1 => Some(WaitingOn::Source),
            2 => Some(WaitingOn::Destination),
            3 => Some(WaitingOn::Mixed),
            _ => None,
        }
    }

    fn set_live(&self, w: Option<WaitingOn>) {
        let n = match w {
            None => 0,
            Some(WaitingOn::Source) => 1,
            Some(WaitingOn::Destination) => 2,
            Some(WaitingOn::Mixed) => 3,
        };
        self.live.store(n, Relaxed);
    }
}

/// How a batch, or one game in it, went.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Summary {
    pub bytes: u64,
    pub files: u64,
    /// Time spent copying, leaving out scanning and tidying up.
    pub seconds: f64,
    pub bytes_per_sec: f64,
    /// What most of the time went on overall. Left out for copies too short to tell. This can
    /// hide a slow spell, which is what `destination_seconds` is for.
    pub waiting_on: Option<WaitingOn>,
    /// How long the copy was mostly waiting on the destination, to the nearest second or so.
    pub destination_seconds: f64,
    pub longest_write_ms: f64,
}

fn ms(d: Duration) -> f64 {
    (d.as_secs_f64() * 10_000.0).round() / 10.0
}

// ---- Sampling ----

/// Samples `stats` every second until the other end of `done` is dropped. Adds each sample to
/// the log and keeps the live "waiting on" up to date.
pub fn sample_until(done: &Receiver<()>, stats: &Stats, log: Option<&JobLog>) {
    let (mut last_t, mut last_times, mut last_bytes) = (Instant::now(), stats.times(), stats.bytes());
    let mut recent: VecDeque<Times> = VecDeque::new();
    let mut last_files = stats.files.load(Relaxed);
    let mut held_up = false;
    let mut links = net::links();
    let mut n = 0usize;
    loop {
        let stopping = !matches!(done.recv_timeout(SAMPLE_EVERY), Err(RecvTimeoutError::Timeout));
        let (t, times, bytes) = (Instant::now(), stats.times(), stats.bytes());
        let delta = times.since(&last_times);
        let (files, active) = (stats.files.load(Relaxed), stats.active.load(Relaxed));
        // With nothing new to go on, a stall that's still going counts as more of the same.
        held_up = delta.held_up_by_destination(t - last_t).unwrap_or(held_up && active > 0);
        if held_up {
            stats.destination_ns.fetch_add(ns(t - last_t), Relaxed);
        }
        recent.push_back(delta);
        if recent.len() > LIVE_SAMPLES {
            recent.pop_front();
        }
        // A full window only, so a moment's delay doesn't get blamed on anything. Times are
        // counted when a read or write ends, so a long stall adds nothing until it's over:
        // a window with nothing in it keeps the last answer.
        if recent.len() == LIVE_SAMPLES {
            let mut sum = Times::default();
            recent.iter().for_each(|d| sum.add(d));
            if let Some(w) = sum.waiting_on() {
                stats.set_live(Some(w));
            }
        }
        if let Some(log) = log {
            log.add("sample", json!({
                // Not always 1 s, e.g. if the PC is busy.
                "seconds": (t - last_t).as_secs_f64(),
                "directBytes": bytes.0 - last_bytes.0,
                "bufferedBytes": bytes.1 - last_bytes.1,
                "timesMs": delta.to_json(),
                "maxReadMs": ms(Duration::from_nanos(stats.max_read_ns.swap(0, Relaxed))),
                "maxWriteMs": ms(Duration::from_nanos(stats.max_write_ns.swap(0, Relaxed))),
                "files": files - last_files,
                "workers": stats.workers.load(Relaxed),
                "active": active,
                "heldUpByDestination": held_up,
            }));
            n += 1;
            if n.is_multiple_of(LINK_CHECK_SAMPLES) && !stopping {
                let now = net::links();
                if now != links {
                    log.add("linksChanged", json!({ "links": &now }));
                    links = now;
                }
            }
        }
        if stopping {
            return;
        }
        (last_t, last_times, last_bytes, last_files) = (t, times, bytes, files);
    }
}

// ---- Log files ----

/// A log file being written, one JSON object per line. Dropping it waits for the last lines to
/// be written.
pub struct JobLog {
    start: Instant,
    tx: Option<Sender<Value>>,
    writer: Option<JoinHandle<()>>,
}

impl JobLog {
    /// Starts `<kind>-<time>.jsonl` in `dir`. The file is created in the background, once
    /// there's something to put in it.
    pub fn start(dir: PathBuf, kind: &'static str) -> Self {
        let (tx, rx) = mpsc::channel();
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
        let name = format!("{kind}-{}", utc_stamp(now.as_secs()).replace(':', "-"));
        let writer = std::thread::Builder::new()
            .name("copy-log".into())
            .spawn(move || {
                // Ending early drops `rx`, after which new lines are thrown away.
                let _ = write_lines(&dir, &name, &rx);
            })
            .ok();
        Self { start: Instant::now(), tx: Some(tx), writer }
    }

    /// Adds a line: `fields` (an object) plus its type and the time since the log started.
    pub fn add(&self, kind: &str, mut fields: Value) {
        if let Some(o) = fields.as_object_mut() {
            o.insert("type".into(), kind.into());
            o.insert("t".into(), json!(ms(self.start.elapsed()) / 1000.0));
        }
        if let Some(tx) = &self.tx {
            let _ = tx.send(fields);
        }
    }

    /// Adds the first line, with what's needed to compare this log with others.
    pub fn add_start(&self, mut fields: Value) {
        if let Some(o) = fields.as_object_mut() {
            let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
            o.insert("startedUtc".into(), utc_stamp(now.as_secs()).into());
            o.insert("ferry".into(), env!("CARGO_PKG_VERSION").into());
            o.insert("os".into(), std::env::consts::OS.into());
        }
        self.add("start", fields);
    }

    /// Adds a batch's last line.
    pub fn add_end(&self, totals: Totals, summary: &Option<Summary>, fields: Value) {
        self.add_totals("end", totals, summary, fields);
    }

    /// Adds a finished game.
    pub fn add_game_done(&self, totals: Totals, summary: &Option<Summary>, fields: Value) {
        self.add_totals("gameDone", totals, summary, fields);
    }

    fn add_totals(&self, kind: &str, totals: Totals, summary: &Option<Summary>, mut fields: Value) {
        if let Some(o) = fields.as_object_mut() {
            o.insert("summary".into(), json!(summary));
            o.insert("totals".into(), totals.to_json());
        }
        self.add(kind, fields);
    }

    /// Adds a copied file. `started` is when its copy began.
    pub fn add_file(&self, appid: &str, rel: &Path, size: u64, started: Instant, took: Duration, f: &FileTiming) {
        let from = started.saturating_duration_since(self.start);
        self.add("file", json!({
            "appid": appid,
            "file": rel.display().to_string(),
            "bytes": size,
            "from": ms(from) / 1000.0,
            "to": ms(from + took) / 1000.0,
            "directBytes": f.direct_bytes,
            "bufferedBytes": f.buffered_bytes,
            "timesMs": f.times.to_json(),
            "maxReadMs": ms(f.max_read),
            "maxWriteMs": ms(f.max_write),
        }));
    }
}

impl Drop for JobLog {
    fn drop(&mut self) {
        self.tx = None;
        if let Some(w) = self.writer.take() {
            let _ = w.join();
        }
    }
}

fn write_lines(dir: &Path, name: &str, rx: &Receiver<Value>) -> std::io::Result<()> {
    let Ok(first) = rx.recv() else { return Ok(()) };
    fs::create_dir_all(dir)?;
    prune(dir, MAX_LOGS - 1, MAX_LOG_BYTES);
    let mut out = BufWriter::new(create_unique(dir, name)?);
    serde_json::to_writer(&mut out, &first)?;
    out.write_all(b"\n")?;
    let mut flushed = Instant::now();
    loop {
        match rx.recv_timeout(FLUSH_EVERY) {
            Ok(line) => {
                serde_json::to_writer(&mut out, &line)?;
                out.write_all(b"\n")?;
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return out.flush(),
        }
        if flushed.elapsed() >= FLUSH_EVERY {
            out.flush()?;
            flushed = Instant::now();
        }
    }
}

/// Creates `<name>.jsonl`, or `<name>-2.jsonl` and so on if that's taken. Never overwrites a log.
fn create_unique(dir: &Path, name: &str) -> std::io::Result<File> {
    let mut n = 1;
    loop {
        let file = if n == 1 { format!("{name}.jsonl") } else { format!("{name}-{n}.jsonl") };
        match File::create_new(dir.join(file)) {
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && n < 100 => n += 1,
            r => return r,
        }
    }
}

/// Whether a file name is one of Ferry's logs, so nothing else in the folder is ever deleted.
fn is_log_name(name: &str) -> bool {
    name.ends_with(".jsonl") && ["copy-2", "move-2", "trim-2"].iter().any(|p| name.starts_with(p))
}

/// Deletes the oldest logs until at most `max_files` and `max_bytes` are left.
fn prune(dir: &Path, max_files: usize, max_bytes: u64) {
    let Ok(entries) = fs::read_dir(dir) else { return };
    let mut logs: Vec<(SystemTime, PathBuf, u64)> = entries
        .flatten()
        .filter(|e| e.file_name().to_str().is_some_and(is_log_name))
        .filter_map(|e| {
            let m = e.metadata().ok().filter(|m| m.is_file())?;
            Some((m.modified().unwrap_or(UNIX_EPOCH), e.path(), m.len()))
        })
        .collect();
    // Newest first: keep them while they fit, and delete the rest.
    logs.sort_by(|a, b| b.cmp(a));
    let mut bytes = 0;
    let mut full = false;
    for (i, (_, path, len)) in logs.iter().enumerate() {
        bytes += len;
        full |= i >= max_files || bytes > max_bytes;
        if full {
            let _ = fs::remove_file(path);
        }
    }
}

/// `2026-12-01T00:45:09Z` for a Unix time.
fn utc_stamp(secs: u64) -> String {
    let (days, rem) = ((secs / 86_400) as i64, secs % 86_400);
    // Days to a calendar date: http://howardhinnant.github.io/date_algorithms.html#civil_from_days
    let z = days + 719_468;
    let era = z / 146_097;
    let doe = z % 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z", rem / 3600, rem % 3600 / 60, rem % 60)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn secs(read: u64, direct: u64, buffered: u64, finish: u64) -> Times {
        let s = Duration::from_secs;
        Times { open: Duration::ZERO, read: s(read), direct_write: s(direct), buffered_write: s(buffered), finish: s(finish) }
    }

    fn read_lines(path: &Path) -> Vec<Value> {
        fs::read_to_string(path).unwrap().lines().map(|l| serde_json::from_str(l).unwrap()).collect()
    }

    fn only_file(dir: &Path) -> PathBuf {
        let files: Vec<_> = fs::read_dir(dir).unwrap().map(|e| e.unwrap().path()).collect();
        assert_eq!(files.len(), 1, "{files:?}");
        files[0].clone()
    }

    #[test]
    fn formats_utc_times() {
        assert_eq!(utc_stamp(0), "1970-01-01T00:00:00Z");
        assert_eq!(utc_stamp(951_782_399), "2000-02-28T23:59:59Z");
        assert_eq!(utc_stamp(951_782_400), "2000-02-29T00:00:00Z");
        assert_eq!(utc_stamp(1_796_085_909), "2026-12-01T00:45:09Z");
    }

    #[test]
    fn says_what_the_time_went_on() {
        assert_eq!(Times::default().waiting_on(), None);
        assert_eq!(secs(9, 1, 0, 0).waiting_on(), Some(WaitingOn::Source));
        assert_eq!(secs(1, 9, 0, 0).waiting_on(), Some(WaitingOn::Destination));
        // Every kind of destination work counts towards the destination.
        assert_eq!(secs(3, 1, 3, 3).waiting_on(), Some(WaitingOn::Destination));
        assert_eq!(secs(5, 5, 0, 0).waiting_on(), Some(WaitingOn::Mixed));
    }

    #[test]
    fn summary_only_blames_something_after_a_long_enough_copy() {
        let stats = Stats::default();
        assert!(stats.totals().summary(Duration::ZERO).is_none());

        let mut f = FileTiming::default();
        stats.wrote(&mut f, true, 1 << 20, Duration::from_secs(2));
        stats.copied_for(Duration::from_secs(2));
        let s = stats.totals().summary(Duration::ZERO).unwrap();
        assert_eq!((s.bytes, s.waiting_on), (1 << 20, None));

        stats.wrote(&mut f, true, 2 << 30, Duration::from_secs(60));
        stats.copied_for(Duration::from_secs(18));
        let s = stats.totals().summary(Duration::ZERO).unwrap();
        assert_eq!(s.waiting_on, Some(WaitingOn::Destination));
        assert_eq!(s.seconds, 20.0);
        assert_eq!(f.max_write, Duration::from_secs(60));
    }

    #[test]
    fn opening_files_counts_as_waiting_on_the_source() {
        let t = Times { open: Duration::from_secs(8), ..secs(1, 1, 0, 0) };
        assert_eq!(t.waiting_on(), Some(WaitingOn::Source));
    }

    #[test]
    fn only_says_whats_holding_a_copy_up_when_theres_enough_to_go_on() {
        let sample = Duration::from_secs(1);
        assert_eq!(secs(0, 4, 0, 0).held_up_by_destination(sample), Some(true));
        assert_eq!(secs(4, 0, 0, 0).held_up_by_destination(sample), Some(false));
        assert_eq!(Times::default().held_up_by_destination(sample), None);
        let brief = Times { direct_write: Duration::from_millis(100), ..Times::default() };
        assert_eq!(brief.held_up_by_destination(sample), None);
    }

    #[test]
    fn a_slow_spell_isnt_hidden_by_the_rest_of_the_batch() {
        // Like the real log this came from: mostly small files from the share, then 18 s of
        // slow writes.
        let stats = Stats::default();
        let mut f = FileTiming::default();
        stats.read(&mut f, Duration::from_secs(126));
        stats.copied_for(Duration::from_secs(33));
        let first_games = stats.totals();
        assert_eq!(stats.take_longest_write(), Duration::ZERO);

        stats.wrote(&mut f, true, 9 << 30, Duration::from_secs(63));
        stats.destination_ns.fetch_add(ns(Duration::from_secs(18)), Relaxed);
        stats.copied_for(Duration::from_secs(20));
        stats.file_done();

        let batch = stats.totals().summary(Duration::from_millis(2187)).unwrap();
        assert_eq!(batch.waiting_on, Some(WaitingOn::Source));
        assert_eq!((batch.destination_seconds, batch.longest_write_ms), (18.0, 2187.0));
        let game = stats.totals().since(&first_games).summary(stats.take_longest_write()).unwrap();
        assert_eq!((game.waiting_on, game.files), (Some(WaitingOn::Destination), 1));
        assert_eq!((game.seconds, game.destination_seconds, game.longest_write_ms), (20.0, 18.0, 63_000.0));
        assert_eq!(stats.take_longest_write(), Duration::ZERO, "starts again for the next game");
    }

    #[test]
    fn keeps_direct_and_buffered_writes_apart() {
        let stats = Stats::default();
        let mut f = FileTiming::default();
        stats.opened(&mut f, Duration::from_millis(1));
        stats.read(&mut f, Duration::from_millis(4));
        stats.wrote(&mut f, true, 100, Duration::from_millis(7));
        stats.wrote(&mut f, false, 30, Duration::from_millis(1));
        stats.finish(&mut f, Duration::from_millis(2));
        assert_eq!(stats.bytes(), (100, 30));
        assert_eq!((f.direct_bytes, f.buffered_bytes), (100, 30));
        assert_eq!(stats.times(), f.times);
        assert_eq!(f.times.total(), Duration::from_millis(15));
    }

    #[test]
    fn writes_one_json_object_per_line() {
        let dir = tempfile::tempdir().unwrap();
        let logs = dir.path().join("not/there/yet");
        let log = JobLog::start(logs.clone(), "copy");
        log.add_start(json!({ "mode": "copy" }));
        log.add_file("42", Path::new("a.bin"), 5, Instant::now(), Duration::from_millis(3), &FileTiming::default());
        log.add_end(Totals::default(), &None, json!({ "cancelled": false }));
        drop(log);

        let path = only_file(&logs);
        assert!(is_log_name(path.file_name().unwrap().to_str().unwrap()), "{path:?}");
        let lines = read_lines(&path);
        let types: Vec<_> = lines.iter().map(|l| l["type"].as_str().unwrap()).collect();
        assert_eq!(types, ["start", "file", "end"]);
        assert_eq!(lines[0]["ferry"], env!("CARGO_PKG_VERSION"));
        assert!(lines[0]["startedUtc"].as_str().unwrap().ends_with('Z'));
        assert_eq!(lines[1]["bytes"], 5);
        assert!(lines[2]["summary"].is_null());
        assert!(lines.iter().all(|l| l["t"].is_number()));
    }

    #[test]
    fn logging_errors_are_ignored() {
        let dir = tempfile::tempdir().unwrap();
        // A file where the log folder should be.
        let blocked = dir.path().join("logs");
        fs::write(&blocked, b"in the way").unwrap();
        let log = JobLog::start(blocked.clone(), "copy");
        for _ in 0..100 {
            log.add("sample", json!({}));
        }
        drop(log);
        assert_eq!(fs::read(&blocked).unwrap(), b"in the way");
    }

    #[test]
    fn an_unused_log_leaves_nothing_behind() {
        let dir = tempfile::tempdir().unwrap();
        drop(JobLog::start(dir.path().to_path_buf(), "copy"));
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn never_overwrites_a_log() {
        let dir = tempfile::tempdir().unwrap();
        create_unique(dir.path(), "copy-2026").unwrap().write_all(b"first").unwrap();
        create_unique(dir.path(), "copy-2026").unwrap();
        assert_eq!(fs::read(dir.path().join("copy-2026.jsonl")).unwrap(), b"first");
        assert!(dir.path().join("copy-2026-2.jsonl").is_file());
    }

    #[test]
    fn prunes_only_the_oldest_logs() {
        let dir = tempfile::tempdir().unwrap();
        let add = |name: &str, age: i64, len: usize| {
            let p = dir.path().join(name);
            fs::write(&p, vec![b'x'; len]).unwrap();
            filetime::set_file_mtime(&p, filetime::FileTime::from_unix_time(1_000_000 - age, 0)).unwrap();
        };
        let left = || {
            let mut v: Vec<_> =
                fs::read_dir(dir.path()).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
            v.sort();
            v
        };
        add("copy-2026-a.jsonl", 10, 10);
        add("move-2026-b.jsonl", 20, 10);
        add("trim-2026-c.jsonl", 30, 10);
        add("copy-2026-d.jsonl", 40, 10);
        add("notes.jsonl", 999, 10);
        add("copy-2026.txt", 999, 10);

        prune(dir.path(), 3, 1000);
        assert_eq!(
            left(),
            ["copy-2026-a.jsonl", "copy-2026.txt", "move-2026-b.jsonl", "notes.jsonl", "trim-2026-c.jsonl"]
        );
        prune(dir.path(), 3, 25);
        assert_eq!(left(), ["copy-2026-a.jsonl", "copy-2026.txt", "move-2026-b.jsonl", "notes.jsonl"]);
    }

    #[test]
    fn samples_until_told_to_stop() {
        let dir = tempfile::tempdir().unwrap();
        let log = JobLog::start(dir.path().to_path_buf(), "copy");
        let stats = Stats::default();
        let (tx, rx) = mpsc::channel::<()>();
        std::thread::scope(|s| {
            let (stats, log) = (&stats, &log);
            s.spawn(move || sample_until(&rx, stats, Some(log)));
            std::thread::sleep(Duration::from_millis(100));
            stats.wrote(&mut FileTiming::default(), true, 4096, Duration::from_millis(9));
            drop(tx);
        });
        drop(log);
        // Stopping takes a last sample straight away, so nothing at the end is missed.
        let lines = read_lines(&only_file(dir.path()));
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0]["directBytes"], 4096);
        assert_eq!(lines[0]["maxWriteMs"], 9.0);
    }
}
