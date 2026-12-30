use std::collections::VecDeque;
use std::fs::File;
use std::io;
use std::num::NonZeroUsize;
use std::ops::RangeInclusive;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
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
const SHARD_CAPACITY: usize = 8;

struct SieveEntry {
    base: u64,
    data: Bytes,
    visited: AtomicBool,
}

struct SieveShard {
    entries: VecDeque<SieveEntry>,
    hand: Option<usize>,
}

impl SieveShard {
    fn new() -> Self {
        Self { entries: VecDeque::with_capacity(SHARD_CAPACITY), hand: None }
    }

    fn get(&self, base: u64) -> Option<Bytes> {
        for entry in &self.entries {
            if entry.base == base {
                entry.visited.store(true, Ordering::Relaxed);
                return Some(entry.data.clone());
            }
        }
        None
    }

    fn insert(&mut self, base: u64, data: Bytes) {
        if let Some(entry) = self.entries.iter_mut().find(|entry| entry.base == base) {
            entry.data = data;
            entry.visited.store(true, Ordering::Relaxed);
            return;
        }
        if self.entries.len() >= SHARD_CAPACITY {
            let len = self.entries.len();
            let mut idx = self.hand.filter(|&i| i < len).unwrap_or(len - 1);
            loop {
                if self.entries[idx].visited.swap(false, Ordering::Relaxed) {
                    idx = if idx == 0 { len - 1 } else { idx - 1 };
                } else {
                    self.entries.remove(idx);
                    self.hand = if idx == 0 { None } else { Some(idx) };
                    break;
                }
            }
        }
        self.entries.push_front(SieveEntry { base, data, visited: AtomicBool::new(false) });
    }
}

pub(crate) struct Disc {
    pub(crate) len: u64,
    modified: SystemTime,
    tag: ETag,
    file: File,
    shards: [RwLock<SieveShard>; CACHE_SHARDS],
}

#[cfg(unix)]
fn read_exact_at(file: &File, buf: &mut [u8], offset: u64) -> io::Result<()> {
    use std::os::unix::fs::FileExt;
    file.read_exact_at(buf, offset)
}

#[cfg(windows)]
fn read_exact_at(file: &File, mut buf: &mut [u8], mut offset: u64) -> io::Result<()> {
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
    pub(crate) fn open(path: &Path) -> io::Result<Self> {
        let file = File::open(path)?;
        let metadata = file.metadata()?;
        if !metadata.is_file() || metadata.len() == 0 {
            return Err(io::Error::other("expected a nonempty disc image"));
        }

        // A mount owns one immutable file handle. Remounts always invalidate partial responses,
        // even for same-size replacements, without scanning the disc at startup.
        let tag = format!("\"{}\"", Uuid::new_v4()).parse().expect("quoted UUID");
        let shards = std::array::from_fn(|_| RwLock::new(SieveShard::new()));
        Ok(Self { len: metadata.len(), modified: metadata.modified()?, tag, file, shards })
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

    fn read(&self, offset: u64, end: u64) -> io::Result<Bytes> {
        let base = offset / BLOCK * BLOCK;
        let shard = self.shard(base);
        let cached = shard.read().ok().and_then(|guard| guard.get(base));
        let block = match cached {
            Some(data) => data,
            None => {
                // Issue positional pread outside every lock so parallel range requests never serialize.
                let mut data = vec![0; (self.len - base).min(BLOCK) as usize];
                read_exact_at(&self.file, &mut data, base)?;
                let data = Bytes::from(data);
                if let Ok(mut guard) = shard.write() {
                    guard.insert(base, data.clone());
                }
                data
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
                // One blocking task per bounded batch. Each chunk remains a slice of a cache
                // block and the next batch waits for downstream demand.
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

async fn mounted(app: &App) -> Result<Arc<Disc>> {
    let disc = app.disc.clone().ok_or(StatusCode::NOT_FOUND)?;
    crate::blocking(move || {
        disc.verify_unchanged().map_err(|_| StatusCode::CONFLICT)?;
        Ok(disc)
    })
    .await
}

pub(crate) async fn info(State(app): State<App>) -> Result<axum::Json<serde_json::Value>> {
    let disc = mounted(&app).await?;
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
    let disc = mounted(&app).await?;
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
