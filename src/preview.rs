// SPDX-License-Identifier: LicenseRef-MITNC-1.0
//! Studio-only OpenBOF3 all-states preview catalog, state dispatcher, and engine switcher.
//!
//! Mounted exclusively on the authenticated Studio router (`/api/v1/studio/engine/*`) and
//! never on the read-only public preview listener.

use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use bof3_studio_core::engine_host::{ENGINE_STATE_DOMAINS, EngineHost, Kind as EngineHostKind, PlayMode};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{App, Result, assets, blocking, component, relative};

struct PreviewViewSpec {
    id: &'static str,
    label: &'static str,
    mode_name: &'static str,
    domains: &'static [&'static str],
    commands: &'static [&'static str],
    default_area: Option<u32>,
}

// Each view maps directly to commands implemented by OpenBOF3 DevBridge and EngineHost domains.
const PREVIEW_VIEWS: &[PreviewViewSpec] = &[
    PreviewViewSpec { id: "field", label: "Field", mode_name: "field", domains: &["camera", "atmosphere", "flags"], commands: &["warp", "scene", "camera", "lighting", "csm"], default_area: Some(0) },
    PreviewViewSpec { id: "battle", label: "Battle", mode_name: "battle", domains: &["battle", "encounters", "party", "camera"], commands: &["enter_battle", "boss", "party"], default_area: None },
    PreviewViewSpec {
        id: "spells",
        label: "Spells",
        mode_name: "battle",
        domains: &["battle", "scaling", "audio"],
        commands: &["spell_catalog", "spell_preview", "spell_sandbox"],
        default_area: None,
    },
    PreviewViewSpec { id: "camp", label: "Camp", mode_name: "camp", domains: &["party", "inventory", "audio"], commands: &["party", "give_item", "set_hp"], default_area: None },
    PreviewViewSpec { id: "dialogue", label: "Dialogue", mode_name: "dialogue", domains: &["dialogue", "flags", "locale"], commands: &["flag"], default_area: None },
    PreviewViewSpec { id: "fishing", label: "Fishing", mode_name: "field", domains: &["atmosphere", "camera", "audio"], commands: &["warp", "scene", "camera"], default_area: None },
    PreviewViewSpec { id: "fairy_village", label: "Fairy Village", mode_name: "field", domains: &["flags", "shop", "atmosphere"], commands: &["warp", "scene", "flag"], default_area: None },
    PreviewViewSpec { id: "dragon_forms", label: "Dragon Forms", mode_name: "battle", domains: &["scaling", "party", "battle"], commands: &["spell_sandbox", "party"], default_area: None },
    PreviewViewSpec {
        id: "shaders_mods",
        label: "Shaders & Mods",
        mode_name: "field",
        domains: &["atmosphere", "camera"],
        commands: &["lighting", "csm", "camera", "reload_asset"],
        default_area: None,
    },
    PreviewViewSpec { id: "menus_ui", label: "Menus & UI", mode_name: "title", domains: &["party", "shop", "locale", "audio"], commands: &["party", "snapshot"], default_area: None },
];

const CASTERS: &[&str] = &["ryu", "ryu_adult", "adult_ryu", "nina", "nina_adult", "adult_nina", "garr", "teepo", "rei", "momo", "peco", "whelp"];
const MAX_AREA_ID: u32 = 200;
const MAX_ENCOUNTER_ID: u32 = 4096;
const MAX_BOSS_ID: u32 = 35;
const MAX_SPELL_ID: u32 = 228;
const MAX_CAMERA_OFFSET_Y: i32 = 2048;

#[derive(Deserialize)]
pub(crate) struct SelectEngineRequest {
    engine: String,
}

#[derive(Deserialize)]
pub(crate) struct PreviewRequest {
    view: String,
    area_id: Option<u32>,
    encounter_id: Option<u32>,
    boss_id: Option<u32>,
    spell_id: Option<u32>,
    caster: Option<String>,
    camera_offset_y: Option<i32>,
    state_domain: Option<String>,
    state_patch: Option<Value>,
    reload_asset: Option<String>,
    mode: Option<String>,
    lighting: Option<bool>,
    ao: Option<bool>,
    reflections: Option<bool>,
    shadows: Option<bool>,
    debug_shadow: Option<bool>,
}

fn validate_preview_request(req: &PreviewRequest) -> Result<(&'static PreviewViewSpec, Option<PlayMode>)> {
    let view = PREVIEW_VIEWS.iter().find(|spec| spec.id == req.view).ok_or(StatusCode::BAD_REQUEST)?;
    if req.area_id.is_some_and(|id| id >= MAX_AREA_ID) {
        return Err(StatusCode::BAD_REQUEST);
    }
    if req.encounter_id.is_some_and(|id| id == 0 || id >= MAX_ENCOUNTER_ID) {
        return Err(StatusCode::BAD_REQUEST);
    }
    if req.boss_id.is_some_and(|id| id >= MAX_BOSS_ID) {
        return Err(StatusCode::BAD_REQUEST);
    }
    if req.spell_id.is_some_and(|id| id == 0 || id >= MAX_SPELL_ID) {
        return Err(StatusCode::BAD_REQUEST);
    }
    if req.caster.as_deref().is_some_and(|name| !CASTERS.contains(&name)) {
        return Err(StatusCode::BAD_REQUEST);
    }
    if req.camera_offset_y.is_some_and(|off| !(-MAX_CAMERA_OFFSET_Y..=MAX_CAMERA_OFFSET_Y).contains(&off)) {
        return Err(StatusCode::BAD_REQUEST);
    }
    if req.state_domain.as_deref().is_some_and(|domain| !ENGINE_STATE_DOMAINS.contains(&domain)) {
        return Err(StatusCode::BAD_REQUEST);
    }
    if req.state_patch.as_ref().is_some_and(|patch| !patch.is_object() || req.state_domain.is_none()) {
        return Err(StatusCode::BAD_REQUEST);
    }
    if let Some(path) = req.reload_asset.as_deref()
        && path != "*"
    {
        relative(path)?;
    }
    let mode = match req.mode.as_deref() {
        None => None,
        Some("play") => Some(PlayMode::Playing),
        Some("pause") => Some(PlayMode::Paused),
        Some("stop") => Some(PlayMode::Stopped),
        Some(_) => return Err(StatusCode::BAD_REQUEST),
    };
    Ok((view, mode))
}

fn on_off(flag: bool) -> &'static str {
    if flag { "on" } else { "off" }
}

fn run_dev_command(host: &mut (dyn EngineHost + Send), cmd: &str, applied: &mut Vec<String>) -> Result<()> {
    host.exec_command(cmd).map_err(|_| StatusCode::CONFLICT)?;
    applied.push(cmd.to_owned());
    Ok(())
}

fn apply_native_commands(host: &mut (dyn EngineHost + Send), view: &PreviewViewSpec, req: &PreviewRequest, applied: &mut Vec<String>) -> Result<()> {
    if let Some(area) = req.area_id.or(view.default_area) {
        run_dev_command(host, &format!("warp {area}"), applied)?;
    }
    if let Some(boss) = req.boss_id {
        run_dev_command(host, &format!("boss {boss}"), applied)?;
    } else if let Some(spell) = req.spell_id {
        let enc = req.encounter_id.unwrap_or(36);
        let cmd = match req.caster.as_deref() {
            Some(caster) => format!("spell_sandbox {caster} {spell} {enc}"),
            None => format!("spell_sandbox {spell} {enc}"),
        };
        run_dev_command(host, &cmd, applied)?;
    } else if let Some(enc) = req.encounter_id {
        run_dev_command(host, &format!("enter_battle {enc}"), applied)?;
    }
    if let Some(offset_y) = req.camera_offset_y {
        run_dev_command(host, &format!("camera offset_y {offset_y}"), applied)?;
    }
    if let Some(flag) = req.lighting {
        run_dev_command(host, &format!("lighting {}", on_off(flag)), applied)?;
    }
    if let Some(flag) = req.ao {
        run_dev_command(host, &format!("lighting ao {}", on_off(flag)), applied)?;
    }
    if let Some(flag) = req.reflections {
        run_dev_command(host, &format!("lighting reflections {}", on_off(flag)), applied)?;
    }
    if let Some(flag) = req.shadows {
        run_dev_command(host, &format!("csm shadows {}", on_off(flag)), applied)?;
    }
    if let Some(flag) = req.debug_shadow {
        run_dev_command(host, &format!("csm debug {}", on_off(flag)), applied)?;
    }
    Ok(())
}

fn build_scene_spec(view: &PreviewViewSpec, req: &PreviewRequest) -> Value {
    let mut spec = serde_json::Map::new();
    spec.insert("mode".into(), json!(view.mode_name));
    spec.insert("view".into(), json!(view.id));
    spec.insert("scene".into(), json!(req.area_id.map_or_else(|| view.id.to_owned(), |id| format!("area_{id:03}"))));
    if let Some(area) = req.area_id.or(view.default_area) {
        spec.insert("area_id".into(), json!(area));
    }
    if let Some(enc) = req.encounter_id {
        spec.insert("encounter_id".into(), json!(enc));
    }
    if let Some(boss) = req.boss_id {
        spec.insert("boss_id".into(), json!(boss));
    }
    if let Some(spell) = req.spell_id {
        spec.insert("spell_id".into(), json!(spell));
    }
    if let Some(caster) = req.caster.as_deref() {
        spec.insert("caster".into(), json!(caster));
    }
    Value::Object(spec)
}

fn apply_mock_overrides(host: &mut (dyn EngineHost + Send), view: &PreviewViewSpec, req: &PreviewRequest, applied: &mut Vec<String>) -> Result<()> {
    let spec = build_scene_spec(view, req);
    host.load_scene(&spec.to_string()).map_err(|_| StatusCode::CONFLICT)?;
    applied.push(format!("load_scene:{}", view.id));
    if let Some(offset_y) = req.camera_offset_y {
        let patch = json!({ "offset_y": offset_y }).to_string();
        host.set_state_json("camera", &patch).map_err(|_| StatusCode::CONFLICT)?;
        applied.push("state:camera".to_owned());
    }
    let mut atmo = serde_json::Map::new();
    for (key, value) in [("lighting", req.lighting), ("ao", req.ao), ("reflections", req.reflections), ("shadows", req.shadows), ("debug_shadow", req.debug_shadow)] {
        if let Some(flag) = value {
            atmo.insert(key.into(), json!(flag));
        }
    }
    if !atmo.is_empty() {
        host.set_state_json("atmosphere", &Value::Object(atmo).to_string()).map_err(|_| StatusCode::CONFLICT)?;
        applied.push("state:atmosphere".to_owned());
    }
    Ok(())
}

fn snapshot_domains(host: &(dyn EngineHost + Send), view: &PreviewViewSpec, extra: Option<&str>) -> Value {
    let mut out = serde_json::Map::new();
    for &domain in view.domains {
        if let Ok(raw) = host.get_state_json(domain)
            && let Ok(parsed) = serde_json::from_str::<Value>(&raw)
        {
            out.insert(domain.into(), parsed);
        }
    }
    if let Some(domain) = extra
        && !out.contains_key(domain)
        && let Ok(raw) = host.get_state_json(domain)
        && let Ok(parsed) = serde_json::from_str::<Value>(&raw)
    {
        out.insert(domain.into(), parsed);
    }
    Value::Object(out)
}

pub(crate) async fn views(State(app): State<App>) -> Result<Json<Value>> {
    let engines = assets::runnable_engines(&app)?;
    let active_engine = assets::active_engine_name(&app, false)?;
    let default_engine = app.config.default_engine.clone();
    let catalog: Vec<Value> = PREVIEW_VIEWS
        .iter()
        .map(|spec| {
            json!({
                "id": spec.id,
                "label": spec.label,
                "mode": spec.mode_name,
                "domains": spec.domains,
                "commands": spec.commands,
                "default_area": spec.default_area,
            })
        })
        .collect();
    let (engine_backend, native_editor, mode, metrics) = if let Some(studio) = app.studio.clone() {
        let read_only = app.config.read_only;
        blocking(move || {
            let host = studio.engine_host.lock().map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
            let kind = studio.engine_host_kind;
            let native = !read_only && kind == EngineHostKind::DynamicFfi;
            Ok((Some(kind.label()), native, Some(host.mode()), Some(host.poll_metrics())))
        })
        .await?
    } else {
        (None, false, None, None)
    };
    Ok(Json(json!({
        "views": catalog,
        "engines": engines.as_ref(),
        "active_engine": active_engine,
        "default_engine": default_engine,
        "engine_backend": engine_backend,
        "native_editor": native_editor,
        "mode": mode,
        "metrics": metrics,
        "state_domains": ENGINE_STATE_DOMAINS,
    })))
}

pub(crate) async fn select_engine(State(app): State<App>, Json(req): Json<SelectEngineRequest>) -> Result<Json<Value>> {
    component(&req.engine)?;
    let engines = assets::runnable_engines(&app)?;
    if !engines.iter().any(|name| name == &req.engine) {
        return Err(StatusCode::NOT_FOUND);
    }
    {
        let mut selected = app.studio_engine.write().map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        *selected = Some(req.engine.clone());
    }
    Ok(Json(json!({
        "ok": true,
        "engine": req.engine,
        "url": format!("/engines/{}/", req.engine),
        "latest": "/engines/latest/",
        "engines": engines.as_ref(),
    })))
}

pub(crate) async fn apply_preview(State(app): State<App>, Json(req): Json<PreviewRequest>) -> Result<Json<Value>> {
    let (view, mode_opt) = validate_preview_request(&req)?;
    let studio = app.studio.clone().ok_or(StatusCode::NOT_FOUND)?;
    blocking(move || {
        let mut host = studio.engine_host.lock().map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        let kind = studio.engine_host_kind;
        let mut applied = Vec::new();
        if kind == EngineHostKind::DynamicFfi {
            apply_native_commands(&mut **host, view, &req, &mut applied)?;
        } else {
            apply_mock_overrides(&mut **host, view, &req, &mut applied)?;
        }
        if let (Some(domain), Some(patch)) = (req.state_domain.as_deref(), req.state_patch.as_ref()) {
            host.set_state_json(domain, &patch.to_string()).map_err(|_| StatusCode::CONFLICT)?;
            applied.push(format!("state:{domain}"));
        }
        if let Some(asset_path) = req.reload_asset.as_deref() {
            host.reload_asset(asset_path).map_err(|_| StatusCode::CONFLICT)?;
            applied.push(format!("reload:{asset_path}"));
        }
        if let Some(mode) = mode_opt {
            host.set_mode(mode).map_err(|_| StatusCode::CONFLICT)?;
            applied.push(format!("mode:{}", mode.label().to_ascii_lowercase()));
        }
        studio.invalidate_frame_cache();
        let state = snapshot_domains(&**host, view, req.state_domain.as_deref());
        Ok(Json(json!({
            "ok": true,
            "view": view.id,
            "backend": kind.label(),
            "mode": host.mode(),
            "metrics": host.poll_metrics(),
            "applied": applied,
            "state": state,
        })))
    })
    .await
}
