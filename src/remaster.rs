// SPDX-License-Identifier: LicenseRef-MITNC-1.0
//! Native Rust Axum provider for 4-tier remaster pipelines (`--remaster-work` / `--remaster-out`).
//!
//! Serves confined tier files via `cap-std`, pure-Rust `symphonia` waveform peaks with per-key
//! singleflight deduplication, lazy MKV-to-MP4 preview transcode caching, and atomic override
//! persistence under `t2-prepared/overrides/` with zero local host-path leakage.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::File;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::UNIX_EPOCH;

use axum::Json;
use axum::Router;
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Path as AxumPath, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, Uri, header};
use axum::response::Response;
use axum::routing::{get, post};
use cap_std::fs::Dir;
use serde::Serialize;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use symphonia::core::audio::SampleBuffer;
use symphonia::core::codecs::{CODEC_TYPE_NULL, DecoderOptions};
use symphonia::core::errors::Error as SymphoniaError;
use symphonia::core::formats::FormatOptions;
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;
use tokio::process::Command;
use tokio::sync::OnceCell;

use crate::{Result, assets, blocking, component, open, relative, status};

const OVERRIDE_SCHEMA: &str = "bof3-remaster-override/1";
const MAX_OVERRIDE_BYTES: usize = 256 * 1024;
const MAX_IMPORT_BYTES: usize = 32 * 1024 * 1024;
const MAX_SIDECAR_BYTES: u64 = 4 * 1024 * 1024;
const MAX_TREE_ENTRIES: usize = 2000;
const MAX_PEAKS_CACHE: usize = 256;
const MAX_VIDEO_CACHE: usize = 64;
const ALLOWED_IMPORT_EXTS: &[&str] = &[".png", ".ktx2", ".glb", ".wav", ".ogg"];
const ASSET_GROUPS: &[&str] = &["textures", "sprites", "meshes", "audio", "banks", "fmv", "fonts", "messages", "palettes", "tables"];

#[derive(Clone, Eq, Hash, PartialEq)]
struct PeakKey {
    tier: String,
    rel: String,
    mtime_nanos: u128,
    buckets: usize,
}

#[derive(Clone, Serialize)]
struct PeakData {
    peaks: Vec<[f64; 2]>,
    duration: f64,
}

#[derive(Clone)]
struct IndexedAsset {
    summary: Value,
    group: String,
    raw_item: Value,
}

struct CachedIndex {
    stamp: u128,
    summary: Value,
    assets: BTreeMap<String, IndexedAsset>,
}

struct TierSlot {
    name: &'static str,
    abs: Option<PathBuf>,
    dir: Option<Dir>,
}

pub(crate) struct RemasterState {
    work_root: Option<PathBuf>,
    tiers: [TierSlot; 4],
    index_cache: Mutex<Option<CachedIndex>>,
    peaks_cache: Mutex<HashMap<PeakKey, Arc<OnceCell<PeakData>>>>,
    video_cache: Mutex<HashMap<String, Arc<OnceCell<PathBuf>>>>,
}

type RemasterApp = Arc<RemasterState>;

impl RemasterState {
    pub(crate) fn open(work_root: Option<&Path>, out_root: Option<&Path>) -> io::Result<Option<RemasterApp>> {
        if work_root.is_none() && out_root.is_none() {
            return Ok(None);
        }
        let open_opt = |base: Option<&Path>, sub: &str| -> io::Result<(Option<PathBuf>, Option<Dir>)> {
            let Some(root) = base else { return Ok((None, None)) };
            let path = root.join(sub);
            if path.is_dir() {
                let canon = path.canonicalize().unwrap_or_else(|_| path.clone());
                let dir = Dir::open_ambient_dir(&canon, cap_std::ambient_authority())?;
                Ok((Some(canon), Some(dir)))
            } else {
                Ok((Some(path), None))
            }
        };
        let (t1_abs, t1_dir) = open_opt(work_root, "t1-extracted")?;
        let (t2_abs, t2_dir) = open_opt(work_root, "t2-prepared")?;
        let (t3_abs, t3_dir) = open_opt(out_root, "t3-generated")?;
        let (t4_abs, t4_dir) = open_opt(out_root, "t4-packages")?;

        Ok(Some(Arc::new(Self {
            work_root: work_root.map(|p| p.canonicalize().unwrap_or_else(|_| p.to_path_buf())),
            tiers: [
                TierSlot { name: "t1", abs: t1_abs, dir: t1_dir },
                TierSlot { name: "t2", abs: t2_abs, dir: t2_dir },
                TierSlot { name: "t3", abs: t3_abs, dir: t3_dir },
                TierSlot { name: "t4", abs: t4_abs, dir: t4_dir },
            ],
            index_cache: Mutex::new(None),
            peaks_cache: Mutex::new(HashMap::new()),
            video_cache: Mutex::new(HashMap::new()),
        })))
    }

    fn tier(&self, name: &str) -> Option<&TierSlot> {
        self.tiers.iter().find(|slot| slot.name == name)
    }

    fn tier_dir(&self, name: &str) -> Result<&Dir> {
        self.tier(name).and_then(|slot| slot.dir.as_ref()).ok_or(StatusCode::NOT_FOUND)
    }

    fn tier_abs(&self, name: &str) -> Option<&Path> {
        self.tier(name).and_then(|slot| slot.abs.as_deref())
    }

    fn tier_rel(&self, path: &Path) -> Option<String> {
        let resolved = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
        for slot in &self.tiers {
            let Some(root) = slot.abs.as_deref() else { continue };
            if let Ok(rel) = resolved.strip_prefix(root) {
                let posix = rel.components().map(|c| c.as_os_str().to_string_lossy()).collect::<Vec<_>>().join("/");
                if !posix.is_empty() {
                    return Some(format!("{}/{posix}", slot.name));
                }
            }
        }
        None
    }

    fn file_url(&self, path: &Path) -> Option<String> {
        self.tier_rel(path).map(|rel| format!("/api/v1/remaster/file/{rel}"))
    }

    fn sanitize_value(&self, value: Value) -> Value {
        match value {
            Value::Object(map) => {
                let mut out = Map::with_capacity(map.len());
                for (k, v) in map {
                    if k == "imported_file" {
                        continue;
                    }
                    out.insert(k, self.sanitize_value(v));
                }
                Value::Object(out)
            }
            Value::Array(items) => Value::Array(items.into_iter().map(|v| self.sanitize_value(v)).collect()),
            Value::String(s) => {
                if is_abs_host_path(&s) {
                    if let Some(rel) = self.tier_rel(Path::new(&s)) {
                        return Value::String(rel);
                    }
                    let base = Path::new(&s).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                    return Value::String(base);
                }
                Value::String(s)
            }
            other => other,
        }
    }

    fn read_json_in_tier(&self, tier: &str, rel: &str) -> Option<Value> {
        let dir = self.tier(tier)?.dir.as_ref()?;
        let mut file = open(dir, rel).ok()?;
        let mut text = String::new();
        file.read_to_string(&mut text).ok()?;
        serde_json::from_str(&text).ok()
    }

    fn mtime_nanos_in_tier(&self, tier: &str, rel: &str) -> u128 {
        let Some(dir) = self.tier(tier).and_then(|s| s.dir.as_ref()) else {
            return 0;
        };
        dir.metadata(rel).ok().and_then(|m| m.modified().ok()).and_then(|t| t.into_std().duration_since(UNIX_EPOCH).ok()).map_or(0, |d| d.as_nanos())
    }

    fn refresh_index(&self) -> Result<(Value, BTreeMap<String, IndexedAsset>)> {
        let stamp = self.mtime_nanos_in_tier("t2", "prepared.json").wrapping_add(self.mtime_nanos_in_tier("t3", "checkpoints.json"));
        if let Ok(guard) = self.index_cache.lock()
            && let Some(cached) = guard.as_ref()
            && cached.stamp == stamp
        {
            return Ok((cached.summary.clone(), cached.assets.clone()));
        }

        let prepared = self.read_json_in_tier("t2", "prepared.json").unwrap_or_else(|| json!({}));
        let mut assets = BTreeMap::new();
        for &group in ASSET_GROUPS {
            let Some(items) = prepared.get(group).and_then(Value::as_array) else {
                continue;
            };
            for raw in items {
                let Some(aid) = raw.get("id").and_then(Value::as_str) else {
                    continue;
                };
                let mut item = raw.clone();
                if group == "palettes"
                    && let Some(obj) = item.as_object_mut()
                    && let Some(ramp) = obj.get("ramp").cloned()
                {
                    obj.insert("path".to_owned(), ramp);
                }
                let default_cat = match group {
                    "messages" | "tables" => "text",
                    "palettes" => "palettes",
                    other => other,
                };
                let default_kind = match group {
                    "messages" | "tables" => "json",
                    "palettes" => "palette",
                    other => other,
                };
                let category = item.get("category").and_then(Value::as_str).unwrap_or(default_cat);
                let kind = item.get("kind").and_then(Value::as_str).unwrap_or(default_kind);
                let title = item.get("title").and_then(Value::as_str).or_else(|| item.get("name").and_then(Value::as_str)).unwrap_or_else(|| aid.split_once(':').map_or(aid, |(_, rest)| rest));
                let thumb = item.get("path").and_then(Value::as_str).filter(|p| p.ends_with(".png")).and_then(|p| self.file_url(Path::new(p)));
                let summary = json!({
                    "id": aid,
                    "group": group,
                    "category": category,
                    "kind": kind,
                    "title": title,
                    "family": item.get("family").cloned().unwrap_or(Value::Null),
                    "name": item.get("name").cloned().unwrap_or(Value::Null),
                    "cue_id": item.get("cue_id").cloned().unwrap_or(Value::Null),
                    "thumb": thumb,
                    "source": item.get("source").cloned().unwrap_or(Value::Null),
                });
                assets.insert(aid.to_owned(), IndexedAsset { summary, group: group.to_owned(), raw_item: item });
            }
        }
        let summary = self.tier_summary(&prepared);
        if let Ok(mut guard) = self.index_cache.lock() {
            *guard = Some(CachedIndex { stamp, summary: summary.clone(), assets: assets.clone() });
        }
        Ok((summary, assets))
    }

    fn tier_summary(&self, prepared: &Value) -> Value {
        let manifest = self.read_json_in_tier("t1", "manifest.json").unwrap_or_else(|| json!({}));
        let qa = self.read_json_in_tier("t3", "qa-report.json").unwrap_or_else(|| json!({}));
        let packages = self.read_json_in_tier("t4", "packages.json").unwrap_or_else(|| json!({}));
        let ckpt = self.read_json_in_tier("t3", "checkpoints.json").unwrap_or_else(|| json!({}));

        let mut tiers_avail = Map::new();
        for slot in &self.tiers {
            tiers_avail.insert(slot.name.to_owned(), Value::Bool(slot.dir.is_some()));
        }

        let mut t2_counts = Map::new();
        if let Some(obj) = prepared.as_object() {
            for (k, v) in obj {
                if let Some(arr) = v.as_array() {
                    t2_counts.insert(k.clone(), json!(arr.len()));
                }
            }
        }
        let completed = ckpt.as_object().map_or(0usize, |m| m.values().filter(|v| v.get("status").and_then(Value::as_str) == Some("done")).count());
        let packs: Vec<Value> = packages
            .get("packs")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|p| {
                        let archive_path = p.get("zip_path").or_else(|| p.get("pk4_path")).and_then(Value::as_str)?;
                        let path = Path::new(archive_path);
                        Some(json!({
                            "name": path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
                            "bytes": p.get("bytes").cloned().unwrap_or(Value::Null),
                            "sha256": p.get("sha256").cloned().unwrap_or(Value::Null),
                            "url": self.file_url(path),
                            "verify": p.get("verify").cloned().unwrap_or(Value::Null),
                        }))
                    })
                    .collect()
            })
            .unwrap_or_default();
        let dashboard_url = self.tier("t4").and_then(|s| s.dir.as_ref()).and_then(|d| d.metadata("dashboard.html").ok()).filter(|m| m.is_file()).map(|_| "/api/v1/remaster/file/t4/dashboard.html");
        let style_anchor = prepared.get("style_anchor").and_then(Value::as_str).and_then(|p| self.file_url(Path::new(p)));

        json!({
            "tiers": tiers_avail,
            "t1": {
                "mode": manifest.get("mode").cloned().unwrap_or(Value::Null),
                "disc_files": manifest.get("disc_files").and_then(|v| v.get("count")).cloned().unwrap_or(Value::Null),
                "catalog_entries": manifest.get("catalog_entry_count").cloned().unwrap_or(Value::Null),
                "decoded": manifest.get("decoded").cloned().unwrap_or_else(|| json!({})),
            },
            "t2": {
                "mode": prepared.get("mode").cloned().unwrap_or(Value::Null),
                "counts": t2_counts,
                "stats": prepared.get("stats").cloned().unwrap_or_else(|| json!({})),
                "style_anchor": style_anchor,
            },
            "t3": {
                "completed": completed,
                "qa": {
                    "passed": qa.get("passed").cloned().unwrap_or(Value::Null),
                    "failed": qa.get("failed").cloned().unwrap_or(Value::Null),
                    "total_evaluated": qa.get("total_evaluated").cloned().unwrap_or(Value::Null),
                    "by_kind": qa.get("by_kind").cloned().unwrap_or(Value::Null),
                },
            },
            "t4": {
                "packs": packs,
                "dashboard": dashboard_url,
            },
        })
    }

    fn file_entry(&self, path: &Path, role: &str) -> Option<(Value, PathBuf)> {
        if !path.is_file() {
            return None;
        }
        let rel = self.tier_rel(path)?;
        let bytes = path.metadata().ok()?.len();
        let name = path.file_name()?.to_string_lossy().into_owned();
        let entry = json!({
            "role": role,
            "name": name,
            "url": format!("/api/v1/remaster/file/{rel}"),
            "rel_path": rel,
            "bytes": bytes,
        });
        Some((entry, path.to_path_buf()))
    }

    fn files_for(&self, item: &Value, group: &str) -> Vec<(Value, PathBuf)> {
        let mut raw: Vec<(Value, PathBuf)> = Vec::new();
        let mut push = |p: Option<&Path>, role: &str| {
            if let Some(path) = p
                && let Some(entry) = self.file_entry(path, role)
            {
                raw.push(entry);
            }
        };
        let item_path = item.get("path").and_then(Value::as_str).map(PathBuf::from);
        push(item_path.as_deref(), "t2");
        for key in ["json", "sidecar", "layout", "midi", "raw_glb", "palette"] {
            if let Some(p) = item.get(key).and_then(Value::as_str) {
                let role = if key == "raw_glb" { "t1:glb".to_owned() } else { format!("t2:{key}") };
                push(Some(Path::new(p)), &role);
            }
        }
        if let Some(p) = item_path.as_deref() {
            for ext in ["gpl", "json"] {
                push(Some(&p.with_extension(ext)), &format!("t2:{ext}"));
            }
        }
        if let Some(layers) = item.get("layers").and_then(Value::as_array) {
            for layer in layers {
                if let Some(p) = layer.get("path").and_then(Value::as_str) {
                    push(Some(Path::new(p)), "t2:layer");
                }
                if let Some(p) = layer.get("palette").and_then(Value::as_str) {
                    push(Some(Path::new(p)), "t2:gpl");
                }
            }
        }
        if matches!(group, "textures" | "sprites")
            && let (Some(p), Some(t2), Some(t3)) = (item_path.as_deref(), self.tier_abs("t2"), self.tier_abs("t3"))
            && let Ok(rel) = p.strip_prefix(t2)
        {
            let mirror = t3.join("2d").join(rel);
            push(Some(&mirror), "t3");
            push(Some(&mirror.with_extension("json")), "t3:json");
            push(Some(&mirror.with_extension("ktx2")), "t3:ktx2");
        }
        if group == "audio"
            && let (Some(p), Some(t2), Some(t3)) = (item_path.as_deref(), self.tier_abs("t2"), self.tier_abs("t3"))
            && let Ok(rel) = p.strip_prefix(t2.join("audio"))
        {
            push(Some(&t3.join("audio").join(rel).with_extension("ogg")), "t3:ogg");
        }
        if group == "fmv"
            && let (Some(p), Some(t3)) = (item_path.as_deref(), self.tier_abs("t3"))
            && let Some(stem) = p.file_stem()
        {
            push(Some(&t3.join("fmv").join(stem).with_extension("webm")), "t3:webm");
        }

        let mut seen = HashSet::new();
        raw.into_iter().filter(|(entry, _)| entry.get("url").and_then(Value::as_str).is_some_and(|u| seen.insert(u.to_owned()))).collect()
    }

    fn override_path(&self, asset_id: &str) -> Result<PathBuf> {
        let t2 = self.tier_abs("t2").ok_or(StatusCode::NOT_FOUND)?;
        Ok(t2.join("overrides").join(format!("{}.json", safe_id(asset_id)?)))
    }

    fn read_override_raw(&self, asset_id: &str) -> Result<Option<Value>> {
        let path = self.override_path(asset_id)?;
        if !path.is_file() {
            return Ok(None);
        }
        let text = std::fs::read_to_string(&path).map_err(status)?;
        let doc: Value = serde_json::from_str(&text).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        Ok(Some(doc))
    }

    fn read_override(&self, asset_id: &str) -> Result<Option<Value>> {
        Ok(self.read_override_raw(asset_id)?.map(|v| self.sanitize_value(v)))
    }

    fn write_override(&self, asset_id: &str, doc: Value) -> Result<Value> {
        let Value::Object(mut map) = doc else {
            return Err(StatusCode::BAD_REQUEST);
        };
        map.remove("imported_file");
        map.insert("schema".to_owned(), Value::String(OVERRIDE_SCHEMA.to_owned()));
        map.insert("asset".to_owned(), Value::String(asset_id.to_owned()));
        let record = Value::Object(map);

        let path = self.override_path(asset_id)?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(status)?;
            let mut tmp = tempfile::NamedTempFile::new_in(parent).map_err(status)?;
            let mut text = serde_json::to_string_pretty(&record).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
            text.push('\n');
            tmp.write_all(text.as_bytes()).map_err(status)?;
            tmp.flush().map_err(status)?;
            tmp.persist(&path).map_err(|e| status(e.error))?;
        }
        Ok(self.sanitize_value(record))
    }

    fn import_override_file(&self, asset_id: &str, filename: &str, raw: &[u8]) -> Result<Value> {
        let ext = Path::new(filename).extension().and_then(|e| e.to_str()).map(|e| format!(".{}", e.to_ascii_lowercase())).unwrap_or_default();
        if !ALLOWED_IMPORT_EXTS.contains(&ext.as_str()) {
            return Err(StatusCode::BAD_REQUEST);
        }
        if raw.is_empty() || raw.len() > MAX_IMPORT_BYTES {
            return Err(StatusCode::PAYLOAD_TOO_LARGE);
        }
        let t2 = self.tier_abs("t2").ok_or(StatusCode::NOT_FOUND)?;
        let imports_dir = t2.join("overrides").join("imports");
        std::fs::create_dir_all(&imports_dir).map_err(status)?;
        let file_name = format!("{}{ext}", safe_id(asset_id)?);
        let dst = imports_dir.join(&file_name);
        let mut tmp = tempfile::NamedTempFile::new_in(&imports_dir).map_err(status)?;
        tmp.write_all(raw).map_err(status)?;
        tmp.flush().map_err(status)?;
        tmp.persist(&dst).map_err(|e| status(e.error))?;

        let mut existing = match self.read_override(asset_id)? {
            Some(Value::Object(map)) => map,
            _ => Map::new(),
        };
        existing.insert("imported_rel".to_owned(), Value::String(format!("overrides/imports/{file_name}")));
        if let Some(url) = self.file_url(&dst) {
            existing.insert("imported_url".to_owned(), Value::String(url));
        }
        self.write_override(asset_id, Value::Object(existing))
    }

    fn revert_override(&self, asset_id: &str) -> Result<bool> {
        let path = self.override_path(asset_id)?;
        let existing = self.read_override_raw(asset_id)?;
        let mut removed = false;
        if path.is_file() {
            std::fs::remove_file(&path).map_err(status)?;
            removed = true;
        }
        if let (Some(t2), Some(Value::Object(map))) = (self.tier_abs("t2"), existing)
            && let Ok(overrides_root) = t2.join("overrides").canonicalize()
        {
            let mut candidates = Vec::new();
            if let Some(rel) = map.get("imported_rel").and_then(Value::as_str) {
                candidates.push(t2.join(rel));
            }
            if let Some(abs) = map.get("imported_file").and_then(Value::as_str) {
                candidates.push(PathBuf::from(abs));
            }
            for cand in candidates {
                if let Ok(resolved) = cand.canonicalize()
                    && resolved.starts_with(&overrides_root)
                    && resolved.is_file()
                    && std::fs::remove_file(&resolved).is_ok()
                {
                    removed = true;
                }
            }
        }
        Ok(removed)
    }
}

pub(crate) fn router(state: RemasterApp) -> Router {
    Router::new()
        .route("/index", get(index))
        .route("/asset/{*id}", get(asset))
        .route("/file/{tier}/{*rel}", get(file))
        .route("/video/{tier}/{*rel}", get(video))
        .route("/tree/{tier}", get(tree_root))
        .route("/tree/{tier}/{*rel}", get(tree_sub))
        .route("/peaks/{tier}/{*rel}", get(peaks))
        .route("/override/{*id}", get(get_override).post(post_override).layer(DefaultBodyLimit::max(MAX_OVERRIDE_BYTES)))
        .route("/import/{*id}", post(post_import).layer(DefaultBodyLimit::max(MAX_IMPORT_BYTES)))
        .route("/revert/{*id}", post(post_revert).layer(DefaultBodyLimit::max(MAX_OVERRIDE_BYTES)))
        .with_state(state)
}

fn is_abs_host_path(s: &str) -> bool {
    if s.starts_with('/') {
        return true;
    }
    let bytes = s.as_bytes();
    bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && matches!(bytes[2], b'/' | b'\\')
}

fn safe_id(asset_id: &str) -> Result<String> {
    let mut out = String::with_capacity(asset_id.len().min(180));
    let mut prev_underscore = false;
    for ch in asset_id.chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-') {
            out.push(ch);
            prev_underscore = false;
        } else if !prev_underscore {
            out.push('_');
            prev_underscore = true;
        }
    }
    let trimmed = out.trim_matches(['.', '_']);
    if trimmed.is_empty() {
        return Err(StatusCode::BAD_REQUEST);
    }
    Ok(trimmed.chars().take(180).collect())
}

fn apply_remaster_mime(response: &mut Response, path: &str) {
    let ext = path.rsplit_once('.').map_or("", |(_, e)| e).to_ascii_lowercase();
    let custom = match ext.as_str() {
        "glb" => Some("model/gltf-binary"),
        "ktx2" => Some("image/ktx2"),
        "sf2" => Some("audio/sf2"),
        "mid" => Some("audio/midi"),
        "gpl" => Some("text/plain; charset=utf-8"),
        _ => None,
    };
    if let Some(mime) = custom {
        response.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static(mime));
    }
}

async fn index(State(state): State<RemasterApp>) -> Result<Json<Value>> {
    blocking(move || {
        let (summary, assets_map) = state.refresh_index()?;
        let assets: Vec<Value> = assets_map.into_values().map(|a| a.summary).collect();
        Ok(Json(json!({ "summary": summary, "assets": assets })))
    })
    .await
}

async fn asset(State(state): State<RemasterApp>, AxumPath(id): AxumPath<String>) -> Result<Json<Value>> {
    blocking(move || {
        let (_, assets_map) = state.refresh_index()?;
        let entry = assets_map.get(&id).ok_or(StatusCode::NOT_FOUND)?;
        let file_pairs = state.files_for(&entry.raw_item, &entry.group);
        let mut sidecars = Map::new();
        let mut files = Vec::with_capacity(file_pairs.len());
        for (meta, abs_path) in file_pairs {
            let is_json = meta.get("name").and_then(Value::as_str).is_some_and(|n| n.ends_with(".json"));
            let size = meta.get("bytes").and_then(Value::as_u64).unwrap_or(u64::MAX);
            if is_json
                && size <= MAX_SIDECAR_BYTES
                && let Some(role) = meta.get("role").and_then(Value::as_str)
                && let Ok(text) = std::fs::read_to_string(&abs_path)
                && let Ok(doc) = serde_json::from_str::<Value>(&text)
            {
                sidecars.insert(role.to_owned(), state.sanitize_value(doc));
            }
            files.push(meta);
        }
        let mut doc = match entry.summary.clone() {
            Value::Object(m) => m,
            _ => Map::new(),
        };
        doc.insert("item".to_owned(), state.sanitize_value(entry.raw_item.clone()));
        doc.insert("files".to_owned(), Value::Array(files));
        doc.insert("sidecars".to_owned(), Value::Object(sidecars));
        doc.insert("override".to_owned(), state.read_override(&id)?.unwrap_or(Value::Null));
        Ok(Json(Value::Object(doc)))
    })
    .await
}

async fn file(State(state): State<RemasterApp>, AxumPath((tier, rel)): AxumPath<(String, String)>, headers: HeaderMap) -> Result<Response> {
    blocking(move || {
        let dir = state.tier_dir(&tier)?;
        let mut resp = assets::static_file(Some(dir), &rel, headers, true)?;
        if resp.status().is_success() {
            apply_remaster_mime(&mut resp, &rel);
        }
        Ok(resp)
    })
    .await
}

async fn video(State(state): State<RemasterApp>, AxumPath((tier, rel)): AxumPath<(String, String)>, headers: HeaderMap) -> Result<Response> {
    let ext = rel.rsplit_once('.').map_or("", |(_, e)| e).to_ascii_lowercase();
    if matches!(ext.as_str(), "webm" | "mp4") {
        return file(State(state), AxumPath((tier, rel)), headers).await;
    }

    let meta_info = blocking({
        let state = Arc::clone(&state);
        let tier = tier.clone();
        let rel = rel.clone();
        move || {
            let dir = state.tier_dir(&tier)?;
            let f = open(dir, &rel)?;
            let meta = f.metadata().map_err(status)?;
            let mtime = meta.modified().map_err(status)?.duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos();
            let src_abs = state.tier_abs(&tier).ok_or(StatusCode::NOT_FOUND)?.join(&rel);
            Ok((src_abs, meta.len(), mtime))
        }
    })
    .await?;

    let Some(work_root) = state.work_root.clone() else {
        return file(State(state), AxumPath((tier, rel)), headers).await;
    };

    let (src_abs, size, mtime) = meta_info;
    let mut hasher = Sha256::new();
    hasher.update(format!("{tier}/{rel}:{size}:{mtime}").as_bytes());
    let digest = hasher.finalize();
    let short_key: String = digest[..8].iter().map(|b| format!("{b:02x}")).collect();

    let cell = {
        let mut cache = state.video_cache.lock().map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        if cache.len() >= MAX_VIDEO_CACHE && !cache.contains_key(&short_key) {
            cache.clear();
        }
        Arc::clone(cache.entry(short_key.clone()).or_insert_with(|| Arc::new(OnceCell::new())))
    };

    let stem = Path::new(&rel).file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| "preview".to_owned());
    let cache_dir = work_root.join(".viewer-cache").join("video");
    let cached_name = format!("{stem}-{short_key}.mp4");
    let cached_path = cache_dir.join(&cached_name);

    let result_path = cell
        .get_or_try_init(|| async move {
            if cached_path.is_file() && cached_path.metadata().is_ok_and(|m| m.len() > 0) {
                return Ok::<PathBuf, StatusCode>(cached_path);
            }
            tokio::fs::create_dir_all(&cache_dir).await.map_err(status)?;
            let tmp_path = cache_dir.join(format!(".{cached_name}.{}.tmp.mp4", uuid::Uuid::new_v4()));
            let proc = Command::new("ffmpeg")
                .args([
                    "-y",
                    "-v",
                    "error",
                    "-i",
                    &src_abs.to_string_lossy(),
                    "-c:v",
                    "libx264",
                    "-preset",
                    "veryfast",
                    "-crf",
                    "14",
                    "-pix_fmt",
                    "yuv420p",
                    "-c:a",
                    "aac",
                    "-b:a",
                    "192k",
                    "-movflags",
                    "+faststart",
                    &tmp_path.to_string_lossy(),
                ])
                .status()
                .await;
            match proc {
                Ok(exit) if exit.success() && tmp_path.is_file() && tmp_path.metadata().is_ok_and(|m| m.len() > 0) => {
                    tokio::fs::rename(&tmp_path, &cached_path).await.map_err(status)?;
                    Ok(cached_path)
                }
                _ => {
                    let _ = tokio::fs::remove_file(&tmp_path).await;
                    Err(StatusCode::BAD_GATEWAY)
                }
            }
        })
        .await;

    match result_path {
        Ok(mp4_path) => {
            let parent = mp4_path.parent().ok_or(StatusCode::INTERNAL_SERVER_ERROR)?.to_path_buf();
            let fname = mp4_path.file_name().ok_or(StatusCode::INTERNAL_SERVER_ERROR)?.to_string_lossy().into_owned();
            blocking(move || {
                let dir = Dir::open_ambient_dir(&parent, cap_std::ambient_authority()).map_err(status)?;
                assets::static_file(Some(&dir), &fname, headers, true)
            })
            .await
        }
        Err(_) => file(State(state), AxumPath((tier, rel)), headers).await,
    }
}

async fn tree_root(State(state): State<RemasterApp>, AxumPath(tier): AxumPath<String>) -> Result<Json<Value>> {
    tree_impl(state, tier, None).await
}

async fn tree_sub(State(state): State<RemasterApp>, AxumPath((tier, rel)): AxumPath<(String, String)>) -> Result<Json<Value>> {
    tree_impl(state, tier, Some(rel)).await
}

async fn tree_impl(state: RemasterApp, tier: String, rel: Option<String>) -> Result<Json<Value>> {
    blocking(move || {
        let root = state.tier_dir(&tier)?;
        let entries = match rel.as_deref() {
            Some(sub) if !sub.is_empty() => {
                relative(sub)?;
                root.open_dir(sub).map_err(status)?.entries().map_err(status)?
            }
            _ => root.entries().map_err(status)?,
        };
        let mut rows: Vec<(bool, String, Option<u64>)> = Vec::new();
        for item in entries {
            let item = item.map_err(status)?;
            let Ok(name) = item.file_name().into_string() else { continue };
            if component(&name).is_err() {
                continue;
            }
            let kind = item.file_type().map_err(status)?;
            let is_dir = kind.is_dir();
            let bytes = if kind.is_file() { item.metadata().ok().map(|m| m.len()) } else { None };
            rows.push((!is_dir, name, bytes));
        }
        rows.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        rows.truncate(MAX_TREE_ENTRIES);
        let json_rows: Vec<Value> = rows.into_iter().map(|(is_file, name, bytes)| json!({ "name": name, "dir": !is_file, "bytes": bytes })).collect();
        Ok(Json(Value::Array(json_rows)))
    })
    .await
}

fn parse_peaks_buckets(uri: &Uri) -> usize {
    let n = uri
        .query()
        .and_then(|q| {
            q.split('&').find_map(|pair| {
                let (k, v) = pair.split_once('=')?;
                (k == "n").then(|| v.parse::<usize>().ok())?
            })
        })
        .unwrap_or(1200);
    n.clamp(16, 8000)
}

async fn peaks(State(state): State<RemasterApp>, AxumPath((tier, rel)): AxumPath<(String, String)>, uri: Uri) -> Result<Json<PeakData>> {
    let buckets = parse_peaks_buckets(&uri);
    let (file, mtime_nanos) = blocking({
        let state = Arc::clone(&state);
        let tier = tier.clone();
        let rel = rel.clone();
        move || {
            let dir = state.tier_dir(&tier)?;
            let f = open(dir, &rel)?;
            let mtime = f.metadata().map_err(status)?.modified().map_err(status)?.duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos();
            Ok((f, mtime))
        }
    })
    .await?;

    let key = PeakKey { tier, rel: rel.clone(), mtime_nanos, buckets };
    let cell = {
        let mut cache = state.peaks_cache.lock().map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        if cache.len() >= MAX_PEAKS_CACHE && !cache.contains_key(&key) {
            cache.clear();
        }
        Arc::clone(cache.entry(key).or_insert_with(|| Arc::new(OnceCell::new())))
    };

    let data = cell
        .get_or_try_init(|| async move {
            let ext = Path::new(&rel).extension().and_then(|e| e.to_str()).map(str::to_owned);
            blocking(move || decode_peaks_symphonia(file, ext.as_deref(), buckets)).await
        })
        .await?;
    Ok(Json(data.clone()))
}

struct OpenedTrack {
    format: Box<dyn symphonia::core::formats::FormatReader>,
    decoder: Box<dyn symphonia::core::codecs::Decoder>,
    track_id: u32,
    sample_rate: f64,
    n_frames: Option<u64>,
}

fn open_symphonia_track(file: File, ext: Option<&str>) -> Result<OpenedTrack> {
    let mss = MediaSourceStream::new(Box::new(file), Default::default());
    let mut hint = Hint::new();
    if let Some(e) = ext {
        hint.with_extension(e);
    }
    let probed = symphonia::default::get_probe().format(&hint, mss, &FormatOptions::default(), &MetadataOptions::default()).map_err(|_| StatusCode::UNSUPPORTED_MEDIA_TYPE)?;
    let format = probed.format;
    let track = format.tracks().iter().find(|t| t.codec_params.codec != CODEC_TYPE_NULL).ok_or(StatusCode::UNSUPPORTED_MEDIA_TYPE)?;
    let track_id = track.id;
    let sample_rate = track.codec_params.sample_rate.unwrap_or(44_100) as f64;
    let n_frames = track.codec_params.n_frames;
    let decoder = symphonia::default::get_codecs().make(&track.codec_params, &DecoderOptions::default()).map_err(|_| StatusCode::UNSUPPORTED_MEDIA_TYPE)?;
    Ok(OpenedTrack { format, decoder, track_id, sample_rate, n_frames })
}

fn decode_mono_samples(track: &mut OpenedTrack) -> Vec<f32> {
    let mut mono = track.n_frames.and_then(|n| usize::try_from(n).ok()).map_or_else(Vec::new, Vec::with_capacity);
    let mut sample_buf: Option<SampleBuffer<f32>> = None;
    loop {
        let packet = match track.format.next_packet() {
            Ok(packet) => packet,
            Err(SymphoniaError::IoError(err)) if err.kind() == io::ErrorKind::UnexpectedEof => break,
            Err(SymphoniaError::ResetRequired) => {
                track.decoder.reset();
                continue;
            }
            Err(_) => break,
        };
        if packet.track_id() != track.track_id {
            continue;
        }
        let decoded = match track.decoder.decode(&packet) {
            Ok(buf) => buf,
            Err(SymphoniaError::DecodeError(_)) => continue,
            Err(_) => break,
        };
        let spec = *decoded.spec();
        let channels = spec.channels.count().max(1);
        let frames = decoded.frames();
        let buf = sample_buf.get_or_insert_with(|| SampleBuffer::<f32>::new(decoded.capacity() as u64, spec));
        if buf.capacity() < frames * channels {
            *buf = SampleBuffer::<f32>::new(decoded.capacity() as u64, spec);
        }
        buf.copy_interleaved_ref(decoded);
        let interleaved = buf.samples();
        if channels == 1 {
            mono.extend_from_slice(&interleaved[..frames]);
        } else {
            let inv = 1.0 / channels as f32;
            mono.extend(interleaved[..frames * channels].chunks_exact(channels).map(|frame| frame.iter().copied().sum::<f32>() * inv));
        }
    }
    mono
}

fn downsample_peaks(mono: &[f32], sample_rate: f64, buckets: usize) -> PeakData {
    if mono.is_empty() {
        return PeakData { peaks: Vec::new(), duration: 0.0 };
    }
    let duration = mono.len() as f64 / sample_rate.max(1.0);
    let count = buckets.min(mono.len());
    let base = mono.len() / count;
    let rem = mono.len() % count;
    let mut peaks = Vec::with_capacity(count);
    let mut offset = 0usize;
    let r4 = |v: f32| (f64::from(v) * 10_000.0).round() / 10_000.0;
    for i in 0..count {
        let len = base + usize::from(i < rem);
        let slice = &mono[offset..offset + len];
        offset += len;
        let (lo, hi) = slice.iter().copied().fold((f32::INFINITY, f32::NEG_INFINITY), |(lo, hi), s| (lo.min(s), hi.max(s)));
        peaks.push([r4(lo), r4(hi)]);
    }
    PeakData { peaks, duration }
}

fn decode_peaks_symphonia(file: File, ext: Option<&str>, buckets: usize) -> Result<PeakData> {
    let mut track = open_symphonia_track(file, ext)?;
    let mono = decode_mono_samples(&mut track);
    Ok(downsample_peaks(&mono, track.sample_rate, buckets))
}

fn ensure_asset_exists(state: &RemasterState, id: &str) -> Result<()> {
    let (_, assets_map) = state.refresh_index()?;
    if !assets_map.contains_key(id) {
        return Err(StatusCode::NOT_FOUND);
    }
    Ok(())
}

enum AssetExistence {
    Optional,
    Required,
}

async fn run_override_op<T, F>(state: RemasterApp, id: String, existence: AssetExistence, key: &'static str, op: F) -> Result<Json<Value>>
where
    T: serde::Serialize + Send + 'static,
    F: FnOnce(&RemasterState, &str) -> Result<T> + Send + 'static,
{
    blocking(move || {
        if matches!(existence, AssetExistence::Required) {
            ensure_asset_exists(&state, &id)?;
        }
        let value = op(&state, &id)?;
        Ok(Json(json!({ "asset": id, key: value })))
    })
    .await
}

async fn get_override(State(state): State<RemasterApp>, AxumPath(id): AxumPath<String>) -> Result<Json<Value>> {
    run_override_op(state, id, AssetExistence::Optional, "override", |st, id| st.read_override(id)).await
}

async fn post_override(State(state): State<RemasterApp>, AxumPath(id): AxumPath<String>, Json(doc): Json<Value>) -> Result<Json<Value>> {
    run_override_op(state, id, AssetExistence::Required, "override", move |st, id| st.write_override(id, doc)).await
}

async fn post_import(State(state): State<RemasterApp>, AxumPath(id): AxumPath<String>, headers: HeaderMap, body: Bytes) -> Result<Json<Value>> {
    let filename = headers.get("x-filename").and_then(|v| v.to_str().ok()).map(str::trim).filter(|s| !s.is_empty()).ok_or(StatusCode::BAD_REQUEST)?.to_owned();
    run_override_op(state, id, AssetExistence::Required, "override", move |st, id| st.import_override_file(id, &filename, &body)).await
}

async fn post_revert(State(state): State<RemasterApp>, AxumPath(id): AxumPath<String>) -> Result<Json<Value>> {
    run_override_op(state, id, AssetExistence::Required, "reverted", |st, id| st.revert_override(id)).await
}
