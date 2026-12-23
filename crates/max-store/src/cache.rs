//! Size-bounded on-disk cache for downloaded media.
//!
//! Layout: `<root>/<kind>/<aa>/<sha256(key)>`, where `aa` is the first byte of the hash of the
//! caller's key. Data is written to `<root>/<kind>/tmp/` first and renamed into place, so a
//! crash never leaves a partial file under a final name. Each kind has its own byte quota; the
//! least recently used files are deleted when a new one pushes the total over it. A file's
//! modification time records its last use and survives restarts. Quotas can be changed at
//! runtime with [`DiskCache::set_limits`]. Temporary `.part` files are left alone by runtime
//! clears so in-flight downloads are never broken; they are removed on the next open.

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::SystemTime;

use sha2::{Digest, Sha256};

static TEMP_SEQUENCE: AtomicU64 = AtomicU64::new(0);

/// Kinds of cached media. Each has its own folder and byte quota.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CacheKind {
    /// Photos, avatars, stickers, link previews and animated emoji files.
    Image,
    /// Downloaded videos.
    Video,
    /// Voice and audio messages.
    Audio,
    /// Animated emoji (Lottie JSON) files.
    Emoji,
}

impl CacheKind {
    /// Every kind, in a stable order.
    pub const ALL: [CacheKind; 4] = [
        CacheKind::Image,
        CacheKind::Video,
        CacheKind::Audio,
        CacheKind::Emoji,
    ];

    /// Folder name under the cache root.
    pub fn name(self) -> &'static str {
        match self {
            CacheKind::Image => "images",
            CacheKind::Video => "videos",
            CacheKind::Audio => "audio",
            CacheKind::Emoji => "emoji",
        }
    }
}

/// Byte quotas of the cache kinds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CacheLimits {
    /// Photos, avatars, stickers and link preview images.
    pub image: u64,
    /// Videos.
    pub video: u64,
    /// Voice messages.
    pub audio: u64,
    /// Animated emoji (Lottie) files.
    pub emoji: u64,
}

impl Default for CacheLimits {
    /// 128 MiB of images, 1 GiB of video, 64 MiB of voice and 32 MiB of animated emoji.
    fn default() -> Self {
        CacheLimits {
            image: 128 * 1024 * 1024,
            video: 1024 * 1024 * 1024,
            audio: 64 * 1024 * 1024,
            emoji: 32 * 1024 * 1024,
        }
    }
}

impl CacheLimits {
    /// Quota of one kind, in bytes.
    pub fn quota(&self, kind: CacheKind) -> u64 {
        match kind {
            CacheKind::Image => self.image,
            CacheKind::Video => self.video,
            CacheKind::Audio => self.audio,
            CacheKind::Emoji => self.emoji,
        }
    }

    /// Sum of all quotas, in bytes.
    pub fn total(&self) -> u64 {
        self.image
            .saturating_add(self.video)
            .saturating_add(self.audio)
            .saturating_add(self.emoji)
    }
}

#[derive(Debug, Clone, Copy)]
struct Entry {
    size: u64,
    used: SystemTime,
}

#[derive(Debug, Default)]
struct State {
    limits: CacheLimits,
    entries: HashMap<CacheKind, HashMap<String, Entry>>,
    totals: HashMap<CacheKind, u64>,
}

/// A size-bounded LRU cache of immutable blobs on disk. Cheap to share behind an `Arc`.
pub struct DiskCache {
    root: PathBuf,
    state: Mutex<State>,
}

impl DiskCache {
    /// Open (creating if needed) the cache under `root` with the given quotas. Leftover
    /// temporary files from an interrupted write are removed; entries over the quota are
    /// evicted least recently used first.
    pub fn open(root: PathBuf, limits: CacheLimits) -> io::Result<DiskCache> {
        fs::create_dir_all(&root)?;
        for kind in CacheKind::ALL {
            fs::create_dir_all(root.join(kind.name()))?;
            let tmp = root.join(kind.name()).join("tmp");
            match fs::remove_dir_all(&tmp) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
        }
        // Older versions had an unused `files` bucket; clean it up best-effort.
        let _ = fs::remove_dir_all(root.join("files"));
        let state = State {
            limits,
            ..State::default()
        };
        let cache = DiskCache {
            root,
            state: Mutex::new(state),
        };
        cache.scan()?;
        Ok(cache)
    }

    /// Folder of the whole cache.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Quotas in force.
    pub fn limits(&self) -> CacheLimits {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .limits
    }

    /// Replace the quotas, evicting least recently used entries of any kind now over its new quota.
    pub fn set_limits(&self, limits: CacheLimits) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.limits = limits;
        for kind in CacheKind::ALL {
            self.evict(&mut state, kind);
        }
    }

    /// Bytes stored for `kind`.
    pub fn total(&self, kind: CacheKind) -> u64 {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .totals
            .get(&kind)
            .copied()
            .unwrap_or(0)
    }

    /// Number of files indexed for `kind`.
    pub fn count(&self, kind: CacheKind) -> usize {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entries
            .get(&kind)
            .map_or(0, HashMap::len)
    }

    /// Bytes stored for all kinds together.
    pub fn total_all(&self) -> u64 {
        let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        CacheKind::ALL
            .iter()
            .map(|kind| state.totals.get(kind).copied().unwrap_or(0))
            .sum()
    }

    /// Final path of `key`, whether or not the file exists.
    pub fn entry_path(&self, kind: CacheKind, key: &str) -> PathBuf {
        let name = Self::hash(key);
        self.path_of(kind, &name)
    }

    /// A fresh temporary file on the same volume as the final entries. The caller writes the
    /// data and passes the path to [`DiskCache::commit_file`].
    pub fn temp_path(&self, kind: CacheKind) -> io::Result<PathBuf> {
        let dir = self.root.join(kind.name()).join("tmp");
        fs::create_dir_all(&dir)?;
        let n = TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        Ok(dir.join(format!("{}-{n}.part", std::process::id())))
    }

    /// Bytes of `key`, touching it as most recently used. `None` when missing or unreadable.
    pub fn get(&self, kind: CacheKind, key: &str) -> Option<Vec<u8>> {
        let name = Self::hash(key);
        let path = self.path_of(kind, &name);
        // Writing access is what lets `set_modified` bump the time on Windows; a read-only
        // fallback still serves the data when another program holds the file.
        let (mut file, writable) = match OpenOptions::new().read(true).write(true).open(&path) {
            Ok(file) => (file, true),
            Err(_) => (File::open(&path).ok()?, false),
        };
        let mut data = Vec::new();
        if file.read_to_end(&mut data).is_err() {
            self.remove_name(kind, &name);
            return None;
        }
        let size = data.len() as u64;
        if writable {
            self.touch(kind, &name, &file, size);
        } else {
            self.note_use(kind, &name, size, SystemTime::now());
        }
        Some(data)
    }

    /// Path of `key` when the file exists, touching it as most recently used.
    pub fn file(&self, kind: CacheKind, key: &str) -> Option<PathBuf> {
        let name = Self::hash(key);
        let path = self.path_of(kind, &name);
        if !path.is_file() {
            return None;
        }
        // Opening for writing lets us bump the modification time; a file another process is
        // playing may refuse that, in which case the path is still valid and goes untouched.
        if let Ok(file) = OpenOptions::new().read(true).write(true).open(&path) {
            let size = file.metadata().map(|m| m.len()).unwrap_or(0);
            self.touch(kind, &name, &file, size);
        }
        Some(path)
    }

    /// Store `data` under `key`. Empty data or data larger than the kind's quota is not stored.
    pub fn put(&self, kind: CacheKind, key: &str, data: &[u8]) -> io::Result<()> {
        if data.is_empty() || data.len() as u64 > self.limits().quota(kind) {
            return Ok(());
        }
        let temp = self.temp_path(kind)?;
        let written = (|| -> io::Result<()> {
            let mut file = File::create(&temp)?;
            file.write_all(data)?;
            file.flush()
        })();
        if let Err(e) = written {
            let _ = fs::remove_file(&temp);
            return Err(e);
        }
        self.commit_file(kind, key, &temp)
            .map(|_| ())
            .inspect_err(|_| {
                let _ = fs::remove_file(&temp);
            })
    }

    /// Move a finished file into the cache under `key` and return its final path. Fails
    /// without caching when the file is larger than the kind's quota. On failure the
    /// temporary file is left in place so the caller can still use or remove it.
    pub fn commit_file(&self, kind: CacheKind, key: &str, temp: &Path) -> io::Result<PathBuf> {
        let size = fs::metadata(temp)?.len();
        if size > self.limits().quota(kind) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "cache entry is larger than its quota",
            ));
        }
        let name = Self::hash(key);
        let final_path = self.path_of(kind, &name);
        if let Some(parent) = final_path.parent() {
            fs::create_dir_all(parent)?;
        }
        if let Err(first) = fs::rename(temp, &final_path) {
            // Windows refuses to rename over an existing file in some states; replacing it
            // explicitly is still safe because the cache is content-addressed by key.
            match fs::remove_file(&final_path) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(_) => return Err(first),
            }
            fs::rename(temp, &final_path)?;
        }
        let now = SystemTime::now();
        let _ = OpenOptions::new()
            .write(true)
            .open(&final_path)
            .and_then(|file| file.set_modified(now));
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let old = state
            .entries
            .entry(kind)
            .or_default()
            .insert(name, Entry { size, used: now });
        let total = state.totals.entry(kind).or_insert(0);
        if let Some(old) = old {
            *total = total.saturating_sub(old.size).saturating_add(size);
        } else {
            *total = total.saturating_add(size);
        }
        self.evict(&mut state, kind);
        Ok(final_path)
    }

    /// Remove one entry; removing a missing entry is fine.
    pub fn remove(&self, kind: CacheKind, key: &str) {
        let name = Self::hash(key);
        self.remove_name(kind, &name);
    }

    /// Remove every entry of `kind`.
    pub fn clear(&self, kind: CacheKind) {
        let names: Vec<String> = {
            let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            state
                .entries
                .get(&kind)
                .map(|entries| entries.keys().cloned().collect())
                .unwrap_or_default()
        };
        for name in names {
            self.remove_name(kind, &name);
        }
        // Leave `tmp/` untouched: a download in flight writes there and is either committed
        // after the clear or cleaned up on the next open.
    }

    /// Remove every entry of every kind.
    pub fn clear_all(&self) {
        for kind in CacheKind::ALL {
            self.clear(kind);
        }
    }

    fn hash(key: &str) -> String {
        const DIGITS: &[u8; 16] = b"0123456789abcdef";
        let digest = Sha256::digest(key.as_bytes());
        let mut out = String::with_capacity(64);
        for byte in digest {
            out.push(char::from(DIGITS[usize::from(byte >> 4)]));
            out.push(char::from(DIGITS[usize::from(byte & 0x0f)]));
        }
        out
    }

    fn path_of(&self, kind: CacheKind, name: &str) -> PathBuf {
        self.root.join(kind.name()).join(&name[..2]).join(name)
    }

    fn scan(&self) -> io::Result<()> {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        for kind in CacheKind::ALL {
            let dir = self.root.join(kind.name());
            let Ok(shards) = fs::read_dir(&dir) else {
                continue;
            };
            for shard in shards.flatten() {
                let path = shard.path();
                if !path.is_dir() || shard.file_name().to_str() == Some("tmp") {
                    continue;
                }
                let Ok(files) = fs::read_dir(&path) else {
                    continue;
                };
                for file in files.flatten() {
                    let name = file.file_name();
                    let Some(name) = name.to_str() else {
                        continue;
                    };
                    if name.len() != 64
                        || !name.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
                    {
                        continue;
                    }
                    let Ok(meta) = file.metadata() else {
                        continue;
                    };
                    if !meta.is_file() {
                        continue;
                    }
                    let entry = Entry {
                        size: meta.len(),
                        used: meta.modified().unwrap_or(SystemTime::UNIX_EPOCH),
                    };
                    *state.totals.entry(kind).or_insert(0) += entry.size;
                    state
                        .entries
                        .entry(kind)
                        .or_default()
                        .insert(name.to_string(), entry);
                }
            }
            self.evict(&mut state, kind);
        }
        Ok(())
    }

    fn touch(&self, kind: CacheKind, name: &str, file: &File, size: u64) {
        let now = SystemTime::now();
        let _ = file.set_modified(now);
        self.note_use(kind, name, size, now);
    }

    fn note_use(&self, kind: CacheKind, name: &str, size: u64, now: SystemTime) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let (old_size, existed) = {
            let entries = state.entries.entry(kind).or_default();
            match entries.get_mut(name) {
                Some(entry) => {
                    let old = entry.size;
                    entry.size = size;
                    entry.used = now;
                    (old, true)
                }
                None => {
                    entries.insert(name.to_string(), Entry { size, used: now });
                    (0, false)
                }
            }
        };
        let total = state.totals.entry(kind).or_insert(0);
        if existed {
            *total = total.saturating_sub(old_size).saturating_add(size);
        } else {
            *total = total.saturating_add(size);
        }
        if state.totals.get(&kind).copied().unwrap_or(0) > state.limits.quota(kind) {
            self.evict(&mut state, kind);
        }
    }

    fn remove_name(&self, kind: CacheKind, name: &str) {
        let _ = fs::remove_file(self.path_of(kind, name));
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let removed = state
            .entries
            .get_mut(&kind)
            .and_then(|entries| entries.remove(name));
        if let Some(entry) = removed {
            let total = state.totals.entry(kind).or_insert(0);
            *total = total.saturating_sub(entry.size);
        }
    }

    fn evict(&self, state: &mut State, kind: CacheKind) {
        let quota = state.limits.quota(kind);
        loop {
            let total = state.totals.get(&kind).copied().unwrap_or(0);
            if total <= quota {
                break;
            }
            let victim = state.entries.get(&kind).and_then(|entries| {
                entries
                    .iter()
                    .min_by(|a, b| {
                        a.1.used
                            .cmp(&b.1.used)
                            .then_with(|| a.0.as_str().cmp(b.0.as_str()))
                    })
                    .map(|(name, entry)| (name.clone(), entry.size))
            });
            let Some((name, size)) = victim else {
                state.totals.insert(kind, 0);
                break;
            };
            // Even when the file cannot be removed right now (another process holds it), it
            // leaves the index and its bytes stop counting, so eviction always terminates.
            let _ = fs::remove_file(self.path_of(kind, &name));
            if let Some(entries) = state.entries.get_mut(&kind) {
                entries.remove(&name);
            }
            let total = state.totals.entry(kind).or_insert(0);
            *total = total.saturating_sub(size);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;
    use std::time::Duration;

    fn limits(image: u64, video: u64) -> CacheLimits {
        CacheLimits {
            image,
            video,
            audio: 1024,
            emoji: 1024,
        }
    }

    #[test]
    fn stores_reads_and_survives_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("cache");
        let cache = DiskCache::open(root.clone(), CacheLimits::default()).unwrap();
        cache
            .put(CacheKind::Image, "image:https://cdn/a", b"abc")
            .unwrap();
        cache
            .put(CacheKind::Image, "image:https://cdn/b", b"defg")
            .unwrap();
        assert_eq!(
            cache.get(CacheKind::Image, "image:https://cdn/a").unwrap(),
            b"abc"
        );
        assert_eq!(cache.total(CacheKind::Image), 7);
        drop(cache);

        let cache = DiskCache::open(root, CacheLimits::default()).unwrap();
        assert_eq!(cache.total(CacheKind::Image), 7);
        assert_eq!(
            cache.get(CacheKind::Image, "image:https://cdn/b").unwrap(),
            b"defg"
        );
        assert_eq!(cache.get(CacheKind::Video, "video:1"), None);
        assert!(
            cache
                .entry_path(CacheKind::Image, "image:https://cdn/a")
                .is_file()
        );
    }

    #[test]
    fn evicts_least_recently_used_when_over_quota() {
        let dir = tempfile::tempdir().unwrap();
        let cache = DiskCache::open(dir.path().into(), limits(10, 1000)).unwrap();
        cache.put(CacheKind::Image, "a", b"1234").unwrap();
        thread::sleep(Duration::from_millis(20));
        cache.put(CacheKind::Image, "b", b"5678").unwrap();
        thread::sleep(Duration::from_millis(20));
        // Touch "a" so "b" becomes the oldest entry.
        assert!(cache.get(CacheKind::Image, "a").is_some());
        thread::sleep(Duration::from_millis(20));
        cache.put(CacheKind::Image, "c", b"abcd").unwrap();

        assert_eq!(cache.total(CacheKind::Image), 8);
        assert!(cache.get(CacheKind::Image, "a").is_some());
        assert!(cache.get(CacheKind::Image, "b").is_none());
        assert!(cache.get(CacheKind::Image, "c").is_some());
    }

    #[test]
    fn skips_entries_larger_than_quota() {
        let dir = tempfile::tempdir().unwrap();
        let cache = DiskCache::open(dir.path().into(), limits(4, 1000)).unwrap();
        cache.put(CacheKind::Image, "big", b"12345").unwrap();
        assert_eq!(cache.get(CacheKind::Image, "big"), None);
        assert_eq!(cache.total(CacheKind::Image), 0);
    }

    #[test]
    fn commits_a_finished_file_and_cleans_temps() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("cache");
        let cache = DiskCache::open(root.clone(), limits(100, 100)).unwrap();
        let temp = cache.temp_path(CacheKind::Video).unwrap();
        fs::write(&temp, b"movie").unwrap();
        let path = cache
            .commit_file(CacheKind::Video, "video:1:2:3", &temp)
            .unwrap();
        assert!(!temp.exists());
        assert_eq!(fs::read(&path).unwrap(), b"movie");
        assert_eq!(
            cache.file(CacheKind::Video, "video:1:2:3").as_deref(),
            Some(path.as_path())
        );
        assert_eq!(cache.total(CacheKind::Video), 5);

        // A leftover partial download is removed on the next open.
        let partial = cache.temp_path(CacheKind::Video).unwrap();
        fs::write(&partial, b"partial").unwrap();
        drop(cache);
        let cache = DiskCache::open(root, limits(100, 100)).unwrap();
        assert!(!partial.exists());
        assert_eq!(cache.total(CacheKind::Video), 5);
    }

    #[test]
    fn removes_and_clears_entries() {
        let dir = tempfile::tempdir().unwrap();
        let cache = DiskCache::open(dir.path().into(), CacheLimits::default()).unwrap();
        cache.put(CacheKind::Image, "a", b"1234").unwrap();
        cache.put(CacheKind::Audio, "b", b"5678").unwrap();
        let path = cache.entry_path(CacheKind::Image, "a");
        cache.remove(CacheKind::Image, "a");
        assert!(!path.exists());
        assert_eq!(cache.total(CacheKind::Image), 0);
        cache.clear_all();
        assert_eq!(cache.total_all(), 0);
        assert_eq!(cache.get(CacheKind::Audio, "b"), None);
    }

    #[test]
    fn open_enforces_quotas_on_existing_files() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("cache");
        {
            let cache = DiskCache::open(root.clone(), CacheLimits::default()).unwrap();
            for key in ["a", "b", "c"] {
                cache.put(CacheKind::Image, key, b"1234").unwrap();
                thread::sleep(Duration::from_millis(20));
            }
        }
        let cache = DiskCache::open(root, limits(8, 1000)).unwrap();
        assert_eq!(cache.total(CacheKind::Image), 8);
        assert!(cache.get(CacheKind::Image, "a").is_none());
        assert!(cache.get(CacheKind::Image, "b").is_some());
        assert!(cache.get(CacheKind::Image, "c").is_some());
    }

    #[test]
    fn set_limits_evicts_immediately_and_reports_counts() {
        let dir = tempfile::tempdir().unwrap();
        let cache = DiskCache::open(dir.path().into(), limits(1000, 1000)).unwrap();
        for key in ["a", "b", "c"] {
            cache.put(CacheKind::Image, key, b"1234").unwrap();
            thread::sleep(Duration::from_millis(20));
        }
        cache.put(CacheKind::Emoji, "e1", b"xyz").unwrap();
        assert_eq!(cache.count(CacheKind::Image), 3);
        assert_eq!(cache.count(CacheKind::Emoji), 1);
        assert_eq!(cache.total(CacheKind::Emoji), 3);

        cache.set_limits(limits(8, 1000));
        assert_eq!(cache.limits().image, 8);
        assert_eq!(cache.total(CacheKind::Image), 8);
        assert_eq!(cache.count(CacheKind::Image), 2);
        assert!(cache.get(CacheKind::Image, "a").is_none());
        assert_eq!(cache.total(CacheKind::Emoji), 3);
    }

    #[test]
    fn failed_commit_leaves_temp_for_fallback_playback() {
        let dir = tempfile::tempdir().unwrap();
        let cache = DiskCache::open(dir.path().into(), limits(100, 8)).unwrap();
        let temp = cache.temp_path(CacheKind::Video).unwrap();
        fs::write(&temp, b"movie-longer-than-quota").unwrap();
        let err = cache
            .commit_file(CacheKind::Video, "video:1", &temp)
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert!(
            temp.exists(),
            "caller can still play the downloaded temp file"
        );
        assert_eq!(cache.total(CacheKind::Video), 0);

        // A runtime clear leaves in-flight temp downloads alone.
        cache.clear(CacheKind::Video);
        assert!(temp.exists());
        fs::remove_file(&temp).unwrap();
    }

    #[test]
    fn open_removes_legacy_files_folder() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("cache");
        fs::create_dir_all(root.join("files")).unwrap();
        fs::write(root.join("files").join("stale"), b"old").unwrap();
        let cache = DiskCache::open(root.clone(), CacheLimits::default()).unwrap();
        assert!(!root.join("files").exists());
        assert_eq!(cache.total_all(), 0);
    }

    #[test]
    fn unlimited_quota_never_evicts_or_rejects() {
        let dir = tempfile::tempdir().unwrap();
        let mut lim = limits(10, 10);
        lim.image = u64::MAX;
        let cache = DiskCache::open(dir.path().into(), lim).unwrap();
        for key in ["a", "b", "c"] {
            cache
                .put(CacheKind::Image, key, b"0123456789abcdef")
                .unwrap();
        }
        assert_eq!(cache.total(CacheKind::Image), 48);
        assert_eq!(cache.count(CacheKind::Image), 3);
        assert_eq!(cache.limits().image, u64::MAX);
        // Switching back down to a finite quota evicts on demand.
        cache.set_limits(limits(20, 10));
        assert_eq!(cache.total(CacheKind::Image), 16);
    }
}
