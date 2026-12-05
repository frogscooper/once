//! Zero-syscall SQLite WAL `-shm` header-validated in-process replay cache.
//!
//! For file-backed SQLite databases in WAL mode, SQLite maintains a shared-memory
//! WAL-index file (`<db>-shm`) whose first 96 bytes hold two redundant 48-byte
//! `WalIndexHdr` copies in host byte order. Every committed write transaction
//! from any process atomically updates `iChange`, `mxFrame`, `aFrameCksum`, and
//! (on WAL reset) `aSalt`.
//!
//! Reading both copies with an acquire fence (~3 ns, zero syscalls) lets us
//! serve cached `DONE` replays directly from memory while guaranteeing instant
//! invalidation whenever any external process or raw SQLite connection modifies
//! the database.
//!
//! For `:memory:` databases (single-process by definition), an atomic generation
//! counter provides exact invalidation.

use std::collections::HashMap;
use std::fs::OpenOptions;
use std::path::PathBuf;
use std::ptr;
use std::sync::atomic::{AtomicU64, Ordering, fence};

use foldhash::fast::RandomState;
use memmap2::{Mmap, MmapOptions};
use parking_lot::RwLock;
use pyo3::prelude::*;

use crate::json::{clone_json_py, is_json_immutable};
use crate::time_fmt::{now_us, parse_utc_us};

const WAL_INDEX_VERSION: u32 = 3007000;
const WAL_HDR_BYTES: usize = 48;
const WAL_SHM_MIN_LEN: usize = 96;
const MAX_CACHE_ENTRIES: usize = 16_384;

/// Snapshot of the fields in SQLite's `WalIndexHdr` that change on any write
/// transaction or WAL reset.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct WalSig {
    pub i_change: u32,
    pub mx_frame: u32,
    pub frame_cksum0: u32,
    pub frame_cksum1: u32,
    pub salt0: u32,
    pub salt1: u32,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum CacheEpoch {
    Memory(u64),
    Wal(WalSig),
}

pub struct CachedDone {
    pub args_hash: String,
    pub expires_at_us: Option<i128>,
    /// Pre-parsed Python object template for the stored `result`.
    pub value: Py<PyAny>,
    /// True if `value` is deeply immutable (`None`, `bool`, `int`, `float`, `str`).
    pub is_immutable: bool,
    /// Pre-parsed Python dict for `record.args` (only set for intent tools).
    pub compared_args: Option<Py<PyAny>>,
}

struct CacheInner {
    shm: Option<Mmap>,
    epoch: Option<CacheEpoch>,
    entries: HashMap<String, CachedDone, RandomState>,
}

pub struct WalReplayCache {
    shm_path: Option<PathBuf>,
    is_memory: bool,
    mem_gen: AtomicU64,
    inner: RwLock<CacheInner>,
}

/// Lock-free atomic read of SQLite's two redundant 48-byte `WalIndexHdr` copies.
///
/// SQLite writes copy 1 (bytes 0..48), issues a full memory barrier, then writes
/// copy 2 (bytes 48..96). Reading copy 2, issuing an acquire fence, reading copy 1,
/// and checking equality guarantees a consistent, untorn snapshot.
#[inline]
fn read_wal_sig(mmap: &Mmap) -> Option<WalSig> {
    if mmap.len() < WAL_SHM_MIN_LEN {
        return None;
    }
    let base = mmap.as_ptr();
    // SAFETY: mmap length >= 96 bytes and aligned to page boundary (>= 4096).
    unsafe {
        let mut h2 = [0u32; 12];
        for (i, slot) in h2.iter_mut().enumerate() {
            *slot = ptr::read_volatile((base as *const u32).add(12 + i));
        }
        fence(Ordering::Acquire);
        let mut h1 = [0u32; 12];
        for (i, slot) in h1.iter_mut().enumerate() {
            *slot = ptr::read_volatile((base as *const u32).add(i));
        }
        if h1 != h2 {
            return None;
        }
        // iVersion at word 0
        if h1[0] != WAL_INDEX_VERSION {
            return None;
        }
        // isInit is byte 12 (first byte of word 3 in host endianness)
        let is_init = ptr::read_volatile(base.add(12));
        if is_init != 1 {
            return None;
        }
        let _ = WAL_HDR_BYTES;
        Some(WalSig {
            i_change: h1[2],
            mx_frame: h1[4],
            frame_cksum0: h1[6],
            frame_cksum1: h1[7],
            salt0: h1[8],
            salt1: h1[9],
        })
    }
}

fn try_map_shm(path: &PathBuf) -> Option<Mmap> {
    let file = OpenOptions::new().read(true).open(path).ok()?;
    let meta = file.metadata().ok()?;
    if meta.len() < WAL_SHM_MIN_LEN as u64 {
        return None;
    }
    // SAFETY: SQLite's -shm file is shared memory mapped at fixed header offsets
    // 0..96; we only perform volatile reads of the first 96 bytes and drop the
    // mapping on close() before SQLite closes the database.
    unsafe { MmapOptions::new().len(WAL_SHM_MIN_LEN).map(&file).ok() }
}

pub enum ReplayLookup {
    Miss,
    Hit(Py<PyAny>),
    Conflict(String),
}

pub enum IntentReplayLookup {
    Miss,
    /// `(value_clone, compared_args_borrowed_clone)`
    Hit(Py<PyAny>, Option<Py<PyAny>>),
    Conflict(String),
}

impl WalReplayCache {
    pub fn new(db_path: &str, is_memory: bool) -> Self {
        let shm_path = if is_memory {
            None
        } else {
            let mut s = db_path.to_owned();
            s.push_str("-shm");
            Some(PathBuf::from(s))
        };
        Self {
            shm_path,
            is_memory,
            mem_gen: AtomicU64::new(0),
            inner: RwLock::new(CacheInner {
                shm: None,
                epoch: None,
                entries: HashMap::with_hasher(RandomState::default()),
            }),
        }
    }

    #[inline]
    fn current_epoch_with_guard(&self, inner: &CacheInner) -> Option<CacheEpoch> {
        if self.is_memory {
            return Some(CacheEpoch::Memory(self.mem_gen.load(Ordering::Acquire)));
        }
        let mmap = inner.shm.as_ref()?;
        read_wal_sig(mmap).map(CacheEpoch::Wal)
    }

    /// Ensure `-shm` is mapped (called lazily under write lock on insert/miss).
    fn ensure_shm(&self, inner: &mut CacheInner) -> Option<CacheEpoch> {
        if self.is_memory {
            return Some(CacheEpoch::Memory(self.mem_gen.load(Ordering::Acquire)));
        }
        if inner.shm.is_none() {
            if let Some(ref p) = self.shm_path {
                inner.shm = try_map_shm(p);
            }
        }
        let sig = inner.shm.as_ref().and_then(read_wal_sig);
        if sig.is_none() {
            // Re-try mapping once in case -shm was recreated
            if let Some(ref p) = self.shm_path {
                inner.shm = try_map_shm(p);
            }
            return inner.shm.as_ref().and_then(read_wal_sig).map(CacheEpoch::Wal);
        }
        sig.map(CacheEpoch::Wal)
    }

    /// Read current epoch without blocking other readers.
    #[inline]
    pub fn current_epoch_fast(&self) -> Option<CacheEpoch> {
        if self.is_memory {
            return Some(CacheEpoch::Memory(self.mem_gen.load(Ordering::Acquire)));
        }
        let inner = self.inner.read();
        inner.shm.as_ref().and_then(read_wal_sig).map(CacheEpoch::Wal)
    }

    /// Fast read-only cache lookup for non-intent tools.
    /// Returns `Hit`, `Conflict`, or `Miss` (if absent, expired, or WAL epoch changed).
    #[inline]
    pub fn lookup_done(&self, py: Python<'_>, key: &str, expected_hash: &str) -> PyResult<ReplayLookup> {
        let inner = self.inner.read();
        let Some(cached_epoch) = inner.epoch else {
            return Ok(ReplayLookup::Miss);
        };
        let Some(cur_epoch) = self.current_epoch_with_guard(&inner) else {
            return Ok(ReplayLookup::Miss);
        };
        if cur_epoch != cached_epoch {
            return Ok(ReplayLookup::Miss);
        }
        let Some(entry) = inner.entries.get(key) else {
            return Ok(ReplayLookup::Miss);
        };
        if let Some(exp_us) = entry.expires_at_us {
            if exp_us <= now_us() {
                return Ok(ReplayLookup::Miss);
            }
        }
        if entry.args_hash != expected_hash {
            return Ok(ReplayLookup::Conflict(entry.args_hash.clone()));
        }
        if entry.is_immutable {
            return Ok(ReplayLookup::Hit(entry.value.clone_ref(py)));
        }
        let cloned_ptr = unsafe { clone_json_py(py, entry.value.as_ptr())? };
        let cloned = unsafe { Bound::from_owned_ptr(py, cloned_ptr).unbind() };
        Ok(ReplayLookup::Hit(cloned))
    }

    /// Fast read-only cache lookup for intent tools (returns cloned result + stored compared dict).
    #[inline]
    pub fn lookup_intent_done(
        &self,
        py: Python<'_>,
        key: &str,
        expected_hash: &str,
    ) -> PyResult<IntentReplayLookup> {
        let inner = self.inner.read();
        let Some(cached_epoch) = inner.epoch else {
            return Ok(IntentReplayLookup::Miss);
        };
        let Some(cur_epoch) = self.current_epoch_with_guard(&inner) else {
            return Ok(IntentReplayLookup::Miss);
        };
        if cur_epoch != cached_epoch {
            return Ok(IntentReplayLookup::Miss);
        }
        let Some(entry) = inner.entries.get(key) else {
            return Ok(IntentReplayLookup::Miss);
        };
        if let Some(exp_us) = entry.expires_at_us {
            if exp_us <= now_us() {
                return Ok(IntentReplayLookup::Miss);
            }
        }
        if entry.args_hash != expected_hash {
            return Ok(IntentReplayLookup::Conflict(entry.args_hash.clone()));
        }
        let val = if entry.is_immutable {
            entry.value.clone_ref(py)
        } else {
            let cloned_ptr = unsafe { clone_json_py(py, entry.value.as_ptr())? };
            unsafe { Bound::from_owned_ptr(py, cloned_ptr).unbind() }
        };
        let compared = entry.compared_args.as_ref().map(|c| c.clone_ref(py));
        Ok(IntentReplayLookup::Hit(val, compared))
    }

    /// Record a `DONE` entry read from SQLite (or just written by us).
    ///
    /// If `epoch_before_our_write` matches the cache's stored epoch, we know no
    /// external writer intervened, so we preserve all other cached entries and
    /// advance the cache epoch to the current epoch! Otherwise we clear stale
    /// entries first.
    pub fn insert_done(
        &self,
        py: Python<'_>,
        key: String,
        args_hash: String,
        expires_at: Option<&str>,
        value: Py<PyAny>,
        compared_args: Option<Py<PyAny>>,
        epoch_before_our_write: Option<CacheEpoch>,
    ) {
        let expires_at_us = match expires_at {
            None => None,
            Some(s) => match parse_utc_us(s) {
                Some(us) => Some(us),
                None => return, // non-standard timestamp format -> skip caching
            },
        };
        let is_immutable = unsafe { is_json_immutable(value.as_ptr()) };

        let mut inner = self.inner.write();
        let Some(cur_epoch) = self.ensure_shm(&mut inner) else {
            return;
        };

        let preserve = match (inner.epoch, epoch_before_our_write) {
            (Some(stored), Some(before)) => stored == before || stored == cur_epoch,
            (Some(stored), None) => stored == cur_epoch,
            (None, _) => true,
        };
        if !preserve {
            inner.entries.clear();
        } else if inner.entries.len() >= MAX_CACHE_ENTRIES && !inner.entries.contains_key(&key) {
            inner.entries.clear();
        }
        inner.epoch = Some(cur_epoch);
        inner.entries.insert(
            key,
            CachedDone {
                args_hash,
                expires_at_us,
                value,
                is_immutable,
                compared_args,
            },
        );
        let _ = py;
    }

    /// Called after our own non-destructive `claim` (which only inserts a brand-new
    /// pending key and never modifies any existing DONE key). Advances the cached
    /// WAL epoch if no external writer intervened so existing DONE entries stay warm!
    pub fn advance_after_non_destructive_write(&self, epoch_before: Option<CacheEpoch>) {
        if self.is_memory {
            let new_gen = self.mem_gen.fetch_add(1, Ordering::AcqRel) + 1;
            let mut inner = self.inner.write();
            if let Some(CacheEpoch::Memory(old)) = inner.epoch {
                if epoch_before == Some(CacheEpoch::Memory(old)) {
                    inner.epoch = Some(CacheEpoch::Memory(new_gen));
                } else {
                    inner.entries.clear();
                    inner.epoch = Some(CacheEpoch::Memory(new_gen));
                }
            }
            return;
        }
        let mut inner = self.inner.write();
        if let Some(cur_epoch) = self.ensure_shm(&mut inner) {
            if let Some(stored) = inner.epoch {
                if epoch_before == Some(stored) {
                    inner.epoch = Some(cur_epoch);
                } else {
                    inner.entries.clear();
                    inner.epoch = Some(cur_epoch);
                }
            }
        }
    }

    /// Evict a single key after `delete`, `take`, `renew`, or non-DONE `finish`.
    pub fn invalidate_key(&self, key: &str, epoch_before: Option<CacheEpoch>) {
        if self.is_memory {
            let new_gen = self.mem_gen.fetch_add(1, Ordering::AcqRel) + 1;
            let mut inner = self.inner.write();
            inner.entries.remove(key);
            if let Some(CacheEpoch::Memory(old)) = inner.epoch {
                if epoch_before == Some(CacheEpoch::Memory(old)) {
                    inner.epoch = Some(CacheEpoch::Memory(new_gen));
                } else {
                    inner.entries.clear();
                    inner.epoch = Some(CacheEpoch::Memory(new_gen));
                }
            }
            return;
        }
        let mut inner = self.inner.write();
        inner.entries.remove(key);
        if let Some(cur_epoch) = self.ensure_shm(&mut inner) {
            if let Some(stored) = inner.epoch {
                if epoch_before == Some(stored) {
                    inner.epoch = Some(cur_epoch);
                } else {
                    inner.entries.clear();
                    inner.epoch = Some(cur_epoch);
                }
            }
        }
    }

    /// Clear all entries (used on `purge`, `purge_expired`).
    pub fn clear(&self) {
        if self.is_memory {
            self.mem_gen.fetch_add(1, Ordering::AcqRel);
        }
        let mut inner = self.inner.write();
        inner.entries.clear();
        inner.epoch = None;
    }

    /// Clear all entries and unmap `-shm` (MUST be called before closing SQLite
    /// connections so SQLite can cleanly unlink `-shm` on all platforms).
    pub fn close(&self) {
        if self.is_memory {
            self.mem_gen.fetch_add(1, Ordering::AcqRel);
        }
        let mut inner = self.inner.write();
        inner.entries.clear();
        inner.epoch = None;
        inner.shm = None;
    }

    /// Helper: ensure `-shm` is mapped (used after first write/read).
    pub fn ensure_mapped(&self) {
        if self.is_memory {
            return;
        }
        let mut inner = self.inner.write();
        if inner.shm.is_none() {
            if let Some(ref p) = self.shm_path {
                inner.shm = try_map_shm(p);
            }
        }
    }
}
