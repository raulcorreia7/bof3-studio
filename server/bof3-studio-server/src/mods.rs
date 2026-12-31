//! Schema-1 Mod Store endpoints (`/api/v1/mods/{catalog,state,install}`) aligned with
//! `catalog.toml` + `mod_state.toml` and `bof3-studio-schema`.

use std::io::Read;
use std::path::Path;

use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use bof3_studio_schema::{ModCatalogDoc, ModCatalogPack, ModInstallRequest, ModStateDoc, ModStateEntry};
use cap_std::fs::Dir;
use serde_json::{Value, json};

use crate::{App, Result, assets, blocking, component, open, status};

fn read_text(root: &Dir, name: &str) -> Option<String> {
    let mut file = open(root, name).ok()?;
    let mut out = String::new();
    file.read_to_string(&mut out).ok()?;
    Some(out)
}

fn load_mod_state(root: &Dir) -> ModStateDoc {
    let Some(raw) = read_text(root, "mod_state.toml") else {
        return ModStateDoc::default();
    };
    toml::from_str::<ModStateDoc>(&raw).unwrap_or_default()
}

fn write_mod_state_atomic(mods_dir: &Path, state: &ModStateDoc) -> std::result::Result<(), StatusCode> {
    if state.schema != 1 {
        return Err(StatusCode::BAD_REQUEST);
    }
    for id in &state.load_order {
        component(id)?;
    }
    for entry in &state.entries {
        component(&entry.id)?;
    }
    let text = toml::to_string_pretty(state).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let tmp = mods_dir.join(format!(".mod_state.{}.tmp", uuid::Uuid::new_v4()));
    std::fs::write(&tmp, text).map_err(status)?;
    std::fs::rename(&tmp, mods_dir.join("mod_state.toml")).map_err(status)?;
    Ok(())
}

fn pack_installed(root: &Dir, pack: &ModCatalogPack) -> bool {
    let candidates = [pack.id.as_str(), pack.url.as_str()];
    for base in candidates {
        if base.is_empty() || component(base).is_err() {
            continue;
        }
        if root.metadata(base).is_ok() {
            return true;
        }
        for ext in [".pk4", ".zip"] {
            let file_name = format!("{base}{ext}");
            if root.metadata(&file_name).is_ok() {
                return true;
            }
        }
    }
    false
}

fn load_catalog_doc(root: &Dir) -> Result<ModCatalogDoc> {
    let mut doc = if let Some(raw) = read_text(root, "catalog.toml") {
        toml::from_str::<ModCatalogDoc>(&raw).map_err(|_| StatusCode::UNPROCESSABLE_ENTITY)?
    } else if let Some(raw) = read_text(root, "catalog.json") {
        serde_json::from_str::<ModCatalogDoc>(&raw).map_err(|_| StatusCode::UNPROCESSABLE_ENTITY)?
    } else {
        let mut packs = Vec::new();
        for entry in root.entries().map_err(status)? {
            let entry = entry.map_err(status)?;
            let Ok(name) = entry.file_name().into_string() else { continue };
            if component(&name).is_err() {
                continue;
            }
            let kind = entry.file_type().map_err(status)?;
            if kind.is_dir() || (kind.is_file() && assets::archive(&name)) {
                let bytes = if kind.is_file() { entry.metadata().map_err(status)?.len() } else { 0 };
                packs.push(ModCatalogPack {
                    id: name.clone(),
                    name: name.clone(),
                    version: "local".to_owned(),
                    category: "local".to_owned(),
                    url: name,
                    bytes,
                    installed: true,
                    ..ModCatalogPack::default()
                });
            }
        }
        packs.sort_unstable_by(|a, b| a.id.cmp(&b.id));
        ModCatalogDoc { schema: 1, version: 1, packs }
    };

    let state = load_mod_state(root);
    for pack in &mut doc.packs {
        pack.installed = pack_installed(root, pack);
        pack.enabled = state.entries.iter().find(|e| e.id == pack.id).map_or(pack.default_enabled, |e| e.enabled);
    }
    Ok(doc)
}

pub(crate) async fn catalog(State(app): State<App>) -> Result<Json<ModCatalogDoc>> {
    blocking(move || {
        let Some(root) = app.mods.as_ref() else {
            return Ok(Json(ModCatalogDoc { schema: 1, version: 1, packs: Vec::new() }));
        };
        Ok(Json(load_catalog_doc(root)?))
    })
    .await
}

pub(crate) async fn get_state(State(app): State<App>) -> Result<Json<ModStateDoc>> {
    blocking(move || {
        let Some(root) = app.mods.as_ref() else {
            return Ok(Json(ModStateDoc::default()));
        };
        Ok(Json(load_mod_state(root)))
    })
    .await
}

pub(crate) async fn set_state(State(app): State<App>, Json(next_state): Json<ModStateDoc>) -> Result<Json<ModStateDoc>> {
    blocking(move || {
        let mods_dir = app.config.mods_dir.as_deref().ok_or(StatusCode::NOT_FOUND)?;
        write_mod_state_atomic(mods_dir, &next_state)?;
        Ok(Json(next_state))
    })
    .await
}

pub(crate) async fn install(State(app): State<App>, Json(req): Json<ModInstallRequest>) -> Result<Json<Value>> {
    component(&req.id)?;
    blocking(move || {
        let root = app.mods.as_ref().ok_or(StatusCode::NOT_FOUND)?;
        let mods_dir = app.config.mods_dir.as_deref().ok_or(StatusCode::NOT_FOUND)?;
        let catalog = load_catalog_doc(root)?;
        let pack = catalog.packs.into_iter().find(|p| p.id == req.id).ok_or(StatusCode::NOT_FOUND)?;

        let mut state = load_mod_state(root);
        if !state.load_order.iter().any(|id| id == &req.id) {
            state.load_order.push(req.id.clone());
        }
        if let Some(slot) = state.entries.iter_mut().find(|e| e.id == req.id) {
            slot.enabled = req.enabled;
        } else {
            state.entries.push(ModStateEntry { id: req.id.clone(), enabled: req.enabled });
        }
        write_mod_state_atomic(mods_dir, &state)?;
        Ok(Json(json!({ "ok": true, "pack": pack, "state": state })))
    })
    .await
}
