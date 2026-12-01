//! Reads one file with several readers at once, and hands its chunks back strictly in order.
//!
//! Over a network, one read at a time spends most of its time waiting. Only the reading is done
//! in parallel: whoever asks for the chunks still writes them one after another, because
//! writing ahead in a new file makes Windows fill the gap with zeros first.
//!
//! Each reader opens the file itself, as Windows only does one thing at a time per handle.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::ops::{Deref, DerefMut};
use std::path::Path;
use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::Duration;

/// The most readers one file ever gets.
pub const MAX_READERS: usize = 4;
/// How often waiting readers check whether more of them are allowed to run.
const RECHECK: Duration = Duration::from_millis(50);

/// A buffer whose start is aligned, as unbuffered writes need.
pub struct AlignedBuf {
    store: Vec<u8>,
    start: usize,
    len: usize,
}

impl AlignedBuf {
    pub fn new(len: usize, align: usize) -> Self {
        let store = vec![0u8; len + align];
        let start = store.as_ptr().align_offset(align);
        Self { store, start, len }
    }
}

impl Deref for AlignedBuf {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        &self.store[self.start..self.start + self.len]
    }
}

impl DerefMut for AlignedBuf {
    fn deref_mut(&mut self) -> &mut [u8] {
        &mut self.store[self.start..self.start + self.len]
    }
}

/// A file being read. See [`read_in_order`].
pub struct Chunks<'a> {
    path: &'a Path,
    size: u64,
    chunk: usize,
    align: usize,
    state: Mutex<State>,
    changed: Condvar,
}

#[derive(Default)]
struct State {
    /// The next chunk for a reader to take.
    next_read: u64,
    /// The next chunk to hand back.
    next_out: u64,
    /// Chunks that have been read, waiting for their turn.
    ready: BTreeMap<u64, AlignedBuf>,
    /// Used buffers, to read into again.
    free: Vec<AlignedBuf>,
    error: Option<io::Error>,
    stopped: bool,
}

/// Stops the readers when dropped, so they can't outlive the copy however it ends.
struct StopReaders<'a, 'b>(&'a Chunks<'b>);

impl Drop for StopReaders<'_, '_> {
    fn drop(&mut self) {
        self.0.lock().stopped = true;
        self.0.changed.notify_all();
    }
}

/// Reads the first `size` bytes of `path` in pieces of `chunk` bytes, and runs `f` to collect
/// them. `allowed` says how many readers may run, and can change at any time (it's kept
/// between 1 and [`MAX_READERS`]). At most one more chunk than that is held in memory, plus
/// the one `f` is using, unless `allowed` has just gone down.
pub fn read_in_order<R>(
    path: &Path,
    size: u64,
    chunk: usize,
    align: usize,
    allowed: &(dyn Fn() -> usize + Sync),
    f: impl FnOnce(&Chunks) -> R,
) -> R {
    let chunks = Chunks { path, size, chunk, align, state: Mutex::default(), changed: Condvar::new() };
    std::thread::scope(|s| {
        let _stop = StopReaders(&chunks);
        for index in 0..MAX_READERS {
            let chunks = &chunks;
            s.spawn(move || chunks.read(index, allowed));
        }
        f(&chunks)
    })
}

impl Chunks<'_> {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn count(&self) -> u64 {
        self.size.div_ceil(self.chunk as u64)
    }

    /// How long a chunk is. They're all full except maybe the last.
    fn len_of(&self, index: u64) -> usize {
        (self.size - index * self.chunk as u64).min(self.chunk as u64) as usize
    }

    /// Waits for the next chunk, in file order. `None` at the end. Any read that fails, or comes
    /// up short, is an error: a gap is never skipped or filled in.
    pub fn next(&self) -> io::Result<Option<(AlignedBuf, usize)>> {
        let mut st = self.lock();
        let index = st.next_out;
        if index >= self.count() {
            return Ok(None);
        }
        loop {
            if let Some(e) = st.error.take() {
                st.stopped = true;
                self.changed.notify_all();
                return Err(e);
            }
            if let Some(buf) = st.ready.remove(&index) {
                st.next_out += 1;
                self.changed.notify_all();
                return Ok(Some((buf, self.len_of(index))));
            }
            st = self.changed.wait(st).unwrap_or_else(|e| e.into_inner());
        }
    }

    /// Gives back a buffer from [`Chunks::next`] to be used again.
    pub fn recycle(&self, buf: AlignedBuf) {
        let mut st = self.lock();
        if st.free.len() <= MAX_READERS {
            st.free.push(buf);
        }
    }

    /// One reader: takes chunks until there are none left or it's told to stop.
    fn read(&self, reader: usize, allowed: &(dyn Fn() -> usize + Sync)) {
        let mut file = None;
        while let Some((index, buf)) = self.take(reader, allowed) {
            let mut buf = buf.unwrap_or_else(|| AlignedBuf::new(self.chunk, self.align));
            let result = self.read_chunk(&mut file, index, &mut buf);
            let mut st = self.lock();
            match result {
                Ok(()) => {
                    st.ready.insert(index, buf);
                }
                Err(e) => {
                    st.error.get_or_insert(e);
                }
            }
            drop(st);
            self.changed.notify_all();
        }
    }

    /// Takes the next chunk to read, once this reader is allowed to and it wouldn't get too far
    /// ahead. `None` when it should finish.
    fn take(&self, reader: usize, allowed: &(dyn Fn() -> usize + Sync)) -> Option<(u64, Option<AlignedBuf>)> {
        let mut st = self.lock();
        loop {
            if st.stopped || st.error.is_some() || st.next_read >= self.count() {
                return None;
            }
            let readers = allowed().clamp(1, MAX_READERS);
            if reader < readers && st.next_read <= st.next_out + readers as u64 {
                let index = st.next_read;
                st.next_read += 1;
                return Some((index, st.free.pop()));
            }
            st = self.changed.wait_timeout(st, RECHECK).unwrap_or_else(|e| e.into_inner()).0;
        }
    }

    fn read_chunk(&self, file: &mut Option<File>, index: u64, buf: &mut [u8]) -> io::Result<()> {
        let file = match file {
            Some(f) => f,
            None => file.insert(File::open(self.path)?),
        };
        file.seek(SeekFrom::Start(index * self.chunk as u64))?;
        file.read_exact(&mut buf[..self.len_of(index)]).map_err(|e| match e.kind() {
            io::ErrorKind::UnexpectedEof => io::Error::new(e.kind(), "the file got shorter while it was being copied"),
            _ => e,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

    const CHUNK: usize = 4096;

    /// Every 8 bytes are different, so chunks that are swapped, repeated or missing always show.
    fn data(len: usize) -> Vec<u8> {
        (0..len as u64).step_by(8).flat_map(|n| (n ^ 0x5bd1_e995_97f4_a7c5).to_le_bytes()).take(len).collect()
    }

    fn collect(path: &Path, size: u64, allowed: &(dyn Fn() -> usize + Sync)) -> io::Result<Vec<u8>> {
        read_in_order(path, size, CHUNK, 512, allowed, |chunks| {
            let mut out = Vec::new();
            while let Some((buf, len)) = chunks.next()? {
                assert_eq!(buf.as_ptr() as usize % 512, 0, "aligned");
                out.extend_from_slice(&buf[..len]);
                chunks.recycle(buf);
            }
            assert!(chunks.next()?.is_none(), "the end stays the end");
            Ok(out)
        })
    }

    #[test]
    fn any_size_and_reader_count_comes_back_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f");
        for len in [0, 1, CHUNK - 1, CHUNK, CHUNK + 1, 7 * CHUNK, 300 * CHUNK + 123] {
            let want = data(len);
            std::fs::write(&path, &want).unwrap();
            // 0 and 99 are out of range, and must still work.
            for readers in [0, 1, 2, 3, 4, 99] {
                assert!(collect(&path, len as u64, &|| readers).unwrap() == want, "{len} bytes, {readers} readers");
            }
        }
    }

    #[test]
    fn the_reader_count_can_change_at_any_time() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f");
        let want = data(500 * CHUNK + 77);
        std::fs::write(&path, &want).unwrap();
        let calls = AtomicUsize::new(0);
        for _ in 0..20 {
            let got = collect(&path, want.len() as u64, &|| calls.fetch_add(1, Relaxed) * 7 % 5).unwrap();
            assert!(got == want);
        }
    }

    #[test]
    fn a_file_that_got_shorter_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f");
        for len in [0, 10 * CHUNK, 10 * CHUNK + 5] {
            std::fs::write(&path, data(len)).unwrap();
            let e = collect(&path, len as u64 + 1, &|| 4).unwrap_err();
            assert!(e.to_string().contains("shorter"), "{e}");
        }
    }

    #[test]
    fn a_missing_file_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let e = collect(&dir.path().join("nope"), 10 * CHUNK as u64, &|| 4).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::NotFound);
    }

    #[test]
    fn stopping_early_stops_the_readers() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f");
        std::fs::write(&path, data(1000 * CHUNK)).unwrap();
        // Would hang here if the readers carried on waiting.
        read_in_order(&path, 1000 * CHUNK as u64, CHUNK, 512, &|| 4, |chunks| {
            chunks.next().unwrap().unwrap();
        });
        read_in_order(&path, 1000 * CHUNK as u64, CHUNK, 512, &|| 4, |_| ());
    }

    #[test]
    fn readers_dont_get_too_far_ahead() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f");
        std::fs::write(&path, data(100 * CHUNK)).unwrap();
        for readers in 1..=MAX_READERS {
            read_in_order(&path, 100 * CHUNK as u64, CHUNK, 512, &|| readers, |chunks| {
                let _held = chunks.next().unwrap().unwrap();
                std::thread::sleep(Duration::from_millis(120));
                let st = chunks.lock();
                assert_eq!(st.next_read, 1 + readers as u64 + 1, "{readers} readers");
                assert_eq!(st.ready.len(), readers + 1);
            });
        }
    }
}
