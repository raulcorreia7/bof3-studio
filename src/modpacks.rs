// SPDX-License-Identifier: LicenseRef-MITNC-1.0
//! Native Rust Axum provider for `--modpacks-dir` (`BOF3_MODPACKS_DIR`), retiring
//! the server-side archive routes of `mods/studio/serve.py`:
//! - `GET  /preview/images.zip?p=...` (bounded stored PNG batch archive)
//! - `POST /mix`                      (reproducible multi-edition `.zip` mix bundle, with `.pk4` read fallback)
//! - `POST /mix/subset`               (binding or key-list texture subset `.zip` bundle, with `.pk4` read fallback)

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io::{self, Cursor, Read, Write};
use std::path::Path;
use std::sync::Arc;

use axum::Router;
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, State};
use axum::http::{HeaderValue, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use cap_std::fs::Dir;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::Semaphore;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

use crate::{Result, blocking, component, open, relative, status};

const MAX_COOK_BODY: usize = 12 * 1024 * 1024;
// OpenBOF reads at most 1 MiB of field edits across mounted packs.
const MAX_FIELD_EDITS_BYTES: usize = 1024 * 1024;
const MAX_BATCH_QUERY: usize = 8192;
const MAX_BATCH_IMAGES: usize = 64;
const MAX_BATCH_PATH_LEN: usize = 192;
const MAX_BATCH_BYTES: usize = 8 * 1024 * 1024;
const MAX_PACK_BYTES: usize = 64 * 1024 * 1024;
const MAX_PACK_MEMBERS: usize = 1024;
const SUBSET_PART_BYTES: usize = 8 * 1024 * 1024;

pub(crate) struct ModpacksState {
    root: Dir,
    cook_slots: Semaphore,
}

type ModpacksApp = Arc<ModpacksState>;

impl ModpacksState {
    pub(crate) fn open(dir: Option<&Path>) -> io::Result<Option<ModpacksApp>> {
        let Some(path) = dir else {
            return Ok(None);
        };
        let opened = Dir::open_ambient_dir(path, cap_std::ambient_authority())?;
        Ok(Some(Arc::new(Self { root: opened, cook_slots: Semaphore::new(2) })))
    }
}

pub(crate) fn api_router(state: ModpacksApp) -> Router {
    root_get_router(Arc::clone(&state)).merge(root_post_router(state))
}

pub(crate) fn root_post_router(state: ModpacksApp) -> Router {
    Router::new().route("/mix", post(post_mix).layer(DefaultBodyLimit::max(MAX_COOK_BODY))).route("/mix/subset", post(post_mix_subset).layer(DefaultBodyLimit::max(MAX_COOK_BODY))).with_state(state)
}

pub(crate) fn root_get_router(state: ModpacksApp) -> Router {
    Router::new().route("/preview/images.zip", get(preview_images_zip)).with_state(state)
}

fn sha256_hex(data: &[u8]) -> String {
    let digest = Sha256::digest(data);
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

fn is_valid_edition(name: &str) -> bool {
    !name.is_empty() && name.len() <= 48 && name.as_bytes()[0].is_ascii_lowercase() && name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

fn is_valid_key(key: &str) -> bool {
    let Some((dims, hash)) = key.split_once('-') else {
        return false;
    };
    let Some((w, h)) = dims.split_once('x') else {
        return false;
    };
    let valid_dim = |d: &str| !d.is_empty() && d.len() <= 4 && !d.starts_with('0') && d.bytes().all(|b| b.is_ascii_digit());
    valid_dim(w) && valid_dim(h) && hash.len() == 16 && hash.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn profile_quality(profile: &str) -> Option<&'static str> {
    match profile {
        "4x" => Some("off"),
        "balanced" => Some("low"),
        "radiant" => Some("high"),
        _ => None,
    }
}

fn percent_decode(raw: &str) -> Result<String> {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).map_err(|_| StatusCode::BAD_REQUEST)?;
                let val = u8::from_str_radix(hex, 16).map_err(|_| StatusCode::BAD_REQUEST)?;
                out.push(val);
                i += 3;
            }
            b'%' => return Err(StatusCode::BAD_REQUEST),
            other => {
                out.push(other);
                i += 1;
            }
        }
    }
    String::from_utf8(out).map_err(|_| StatusCode::BAD_REQUEST)
}

async fn preview_images_zip(State(state): State<ModpacksApp>, uri: Uri) -> Result<Response> {
    let query = uri.query().unwrap_or("").to_owned();
    if query.is_empty() || query.len() > MAX_BATCH_QUERY {
        return Err(StatusCode::BAD_REQUEST);
    }
    let mut paths = Vec::new();
    let mut seen = HashSet::new();
    for pair in query.split('&') {
        let (k, v) = pair.split_once('=').ok_or(StatusCode::BAD_REQUEST)?;
        if k != "p" {
            return Err(StatusCode::BAD_REQUEST);
        }
        let decoded = percent_decode(v)?;
        if decoded.is_empty() || decoded.len() > MAX_BATCH_PATH_LEN || !decoded.is_ascii() || !decoded.ends_with(".png") {
            return Err(StatusCode::BAD_REQUEST);
        }
        relative(&decoded)?;
        if !seen.insert(decoded.clone()) {
            return Err(StatusCode::BAD_REQUEST);
        }
        paths.push(decoded);
        if paths.len() > MAX_BATCH_IMAGES {
            return Err(StatusCode::BAD_REQUEST);
        }
    }
    if paths.is_empty() {
        return Err(StatusCode::BAD_REQUEST);
    }

    blocking(move || {
        let mut cursor = Cursor::new(Vec::new());
        let mut budget = MAX_BATCH_BYTES;
        {
            let mut zip = ZipWriter::new(&mut cursor);
            let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
            for rel in &paths {
                let mut file = match open(&state.root, rel) {
                    Ok(f) => f,
                    Err(StatusCode::NOT_FOUND) => continue,
                    Err(code) => return Err(code),
                };
                let mut buf = Vec::new();
                let read = Read::by_ref(&mut file).take((budget + 1) as u64).read_to_end(&mut buf).map_err(status)?;
                if read > budget {
                    return Err(StatusCode::BAD_REQUEST);
                }
                budget -= read;
                zip.start_file(rel, opts).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
                zip.write_all(&buf).map_err(status)?;
            }
            zip.finish().map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        }
        let bytes = cursor.into_inner();
        let etag = format!("\"preview-{}\"", sha256_hex(&bytes));
        let mut resp = (StatusCode::OK, [(header::CONTENT_TYPE, "application/zip"), (header::CONTENT_LENGTH, &bytes.len().to_string())], bytes).into_response();
        resp.headers_mut().insert(header::ETAG, HeaderValue::from_str(&etag).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?);
        Ok(resp)
    })
    .await
}

#[derive(Clone, Deserialize)]
struct CatalogDoc {
    version: u32,
    scale: u32,
    packs: Vec<CatalogPackRow>,
}

#[derive(Clone, Deserialize)]
struct CatalogPackRow {
    file: String,
    textures: Vec<String>,
    bytes: u64,
    sha256: String,
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct MixRecipe {
    version: u32,
    edition: String,
    profile: String,
    #[serde(default)]
    groups: Vec<String>,
    #[serde(default)]
    mix: BTreeMap<String, String>,
    #[serde(default)]
    addons: Vec<String>,
    #[serde(default)]
    textures: BTreeMap<String, String>,
    #[serde(default)]
    #[allow(dead_code)]
    media: Value,
}

fn load_catalog(root: &Dir, edition: &str) -> Result<BTreeMap<String, CatalogPackRow>> {
    if !is_valid_edition(edition) {
        return Err(StatusCode::BAD_REQUEST);
    }
    let rel = format!("editions/{edition}/packs/catalog.json");
    let mut f = open(root, &rel)?;
    let mut raw = String::new();
    f.read_to_string(&mut raw).map_err(status)?;
    let doc: CatalogDoc = serde_json::from_str(&raw).map_err(|_| StatusCode::BAD_REQUEST)?;
    if doc.version != 1 || doc.scale != 4 {
        return Err(StatusCode::BAD_REQUEST);
    }
    let prefix = format!("{edition}-");
    let mut rows = BTreeMap::new();
    let mut seen_keys = HashSet::new();
    for row in doc.packs {
        let Some(rest) = row.file.strip_prefix(&prefix).and_then(|s| s.strip_suffix(".zip").or_else(|| s.strip_suffix(".pk4"))) else {
            return Err(StatusCode::BAD_REQUEST);
        };
        if rest.is_empty() || !rest.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-') {
            return Err(StatusCode::BAD_REQUEST);
        }
        let is_profile = profile_quality(rest).is_some();
        if row.textures.is_empty() != is_profile || rows.contains_key(rest) {
            return Err(StatusCode::BAD_REQUEST);
        }
        for key in &row.textures {
            if !is_valid_key(key) || !seen_keys.insert(key.clone()) {
                return Err(StatusCode::BAD_REQUEST);
            }
        }
        rows.insert(rest.to_owned(), row);
    }
    Ok(rows)
}

fn select_parts(recipe: &MixRecipe, rows: &BTreeMap<String, CatalogPackRow>) -> Result<Vec<String>> {
    let mut group_set = HashSet::new();
    for g in &recipe.groups {
        if !group_set.insert(g.as_str()) {
            return Err(StatusCode::BAD_REQUEST);
        }
    }
    let mut addon_set = HashSet::new();
    for a in &recipe.addons {
        if !matches!(a.as_str(), "illustrated-items" | "faithful-items") || !addon_set.insert(a.as_str()) {
            return Err(StatusCode::BAD_REQUEST);
        }
    }
    if recipe.addons.len() > 1 {
        return Err(StatusCode::BAD_REQUEST);
    }

    let parts: BTreeSet<&str> = rows.iter().filter(|(_, r)| !r.textures.is_empty()).map(|(p, _)| p.as_str()).collect();
    let mut selected: BTreeSet<String> = BTreeSet::new();
    if recipe.groups.is_empty() {
        for p in &parts {
            selected.insert((*p).to_owned());
        }
    } else {
        for group in &recipe.groups {
            let prefix = format!("{group}-");
            let mut matched = false;
            for &p in &parts {
                if p == group || p.starts_with(&prefix) {
                    selected.insert(p.to_owned());
                    matched = true;
                }
            }
            if !matched {
                return Err(StatusCode::BAD_REQUEST);
            }
        }
    }
    if selected.is_empty() {
        return Err(StatusCode::BAD_REQUEST);
    }

    let mut allowed_mix_targets: HashSet<String> = HashSet::new();
    let mut allowed_keys: HashSet<&str> = HashSet::new();
    for part in &selected {
        allowed_mix_targets.insert(part.clone());
        if let Some((head, _)) = part.split_once('-') {
            allowed_mix_targets.insert(head.to_owned());
        }
        for k in &rows[part].textures {
            allowed_keys.insert(k.as_str());
        }
    }
    for (target, edition) in &recipe.mix {
        if !allowed_mix_targets.contains(target) || !is_valid_edition(edition) {
            return Err(StatusCode::BAD_REQUEST);
        }
    }
    for (key, edition) in &recipe.textures {
        if !allowed_keys.contains(key.as_str()) || !is_valid_edition(edition) {
            return Err(StatusCode::BAD_REQUEST);
        }
    }
    Ok(selected.into_iter().collect())
}

fn read_verified_pack(root: &Dir, edition: &str, row: &CatalogPackRow) -> Result<Vec<u8>> {
    let rel = format!("editions/{edition}/packs/{}", row.file);
    let mut file = open(root, &rel)?;
    let mut data = Vec::new();
    file.read_to_end(&mut data).map_err(status)?;
    if data.len() as u64 != row.bytes || sha256_hex(&data) != row.sha256 {
        return Err(StatusCode::BAD_REQUEST);
    }
    let mut archive = ZipArchive::new(Cursor::new(&data)).map_err(|_| StatusCode::BAD_REQUEST)?;
    let mut mod_toml = String::new();
    archive.by_name("mod.toml").map_err(|_| StatusCode::BAD_REQUEST)?.read_to_string(&mut mod_toml).map_err(|_| StatusCode::BAD_REQUEST)?;
    let parsed: toml::Value = toml::from_str(&mod_toml).map_err(|_| StatusCode::BAD_REQUEST)?;
    let has_profile = parsed.get("profile").is_some();
    if has_profile == !row.textures.is_empty() {
        return Err(StatusCode::BAD_REQUEST);
    }
    Ok(data)
}

fn open_addon(root: &Dir, addon: &str) -> Result<std::fs::File> {
    component(addon)?;
    match open(root, &format!("addons/{addon}.zip")) {
        Err(StatusCode::NOT_FOUND) => open(root, &format!("addons/{addon}.pk4")),
        other => other,
    }
}

fn canonical_zip_name(file: &str) -> String {
    file.strip_suffix(".pk4").map_or_else(|| file.to_owned(), |stem| format!("{stem}.zip"))
}

fn write_zip_bytes(entries: &BTreeMap<String, Vec<u8>>) -> Result<Vec<u8>> {
    if entries.len() > MAX_PACK_MEMBERS {
        return Err(StatusCode::BAD_REQUEST);
    }
    let total: usize = entries.values().map(Vec::len).sum();
    if total > MAX_PACK_BYTES {
        return Err(StatusCode::BAD_REQUEST);
    }
    let mut cursor = Cursor::new(Vec::new());
    {
        let mut zip = ZipWriter::new(&mut cursor);
        let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
        for (name, payload) in entries {
            zip.start_file(name, opts).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
            zip.write_all(payload).map_err(status)?;
        }
        zip.finish().map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    }
    Ok(cursor.into_inner())
}

fn combine_zip(primary_file: &str, sources: &[(String, Vec<u8>, HashSet<String>)]) -> Result<Vec<u8>> {
    let mut entries: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    for (file_name, raw, keys) in sources {
        let mut archive = ZipArchive::new(Cursor::new(raw)).map_err(|_| StatusCode::BAD_REQUEST)?;
        for idx in 0..archive.len() {
            let mut item = archive.by_index(idx).map_err(|_| StatusCode::BAD_REQUEST)?;
            let name = item.name().map_err(|_| StatusCode::BAD_REQUEST)?.into_owned();
            if name == "mod.toml" {
                if file_name == primary_file {
                    let mut buf = Vec::new();
                    item.read_to_end(&mut buf).map_err(status)?;
                    entries.insert(name, buf);
                }
                continue;
            }
            let stem = Path::new(&name).file_stem().and_then(|s| s.to_str()).unwrap_or("");
            if keys.contains(stem) {
                let mut buf = Vec::new();
                item.read_to_end(&mut buf).map_err(status)?;
                entries.insert(name, buf);
            }
        }
    }
    write_zip_bytes(&entries)
}

fn build_mix_zip(root: &Dir, recipe: &MixRecipe, recipe_json: &Value) -> Result<Vec<u8>> {
    if recipe.version != 1 || !is_valid_edition(&recipe.edition) {
        return Err(StatusCode::BAD_REQUEST);
    }
    let quality = profile_quality(&recipe.profile).ok_or(StatusCode::BAD_REQUEST)?;
    let base = recipe.edition.as_str();
    let base_rows = load_catalog(root, base)?;
    let parts = select_parts(recipe, &base_rows)?;

    let mut catalogs: HashMap<String, BTreeMap<String, CatalogPackRow>> = HashMap::new();
    catalogs.insert(base.to_owned(), base_rows.clone());

    let mut ensure_source = |edition: &str, part: &str| -> Result<(CatalogPackRow, Vec<u8>)> {
        if !catalogs.contains_key(edition) {
            catalogs.insert(edition.to_owned(), load_catalog(root, edition)?);
        }
        let row = catalogs[edition].get(part).ok_or(StatusCode::BAD_REQUEST)?.clone();
        let expected: HashSet<&str> = base_rows[part].textures.iter().map(String::as_str).collect();
        let actual: HashSet<&str> = row.textures.iter().map(String::as_str).collect();
        if expected != actual {
            return Err(StatusCode::BAD_REQUEST);
        }
        let bytes = read_verified_pack(root, edition, &row)?;
        Ok((row, bytes))
    };

    let mut staged: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    let (prof_row, prof_bytes) = ensure_source(base, &recipe.profile)?;
    staged.insert(format!("mods/{}", canonical_zip_name(&prof_row.file)), prof_bytes);

    for part in &parts {
        let row = &base_rows[part];
        let part_head = part.split_once('-').map_or(part.as_str(), |(h, _)| h);
        let part_edition = recipe.mix.get(part).or_else(|| recipe.mix.get(part_head)).map_or(base, String::as_str);

        let mut choices: BTreeMap<String, HashSet<String>> = BTreeMap::new();
        for key in &row.textures {
            let chosen = recipe.textures.get(key).map_or(part_edition, String::as_str);
            choices.entry(chosen.to_owned()).or_default().insert(key.clone());
        }
        if choices.len() == 1 {
            let only_ed = choices.keys().next().expect("non-empty").clone();
            let (src_row, src_bytes) = ensure_source(&only_ed, part)?;
            staged.insert(format!("mods/{}", canonical_zip_name(&src_row.file)), src_bytes);
        } else {
            choices.entry(part_edition.to_owned()).or_default();
            let mut sources = Vec::with_capacity(choices.len());
            let mut target_file = String::new();
            for (ed, keys) in choices {
                let (src_row, src_bytes) = ensure_source(&ed, part)?;
                if ed == part_edition {
                    target_file = src_row.file.clone();
                }
                sources.push((src_row.file, src_bytes, keys));
            }
            if target_file.is_empty() {
                return Err(StatusCode::BAD_REQUEST);
            }
            let combined = combine_zip(&target_file, &sources)?;
            staged.insert(format!("mods/{}", canonical_zip_name(&target_file)), combined);
        }
    }

    for addon in &recipe.addons {
        let mut f = open_addon(root, addon)?;
        let mut buf = Vec::new();
        f.read_to_end(&mut buf).map_err(status)?;
        staged.insert(format!("mods/{addon}.zip"), buf);
    }

    let mounts: Vec<String> = staged.keys().filter_map(|k| Path::new(k).file_stem().and_then(|s| s.to_str())).map(|stem| format!("--mod {stem}")).collect();
    let mut display = format!("--internal-res 4 --set video.texture_scale=4x --set video.texture_policy=all --set video.radiance_cascades={quality}");
    if quality != "off" {
        display.push_str(" --set video.light_intensity=55 --set video.light_reach=65");
    }
    let readme = format!(
        "Breath of Fire III Enhanced\n\nExtract this ZIP into its own folder. From that folder, run:\n\nbof3-enhanced --mods-dir mods {display} {} \"game.cue\"\n\nUse sha256sum -c SHA256SUMS.txt to verify extracted archives.\n",
        mounts.join(" ")
    );

    let mut cursor = Cursor::new(Vec::new());
    {
        let mut zip = ZipWriter::new(&mut cursor);
        let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
        zip.start_file("README.txt", opts).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        zip.write_all(readme.as_bytes()).map_err(status)?;

        let mut recipe_text = serde_json::to_string_pretty(recipe_json).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        recipe_text.push('\n');
        zip.start_file("recipe.json", opts).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        zip.write_all(recipe_text.as_bytes()).map_err(status)?;

        let mut checksums = String::new();
        for (name, bytes) in &staged {
            checksums.push_str(&format!("{}  {name}\n", sha256_hex(bytes)));
            zip.start_file(name, opts).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
            zip.write_all(bytes).map_err(status)?;
        }
        zip.start_file("SHA256SUMS.txt", opts).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        zip.write_all(checksums.as_bytes()).map_err(status)?;
        zip.finish().map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    }
    Ok(cursor.into_inner())
}

#[derive(Deserialize)]
struct BindingsIndex {
    version: u32,
    keys: Vec<String>,
    sets: Vec<BindingSet>,
}

#[derive(Deserialize)]
struct BindingSet {
    id: String,
    keys: Vec<usize>,
}

fn resolve_binding_keys(root: &Dir, identifier: &str) -> Result<BTreeSet<String>> {
    let valid_id = identifier.split_once(':').is_some_and(|(pfx, rest)| {
        !pfx.is_empty() && pfx.bytes().all(|b| b.is_ascii_lowercase()) && !rest.is_empty() && rest.len() <= 128 && rest.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'#' | b'-'))
    });
    if !valid_id {
        return Err(StatusCode::BAD_REQUEST);
    }
    let mut f = open(root, "bindings/index.json")?;
    let mut raw = String::new();
    f.read_to_string(&mut raw).map_err(status)?;
    let doc: BindingsIndex = serde_json::from_str(&raw).map_err(|_| StatusCode::BAD_REQUEST)?;
    if doc.version != 1 {
        return Err(StatusCode::BAD_REQUEST);
    }
    let matches: Vec<&BindingSet> = doc.sets.iter().filter(|s| s.id == identifier).collect();
    if matches.len() != 1 || matches[0].keys.is_empty() {
        return Err(StatusCode::BAD_REQUEST);
    }
    let mut out = BTreeSet::new();
    for &idx in &matches[0].keys {
        let key = doc.keys.get(idx).ok_or(StatusCode::BAD_REQUEST)?;
        if !is_valid_key(key) || !out.insert(key.clone()) {
            return Err(StatusCode::BAD_REQUEST);
        }
    }
    Ok(out)
}

type SubsetOwners = BTreeMap<String, BTreeMap<String, Vec<String>>>;
type DrawLayers = (String, String, BTreeMap<String, Vec<u8>>);

struct SubsetRequest {
    recipe: MixRecipe,
    identifier: String,
    wanted: BTreeSet<String>,
}

struct SubsetPacker {
    stem: String,
    stamp: String,
    part_num: usize,
    cur_size: usize,
    entries: BTreeMap<String, Vec<u8>>,
    sources: BTreeMap<String, String>,
    staged_packs: Vec<(String, Vec<u8>)>,
    keys_meta: Map<String, Value>,
    mounts: Vec<String>,
}

impl SubsetPacker {
    fn new(identifier: &str, portable_str: &str) -> Self {
        let stem: String = identifier.to_ascii_lowercase().chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect::<String>().trim_matches('-').chars().take(40).collect();
        let stamp = sha256_hex(format!("{identifier}{portable_str}").as_bytes())[..12].to_owned();
        Self { stem, stamp, part_num: 0, cur_size: 0, entries: BTreeMap::new(), sources: BTreeMap::new(), staged_packs: Vec::new(), keys_meta: Map::new(), mounts: Vec::new() }
    }

    fn flush(&mut self) -> Result<()> {
        if self.entries.is_empty() {
            return Ok(());
        }
        self.part_num += 1;
        let mod_id = format!("subset-{}-{}-{:03}", self.stem, self.stamp, self.part_num);
        let file_name = format!("{mod_id}.zip");
        let manifest = format!("api_version = 1\nid = \"{mod_id}\"\nname = \"Studio {} {}\"\ntextures = true\n", self.stem, self.part_num);
        self.entries.insert("mod.toml".to_owned(), manifest.into_bytes());
        let archive = write_zip_bytes(&self.entries)?;
        self.staged_packs.push((format!("mods/{file_name}"), archive));
        self.mounts.push(format!("--mod {mod_id}"));
        for (k, owner) in &self.sources {
            self.keys_meta.insert(k.clone(), json!({ "owner": owner, "pack": file_name }));
        }
        self.entries.clear();
        self.sources.clear();
        self.cur_size = 0;
        Ok(())
    }

    fn push(&mut self, key: String, owner: String, layers: BTreeMap<String, Vec<u8>>) -> Result<()> {
        let add_bytes: usize = layers.values().map(Vec::len).sum();
        if !self.entries.is_empty() && (self.entries.len() + layers.len() + 1 > MAX_PACK_MEMBERS || self.cur_size + add_bytes > SUBSET_PART_BYTES) {
            self.flush()?;
        }
        self.sources.insert(key, owner);
        self.entries.extend(layers);
        self.cur_size += add_bytes;
        Ok(())
    }
}

fn parse_subset_request(root: &Dir, payload: &Value) -> Result<SubsetRequest> {
    let Value::Object(obj) = payload else {
        return Err(StatusCode::BAD_REQUEST);
    };
    if obj.len() != 2 || !obj.contains_key("recipe") {
        return Err(StatusCode::BAD_REQUEST);
    }
    let recipe: MixRecipe = serde_json::from_value(obj["recipe"].clone()).map_err(|_| StatusCode::BAD_REQUEST)?;
    if recipe.version != 1 || !is_valid_edition(&recipe.edition) || profile_quality(&recipe.profile).is_none() {
        return Err(StatusCode::BAD_REQUEST);
    }
    let (identifier, wanted) = if let Some(id) = obj.get("id").and_then(Value::as_str) {
        (id.to_owned(), resolve_binding_keys(root, id)?)
    } else if let Some(arr) = obj.get("keys").and_then(Value::as_array) {
        let keys = parse_subset_keys(arr)?;
        let joined = keys.iter().cloned().collect::<Vec<_>>().join("\n");
        let digest = sha256_hex(joined.as_bytes());
        (format!("draws:{}", &digest[..16]), keys)
    } else {
        return Err(StatusCode::BAD_REQUEST);
    };
    Ok(SubsetRequest { recipe, identifier, wanted })
}

fn parse_subset_keys(arr: &[Value]) -> Result<BTreeSet<String>> {
    if arr.is_empty() {
        return Err(StatusCode::BAD_REQUEST);
    }
    let mut keys = BTreeSet::new();
    for item in arr {
        let k = item.as_str().ok_or(StatusCode::BAD_REQUEST)?;
        if !is_valid_key(k) || !keys.insert(k.to_owned()) {
            return Err(StatusCode::BAD_REQUEST);
        }
    }
    Ok(keys)
}

fn collect_subset_owners(req: &SubsetRequest, base_rows: &BTreeMap<String, CatalogPackRow>) -> Result<(SubsetOwners, Value)> {
    let base = req.recipe.edition.as_str();
    let parts = select_parts(&req.recipe, base_rows)?;
    let mut owners: SubsetOwners = BTreeMap::new();
    let mut selected: BTreeMap<String, String> = BTreeMap::new();
    for part in &parts {
        let part_head = part.split_once('-').map_or(part.as_str(), |(h, _)| h);
        let style = req.recipe.mix.get(part).or_else(|| req.recipe.mix.get(part_head)).map_or(base, String::as_str);
        for key in &base_rows[part].textures {
            if req.wanted.contains(key) {
                let ed = req.recipe.textures.get(key).map_or(style, String::as_str);
                owners.entry(ed.to_owned()).or_default().entry(part.clone()).or_default().push(key.clone());
                selected.insert(key.clone(), ed.to_owned());
            }
        }
    }
    if selected.len() != req.wanted.len() {
        return Err(StatusCode::BAD_REQUEST);
    }
    let groups_used: BTreeSet<String> = owners.values().flat_map(|m| m.keys().cloned()).collect();
    let tex_overrides: BTreeMap<String, String> = selected.iter().filter(|(_, e)| e.as_str() != base).map(|(k, e)| (k.clone(), e.clone())).collect();
    let portable = json!({
        "version": 1,
        "edition": base,
        "profile": req.recipe.profile,
        "groups": groups_used.into_iter().collect::<Vec<_>>(),
        "textures": tex_overrides,
    });
    Ok((owners, portable))
}

fn read_draw_layers(archive: &mut ZipArchive<Cursor<&Vec<u8>>>, key: &str) -> Result<BTreeMap<String, Vec<u8>>> {
    let mut layers = BTreeMap::new();
    let render_name = format!("media/render/{key}.png");
    let mut render_bytes = Vec::new();
    archive.by_name(&render_name).map_err(|_| StatusCode::BAD_REQUEST)?.read_to_end(&mut render_bytes).map_err(status)?;
    layers.insert(render_name, render_bytes);
    for layer in ["coverage", "brightmaps"] {
        let lname = format!("media/{layer}/{key}.png");
        if let Ok(mut entry) = archive.by_name(&lname) {
            let mut lbytes = Vec::new();
            entry.read_to_end(&mut lbytes).map_err(status)?;
            layers.insert(lname, lbytes);
        }
    }
    Ok(layers)
}

fn extract_subset_draws(root: &Dir, base: &str, base_rows: &BTreeMap<String, CatalogPackRow>, owners: &SubsetOwners) -> Result<Vec<DrawLayers>> {
    let mut draws = Vec::new();
    for (edition, ed_parts) in owners {
        let owned_table;
        let table = if edition == base {
            base_rows
        } else {
            owned_table = load_catalog(root, edition)?;
            &owned_table
        };
        for (part, keys) in ed_parts {
            let row = table.get(part).ok_or(StatusCode::BAD_REQUEST)?;
            let raw_pack = read_verified_pack(root, edition, row)?;
            let mut archive = ZipArchive::new(Cursor::new(&raw_pack)).map_err(|_| StatusCode::BAD_REQUEST)?;
            let mut sorted_keys = keys.clone();
            sorted_keys.sort();
            for key in sorted_keys {
                let layers = read_draw_layers(&mut archive, &key)?;
                draws.push((key, row.file.clone(), layers));
            }
        }
    }
    Ok(draws)
}

fn write_subset_bundle(identifier: &str, portable_str: &str, packer: &SubsetPacker) -> Result<Vec<u8>> {
    let selection_str = format!("{}\n", serde_json::to_string_pretty(&json!({ "version": 1, "id": identifier, "keys": packer.keys_meta })).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?);
    let readme = format!(
        "Breath of Fire III Enhanced\nSelection {identifier}\n{} draw keys across {} texture packs\n\nbof3-enhanced --mods-dir mods --internal-res 4 --set video.texture_scale=4x --set video.texture_policy=all {} \"game.cue\"\n",
        packer.keys_meta.len(),
        packer.mounts.len(),
        packer.mounts.join(" ")
    );
    let mut cursor = Cursor::new(Vec::new());
    {
        let mut zip = ZipWriter::new(&mut cursor);
        let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
        for (name, archive) in &packer.staged_packs {
            zip.start_file(name, opts).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
            zip.write_all(archive).map_err(status)?;
        }
        for (name, body) in [("selection.json", selection_str.as_bytes()), ("recipe.json", portable_str.as_bytes()), ("README.txt", readme.as_bytes())] {
            zip.start_file(name, opts).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
            zip.write_all(body).map_err(status)?;
        }
        zip.finish().map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    }
    Ok(cursor.into_inner())
}

fn build_subset_zip(root: &Dir, payload: &Value) -> Result<Vec<u8>> {
    let req = parse_subset_request(root, payload)?;
    let base_rows = load_catalog(root, &req.recipe.edition)?;
    let (owners, portable) = collect_subset_owners(&req, &base_rows)?;
    let draws = extract_subset_draws(root, &req.recipe.edition, &base_rows, &owners)?;
    let portable_str = format!("{}\n", serde_json::to_string_pretty(&portable).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?);
    let mut packer = SubsetPacker::new(&req.identifier, &portable_str);
    for (key, owner, layers) in draws {
        packer.push(key, owner, layers)?;
    }
    packer.flush()?;
    write_subset_bundle(&req.identifier, &portable_str, &packer)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct FieldMod {
    title: String,
    patch: FieldPatch,
    control_script: Option<String>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct FieldPatch {
    schema: u8,
    area: u16,
    edits: Vec<FieldEdit>,
}

#[derive(Deserialize, Serialize)]
#[serde(untagged, deny_unknown_fields)]
enum FieldEdit {
    Height { x: u16, z: u16, y: f64 },
    Placement { id: u32, x: f64, y: f64, z: f64, yaw: f64, scale: f64 },
    Vertex { id: u32, vertex: u32, local: [f64; 3] },
}

impl FieldEdit {
    // Match the native field commands. The mounted game checks map and mesh membership.
    fn valid(&self) -> bool {
        match *self {
            Self::Height { y, .. } => (-16.0..=15.875).contains(&y) && (y * 8.0).fract() == 0.0,
            Self::Placement { x, y, z, yaw, scale, .. } => x >= -0.5 && z >= -0.5 && (-128.0..=127.0).contains(&y) && yaw.abs() <= 360.0 && (0.125..=8.0).contains(&scale),
            Self::Vertex { local, .. } => local.iter().all(|v| v.abs() <= 128.0),
        }
    }
}

pub(crate) async fn field_mod(axum::Json(FieldMod { title, patch, control_script }): axum::Json<FieldMod>) -> Result<Response> {
    blocking(move || {
        let title = title.trim();
        if title.is_empty() || title.chars().any(char::is_control) || patch.schema != 1 || patch.area == u16::MAX || patch.edits.is_empty() || !patch.edits.iter().all(FieldEdit::valid) {
            return Err(StatusCode::BAD_REQUEST);
        }
        let digest = sha256_hex(title.as_bytes());
        let mut stem = title.split(|c: char| !c.is_ascii_alphanumeric()).filter(|part| !part.is_empty()).collect::<Vec<_>>().join("_").to_ascii_lowercase();
        stem.truncate(32);
        let id = format!("studio.area_{:03}_{}_{}", patch.area, stem.trim_end_matches('_'), &digest[..12]);
        let manifest = toml::to_string(&json!({"pack": {
            "format_version": 1, "id": id, "version": "1.0.0", "sdk_api_version": "1.0", "kind": "mod", "title": title,
        }}))
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        let edits = serde_json::to_vec(&patch).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        if edits.len() > MAX_FIELD_EDITS_BYTES {
            return Err(StatusCode::PAYLOAD_TOO_LARGE);
        }
        let mut entries = BTreeMap::from([("pack.toml".to_owned(), manifest.into_bytes()), ("field/edits.json".to_owned(), edits)]);
        if let Some(script) = control_script {
            if script.trim().is_empty() || script.contains('\0') {
                return Err(StatusCode::BAD_REQUEST);
            }
            entries.insert("scripts/control.luau".to_owned(), script.into_bytes());
        }
        Ok(zip_download(&format!("{id}.zip"), write_zip_bytes(&entries)?))
    })
    .await
}

fn zip_download(filename: &str, bytes: Vec<u8>) -> Response {
    let mut resp = (StatusCode::OK, [(header::CONTENT_TYPE, "application/zip"), (header::CONTENT_LENGTH, &bytes.len().to_string())], bytes).into_response();
    if let Ok(val) = HeaderValue::from_str(&format!("attachment; filename=\"{filename}\"")) {
        resp.headers_mut().insert(header::CONTENT_DISPOSITION, val);
    }
    resp
}

async fn run_mix_job<F>(state: ModpacksApp, body: Bytes, filename: &'static str, build: F) -> Result<Response>
where
    F: FnOnce(&Dir, Value) -> Result<Vec<u8>> + Send + 'static,
{
    let _permit = state.cook_slots.try_acquire().map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let payload: Value = serde_json::from_slice(&body).map_err(|_| StatusCode::BAD_REQUEST)?;
    let st = Arc::clone(&state);
    let zip_bytes = blocking(move || build(&st.root, payload)).await?;
    Ok(zip_download(filename, zip_bytes))
}

async fn post_mix(State(state): State<ModpacksApp>, body: Bytes) -> Result<Response> {
    run_mix_job(state, body, "bof3-mix.zip", |root, recipe_json| {
        let recipe: MixRecipe = serde_json::from_value(recipe_json.clone()).map_err(|_| StatusCode::BAD_REQUEST)?;
        build_mix_zip(root, &recipe, &recipe_json)
    })
    .await
}

async fn post_mix_subset(State(state): State<ModpacksApp>, body: Bytes) -> Result<Response> {
    run_mix_job(state, body, "bof3-subset.zip", |root, payload| build_subset_zip(root, &payload)).await
}
