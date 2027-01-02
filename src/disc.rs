// SPDX-License-Identifier: LicenseRef-MITNC-1.0
use std::collections::HashMap;
use std::fs::File;
use std::io;
use std::num::NonZeroUsize;
use std::ops::RangeInclusive;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::time::SystemTime;

use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::{HeaderMap, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use futures_util::{TryStreamExt, stream};
use headers::{AcceptRanges, ContentLength, ContentRange, ETag, HeaderMapExt, IfMatch, IfNoneMatch, IfRange};
use http_range_header::parse_range_header_with_max_ranges;
use uuid::Uuid;

use crate::{App, Result};

const BLOCK: u64 = 64 * 1024;
const CACHE_SHARDS: usize = 16;
pub(crate) const DEFAULT_CACHE_MB: usize = 64;

struct SieveNode {
    base: u64,
    data: Bytes,
    visited: AtomicBool,
    prev: Option<usize>,
    next: Option<usize>,
}

/// O(1) indexed intrusive-arena SIEVE cache shard with zero element shifting on eviction.
struct SieveShard {
    nodes: Vec<SieveNode>,
    index: HashMap<u64, usize>,
    head: Option<usize>,
    tail: Option<usize>,
    hand: Option<usize>,
    free: Vec<usize>,
    capacity: usize,
}

impl SieveShard {
    fn new(capacity: usize) -> Self {
        let cap = capacity.max(1);
        Self { nodes: Vec::with_capacity(cap.min(64)), index: HashMap::with_capacity(cap.min(64)), head: None, tail: None, hand: None, free: Vec::new(), capacity: cap }
    }

    fn get(&self, base: u64) -> Option<Bytes> {
        let &slot = self.index.get(&base)?;
        let node = &self.nodes[slot];
        node.visited.store(true, Ordering::Relaxed);
        Some(node.data.clone())
    }

    fn unlink(&mut self, slot: usize) {
        let prev = self.nodes[slot].prev;
        let next = self.nodes[slot].next;
        match prev {
            Some(p) => self.nodes[p].next = next,
            None => self.head = next,
        }
        match next {
            Some(n) => self.nodes[n].prev = prev,
            None => self.tail = prev,
        }
        self.nodes[slot].prev = None;
        self.nodes[slot].next = None;
    }

    fn push_head(&mut self, slot: usize) {
        self.nodes[slot].prev = None;
        self.nodes[slot].next = self.head;
        match self.head {
            Some(old) => self.nodes[old].prev = Some(slot),
            None => self.tail = Some(slot),
        }
        self.head = Some(slot);
    }

    fn evict_one(&mut self) {
        let mut cur = self.hand.or(self.tail);
        while let Some(slot) = cur {
            if self.nodes[slot].visited.swap(false, Ordering::Relaxed) {
                cur = self.nodes[slot].prev.or(self.tail);
            } else {
                self.hand = self.nodes[slot].prev;
                let base = self.nodes[slot].base;
                self.unlink(slot);
                self.index.remove(&base);
                self.nodes[slot].data = Bytes::new();
                self.free.push(slot);
                return;
            }
        }
    }

    fn insert(&mut self, base: u64, data: Bytes) {
        if let Some(&slot) = self.index.get(&base) {
            self.nodes[slot].data = data;
            self.nodes[slot].visited.store(true, Ordering::Relaxed);
            return;
        }
        if self.index.len() >= self.capacity {
            self.evict_one();
        }
        let slot = if let Some(reused) = self.free.pop() {
            self.nodes[reused] = SieveNode { base, data, visited: AtomicBool::new(false), prev: None, next: None };
            reused
        } else {
            let idx = self.nodes.len();
            self.nodes.push(SieveNode { base, data, visited: AtomicBool::new(false), prev: None, next: None });
            idx
        };
        self.push_head(slot);
        self.index.insert(base, slot);
    }
}

struct InflightSlot {
    result: Mutex<Option<std::result::Result<Bytes, crate::error::DiscRead>>>,
    ready: Condvar,
}

impl InflightSlot {
    fn new() -> Self {
        Self { result: Mutex::new(None), ready: Condvar::new() }
    }

    fn finish(&self, outcome: std::result::Result<Bytes, crate::error::DiscRead>) {
        if let Ok(mut guard) = self.result.lock() {
            *guard = Some(outcome);
            self.ready.notify_all();
        }
    }

    fn wait(&self) -> io::Result<Bytes> {
        let mut guard = self.result.lock().map_err(|_| io::Error::other("inflight lock poisoned"))?;
        while guard.is_none() {
            guard = self.ready.wait(guard).map_err(|_| io::Error::other("inflight condvar poisoned"))?;
        }
        match guard.as_ref().expect("populated") {
            Ok(bytes) => Ok(bytes.clone()),
            Err(err) => Err(io::Error::other(err.to_string())),
        }
    }
}

struct InflightGuard<'a> {
    map: &'a Mutex<HashMap<u64, Arc<InflightSlot>>>,
    base: u64,
    slot: Arc<InflightSlot>,
    completed: bool,
}

impl Drop for InflightGuard<'_> {
    fn drop(&mut self) {
        if let Ok(mut map) = self.map.lock() {
            map.remove(&self.base);
        }
        if !self.completed {
            self.slot.finish(Err(crate::error::DiscRead::Aborted));
        }
    }
}

pub(crate) struct Disc {
    pub(crate) len: u64,
    modified: SystemTime,
    tag: ETag,
    file: File,
    shards: [RwLock<SieveShard>; CACHE_SHARDS],
    inflight: Mutex<HashMap<u64, Arc<InflightSlot>>>,
}

#[cfg(unix)]
pub(crate) fn read_exact_at(file: &File, buf: &mut [u8], offset: u64) -> io::Result<()> {
    use std::os::unix::fs::FileExt;
    file.read_exact_at(buf, offset)
}

#[cfg(windows)]
pub(crate) fn read_exact_at(file: &File, mut buf: &mut [u8], mut offset: u64) -> io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !buf.is_empty() {
        match file.seek_read(buf, offset) {
            Ok(0) => return Err(io::Error::from(io::ErrorKind::UnexpectedEof)),
            Ok(n) => {
                buf = &mut buf[n..];
                offset += n as u64;
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }
    Ok(())
}

impl Disc {
    pub(crate) fn open_with_cache_mb(path: &Path, cache_mb: usize) -> io::Result<Self> {
        let file = File::open(path)?;
        let metadata = file.metadata()?;
        if !metadata.is_file() || metadata.len() == 0 {
            return Err(io::Error::other("expected a nonempty disc image"));
        }

        let total_blocks = (cache_mb.clamp(1, 1024) * 1024 * 1024) / (BLOCK as usize);
        let shard_cap = (total_blocks / CACHE_SHARDS).max(1);

        // A mount owns one immutable file handle. Remounts always invalidate partial responses,
        // even for same-size replacements, without scanning the disc at startup.
        let tag = format!("\"{}\"", Uuid::new_v4()).parse().expect("quoted UUID");
        let shards = std::array::from_fn(|_| RwLock::new(SieveShard::new(shard_cap)));
        Ok(Self { len: metadata.len(), modified: metadata.modified()?, tag, file, shards, inflight: Mutex::new(HashMap::new()) })
    }

    fn verify_unchanged(&self) -> io::Result<()> {
        let metadata = self.file.metadata()?;
        if metadata.len() != self.len || metadata.modified()? != self.modified {
            return Err(io::Error::other("mounted image changed"));
        }
        Ok(())
    }

    fn shard(&self, base: u64) -> &RwLock<SieveShard> {
        let block_index = base / BLOCK;
        let mixed = block_index.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 48;
        &self.shards[(mixed as usize) & (CACHE_SHARDS - 1)]
    }

    /// Non-blocking inline SIEVE fast-path: returns a zero-copy `Bytes` slice when cached.
    fn try_read_cached(&self, offset: u64, end: u64) -> Option<Bytes> {
        let base = offset / BLOCK * BLOCK;
        let block = self.shard(base).read().ok().and_then(|guard| guard.get(base))?;
        Some(block.slice((offset - base) as usize..(end - base).min(BLOCK) as usize))
    }

    /// Reads a block slice with SIEVE lookup and per-block singleflight coalescing on misses.
    fn read(&self, offset: u64, end: u64) -> io::Result<Bytes> {
        if let Some(hit) = self.try_read_cached(offset, end) {
            return Ok(hit);
        }
        let base = offset / BLOCK * BLOCK;
        let block = {
            let existing = {
                let mut map = self.inflight.lock().map_err(|_| io::Error::other("inflight map poisoned"))?;
                if let Some(slot) = map.get(&base) {
                    Ok(Arc::clone(slot))
                } else {
                    let slot = Arc::new(InflightSlot::new());
                    map.insert(base, Arc::clone(&slot));
                    Err(slot)
                }
            };
            match existing {
                Ok(waiter) => waiter.wait()?,
                Err(leader) => {
                    let mut guard = InflightGuard { map: &self.inflight, base, slot: Arc::clone(&leader), completed: false };
                    let mut data = vec![0; (self.len - base).min(BLOCK) as usize];
                    match read_exact_at(&self.file, &mut data, base) {
                        Ok(()) => {
                            let bytes = Bytes::from(data);
                            if let Ok(mut shard) = self.shard(base).write() {
                                shard.insert(base, bytes.clone());
                            }
                            guard.completed = true;
                            leader.finish(Ok(bytes.clone()));
                            bytes
                        }
                        Err(err) => {
                            let message = err.to_string();
                            guard.completed = true;
                            leader.finish(Err(crate::error::DiscRead::Io { message }));
                            return Err(err);
                        }
                    }
                }
            }
        };
        Ok(block.slice((offset - base) as usize..(end - base).min(BLOCK) as usize))
    }

    fn body(self: Arc<Self>, range: RangeInclusive<u64>) -> Body {
        let end = range.end() + 1;
        let batches = stream::try_unfold(*range.start(), move |mut offset| {
            let disc = self.clone();
            async move {
                if offset == end {
                    return Ok::<_, io::Error>(None);
                }
                // Inline SIEVE fast-path: serve cached blocks directly with zero spawn_blocking overhead.
                let mut cached_chunks = Vec::new();
                while offset < end && cached_chunks.len() < 8 {
                    let Some(bytes) = disc.try_read_cached(offset, end) else {
                        break;
                    };
                    offset += bytes.len() as u64;
                    cached_chunks.push(Ok::<_, io::Error>(bytes));
                }
                if !cached_chunks.is_empty() {
                    return Ok(Some((stream::iter(cached_chunks), offset)));
                }
                // Cache miss: issue one bounded blocking batch with per-block singleflight coalescing.
                tokio::task::spawn_blocking(move || {
                    let mut chunks = Vec::with_capacity(8);
                    while offset < end && chunks.len() < 8 {
                        let bytes = disc.read(offset, end)?;
                        offset += bytes.len() as u64;
                        chunks.push(Ok::<_, io::Error>(bytes));
                    }
                    Ok(Some((stream::iter(chunks), offset)))
                })
                .await?
            }
        });
        Body::from_stream(batches.try_flatten())
    }
}

pub(crate) fn single_range(headers: &HeaderMap, len: u64) -> Option<RangeInclusive<u64>> {
    if len == 0 {
        return None;
    }
    let mut values = headers.get_all(header::RANGE).iter();
    let value = values.next()?.to_str().ok()?;
    if values.next().is_some() {
        return None;
    }
    parse_range_header_with_max_ranges(value, NonZeroUsize::MIN).ok()?.validate(len).ok()?.pop()
}

fn mounted(app: &App) -> Result<Arc<Disc>> {
    let disc = app.disc.clone().ok_or(StatusCode::NOT_FOUND)?;
    // Open-fd fstat completes inline in nanoseconds without a spawn_blocking hop.
    disc.verify_unchanged().map_err(|_| StatusCode::CONFLICT)?;
    Ok(disc)
}

pub(crate) async fn info(State(app): State<App>) -> Result<axum::Json<serde_json::Value>> {
    let disc = mounted(&app)?;
    let mut headers = HeaderMap::new();
    headers.typed_insert(disc.tag.clone());
    Ok(axum::Json(serde_json::json!({
        "total_bytes": disc.len,
        "sector_size": app.config.sector_size.map_or(2352, u32::from),
        "etag": headers[header::ETAG].to_str().expect("quoted UUID"),
        "serial": app.config.serial.as_deref().unwrap_or_default(),
        "cue_text": app.config.cue_text.as_deref().unwrap_or_default()
    })))
}

pub(crate) async fn range(State(app): State<App>, method: Method, headers: HeaderMap) -> Result<Response> {
    let disc = mounted(&app)?;
    let mut out = HeaderMap::new();
    out.typed_insert(AcceptRanges::bytes());
    out.typed_insert(disc.tag.clone());
    if headers.contains_key(header::IF_MATCH) && !headers.typed_get::<IfMatch>().is_some_and(|condition| condition.precondition_passes(&disc.tag)) {
        return Ok((StatusCode::PRECONDITION_FAILED, out).into_response());
    }
    if headers.typed_get::<IfNoneMatch>().is_some_and(|condition| !condition.precondition_passes(&disc.tag)) {
        return Ok((StatusCode::NOT_MODIFIED, out).into_response());
    }
    if method == Method::HEAD {
        out.typed_insert(ContentLength(disc.len));
        return Ok(out.into_response());
    }
    // Never fall back to a full image transfer on a missing or stale range.
    if headers.contains_key(header::IF_RANGE) && headers.typed_get::<IfRange>().is_none_or(|condition| condition.is_modified(Some(&disc.tag), None)) {
        return Ok((StatusCode::PRECONDITION_FAILED, out).into_response());
    }
    let Some(range) = single_range(&headers, disc.len) else {
        out.typed_insert(ContentRange::unsatisfied_bytes(disc.len));
        return Ok((StatusCode::RANGE_NOT_SATISFIABLE, out).into_response());
    };

    out.typed_insert(ContentLength(range.end() - range.start() + 1));
    out.typed_insert(ContentRange::bytes(range.clone(), disc.len).expect("validated byte range"));
    out.typed_insert(headers::ContentType::octet_stream());
    Ok((StatusCode::PARTIAL_CONTENT, out, disc.body(range)).into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sieve_shard_second_chance_eviction_and_overwrite() {
        let mut shard = SieveShard::new(3);
        shard.insert(0, Bytes::from_static(b"a"));
        shard.insert(BLOCK, Bytes::from_static(b"b"));
        shard.insert(BLOCK * 2, Bytes::from_static(b"c"));

        // Mark oldest block visited so SIEVE retains it and evicts block 1.
        assert_eq!(shard.get(0).as_deref(), Some(b"a".as_slice()));
        shard.insert(BLOCK * 3, Bytes::from_static(b"d"));
        assert_eq!(shard.get(0).as_deref(), Some(b"a".as_slice()));
        assert_eq!(shard.get(BLOCK), None);
        assert_eq!(shard.get(BLOCK * 2).as_deref(), Some(b"c".as_slice()));
        assert_eq!(shard.get(BLOCK * 3).as_deref(), Some(b"d".as_slice()));

        // Overwriting an existing key updates payload in place without evicting neighbors.
        shard.insert(BLOCK * 2, Bytes::from_static(b"c2"));
        assert_eq!(shard.get(BLOCK * 2).as_deref(), Some(b"c2".as_slice()));
        assert_eq!(shard.index.len(), 3);
        assert!(shard.free.is_empty());

        // Single-slot shard handles eviction and replacement without panicking.
        let mut tiny = SieveShard::new(1);
        tiny.insert(0, Bytes::from_static(b"x"));
        assert_eq!(tiny.get(0).as_deref(), Some(b"x".as_slice()));
        tiny.insert(BLOCK, Bytes::from_static(b"y"));
        assert_eq!(tiny.get(0), None);
        assert_eq!(tiny.get(BLOCK).as_deref(), Some(b"y".as_slice()));
    }
}
