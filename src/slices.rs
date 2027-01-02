// SPDX-License-Identifier: LicenseRef-MITNC-1.0
use std::collections::BTreeSet;
use std::fs::File;
use std::io::{BufReader, Seek};
use std::process::Stdio;
use std::time::Duration;

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::Response;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::process::Command;

use crate::{App, Result, Server, blocking, component, file_response, open, relative, status};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    #[serde(default)]
    ranges: Vec<Extent>,
    #[serde(default)]
    assets: BTreeSet<Asset>,
    state: Option<String>,
}

#[derive(Deserialize, Serialize, Eq, Ord, PartialEq, PartialOrd)]
#[serde(deny_unknown_fields)]
struct Asset {
    pack: String,
    path: String,
}

#[derive(Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum Extent {
    Bytes { offset: u64, length: u64 },
    Sectors { lba: u64, count: u64, sector_size: u64 },
}

#[derive(Serialize)]
struct Span {
    offset: u64,
    length: u64,
}

fn normalize(ranges: Vec<Extent>, disc_len: Option<u64>) -> Result<Vec<Span>> {
    let invalid = StatusCode::UNPROCESSABLE_ENTITY;
    let mut spans = Vec::new();
    for range in ranges {
        let (offset, length) = match range {
            Extent::Bytes { offset, length } => (offset, length),
            Extent::Sectors { lba, count, sector_size } => (lba.checked_mul(sector_size).ok_or(invalid)?, count.checked_mul(sector_size).ok_or(invalid)?),
        };
        let end = offset.checked_add(length).ok_or(invalid)?;
        if length == 0 || disc_len.is_some_and(|len| end > len) {
            return Err(invalid);
        }
        spans.push((offset, end));
    }

    // Merge overlaps and adjacency only. Gaps never become part of the transfer.
    spans.sort_unstable();
    let mut merged: Vec<Span> = Vec::new();
    for (offset, end) in spans {
        if let Some(last) = merged.last_mut()
            && offset <= last.offset + last.length
        {
            last.length = last.length.max(end - last.offset);
        } else {
            merged.push(Span { offset, length: end - offset });
        }
    }
    Ok(merged)
}

struct Slice {
    ranges: Vec<Span>,
    assets: BTreeSet<Asset>,
    state: Option<(String, File)>,
}

fn load(app: &Server, id: &str) -> Result<Slice> {
    component(id)?;
    let root = app.slices.as_ref().ok_or(StatusCode::NOT_FOUND)?;
    let dir = root.open_dir(id).map_err(status)?;
    let source = open(&dir, "manifest.json")?;
    let manifest: Manifest = serde_json::from_reader(BufReader::new(source)).map_err(|_| StatusCode::UNPROCESSABLE_ENTITY)?;
    for asset in &manifest.assets {
        component(&asset.pack)?;
        relative(&asset.path)?;
    }
    let ranges = normalize(manifest.ranges, app.disc.as_ref().map(|disc| disc.len))?;
    let state = match manifest.state {
        Some(name) => {
            component(&name)?;
            let file = open(&dir, &name)?;
            Some((name, file))
        }
        None => None,
    };
    Ok(Slice { ranges, assets: manifest.assets, state })
}

pub(crate) async fn manifest(State(app): State<App>, Path(id): Path<String>) -> Result<Json<Value>> {
    blocking(move || {
        let slice = load(&app, &id)?;
        let state = match slice.state {
            Some((name, file)) => Some(json!({"name": name, "size": file.metadata().map_err(status)?.len()})),
            None => None,
        };
        Ok(Json(json!({"id": id, "ranges": slice.ranges, "assets": slice.assets, "state": state})))
    })
    .await
}

pub(crate) async fn state(State(app): State<App>, Path(id): Path<String>) -> Result<Response> {
    blocking(move || {
        let (_, file) = load(&app, &id)?.state.ok_or(StatusCode::NOT_FOUND)?;
        file_response(file, "application/octet-stream")
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Capture {
    id: String,
}

pub(crate) async fn capture(State(app): State<App>, Json(request): Json<Capture>) -> Result<Response> {
    let config = &app.config;
    let binary = config.engine_bin.as_ref().ok_or(StatusCode::NOT_FOUND)?;
    let _slot = app.capture.try_acquire().map_err(|_| StatusCode::TOO_MANY_REQUESTS)?;
    let source = app.clone();
    let id = blocking(move || {
        if request.id.starts_with('-') {
            return Err(StatusCode::BAD_REQUEST);
        }
        load(&source, &request.id)?;
        Ok(request.id)
    })
    .await?;

    // Keep failed or incomplete captures out of the response and remove them on disconnect.
    let mut image = tempfile::tempfile().map_err(status)?;
    let mut command = Command::new(binary);
    command.args(["capture", "--slice", &id]);
    for (flag, path) in [("--slices-dir", &config.slices_dir), ("--disc", &config.disc), ("--mods-dir", &config.mods_dir)] {
        if let Some(path) = path {
            command.arg(flag).arg(path);
        }
    }
    command.kill_on_drop(true).stdin(Stdio::null()).stdout(image.try_clone().map_err(status)?);
    let result = tokio::time::timeout(Duration::from_secs(60), command.status()).await.map_err(|_| StatusCode::GATEWAY_TIMEOUT)?.map_err(|_| StatusCode::BAD_GATEWAY)?;
    if !result.success() || image.metadata().map_err(status)?.len() == 0 {
        return Err(StatusCode::BAD_GATEWAY);
    }
    image.rewind().map_err(status)?;
    file_response(image, "image/png")
}
