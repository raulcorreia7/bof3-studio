// SPDX-License-Identifier: LicenseRef-MITNC-1.0
use std::fs::{self, File};
use std::io::{Seek, SeekFrom, Write};

use axum::Router;
use axum::body::{Body, Bytes, to_bytes};
use axum::http::{Method, Request, StatusCode, header};
use axum::response::Response;
use bof3_studio_server::{Config, DualRouters, NativeEditor, dual_routers, router};
use serde_json::{Value, json};
use tempfile::tempdir;
use tower::ServiceExt;
use zip::{ZipWriter, write::SimpleFileOptions};

async fn send(app: &Router, request: Request<Body>) -> Response {
    let response = app.clone().oneshot(request).await.unwrap();
    let headers = response.headers();
    assert_eq!(headers["cross-origin-opener-policy"], "same-origin");
    assert_eq!(headers["cross-origin-embedder-policy"], "require-corp");
    assert_eq!(headers["cross-origin-resource-policy"], "same-origin");
    response
}

async fn get(app: &Router, uri: &str) -> Response {
    send(app, Request::get(uri).body(Body::empty()).unwrap()).await
}

async fn bytes(response: Response) -> Bytes {
    assert!(response.status().is_success());
    to_bytes(response.into_body(), 1024 * 1024).await.unwrap()
}

async fn json_body(app: &Router, uri: &str) -> Value {
    serde_json::from_slice(&bytes(get(app, uri).await).await).unwrap()
}

const DISC: &str = "/api/v1/disc/range";
const DISC_BIN: &str = "/api/v1/disc/bin";

async fn range(app: &Router, value: &str) -> Response {
    send(app, Request::get(DISC).header(header::RANGE, value).body(Body::empty()).unwrap()).await
}

async fn assert_disc_preconditions(app: &Router, tag: &axum::http::HeaderValue) {
    for uri in [DISC, DISC_BIN] {
        let head = send(app, Request::head(uri).body(Body::empty()).unwrap()).await;
        assert_eq!(head.status(), StatusCode::OK);
        assert_eq!(head.headers()[header::ACCEPT_RANGES], "bytes");
        assert_eq!(head.headers()[header::CONTENT_LENGTH], "262148");
        assert_eq!(head.headers()[header::ETAG], tag);
        assert!(!head.headers()[header::ETAG].to_str().unwrap().starts_with("W/"));

        let matched = Request::get(uri).header(header::RANGE, "bytes=262143-262146").header(header::IF_MATCH, tag).body(Body::empty()).unwrap();
        let response = send(app, matched).await;
        assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(response.headers()[header::CONTENT_RANGE], "bytes 262143-262146/262148");
        assert_eq!(response.headers()[header::ETAG], tag);
        assert_eq!(bytes(response).await, "bcde");

        for bad in ["\"stale\"", "W/\"stale\"", "bogus"] {
            let mismatch = Request::get(uri).header(header::RANGE, "bytes=262143-262146").header(header::IF_MATCH, bad).body(Body::empty()).unwrap();
            assert_eq!(send(app, mismatch).await.status(), StatusCode::PRECONDITION_FAILED);

            let stale_range = Request::get(uri).header(header::RANGE, "bytes=262143-262146").header(header::IF_RANGE, bad).body(Body::empty()).unwrap();
            assert_eq!(send(app, stale_range).await.status(), StatusCode::PRECONDITION_FAILED);
        }

        let matched_range = Request::get(uri).header(header::RANGE, "bytes=262143-262146").header(header::IF_RANGE, tag).body(Body::empty()).unwrap();
        let response = send(app, matched_range).await;
        assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(bytes(response).await, "bcde");
    }
}

#[tokio::test]
async fn disc_transfers_only_the_requested_span_and_revalidates() {
    let root = tempdir().unwrap();
    let path = root.path().join("disc");
    let mut image = File::create(&path).unwrap();
    image.seek(SeekFrom::Start(262142)).unwrap();
    image.write_all(b"abcdef").unwrap();
    let app =
        router(Config { disc: Some(path), sector_size: std::num::NonZeroU32::new(2048), serial: Some("TEST".into()), cue_text: Some("TRACK 01 MODE1/2048".into()), ..Config::default() }).unwrap();

    let response = range(&app, "bytes=262143-262146").await;
    assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
    let headers = response.headers();
    assert_eq!(headers[header::ACCEPT_RANGES], "bytes");
    assert_eq!(headers[header::CONTENT_RANGE], "bytes 262143-262146/262148");
    assert_eq!(headers[header::CONTENT_LENGTH], "4");
    let tag = headers[header::ETAG].clone();
    assert!(tag.as_bytes().starts_with(b"\"") && tag.as_bytes().ends_with(b"\""));
    assert_eq!(bytes(response).await, "bcde");
    assert_eq!(
        json_body(&app, "/api/v1/disc/info").await,
        json!({
            "total_bytes": 262148, "sector_size": 2048, "serial": "TEST", "cue_text": "TRACK 01 MODE1/2048", "etag": tag.to_str().unwrap()
        })
    );
    assert_eq!(bytes(range(&app, "bytes=-2").await).await, "ef");
    assert_eq!(bytes(range(&app, "bytes=262146-999999").await).await, "ef");

    let cached = Request::get(DISC).header(header::IF_NONE_MATCH, &tag).body(Body::empty()).unwrap();
    let response = send(&app, cached).await;
    assert_eq!(response.status(), StatusCode::NOT_MODIFIED);
    assert_eq!(response.headers()[header::ETAG], tag);
    assert!(to_bytes(response.into_body(), 0).await.unwrap().is_empty());

    assert_disc_preconditions(&app, &tag).await;

    assert_eq!(get(&app, DISC).await.status(), StatusCode::RANGE_NOT_SATISFIABLE);
    assert_eq!(get(&app, DISC_BIN).await.status(), StatusCode::RANGE_NOT_SATISFIABLE);
    for invalid in ["bytes=262148-", "bytes=0-1,4-5", "bytes=-0", "bytes=-", "bogus"] {
        let response = range(&app, invalid).await;
        assert_eq!(response.status(), StatusCode::RANGE_NOT_SATISFIABLE);
        assert_eq!(response.headers()[header::CONTENT_RANGE], "bytes */262148");
    }
    image.set_len(1).unwrap();
    assert_eq!(range(&app, "bytes=0-0").await.status(), StatusCode::CONFLICT);
    assert_eq!(send(&app, Request::get(DISC_BIN).header(header::RANGE, "bytes=0-0").body(Body::empty()).unwrap()).await.status(), StatusCode::CONFLICT);
}

#[tokio::test]
async fn concurrent_disc_range_requests_serve_exact_bytes_via_pread() {
    let root = tempdir().unwrap();
    let path = root.path().join("disc.bin");
    // 160 * 64 KiB = 10 MiB (> 128-block sharded SIEVE capacity to exercise concurrent misses, hits, and evictions).
    let total_len: usize = 160 * 64 * 1024;
    let payload: Vec<u8> = (0..total_len).map(|i| ((i * 31) ^ (i >> 9)) as u8).collect();
    fs::write(&path, &payload).unwrap();

    let app = router(Config { disc: Some(path), ..Config::default() }).unwrap();
    let mut tasks = tokio::task::JoinSet::new();
    for worker in 0..16usize {
        let app = app.clone();
        let expected = payload.clone();
        tasks.spawn(async move {
            for step in 0..24usize {
                let block = (worker * 11 + step * 7) % 158;
                let start = block * 64 * 1024 + (step * 4099) % (64 * 1024);
                let len = 96 * 1024 + (worker * 257);
                let end = (start + len - 1).min(expected.len() - 1);
                let header_val = format!("bytes={start}-{end}");
                let response = send(&app, Request::get(DISC).header(header::RANGE, header_val).body(Body::empty()).unwrap()).await;
                assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
                assert_eq!(response.headers()[header::CONTENT_RANGE], format!("bytes {start}-{end}/{}", expected.len()));
                let body = to_bytes(response.into_body(), len + 16).await.unwrap();
                assert_eq!(&body[..], &expected[start..=end]);
            }
        });
    }
    while let Some(joined) = tasks.join_next().await {
        joined.unwrap();
    }
}

#[tokio::test]
async fn slice_exposes_only_its_declared_ranges_assets_and_state() {
    let root = tempdir().unwrap();
    let scene = root.path().join("scene");
    fs::create_dir(&scene).unwrap();
    let asset = json!({"pack":"test.pk4", "path":"tiles/a"});
    let input = json!({
        "ranges":[{"lba":2,"sector_size":2352,"count":1},{"offset":4700,"length":10},{"offset":1,"length":3}],
        "assets":[asset,asset], "state":"entry.bof3snap"
    });
    let manifest = scene.join("manifest.json");
    fs::write(&manifest, input.to_string()).unwrap();
    fs::write(scene.join("entry.bof3snap"), b"state").unwrap();
    fs::write(scene.join("unrelated"), b"other").unwrap();
    let app = router(Config { slices_dir: Some(root.path().to_owned()), ..Config::default() }).unwrap();
    let uri = "/api/v1/slices/scene/manifest";
    assert_eq!(
        json_body(&app, uri).await,
        json!({
            "id":"scene","ranges":[{"offset":1,"length":3},{"offset":4700,"length":2356}],
            "assets":[asset], "state":{"name":"entry.bof3snap","size":5}
        })
    );
    assert_eq!(bytes(get(&app, "/api/v1/slices/scene/state").await).await, "state");
    fs::write(&manifest, "{}").unwrap();
    assert_eq!(get(&app, "/api/v1/slices/scene/state").await.status(), StatusCode::NOT_FOUND);
    fs::write(&manifest, r#"{"state":"../other"}"#).unwrap();
    assert_eq!(get(&app, uri).await.status(), StatusCode::BAD_REQUEST);
    fs::write(&manifest, r#"{"ranges":[{"lba":18446744073709551615,"count":1,"sector_size":2}]}"#).unwrap();
    assert_eq!(get(&app, uri).await.status(), StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn serves_individual_mod_entries_and_rejects_escaping_paths_and_links() {
    let root = tempdir().unwrap();
    let dir = root.path();
    fs::create_dir_all(dir.join("loose/ui")).unwrap();
    fs::write(dir.join("loose/ui/icon"), b"loose").unwrap();
    fs::write(dir.join("unlisted"), b"private").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink("../unlisted", dir.join("loose/link")).unwrap();

    let mut pack = ZipWriter::new(File::create(dir.join("test.pk4")).unwrap());
    let options = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
    pack.start_file("ui/icon", options).unwrap();
    let data: Vec<u8> = (0..300_000).map(|i| (i % 251) as u8).collect();
    pack.write_all(&data).unwrap();
    pack.start_file("stored", options.compression_method(zip::CompressionMethod::Stored)).unwrap();
    pack.write_all(b"stored").unwrap();
    pack.start_file("../unlisted", options).unwrap();
    pack.write_all(b"bad").unwrap();
    pack.add_symlink("link", "../unlisted", options).unwrap();
    pack.finish().unwrap();
    fs::copy(dir.join("test.pk4"), dir.join("test.zip")).unwrap();
    let app = router(Config { mods_dir: Some(dir.to_owned()), ..Config::default() }).unwrap();
    assert_eq!(json_body(&app, "/api/v1/mods/list").await, json!({"packs":["loose","test.pk4","test.zip"]}));
    assert_eq!(
        json_body(&app, "/api/v1/vfs/index").await,
        json!({"files":[
            {"path":"loose/ui/icon","size":5},
            {"path":"test.pk4/stored","size":6},{"path":"test.pk4/ui/icon","size":300000},
            {"path":"test.zip/stored","size":6},{"path":"test.zip/ui/icon","size":300000}
        ]})
    );
    for (path, range, expected) in [("vfs/test.zip/ui/icon", "bytes=131071-131074", &data[131071..131075]), ("mods/test.pk4/stored", "bytes=1-3", b"tor"), ("vfs/loose/ui/icon", "bytes=-3", b"ose")] {
        let request = Request::get(format!("/api/v1/{path}")).header(header::RANGE, range).body(Body::empty()).unwrap();
        let response = send(&app, request).await;
        assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(response.headers()[header::ACCEPT_RANGES], "bytes");
        assert_eq!(bytes(response).await, expected);
    }
    assert_eq!(get(&app, "/api/v1/vfs/test.zip/%2e%2e/unlisted").await.status(), StatusCode::BAD_REQUEST);
    for pack in ["test.pk4", "test.zip"] {
        let response = get(&app, &format!("/api/v1/mods/{pack}/ui/icon")).await;
        assert_eq!(response.headers()[header::CONTENT_LENGTH], "300000");
        assert_eq!(bytes(response).await, data);
    }
    assert_eq!(bytes(get(&app, "/api/v1/mods/loose/ui/icon").await).await, "loose");
    for path in ["test.zip/../unlisted", "test.pk4/%2e%2e%2Funlisted", "test.zip/link", "loose/..%5Cunlisted", "%2e%2e/unlisted", "loose/%2Fetc", "loose/C%3A/foo"] {
        let status = get(&app, &format!("/api/v1/mods/{path}")).await.status();
        assert!(matches!(status, StatusCode::BAD_REQUEST | StatusCode::FORBIDDEN), "{path} returned {status}");
    }
    #[cfg(unix)]
    assert_eq!(get(&app, "/api/v1/mods/loose/link").await.status(), StatusCode::FORBIDDEN);
    assert_eq!(bytes(get(&app, "/api/v1/vfs/file/loose/ui/icon").await).await, "loose");
    assert_eq!(get(&app, "/api/v1/vfs/unlisted").await.status(), StatusCode::NOT_FOUND);
    assert_eq!(get(&app, "/api/v1/vfs/file/unlisted").await.status(), StatusCode::NOT_FOUND);
}

async fn assert_vfs_emi_and_files(app: &Router, prefix: &str, emi_entry: &[u8]) {
    let full = get(app, &format!("{prefix}/emi/bin/test.emi/1")).await;
    assert_eq!(full.status(), StatusCode::OK);
    assert_eq!(full.headers()[header::CONTENT_LENGTH], "2048");
    assert_eq!(bytes(full).await, emi_entry);

    let slice = send(app, Request::get(format!("{prefix}/emi/bin/test.emi/1")).header(header::RANGE, "bytes=10-19").body(Body::empty()).unwrap()).await;
    assert_eq!(slice.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(slice.headers()[header::CONTENT_RANGE], "bytes 10-19/2048");
    assert_eq!(bytes(slice).await, &emi_entry[10..20]);

    assert_eq!(bytes(get(app, &format!("{prefix}/art/a%20b")).await).await, "hello!");
    assert_eq!(bytes(get(app, &format!("{prefix}/top.bin")).await).await, "topdata");
    let top_slice = send(app, Request::get(format!("{prefix}/top.bin")).header(header::RANGE, "bytes=3-6").body(Body::empty()).unwrap()).await;
    assert_eq!(top_slice.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(bytes(top_slice).await, "data");
}

async fn assert_vfs_archives_and_guards(app: &Router, prefix: &str) {
    assert_eq!(bytes(get(app, &format!("{prefix}/pack.pk4/ui/icon")).await).await, "pk4icon");
    let zip_slice = send(app, Request::get(format!("{prefix}/pack.pk4/stored")).header(header::RANGE, "bytes=1-3").body(Body::empty()).unwrap()).await;
    assert_eq!(zip_slice.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(bytes(zip_slice).await, "tor");

    assert_eq!(get(app, &format!("{prefix}/pack.pk4")).await.status(), StatusCode::NOT_FOUND);
    assert_eq!(get(app, &format!("{prefix}/%2e%2e/secret")).await.status(), StatusCode::BAD_REQUEST);
    assert_eq!(get(app, &format!("{prefix}/pack.pk4/%2e%2e/secret")).await.status(), StatusCode::BAD_REQUEST);
    #[cfg(unix)]
    {
        assert_eq!(get(app, &format!("{prefix}/escape")).await.status(), StatusCode::FORBIDDEN);
        assert_eq!(get(app, &format!("{prefix}/emi/escape")).await.status(), StatusCode::FORBIDDEN);
    }
}

async fn assert_vfs_prefixes(app: &Router, emi_entry: &[u8]) {
    for prefix in ["/api/v1/vfs", "/api/v1/vfs/file"] {
        assert_vfs_emi_and_files(app, prefix, emi_entry).await;
        assert_vfs_archives_and_guards(app, prefix).await;
    }
}

#[tokio::test]
async fn vfs_dir_serves_flat_directories_files_and_archives_on_both_routes() {
    let root = tempdir().unwrap();
    let outside = root.path().join("secret");
    fs::write(&outside, b"secret").unwrap();
    let vfs = root.path().join("vfs");
    fs::create_dir_all(vfs.join("emi/bin/test.emi")).unwrap();
    fs::create_dir_all(vfs.join("art")).unwrap();
    let emi_entry: Vec<u8> = (0..2048).map(|i| (i % 251) as u8).collect();
    fs::write(vfs.join("emi/bin/test.emi/1"), &emi_entry).unwrap();
    fs::write(vfs.join("art/a b"), b"hello!").unwrap();
    fs::write(vfs.join("top.bin"), b"topdata").unwrap();
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink("../secret", vfs.join("escape")).unwrap();
        std::os::unix::fs::symlink("../../secret", vfs.join("emi/escape")).unwrap();
    }

    let mut pack = ZipWriter::new(File::create(vfs.join("pack.pk4")).unwrap());
    let options = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
    pack.start_file("ui/icon", options).unwrap();
    pack.write_all(b"pk4icon").unwrap();
    pack.start_file("stored", options.compression_method(zip::CompressionMethod::Stored)).unwrap();
    pack.write_all(b"stored").unwrap();
    pack.start_file("../secret", options).unwrap();
    pack.write_all(b"bad").unwrap();
    pack.finish().unwrap();

    let app = router(Config { vfs_dir: Some(vfs), ..Config::default() }).unwrap();
    assert_eq!(
        json_body(&app, "/api/v1/vfs/index").await,
        json!({"files":[
            {"path":"art/a b","size":6},
            {"path":"emi/bin/test.emi/1","size":2048},
            {"path":"pack.pk4/stored","size":6},
            {"path":"pack.pk4/ui/icon","size":7},
            {"path":"top.bin","size":7}
        ]})
    );

    for uri in ["/api/v1/vfs/index", "/api/v1/vfs/top.bin", "/api/v1/vfs/file/pack.pk4/ui/icon"] {
        for encoding in ["gzip", "zstd"] {
            let request = Request::get(uri).header(header::ACCEPT_ENCODING, encoding).body(Body::empty()).unwrap();
            let response = send(&app, request).await;
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(response.headers()[header::CONTENT_ENCODING], encoding);
            assert_eq!(response.headers()[header::VARY], "accept-encoding");
            assert!(!response.headers().contains_key(header::CONTENT_LENGTH));
            assert!(!bytes(response).await.is_empty());
        }
    }
    let partial = Request::get("/api/v1/vfs/top.bin").header(header::RANGE, "bytes=1-3").header(header::ACCEPT_ENCODING, "zstd, gzip").body(Body::empty()).unwrap();
    let response = send(&app, partial).await;
    assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
    assert!(!response.headers().contains_key(header::CONTENT_ENCODING));
    assert_eq!(response.headers()[header::CONTENT_RANGE], "bytes 1-3/7");
    assert_eq!(bytes(response).await, "opd");

    assert_vfs_prefixes(&app, &emi_entry).await;
}

async fn assert_mp4_range_and_no_reencode(app: &Router) {
    let uri = "/bof3-previews/clip.mp4";
    let head = send(app, Request::head(uri).body(Body::empty()).unwrap()).await;
    assert_eq!(head.headers()[header::CONTENT_LENGTH], "10");
    assert_eq!(head.headers()[header::ACCEPT_RANGES], "bytes");
    assert_eq!(head.headers()[header::CACHE_CONTROL], "public, no-cache");
    let tag = head.headers()[header::ETAG].clone();
    assert!(bytes(head).await.is_empty());
    let partial = Request::get(uri).header(header::RANGE, "bytes=3-5").header(header::IF_RANGE, tag).header(header::ACCEPT_ENCODING, "zstd").body(Body::empty()).unwrap();
    let response = send(app, partial).await;
    assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(response.headers()[header::CONTENT_RANGE], "bytes 3-5/10");
    assert!(!response.headers().contains_key(header::CONTENT_ENCODING));
    assert_eq!(bytes(response).await, "345");
    let whole = send(app, Request::get(uri).header(header::ACCEPT_ENCODING, "gzip").body(Body::empty()).unwrap()).await;
    assert!(!whole.headers().contains_key(header::CONTENT_ENCODING));
}

async fn assert_preview_and_wasm_caching(app: &Router) {
    let shader = "/engines/latest/present.frag.wgsl";
    assert_eq!(get(app, shader).await.headers()[header::CONTENT_TYPE], "text/wgsl; charset=utf-8");
    for uri in ["/", "/bof3-previews/", "/engines/engine.wasm", shader, "/bof3-previews/assets/app-abc123.js", "/engines/bof3-enhanced/assets/app-abc123.js"] {
        let response = send(app, Request::get(uri).header(header::ACCEPT_ENCODING, "gzip").body(Body::empty()).unwrap()).await;
        assert_eq!(response.headers()[header::CONTENT_ENCODING], "gzip");
        assert_eq!(response.headers()[header::VARY], "accept-encoding");
        assert_eq!(response.headers()[header::CACHE_CONTROL], if uri.contains("/assets/") { "public, max-age=31536000, immutable" } else { "public, no-cache" });
        let tag = &response.headers()[header::ETAG];
        let cached = Request::get(uri).header(header::IF_NONE_MATCH, tag).header(header::ACCEPT_ENCODING, "gzip").body(Body::empty()).unwrap();
        assert_eq!(send(app, cached).await.status(), StatusCode::NOT_MODIFIED);
        assert_ne!(get(app, uri).await.headers()[header::ETAG], tag);
    }
    assert_mp4_range_and_no_reencode(app).await;
}

#[tokio::test]
async fn preview_and_wasm_share_an_origin_without_a_disc() {
    let root = tempdir().unwrap();
    fs::write(root.path().join("index.html"), b"preview").unwrap();
    fs::write(root.path().join("clip.mp4"), b"0123456789").unwrap();
    let assets_dir = root.path().join("assets");
    fs::create_dir(&assets_dir).unwrap();
    fs::write(assets_dir.join("app-abc123.js"), b"console.log(1);").unwrap();
    let engines = root.path().join("build");
    fs::create_dir_all(engines.join("bof3-enhanced/assets")).unwrap();
    fs::write(engines.join("engine.wasm"), b"wasm").unwrap();
    fs::write(engines.join("bof3-enhanced/index.html"), b"<!doctype html><title>Engine</title>").unwrap();
    fs::write(engines.join("bof3-enhanced/present.frag.wgsl"), b"@fragment fn main() {}").unwrap();
    fs::write(engines.join("bof3-enhanced/assets/app-abc123.js"), b"export const v = 1;").unwrap();
    let app = router(Config { previews_dir: Some(root.path().to_owned()), engine_dir: Some(engines), ..Config::default() }).unwrap();
    assert_eq!(
        json_body(&app, "/api/v1/health").await,
        json!({"ok":true,"disc":false,"capture":false,"studio":false,"slices":false,"mods":false,"default_engine":"bof3-enhanced","engine_url":"/engines/latest/"})
    );
    let slices_dir = root.path().join("slices");
    fs::create_dir_all(&slices_dir).unwrap();
    let app_with_slices = router(Config { slices_dir: Some(slices_dir), ..Config::default() }).unwrap();
    assert_eq!(json_body(&app_with_slices, "/api/v1/health").await["slices"], true);
    assert_eq!(get(&app, DISC).await.status(), StatusCode::NOT_FOUND);
    assert_eq!(get(&app, "/api/v1/disc/info").await.status(), StatusCode::NOT_FOUND);
    assert_eq!(bytes(get(&app, "/").await).await, "preview");
    // Bare engine.wasm must be excluded from runnable engine directory listing.
    assert_eq!(
        json_body(&app, "/api/v1/engines").await,
        json!({"engines":["bof3-enhanced"],"default":"bof3-enhanced","latest":"/engines/latest/","entries":[{"id":"bof3-enhanced","label":"bof3-enhanced","url":"/engines/bof3-enhanced/","latest":true}]})
    );
    let wasm = get(&app, "/engines/engine.wasm").await;
    assert_eq!(wasm.headers()[header::CONTENT_TYPE], "application/wasm");
    assert_eq!(bytes(wasm).await, "wasm");
    assert_preview_and_wasm_caching(&app).await;
}

#[tokio::test]
async fn private_previews_require_direct_file_paths_and_disable_caching() {
    let root = tempdir().unwrap();
    let token_dir = root.path().join("tok-a1b2c3");
    fs::create_dir(&token_dir).unwrap();
    fs::write(token_dir.join("review.mp4"), b"0123456789").unwrap();
    let app = router(Config { private_dir: Some(root.path().to_owned()), ..Config::default() }).unwrap();

    assert_eq!(get(&app, "/bof3-previews/private").await.status(), StatusCode::NOT_FOUND);
    assert_eq!(get(&app, "/bof3-previews/private/").await.status(), StatusCode::NOT_FOUND);
    assert_eq!(get(&app, "/bof3-previews/private/tok-a1b2c3").await.status(), StatusCode::NOT_FOUND);
    assert_eq!(get(&app, "/bof3-previews/private/%2e%2e/secret").await.status(), StatusCode::BAD_REQUEST);
    assert_eq!(json_body(&app, "/api/v1/vfs/index").await, json!({"files":[]}));

    let uri = "/bof3-previews/private/tok-a1b2c3/review.mp4";
    let head = send(&app, Request::head(uri).body(Body::empty()).unwrap()).await;
    assert_eq!(head.status(), StatusCode::OK);
    assert_eq!(head.headers()[header::CONTENT_LENGTH], "10");
    assert_eq!(head.headers()[header::ACCEPT_RANGES], "bytes");
    assert_eq!(head.headers()[header::CACHE_CONTROL], "private, no-store");
    assert!(bytes(head).await.is_empty());

    let whole = get(&app, uri).await;
    assert_eq!(whole.status(), StatusCode::OK);
    assert_eq!(whole.headers()[header::CACHE_CONTROL], "private, no-store");
    assert_eq!(bytes(whole).await, "0123456789");

    let partial = send(&app, Request::get(uri).header(header::RANGE, "bytes=2-5").body(Body::empty()).unwrap()).await;
    assert_eq!(partial.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(partial.headers()[header::CONTENT_RANGE], "bytes 2-5/10");
    assert_eq!(partial.headers()[header::ACCEPT_RANGES], "bytes");
    assert_eq!(partial.headers()[header::CACHE_CONTROL], "private, no-store");
    assert_eq!(bytes(partial).await, "2345");
}

#[cfg(unix)]
#[tokio::test]
async fn capture_passes_only_the_configured_inputs_and_a_known_slice() {
    use std::os::unix::fs::PermissionsExt;

    let root = tempdir().unwrap();
    let dir = root.path();
    fs::create_dir(dir.join("scene")).unwrap();
    fs::write(dir.join("scene/manifest.json"), "{}").unwrap();
    let engine = dir.join("engine");
    fs::write(
        &engine,
        r#"#!/bin/sh
[ "$#" = 5 ] && [ "$1" = capture ] && [ "$2" = --slice ] && [ "$3" = scene ] && [ "$4" = --slices-dir ] && [ -f "$5/$3/manifest.json" ] || exit 1
printf 'image'
"#,
    )
    .unwrap();
    fs::set_permissions(&engine, fs::Permissions::from_mode(0o700)).unwrap();

    let app = router(Config { engine_bin: Some(engine), slices_dir: Some(dir.to_owned()), ..Config::default() }).unwrap();
    let post = |id| Request::post("/api/v1/capture").header(header::CONTENT_TYPE, "application/json").body(Body::from(json!({"id": id}).to_string())).unwrap();
    assert_eq!(send(&app, post("../scene")).await.status(), StatusCode::BAD_REQUEST);
    assert_eq!(send(&app, post("absent")).await.status(), StatusCode::NOT_FOUND);
    let response = send(&app, post("scene")).await;
    assert_eq!(response.headers()[header::CONTENT_TYPE], "image/png");
    assert_eq!(bytes(response).await, "image");
}

#[tokio::test]
async fn plain_http_lan_omits_coop_and_coep_while_loopback_and_https_keep_them() {
    let app = router(Config::default()).unwrap();

    for (host, extra) in [
        ("localhost:8765", None),
        ("127.0.0.1:8765", None),
        ("[::1]:8765", None),
        ("192.168.100.30:8765", Some(("x-forwarded-proto", "https"))),
        ("studio.tailnet.ts.net", Some(("forwarded", "proto=https;host=studio.tailnet.ts.net"))),
    ] {
        let mut req = Request::get("/api/v1/health").header(header::HOST, host);
        if let Some((name, val)) = extra {
            req = req.header(name, val);
        }
        let response = app.clone().oneshot(req.body(Body::empty()).unwrap()).await.unwrap();
        let headers = response.headers();
        assert_eq!(headers["cross-origin-opener-policy"], "same-origin", "host={host}");
        assert_eq!(headers["cross-origin-embedder-policy"], "require-corp", "host={host}");
        assert_eq!(headers["cross-origin-resource-policy"], "same-origin", "host={host}");
        assert_eq!(headers[header::X_CONTENT_TYPE_OPTIONS], "nosniff", "host={host}");
    }

    for host in ["192.168.100.30:8765", "100.64.0.10:8765"] {
        let req = Request::get("/api/v1/health").header(header::HOST, host).body(Body::empty()).unwrap();
        let response = app.clone().oneshot(req).await.unwrap();
        let headers = response.headers();
        assert!(!headers.contains_key("cross-origin-opener-policy"), "host={host}");
        assert!(!headers.contains_key("cross-origin-embedder-policy"), "host={host}");
        assert_eq!(headers["cross-origin-resource-policy"], "cross-origin", "host={host}");
        assert_eq!(headers[header::X_CONTENT_TYPE_OPTIONS], "nosniff", "host={host}");
    }
}

async fn assert_latest_engine_responses(app: &Router) {
    let latest_redirect = send(app, Request::get("/engines/latest?embed=studio").body(Body::empty()).unwrap()).await;
    assert_eq!(latest_redirect.status(), StatusCode::TEMPORARY_REDIRECT);
    assert_eq!(latest_redirect.headers()[header::LOCATION], "/engines/latest/?embed=studio");

    let latest_index = send(app, Request::get("/engines/latest/?embed=studio").body(Body::empty()).unwrap()).await;
    assert_eq!(latest_index.status(), StatusCode::OK);
    assert_eq!(latest_index.headers()["cross-origin-opener-policy"], "same-origin");
    assert_eq!(latest_index.headers()["cross-origin-embedder-policy"], "require-corp");
    assert_eq!(bytes(latest_index).await, "<!doctype html><title>BOF3</title>");

    let latest_wasm = send(app, Request::get("/engines/latest/bof3-enhanced.wasm").body(Body::empty()).unwrap()).await;
    assert_eq!(latest_wasm.status(), StatusCode::OK);
    assert_eq!(latest_wasm.headers()[header::CONTENT_TYPE], "application/wasm");
    assert_eq!(bytes(latest_wasm).await, b"\0asm\x01\0\0\0".as_slice());
}

async fn assert_latest_engine_alias(app: &Router, engine_root: &std::path::Path) {
    let health_v1 = send(app, Request::get("/api/v1/health").body(Body::empty()).unwrap()).await;
    assert_eq!(health_v1.status(), StatusCode::OK);
    let health_json: serde_json::Value = serde_json::from_slice(&bytes(health_v1).await).unwrap();
    assert_eq!(health_json["default_engine"], "bof3-enhanced");
    assert_eq!(health_json["engine_url"], "/engines/latest/");

    let engines_res = send(app, Request::get("/api/v1/engines").body(Body::empty()).unwrap()).await;
    assert_eq!(engines_res.status(), StatusCode::OK);
    let engines_json: serde_json::Value = serde_json::from_slice(&bytes(engines_res).await).unwrap();
    assert_eq!(engines_json["engines"], json!(["bof3-enhanced"]));
    assert_eq!(engines_json["default"], "bof3-enhanced");
    assert_eq!(engines_json["latest"], "/engines/latest/");
    assert_eq!(engines_json["entries"][0]["latest"], true);

    assert_latest_engine_responses(app).await;

    let alt_dir = engine_root.join("openbof3");
    fs::create_dir(&alt_dir).unwrap();
    fs::write(alt_dir.join("index.html"), "<!doctype html><title>OpenBOF3</title>").unwrap();
    let custom_app = router(Config { engine_dir: Some(engine_root.to_owned()), default_engine: Some("openbof3".to_owned()), ..Config::default() }).unwrap();
    let custom_latest = send(&custom_app, Request::get("/engines/latest/").body(Body::empty()).unwrap()).await;
    assert_eq!(custom_latest.status(), StatusCode::OK);
    assert_eq!(bytes(custom_latest).await, "<!doctype html><title>OpenBOF3</title>");
}

#[tokio::test]
async fn engine_directory_redirects_and_serves_index_and_health_alias() {
    let root = tempdir().unwrap();
    let engine_dir = root.path().join("bof3-enhanced");
    fs::create_dir(&engine_dir).unwrap();
    fs::write(engine_dir.join("index.html"), "<!doctype html><title>BOF3</title>").unwrap();
    fs::write(engine_dir.join("bof3-enhanced.wasm"), b"\0asm\x01\0\0\0").unwrap();

    let app = router(Config { engine_dir: Some(root.path().to_owned()), ..Config::default() }).unwrap();

    let health = send(&app, Request::get("/health").body(Body::empty()).unwrap()).await;
    assert_eq!(health.status(), StatusCode::OK);
    assert_eq!(serde_json::from_slice::<serde_json::Value>(&bytes(health).await).unwrap()["ok"], true);

    let redirect = send(&app, Request::get("/engines/bof3-enhanced").body(Body::empty()).unwrap()).await;
    assert_eq!(redirect.status(), StatusCode::TEMPORARY_REDIRECT);
    assert_eq!(redirect.headers()[header::LOCATION], "/engines/bof3-enhanced/");

    let redirect_q = send(&app, Request::get("/engines/bof3-enhanced?embed=studio").body(Body::empty()).unwrap()).await;
    assert_eq!(redirect_q.status(), StatusCode::TEMPORARY_REDIRECT);
    assert_eq!(redirect_q.headers()[header::LOCATION], "/engines/bof3-enhanced/?embed=studio");

    let index = send(&app, Request::get("/engines/bof3-enhanced/?embed=studio").body(Body::empty()).unwrap()).await;
    assert_eq!(index.status(), StatusCode::OK);
    assert!(index.headers()[header::CONTENT_TYPE].to_str().unwrap().starts_with("text/html"));
    assert_eq!(index.headers()["cross-origin-opener-policy"], "same-origin");
    assert_eq!(bytes(index).await, "<!doctype html><title>BOF3</title>");

    let wasm = send(&app, Request::get("/engines/bof3-enhanced/bof3-enhanced.wasm").body(Body::empty()).unwrap()).await;
    assert_eq!(wasm.status(), StatusCode::OK);
    assert_eq!(wasm.headers()[header::CONTENT_TYPE], "application/wasm");
    assert_eq!(bytes(wasm).await, b"\0asm\x01\0\0\0".as_slice());

    assert_latest_engine_alias(&app, root.path()).await;
}

#[tokio::test]
async fn unified_studio_api_capabilities_and_authoring_routes_mount_cleanly() {
    let root = tempdir().unwrap();
    let ws_dir = root.path().join("workspace");
    let previews_dir = root.path().join("previews");
    fs::create_dir_all(&previews_dir).unwrap();
    fs::write(previews_dir.join("index.html"), "<!doctype html><title>Unified</title>").unwrap();

    let app = router(Config { previews_dir: Some(previews_dir), workspace_dir: Some(ws_dir), ..Config::default() }).unwrap();

    let health = json_body(&app, "/api/v1/health").await;
    assert_eq!(health["ok"], true);
    assert_eq!(health["studio"], true);

    let caps = json_body(&app, "/api/v1/capabilities").await;
    assert_eq!(caps["schema"], 1);
    assert_eq!(caps["studio"], true);
    assert_eq!(caps["binary_ws"], true);
    assert_eq!(caps["static_ui"], true);
    assert_eq!(caps["workspaces"].as_array().map(Vec::len), Some(13));

    let stats = json_body(&app, "/api/v1/studio/stats").await;
    assert_eq!(stats["logical_assets"], 0);

    let layers = json_body(&app, "/api/v1/studio/layers").await;
    assert!(layers["stack"].is_object());

    let sim_req = Request::post("/api/v1/studio/scaling/simulate")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(r#"{"formula":"overdrive","dragon_trials_tier":4,"overdrive_boost":true}"#))
        .unwrap();
    let sim_resp = send(&app, sim_req).await;
    assert_eq!(sim_resp.status(), StatusCode::OK);
    let sim_json: Value = serde_json::from_slice(&bytes(sim_resp).await).unwrap();
    assert!(sim_json.to_string().contains("Overdrive"));
}

#[tokio::test]
async fn static_416_disables_caching_and_api_responses_carry_no_store() {
    let root = tempdir().unwrap();
    fs::write(root.path().join("clip.mp4"), b"0123456789").unwrap();
    let app = router(Config { previews_dir: Some(root.path().to_owned()), ..Config::default() }).unwrap();

    let bad_range = send(&app, Request::get("/clip.mp4").header(header::RANGE, "bytes=999-1000").header(header::ACCEPT_ENCODING, "gzip").body(Body::empty()).unwrap()).await;
    assert_eq!(bad_range.status(), StatusCode::RANGE_NOT_SATISFIABLE);
    assert_eq!(bad_range.headers()[header::CACHE_CONTROL], "no-store");
    assert!(!bad_range.headers().contains_key(header::ETAG), "416 must not carry ETag");
    assert!(!bad_range.headers().contains_key(header::CONTENT_ENCODING), "416 must not be compressed");

    let health = get(&app, "/api/v1/health").await;
    assert_eq!(health.status(), StatusCode::OK);
    assert_eq!(health.headers()[header::CACHE_CONTROL], "no-store");
}

#[tokio::test]
async fn read_only_csrf_cors_and_bearer_auth_guard_mutating_routes() {
    let root = tempdir().unwrap();
    let ws = root.path().join("ws");
    let mods = root.path().join("mods");
    fs::create_dir_all(&mods).unwrap();
    fs::write(mods.join("catalog.toml"), "schema = 1\nversion = 1\n\n[[packs]]\nid = \"bof3.enhanced_modern\"\nname = \"Modern\"\n").unwrap();

    // 1) Read-only mode blocks all mutating API routes with 403 while keeping GET 200.
    let ro_app = router(Config { workspace_dir: Some(ws.clone()), mods_dir: Some(mods.clone()), read_only: true, ..Config::default() }).unwrap();
    assert_eq!(get(&ro_app, "/api/v1/studio/stats").await.status(), StatusCode::OK);
    assert_eq!(get(&ro_app, "/api/v1/mods/catalog").await.status(), StatusCode::OK);
    for (uri, body) in [
        ("/api/v1/studio/history/undo", ""),
        ("/api/v1/studio/engine/field", "{}"),
        ("/api/v1/capture", r#"{"id":"scene"}"#),
        ("/api/v1/mods/state", r#"{"schema":1,"load_order":[],"entries":[]}"#),
        ("/api/v1/mods/install", r#"{"id":"bof3.enhanced_modern","enabled":true}"#),
    ] {
        let req = Request::post(uri).header(header::CONTENT_TYPE, "application/json").body(Body::from(body)).unwrap();
        assert_eq!(send(&ro_app, req).await.status(), StatusCode::FORBIDDEN, "read-only must block POST {uri}");
    }

    // 2) CSRF checks block cross-site Origin, Sec-Fetch-Site: cross-site, and form Content-Type.
    let csrf_app = router(Config { workspace_dir: Some(ws.clone()), cors_origins: vec!["https://allowed.example".to_owned()], ..Config::default() }).unwrap();
    let cross_origin = Request::post("/api/v1/studio/save/demo").header(header::HOST, "localhost:8765").header(header::ORIGIN, "https://evil.example").body(Body::empty()).unwrap();
    assert_eq!(send(&csrf_app, cross_origin).await.status(), StatusCode::FORBIDDEN);

    let cross_site = Request::post("/api/v1/studio/save/demo").header("sec-fetch-site", "cross-site").body(Body::empty()).unwrap();
    assert_eq!(send(&csrf_app, cross_site).await.status(), StatusCode::FORBIDDEN);

    let form_post = Request::post("/api/v1/studio/save/demo").header(header::CONTENT_TYPE, "application/x-www-form-urlencoded").body(Body::from("a=1")).unwrap();
    assert_eq!(send(&csrf_app, form_post).await.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);

    let preflight = send(&csrf_app, Request::options("/api/v1/studio/stats").header(header::ORIGIN, "https://allowed.example").body(Body::empty()).unwrap()).await;
    assert_eq!(preflight.status(), StatusCode::NO_CONTENT);
    assert_eq!(preflight.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN], "https://allowed.example");

    let allowed_origin = Request::post("/api/v1/studio/save/demo").header(header::ORIGIN, "https://allowed.example").header(header::CONTENT_TYPE, "application/json").body(Body::empty()).unwrap();
    assert_eq!(send(&csrf_app, allowed_origin).await.status(), StatusCode::OK);

    // 3) Bearer auth token enforces 401 without token and 200 with exact token.
    let auth_app = router(Config { workspace_dir: Some(ws), auth_token: Some("secret-token-42".into()), ..Config::default() }).unwrap();
    assert_eq!(send(&auth_app, Request::post("/api/v1/studio/save/demo").body(Body::empty()).unwrap()).await.status(), StatusCode::UNAUTHORIZED);
    let authed = Request::post("/api/v1/studio/save/demo").header(header::AUTHORIZATION, "Bearer secret-token-42").body(Body::empty()).unwrap();
    assert_eq!(send(&auth_app, authed).await.status(), StatusCode::OK);
}

#[tokio::test]
async fn data_dir_auto_discovers_subdirectories_and_mod_store_round_trips() {
    let root = tempdir().unwrap();
    let data = root.path();
    fs::create_dir_all(data.join("disc")).unwrap();
    fs::create_dir_all(data.join("mods/enhanced_modern")).unwrap();
    fs::create_dir_all(data.join("slices/demo")).unwrap();
    fs::create_dir_all(data.join("vfs")).unwrap();
    fs::create_dir_all(data.join("projects")).unwrap();
    fs::create_dir_all(data.join("private/tok1")).unwrap();

    fs::write(data.join("disc/game.bin"), vec![0xABu8; 4096]).unwrap();
    fs::write(data.join("disc/game.cue"), "FILE \"game.bin\" BINARY\n").unwrap();
    fs::write(data.join("slices/demo/manifest.json"), "{}").unwrap();
    fs::write(data.join("vfs/readme.txt"), b"hello-vfs").unwrap();
    fs::write(data.join("private/tok1/proof.png"), b"png").unwrap();
    fs::write(
        data.join("mods/catalog.toml"),
        "schema = 1\nversion = 1\n\n[[packs]]\nid = \"bof3.enhanced_modern\"\nname = \"Enhanced Modern\"\ndescription = \"Modern rules\"\nversion = \"1.0.0\"\ncategory = \"gameplay\"\nurl = \"enhanced_modern\"\n",
    )
    .unwrap();

    let app = router(Config { data_dir: Some(data.to_owned()), cache_mb: Some(8), ..Config::default() }).unwrap();
    let health = json_body(&app, "/api/v1/health").await;
    assert_eq!(health["disc"], true);
    assert_eq!(health["studio"], true);
    assert_eq!(bytes(get(&app, "/api/v1/vfs/readme.txt").await).await, "hello-vfs");
    assert_eq!(bytes(get(&app, "/bof3-previews/private/tok1/proof.png").await).await, "png");
    assert_eq!(json_body(&app, "/api/v1/slices/demo/manifest").await["id"], "demo");

    // Mod Store schema-1 catalog + install + persistent mod_state.toml round-trip.
    let catalog = json_body(&app, "/api/v1/mods/catalog").await;
    assert_eq!(catalog["schema"], 1);
    assert_eq!(catalog["packs"][0]["id"], "bof3.enhanced_modern");
    assert_eq!(catalog["packs"][0]["installed"], true);
    assert_eq!(catalog["packs"][0]["enabled"], false);

    let install_req = Request::post("/api/v1/mods/install").header(header::CONTENT_TYPE, "application/json").body(Body::from(r#"{"id":"bof3.enhanced_modern","enabled":true}"#)).unwrap();
    let install_resp = send(&app, install_req).await;
    assert_eq!(install_resp.status(), StatusCode::OK);

    let state = json_body(&app, "/api/v1/mods/state").await;
    assert_eq!(state["schema"], 1);
    assert_eq!(state["load_order"], json!(["bof3.enhanced_modern"]));
    assert_eq!(state["entries"][0]["enabled"], true);
    assert!(data.join("mods/mod_state.toml").is_file());

    let catalog_after = json_body(&app, "/api/v1/mods/catalog").await;
    assert_eq!(catalog_after["packs"][0]["enabled"], true);
}

#[tokio::test]
async fn dynamic_og_meta_injects_escaped_tags_for_preview_studio_and_play_routes() {
    let root = tempdir().unwrap();
    let previews = root.path();
    fs::create_dir_all(previews.join("previews/hero-track")).unwrap();
    fs::create_dir_all(previews.join("og")).unwrap();
    fs::write(previews.join("index.html"), "<!doctype html><html><head><title>Default</title></head><body>app</body></html>").unwrap();
    fs::write(previews.join("og/index.webp"), b"webp-index").unwrap();
    fs::write(
        previews.join("previews/catalog.json"),
        json!({
            "schema": 1,
            "tracks": [{
                "id": "hero-track",
                "title": "Hero <Lighting> & \"Shadows\"",
                "summary": "Before/after proof with <script>alert(1)</script> safety.",
                "manifest": "hero-track/manifest.json"
            }]
        })
        .to_string(),
    )
    .unwrap();
    fs::write(
        previews.join("previews/hero-track/manifest.json"),
        json!({
            "schema": 1,
            "entries": [{
                "id": "entry-1",
                "poster": "../shorts/hero-poster.webp"
            }]
        })
        .to_string(),
    )
    .unwrap();

    let app =
        router(Config { previews_dir: Some(previews.to_owned()), public_url: Some("https://previews.bof3.example".into()), site_name: Some("BOF3 Preview Hub".into()), ..Config::default() }).unwrap();

    for uri in ["/p/hero-track", "/p/hero-track/"] {
        let resp = get(&app, uri).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let html = String::from_utf8(bytes(resp).await.to_vec()).unwrap();
        assert!(html.contains("Hero &lt;Lighting&gt; &amp; &quot;Shadows&quot; | BOF3 Preview Hub"), "escaped title missing: {html}");
        assert!(!html.contains("<script>alert(1)</script>"), "raw XSS payload leaked into OG meta");
        assert!(html.contains("https://previews.bof3.example/previews/shorts/hero-poster.webp"), "normalized og:image missing: {html}");
        assert!(html.contains("https://previews.bof3.example/p/hero-track/"), "canonical og:url missing: {html}");
        assert!(html.contains(r#"<meta name="bof3-base" content="../../" />"#), "depth-2 bof3-base missing: {html}");
    }

    // When og/<slug>.webp exists, it takes priority over manifest entry poster (1:1 with Pages).
    fs::write(previews.join("og/hero-track.webp"), b"webp-hero").unwrap();
    let with_og = String::from_utf8(bytes(get(&app, "/p/hero-track/").await).await.to_vec()).unwrap();
    assert!(with_og.contains("https://previews.bof3.example/og/hero-track.webp"), "pre-rendered og/<slug>.webp must take priority: {with_og}");

    let studio_root = String::from_utf8(bytes(get(&app, "/studio/").await).await.to_vec()).unwrap();
    assert!(studio_root.contains(r#"<meta name="bof3-base" content="../" />"#));
    assert!(studio_root.contains("https://previews.bof3.example/og/index.webp"));

    let studio_html = String::from_utf8(bytes(get(&app, "/studio/lighting/").await).await.to_vec()).unwrap();
    assert!(studio_html.contains("lighting Studio | BOF3 Preview Hub"));
    assert!(studio_html.contains("https://previews.bof3.example/studio/lighting/"));
    assert!(studio_html.contains(r#"<meta name="bof3-base" content="../../" />"#));
    assert!(studio_html.contains("https://previews.bof3.example/og/index.webp"));

    let play_html = String::from_utf8(bytes(get(&app, "/play/").await).await.to_vec()).unwrap();
    assert!(play_html.contains("Play in Browser | BOF3 Preview Hub"));
    assert!(play_html.contains("https://previews.bof3.example/play/"));
    assert!(play_html.contains(r#"<meta name="bof3-base" content="../" />"#));
    assert!(play_html.contains("https://previews.bof3.example/og/index.webp"));
}

#[tokio::test]
async fn dynamic_meta_rewrites_relative_assets_and_deduplicates_head_tags() {
    let root = tempdir().unwrap();
    let previews = root.path();
    fs::create_dir_all(previews.join("assets")).unwrap();
    fs::create_dir_all(previews.join("og")).unwrap();
    fs::create_dir_all(previews.join("hero-track")).unwrap();
    fs::write(previews.join("assets/index-abc123.js"), b"export const boot = 1;").unwrap();
    fs::write(previews.join("assets/chunk-xyz.js"), b"export const chunk = 2;").unwrap();
    fs::write(previews.join("assets/index-def456.css"), b"body { color: #fff; }").unwrap();
    fs::write(previews.join("favicon.ico"), b"ico").unwrap();
    fs::write(previews.join("favicon.svg"), b"<svg/>").unwrap();
    fs::write(previews.join("og/index.webp"), b"webp-index").unwrap();
    fs::write(previews.join("og/hero-track.webp"), b"webp-hero").unwrap();
    fs::write(
        previews.join("catalog.json"),
        json!({
            "schema": 1,
            "tracks": [{
                "id": "hero-track",
                "title": "Hero Lighting",
                "summary": "Real-time before/after comparison.",
                "manifest": "hero-track/manifest.json"
            }]
        })
        .to_string(),
    )
    .unwrap();

    let template = r##"<!doctype html>
<html lang="en" class="dark">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<meta name="theme-color" content="#080a0e">
<meta name="description" content="Stale homepage description > with angle bracket">
<meta name="bof3-base" content="./">
<title>BOF3 Previews | Visual Compare Studio</title>
<link rel="canonical" href="https://raulcorreia7.github.io/bof3-previews/">
<meta property="og:type" content="website">
<meta property="og:site_name" content="BOF3 Previews">
<meta content="Reversed attr order" property="og:title" />
<meta property="og:description" content="Stale OG description">
<meta property="og:url" content="https://raulcorreia7.github.io/bof3-previews/">
<meta property="og:image" content="https://raulcorreia7.github.io/bof3-previews/og/index.webp">
<meta property="og:image:width" content="1200">
<meta property="og:image:height" content="630">
<meta property="og:image:alt" content="Stale homepage alt">
<meta name='twitter:card' content='summary'>
<meta name="twitter:title" content="Stale Twitter Title">
<meta name="twitter:description" content="Stale Twitter Desc">
<meta name="twitter:image" content="https://raulcorreia7.github.io/bof3-previews/og/index.webp">
<link rel="icon" href="data:,">
<link rel="icon" href="./favicon.ico">
<link rel="icon" type="image/svg+xml" href='./favicon.svg'>
<link rel="preload" href=".//evil.example/keep.js">
<script>
  var keepPath = "./assets/keep-in-js.js";
</script>
  <script type="module" crossorigin src="./assets/index-abc123.js"></script>
  <link rel="modulepreload" crossorigin href="./assets/chunk-xyz.js">
  <link rel="stylesheet" crossorigin href="./assets/index-def456.css">
</head>
<body><div id="page"></div></body>
</html>"##;
    fs::write(previews.join("index.html"), template).unwrap();

    let app =
        router(Config { previews_dir: Some(previews.to_owned()), public_url: Some("https://previews.bof3.example".into()), site_name: Some("BOF3 Studio & Previews".into()), ..Config::default() })
            .unwrap();

    for (uri, expected_canonical) in [
        ("/p/hero-track", "https://previews.bof3.example/p/hero-track/"),
        ("/p/hero-track/", "https://previews.bof3.example/p/hero-track/"),
        ("/studio", "https://previews.bof3.example/studio/"),
        ("/studio/", "https://previews.bof3.example/studio/"),
        ("/studio/lighting", "https://previews.bof3.example/studio/lighting/"),
        ("/studio/lighting/", "https://previews.bof3.example/studio/lighting/"),
        ("/play", "https://previews.bof3.example/play/"),
        ("/play/", "https://previews.bof3.example/play/"),
    ] {
        let resp = get(&app, uri).await;
        assert_eq!(resp.status(), StatusCode::OK, "route={uri}");
        let html = String::from_utf8(bytes(resp).await.to_vec()).unwrap();

        // 1) Relative ./assets/ and ./ favicon refs rewritten to root-relative paths.
        assert!(!html.contains("src=\"./"), "relative src leaked on {uri}: {html}");
        assert!(!html.contains("src='./"), "relative single-quoted src leaked on {uri}: {html}");
        assert!(!html.contains("href=\"./assets/"), "relative assets href leaked on {uri}: {html}");
        assert!(!html.contains("href=\"./favicon"), "relative favicon href leaked on {uri}: {html}");
        assert!(!html.contains("href='./"), "relative single-quoted href leaked on {uri}: {html}");
        assert!(html.contains(r#"src="/assets/index-abc123.js""#), "rewritten JS missing on {uri}: {html}");
        assert!(html.contains(r#"href="/assets/chunk-xyz.js""#), "rewritten modulepreload missing on {uri}: {html}");
        assert!(html.contains(r#"href="/assets/index-def456.css""#), "rewritten CSS missing on {uri}: {html}");
        assert!(html.contains(r#"href="/favicon.ico""#), "rewritten favicon.ico missing on {uri}: {html}");
        assert!(html.contains("href='/favicon.svg'"), "rewritten favicon.svg missing on {uri}: {html}");
        assert!(html.contains(r#"href="data:,""#), "data URI icon must stay intact on {uri}: {html}");
        assert!(html.contains(r#"href=".//evil.example/keep.js""#), "protocol-relative bypass must not rewrite .// on {uri}: {html}");
        assert!(html.contains(r#"var keepPath = "./assets/keep-in-js.js";"#), "inline script body must stay untouched on {uri}: {html}");

        // 2) Preserved non-OG head tags.
        assert!(html.contains(r#"<meta charset="utf-8">"#), "charset missing on {uri}");
        assert!(html.contains(r#"name="viewport""#), "viewport missing on {uri}");
        assert!(html.contains(r#"name="theme-color""#), "theme-color missing on {uri}");

        // 3) Zero duplicate OG, Twitter, description, bof3-base, canonical, or title tags.
        assert!(html.contains(&format!(r#"<link rel="canonical" href="{expected_canonical}" />"#)), "expected canonical missing on {uri}: {html}");
        assert!(!html.contains("https://raulcorreia7.github.io/bof3-previews/"), "stale homepage URL leaked on {uri}: {html}");
        assert!(!html.contains("og:image:width"), "stale og:image:width leaked on {uri}: {html}");
        assert!(!html.contains("og:image:height"), "stale og:image:height leaked on {uri}: {html}");
        assert!(!html.contains("og:image:alt"), "stale og:image:alt leaked on {uri}: {html}");
        for needle in [
            "<title>",
            r#"rel="canonical""#,
            r#"name="description""#,
            r#"name="bof3-base""#,
            r#"property="og:type""#,
            r#"property="og:site_name""#,
            r#"property="og:title""#,
            r#"property="og:description""#,
            r#"property="og:url""#,
            r#"property="og:image""#,
            r#"name="twitter:card""#,
            r#"name="twitter:title""#,
            r#"name="twitter:description""#,
            r#"name="twitter:image""#,
        ] {
            assert_eq!(html.matches(needle).count(), 1, "expected exactly 1 occurrence of {needle} on {uri}, got:\n{html}");
        }
    }

    // 4) Rewritten root-relative bundles and favicons actually resolve 200 OK from the server.
    assert_eq!(bytes(get(&app, "/assets/index-abc123.js").await).await, "export const boot = 1;");
    assert_eq!(bytes(get(&app, "/assets/index-def456.css").await).await, "body { color: #fff; }");
    assert_eq!(bytes(get(&app, "/favicon.ico").await).await, "ico");
}

fn make_pcm16_mono_wav(sample_rate: u32, samples: &[i16]) -> Vec<u8> {
    let data_bytes = (samples.len() * 2) as u32;
    let mut buf = Vec::with_capacity(44 + data_bytes as usize);
    buf.extend_from_slice(b"RIFF");
    buf.extend_from_slice(&(36 + data_bytes).to_le_bytes());
    buf.extend_from_slice(b"WAVEfmt ");
    buf.extend_from_slice(&16u32.to_le_bytes());
    buf.extend_from_slice(&1u16.to_le_bytes()); // PCM
    buf.extend_from_slice(&1u16.to_le_bytes()); // mono
    buf.extend_from_slice(&sample_rate.to_le_bytes());
    buf.extend_from_slice(&(sample_rate * 2).to_le_bytes());
    buf.extend_from_slice(&2u16.to_le_bytes()); // block align
    buf.extend_from_slice(&16u16.to_le_bytes()); // bits per sample
    buf.extend_from_slice(b"data");
    buf.extend_from_slice(&data_bytes.to_le_bytes());
    for &s in samples {
        buf.extend_from_slice(&s.to_le_bytes());
    }
    buf
}

fn remaster_fixture() -> (tempfile::TempDir, std::path::PathBuf, std::path::PathBuf) {
    let root = tempdir().unwrap();
    let work = root.path().join("work");
    let out = root.path().join("out");
    let t2 = work.join("t2-prepared");
    fs::create_dir_all(work.join("t1-extracted")).unwrap();
    fs::create_dir_all(t2.join("sprites/bank")).unwrap();
    fs::create_dir_all(t2.join("audio")).unwrap();
    fs::create_dir_all(out.join("t3-generated")).unwrap();
    fs::create_dir_all(out.join("t4-packages")).unwrap();

    let sheet = t2.join("sprites/bank/s0.png");
    fs::write(&sheet, b"\x89PNG\r\n\x1a\n0123456789abcdef0123456789abcdef").unwrap();
    let sidecar = t2.join("sprites/bank/s0.json");
    fs::write(&sidecar, json!({ "frames": [], "meta": { "source": sheet.to_string_lossy() } }).to_string()).unwrap();

    let samples: Vec<i16> = (0..1600).map(|i| ((i as f64 * 0.2).sin() * 24_000.0) as i16).collect();
    let wav = t2.join("audio/tone.wav");
    fs::write(&wav, make_pcm16_mono_wav(8000, &samples)).unwrap();

    fs::write(
        t2.join("prepared.json"),
        json!({
            "mode": "sample",
            "sprites": [{
                "id": "sprite:bank:s0",
                "category": "sprites",
                "kind": "sprite_sheet",
                "path": sheet.to_string_lossy(),
                "json": sidecar.to_string_lossy()
            }]
        })
        .to_string(),
    )
    .unwrap();
    fs::write(root.path().join("secret.txt"), b"outside").unwrap();
    (root, work, out)
}

#[tokio::test]
async fn remaster_index_asset_file_range_tree_and_zero_host_path_leaks() {
    let (root, work, out) = remaster_fixture();
    let app = router(Config { remaster_work: Some(work.clone()), remaster_out: Some(out.clone()), ..Config::default() }).unwrap();

    let idx_resp = get(&app, "/api/v1/remaster/index").await;
    assert_eq!(idx_resp.status(), StatusCode::OK);
    let idx_text = String::from_utf8(bytes(idx_resp).await.to_vec()).unwrap();
    let idx: Value = serde_json::from_str(&idx_text).unwrap();
    assert_eq!(idx["assets"].as_array().unwrap().len(), 1);
    assert_eq!(idx["assets"][0]["id"], "sprite:bank:s0");
    assert_eq!(idx["summary"]["tiers"]["t2"], true);

    let asset_resp = get(&app, "/api/v1/remaster/asset/sprite:bank:s0").await;
    assert_eq!(asset_resp.status(), StatusCode::OK);
    let asset_text = String::from_utf8(bytes(asset_resp).await.to_vec()).unwrap();
    let asset: Value = serde_json::from_str(&asset_text).unwrap();
    assert_eq!(asset["files"][0]["url"], "/api/v1/remaster/file/t2/sprites/bank/s0.png");
    assert_eq!(asset["files"][0]["rel_path"], "t2/sprites/bank/s0.png");
    assert!(asset["sidecars"]["t2:json"].is_object());

    // Zero host filesystem paths anywhere in JSON responses.
    let raw_root = root.path().to_string_lossy();
    let canon_root = root.path().canonicalize().unwrap().to_string_lossy().into_owned();
    for text in [&idx_text, &asset_text] {
        assert!(!text.contains(raw_root.as_ref()), "raw host path leaked: {text}");
        assert!(!text.contains(&canon_root), "canonical host path leaked: {text}");
    }

    // File + Range 206 + malformed Range: bytes=- 416 + traversal rejection.
    let full = get(&app, "/api/v1/remaster/file/t2/sprites/bank/s0.png").await;
    assert_eq!(full.status(), StatusCode::OK);
    let full_bytes = bytes(full).await;

    let partial = app.clone().oneshot(Request::builder().uri("/api/v1/remaster/file/t2/sprites/bank/s0.png").header("range", "bytes=0-15").body(Body::empty()).unwrap()).await.unwrap();
    assert_eq!(partial.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(bytes(partial).await.as_ref(), &full_bytes[..16]);

    let bad_rng = app.clone().oneshot(Request::builder().uri("/api/v1/remaster/file/t2/sprites/bank/s0.png").header("range", "bytes=-").body(Body::empty()).unwrap()).await.unwrap();
    assert_eq!(bad_rng.status(), StatusCode::RANGE_NOT_SATISFIABLE);

    let traversal = get(&app, "/api/v1/remaster/file/t2/../../secret.txt").await;
    assert_eq!(traversal.status(), StatusCode::BAD_REQUEST);

    let tree = json_body(&app, "/api/v1/remaster/tree/t2").await;
    let names: Vec<&str> = tree.as_array().unwrap().iter().filter_map(|e| e["name"].as_str()).collect();
    assert!(names.contains(&"sprites"));
    assert!(names.contains(&"prepared.json"));
}

#[tokio::test]
async fn remaster_symphonia_peaks_decodes_wav_with_singleflight() {
    let (_root, work, out) = remaster_fixture();
    let app = router(Config { remaster_work: Some(work), remaster_out: Some(out), ..Config::default() }).unwrap();

    let (r1, r2) = tokio::join!(get(&app, "/api/v1/remaster/peaks/t2/audio/tone.wav?n=32"), get(&app, "/api/v1/remaster/peaks/t2/audio/tone.wav?n=32"));
    assert_eq!(r1.status(), StatusCode::OK);
    assert_eq!(r2.status(), StatusCode::OK);
    let b1 = bytes(r1).await;
    let b2 = bytes(r2).await;
    assert_eq!(b1, b2);

    let doc: Value = serde_json::from_slice(&b1).unwrap();
    let peaks = doc["peaks"].as_array().unwrap();
    assert_eq!(peaks.len(), 32);
    let dur = doc["duration"].as_f64().unwrap();
    assert!((dur - 0.2).abs() < 0.01, "expected ~0.2s duration, got {dur}");
    let max_hi = peaks.iter().filter_map(|p| p[1].as_f64()).fold(0.0_f64, f64::max);
    let min_lo = peaks.iter().filter_map(|p| p[0].as_f64()).fold(0.0_f64, f64::min);
    assert!(max_hi > 0.5 && min_lo < -0.5, "expected real sine peaks, got [{min_lo}, {max_hi}]");
}

#[tokio::test]
async fn remaster_overrides_import_revert_and_read_only_csrf_guards() {
    let (root, work, out) = remaster_fixture();
    let app = router(Config { remaster_work: Some(work.clone()), remaster_out: Some(out.clone()), ..Config::default() }).unwrap();

    // Atomic override round-trip.
    let save = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/remaster/override/sprite:bank:s0")
                .header("content-type", "application/json")
                .body(Body::from(json!({ "fps": 12, "loop": "pingpong" }).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(save.status(), StatusCode::OK);
    let saved: Value = serde_json::from_slice(&bytes(save).await).unwrap();
    assert_eq!(saved["override"]["fps"], 12);
    assert_eq!(saved["override"]["schema"], "bof3-remaster-override/1");

    // Atomic media import (zero host path leaked).
    let imp = app
        .clone()
        .oneshot(Request::builder().method("POST").uri("/api/v1/remaster/import/sprite:bank:s0").header("x-filename", "drop.png").body(Body::from(b"\x89PNG\r\n\x1a\nfake".as_slice())).unwrap())
        .await
        .unwrap();
    assert_eq!(imp.status(), StatusCode::OK);
    let imp_text = String::from_utf8(bytes(imp).await.to_vec()).unwrap();
    assert!(!imp_text.contains(root.path().to_string_lossy().as_ref()));
    let imp_doc: Value = serde_json::from_str(&imp_text).unwrap();
    assert_eq!(imp_doc["override"]["imported_rel"], "overrides/imports/sprite_bank_s0.png");
    let on_disk = work.join("t2-prepared/overrides/imports/sprite_bank_s0.png");
    assert!(on_disk.is_file());

    // Cross-site CSRF blocked by api_guard.
    let csrf = app.clone().oneshot(Request::builder().method("POST").uri("/api/v1/remaster/revert/sprite:bank:s0").header("sec-fetch-site", "cross-site").body(Body::empty()).unwrap()).await.unwrap();
    assert_eq!(csrf.status(), StatusCode::FORBIDDEN);

    // Revert deletes override JSON and imported media file.
    let rev = app.clone().oneshot(Request::builder().method("POST").uri("/api/v1/remaster/revert/sprite:bank:s0").body(Body::empty()).unwrap()).await.unwrap();
    assert_eq!(rev.status(), StatusCode::OK);
    let rev_doc: Value = serde_json::from_slice(&bytes(rev).await).unwrap();
    assert_eq!(rev_doc["reverted"], true);
    assert!(!on_disk.exists());

    // BOF3_READ_ONLY blocks all mutating remaster routes with 403.
    let ro_app = router(Config { remaster_work: Some(work), remaster_out: Some(out), read_only: true, ..Config::default() }).unwrap();
    let ro_post = ro_app
        .clone()
        .oneshot(Request::builder().method("POST").uri("/api/v1/remaster/override/sprite:bank:s0").header("content-type", "application/json").body(Body::from(r#"{"fps":8}"#)).unwrap())
        .await
        .unwrap();
    assert_eq!(ro_post.status(), StatusCode::FORBIDDEN);
}

fn write_test_zip(path: &std::path::Path, entries: &[(&str, &[u8])]) -> (u64, String) {
    use sha2::{Digest, Sha256};
    let mut cursor = std::io::Cursor::new(Vec::new());
    {
        let mut zip = zip::ZipWriter::new(&mut cursor);
        let opts = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
        for (name, data) in entries {
            zip.start_file(*name, opts).unwrap();
            std::io::Write::write_all(&mut zip, data).unwrap();
        }
        zip.finish().unwrap();
    }
    let raw = cursor.into_inner();
    fs::write(path, &raw).unwrap();
    let digest: String = Sha256::digest(&raw).iter().map(|b| format!("{b:02x}")).collect();
    (raw.len() as u64, digest)
}

#[tokio::test]
async fn field_mod_requires_explicit_script_opt_in() {
    let app = router(Config::default()).unwrap();
    let title = r#"Mine "West" / test"#;
    let patch = json!({"schema":1,"area":7,"edits":[
        {"id":2,"vertex":5,"local":[1.25,2.0,-0.5]},
        {"id":2,"x":1.0,"y":0.0,"z":2.0,"yaw":90.0,"scale":1.25},
        {"x":3,"z":4,"y":-0.125}
    ]});
    let payload = json!({"title":title,"patch":patch});
    let request = |body: &Value| Request::post("/api/v1/studio/engine/field/mod").header(header::CONTENT_TYPE, "application/json").body(Body::from(body.to_string())).unwrap();
    let response = send(&app, request(&payload)).await;
    assert_eq!(response.headers()[header::CONTENT_TYPE], "application/zip");
    let disposition = response.headers()[header::CONTENT_DISPOSITION].to_str().unwrap().to_owned();
    let archive = bytes(response).await;
    assert_eq!(archive, bytes(send(&app, request(&payload)).await).await);
    let mut zip = zip::ZipArchive::new(std::io::Cursor::new(archive)).unwrap();
    assert_eq!(zip.len(), 2);
    let manifest = std::io::read_to_string(zip.by_name("pack.toml").unwrap()).unwrap();
    let pack = &toml::from_str::<toml::Table>(&manifest).unwrap()["pack"];
    assert_eq!(pack["title"].as_str(), Some(title));
    assert_eq!(pack["kind"].as_str(), Some("mod"));
    assert!(pack["id"].as_str().unwrap().starts_with("studio.area_007_mine_"));
    assert_eq!(disposition, format!(r#"attachment; filename="{}.zip""#, pack["id"].as_str().unwrap()));
    assert_eq!(serde_json::from_reader::<_, Value>(zip.by_name("field/edits.json").unwrap()).unwrap(), patch);
    let mut scripted = payload.clone();
    let source = "--!strict\nreturn {}\n";
    scripted["control_script"] = json!(source);
    let archive = bytes(send(&app, request(&scripted)).await).await;
    let mut zip = zip::ZipArchive::new(std::io::Cursor::new(archive)).unwrap();
    assert_eq!(zip.len(), 3);
    assert_eq!(std::io::read_to_string(zip.by_name("scripts/control.luau").unwrap()).unwrap(), source);
    scripted["control_script"] = json!(" ");
    assert_eq!(send(&app, request(&scripted)).await.status(), StatusCode::BAD_REQUEST);
    for invalid in [json!({"id":2,"vertex":5,"local":[129,0,0]}), json!({"x":3,"z":4,"y":0.1}), json!({"x":3,"z":4,"y":0,"script":"run()"})] {
        let mut modified = payload.clone();
        modified["patch"]["edits"][0] = invalid;
        assert!(send(&app, request(&modified)).await.status().is_client_error());
    }
    let readonly = router(Config { read_only: true, ..Config::default() }).unwrap();
    assert_eq!(send(&readonly, request(&payload)).await.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn modpacks_preview_zip_mix_subset_and_guards() {
    let root = tempdir().unwrap();
    let mp = root.path();
    let k1 = "64x64-0123456789abcdef";
    let k2 = "32x32-fedcba9876543210";

    fs::create_dir_all(mp.join("originals")).unwrap();
    fs::write(mp.join("originals/a.png"), b"\x89PNG\r\n\x1a\naaaa").unwrap();
    fs::write(mp.join("originals/b.png"), b"\x89PNG\r\n\x1a\nbbbb").unwrap();

    for (ed, ext, tag_a, tag_b) in [("faithful", "zip", b"F-A".as_slice(), b"F-B".as_slice()), ("hd", "pk4", b"H-A".as_slice(), b"H-B".as_slice())] {
        let packs_dir = mp.join(format!("editions/{ed}/packs"));
        fs::create_dir_all(&packs_dir).unwrap();
        let (p_bytes, p_sha) = write_test_zip(&packs_dir.join(format!("{ed}-4x.{ext}")), &[("mod.toml", format!("api_version = 1\nid = \"{ed}-4x\"\nprofile = \"4x\"\n").as_bytes())]);
        let (a_bytes, a_sha) = write_test_zip(
            &packs_dir.join(format!("{ed}-areas-000.{ext}")),
            &[("mod.toml", format!("api_version = 1\nid = \"{ed}-areas-000\"\ntextures = true\n").as_bytes()), (&format!("media/render/{k1}.png"), tag_a), (&format!("media/render/{k2}.png"), tag_b)],
        );
        fs::write(
            packs_dir.join("catalog.json"),
            json!({
                "version": 1,
                "scale": 4,
                "packs": [
                    { "file": format!("{ed}-4x.{ext}"), "textures": [], "bytes": p_bytes, "sha256": p_sha },
                    { "file": format!("{ed}-areas-000.{ext}"), "textures": [k1, k2], "bytes": a_bytes, "sha256": a_sha }
                ]
            })
            .to_string(),
        )
        .unwrap();
    }
    fs::create_dir_all(mp.join("addons")).unwrap();
    write_test_zip(&mp.join("addons/illustrated-items.zip"), &[("mod.toml", b"api_version = 1\nid = \"illustrated-items\"\n")]);
    write_test_zip(&mp.join("addons/faithful-items.pk4"), &[("mod.toml", b"api_version = 1\nid = \"faithful-items\"\n")]);

    fs::create_dir_all(mp.join("bindings")).unwrap();
    fs::write(
        mp.join("bindings/index.json"),
        json!({
            "version": 1,
            "keys": [k1, k2],
            "sets": [{ "id": "area:area000", "keys": [0] }]
        })
        .to_string(),
    )
    .unwrap();

    let app = router(Config { modpacks_dir: Some(mp.to_owned()), ..Config::default() }).unwrap();

    for uri in ["/api/v1/modpacks/preview/images.zip?p=originals/a.png&p=originals/b.png", "/preview/images.zip?p=originals/a.png&p=originals/b.png"] {
        let resp = get(&app, uri).await;
        assert_eq!(resp.status(), StatusCode::OK, "uri={uri}");
        assert_eq!(resp.headers()[header::CONTENT_TYPE], "application/zip");
        assert!(resp.headers()[header::ETAG].to_str().unwrap().starts_with("\"preview-"));
        let zip_bytes = bytes(resp).await;
        let mut archive = zip::ZipArchive::new(std::io::Cursor::new(zip_bytes.as_ref())).unwrap();
        assert_eq!(archive.len(), 2);
        let mut a_out = Vec::new();
        std::io::Read::read_to_end(&mut archive.by_name("originals/a.png").unwrap(), &mut a_out).unwrap();
        assert_eq!(a_out, b"\x89PNG\r\n\x1a\naaaa");
    }
    assert_eq!(get(&app, "/preview/images.zip?p=../secret.png").await.status(), StatusCode::BAD_REQUEST);
    assert_eq!(get(&app, "/preview/images.zip?p=originals/a.txt").await.status(), StatusCode::BAD_REQUEST);

    let mix_recipe = json!({
        "version": 1,
        "edition": "faithful",
        "profile": "4x",
        "groups": ["areas"],
        "addons": ["illustrated-items"],
        "textures": { k2: "hd" }
    });
    let mix_resp =
        app.clone().oneshot(Request::builder().method("POST").uri("/api/v1/modpacks/mix").header("content-type", "application/json").body(Body::from(mix_recipe.to_string())).unwrap()).await.unwrap();
    assert_eq!(mix_resp.status(), StatusCode::OK);
    assert_eq!(mix_resp.headers()[header::CONTENT_TYPE], "application/zip");
    let mix_bytes = bytes(mix_resp).await;
    let mut mix_zip = zip::ZipArchive::new(std::io::Cursor::new(mix_bytes.as_ref())).unwrap();
    assert!(mix_zip.by_name("README.txt").is_ok());
    assert!(mix_zip.by_name("recipe.json").is_ok());
    assert!(mix_zip.by_name("SHA256SUMS.txt").is_ok());
    assert!(mix_zip.file_names().all(|name| !name.unwrap().ends_with(".pk4")), "mix output must emit canonical .zip archives");
    assert!(mix_zip.by_name("mods/faithful-4x.zip").is_ok());
    assert!(mix_zip.by_name("mods/illustrated-items.zip").is_ok());
    let mut combined_zip = Vec::new();
    std::io::Read::read_to_end(&mut mix_zip.by_name("mods/faithful-areas-000.zip").unwrap(), &mut combined_zip).unwrap();
    let mut pack_zip = zip::ZipArchive::new(std::io::Cursor::new(&combined_zip)).unwrap();
    let mut got_k1 = Vec::new();
    let mut got_k2 = Vec::new();
    std::io::Read::read_to_end(&mut pack_zip.by_name(&format!("media/render/{k1}.png")).unwrap(), &mut got_k1).unwrap();
    std::io::Read::read_to_end(&mut pack_zip.by_name(&format!("media/render/{k2}.png")).unwrap(), &mut got_k2).unwrap();
    assert_eq!(got_k1, b"F-A");
    assert_eq!(got_k2, b"H-B");

    assert_legacy_pk4_mix_emits_zip(&app).await;
    assert_subset_emits_zip(&app, &mix_recipe, k2).await;

    let ro_app = router(Config { modpacks_dir: Some(mp.to_owned()), read_only: true, ..Config::default() }).unwrap();
    for uri in ["/api/v1/modpacks/mix", "/mix", "/api/v1/modpacks/mix/subset", "/mix/subset"] {
        let ro = ro_app.clone().oneshot(Request::builder().method("POST").uri(uri).header("content-type", "application/json").body(Body::from(mix_recipe.to_string())).unwrap()).await.unwrap();
        assert_eq!(ro.status(), StatusCode::FORBIDDEN, "read-only uri={uri}");

        let csrf = app
            .clone()
            .oneshot(Request::builder().method("POST").uri(uri).header("content-type", "application/json").header("sec-fetch-site", "cross-site").body(Body::from(mix_recipe.to_string())).unwrap())
            .await
            .unwrap();
        assert_eq!(csrf.status(), StatusCode::FORBIDDEN, "csrf uri={uri}");
    }
}

#[tokio::test]
async fn capabilities_advertises_pipeline_workspace_only_when_remaster_mounted() {
    let dir = tempfile::tempdir().unwrap();
    let work = dir.path().join("work");
    let ws = dir.path().join("workspace");
    fs::create_dir_all(&work).unwrap();
    fs::create_dir_all(&ws).unwrap();

    // Without remaster_work: "pipeline" must not be advertised.
    let plain = router(Config::default()).unwrap();
    let resp = get(&plain, "/api/v1/capabilities").await;
    assert_eq!(resp.status(), StatusCode::OK);
    let body: Value = serde_json::from_slice(&bytes(resp).await).unwrap();
    let workspaces = body["workspaces"].as_array().unwrap();
    assert!(!workspaces.iter().any(|v| v == "pipeline"));

    // With remaster_work only (studio: false): "pipeline" is advertised.
    let remaster_only = router(Config { remaster_work: Some(work.clone()), ..Config::default() }).unwrap();
    let resp = get(&remaster_only, "/api/v1/capabilities").await;
    assert_eq!(resp.status(), StatusCode::OK);
    let body: Value = serde_json::from_slice(&bytes(resp).await).unwrap();
    assert_eq!(body["studio"], false);
    assert!(body["workspaces"].as_array().unwrap().iter().any(|v| v == "pipeline"));

    // With both workspace_dir (studio: true) and remaster_work: "pipeline" is appended.
    let full = router(Config { workspace_dir: Some(ws), remaster_work: Some(work), ..Config::default() }).unwrap();
    let resp = get(&full, "/api/v1/capabilities").await;
    assert_eq!(resp.status(), StatusCode::OK);
    let body: Value = serde_json::from_slice(&bytes(resp).await).unwrap();
    assert_eq!(body["studio"], true);
    assert!(body["workspaces"].as_array().unwrap().iter().any(|v| v == "pipeline"));
}

#[tokio::test]
async fn health_reports_mods_flag_with_and_without_mods_dir() {
    let dir = tempfile::tempdir().unwrap();
    let mods = dir.path().join("mods");
    fs::create_dir_all(&mods).unwrap();

    let plain = router(Config::default()).unwrap();
    let resp = get(&plain, "/api/v1/health").await;
    assert_eq!(resp.status(), StatusCode::OK);
    let body: Value = serde_json::from_slice(&bytes(resp).await).unwrap();
    assert_eq!(body["mods"], false);

    let with_mods = router(Config { mods_dir: Some(mods), ..Config::default() }).unwrap();
    let resp = get(&with_mods, "/api/v1/health").await;
    assert_eq!(resp.status(), StatusCode::OK);
    let body: Value = serde_json::from_slice(&bytes(resp).await).unwrap();
    assert_eq!(body["studio"], false);
    assert_eq!(body["mods"], true);
}

#[tokio::test]
async fn multi_engine_serves_bof3_enhanced_and_openbof3_side_by_side() {
    let dir = tempfile::tempdir().unwrap();
    let engines = dir.path().join("engines");
    fs::create_dir_all(engines.join("bof3-enhanced/assets")).unwrap();
    fs::create_dir_all(engines.join("openbof3/assets")).unwrap();
    fs::create_dir_all(engines.join("incomplete")).unwrap();
    fs::write(engines.join("bof3-enhanced/index.html"), b"<!doctype html><title>Enhanced</title>").unwrap();
    fs::write(engines.join("openbof3/index.html"), b"<!doctype html><title>OpenBOF3</title>").unwrap();
    fs::write(engines.join("openbof3/openbof.wasm"), b"wasm-openbof3").unwrap();
    fs::write(engines.join("openbof3/assets/shell.js"), b"export const engine = 'openbof3';").unwrap();

    // Default engine prefers bof3-enhanced while exposing openbof3 side-by-side.
    let app = router(Config { engine_dir: Some(engines.clone()), ..Config::default() }).unwrap();
    assert_eq!(
        json_body(&app, "/api/v1/engines").await,
        json!({
            "engines": ["bof3-enhanced", "openbof3"],
            "default": "bof3-enhanced",
            "latest": "/engines/latest/",
            "entries": [
                {"id": "bof3-enhanced", "label": "bof3-enhanced", "url": "/engines/bof3-enhanced/", "latest": true},
                {"id": "openbof3", "label": "openbof3", "url": "/engines/openbof3/", "latest": false}
            ]
        })
    );

    let redir = get(&app, "/engines/openbof3?embed=studio").await;
    assert_eq!(redir.status(), StatusCode::TEMPORARY_REDIRECT);
    assert_eq!(redir.headers()[header::LOCATION], "/engines/openbof3/?embed=studio");
    assert_eq!(bytes(get(&app, "/engines/openbof3/").await).await, "<!doctype html><title>OpenBOF3</title>");
    let wasm = get(&app, "/engines/openbof3/openbof.wasm").await;
    assert_eq!(wasm.status(), StatusCode::OK);
    assert_eq!(wasm.headers()[header::CONTENT_TYPE], "application/wasm");
    let asset = get(&app, "/engines/openbof3/assets/shell.js").await;
    assert_eq!(asset.status(), StatusCode::OK);
    assert_eq!(asset.headers()[header::CACHE_CONTROL], "public, max-age=31536000, immutable");

    // Explicit --default-engine openbof3 switches /engines/latest/ and health.default_engine.
    let openbof_default = router(Config { engine_dir: Some(engines), default_engine: Some("openbof3".into()), ..Config::default() }).unwrap();
    assert_eq!(json_body(&openbof_default, "/api/v1/health").await["default_engine"], "openbof3");
    assert_eq!(json_body(&openbof_default, "/api/v1/engines").await["default"], "openbof3");
    assert_eq!(bytes(get(&openbof_default, "/engines/latest/").await).await, "<!doctype html><title>OpenBOF3</title>");

    // Standalone openbof3-only directory auto-selects openbof3 cleanly.
    let solo = dir.path().join("solo-engines");
    fs::create_dir_all(solo.join("openbof3")).unwrap();
    fs::write(solo.join("openbof3/index.html"), b"<!doctype html><title>Solo OpenBOF3</title>").unwrap();
    let solo_app = router(Config { engine_dir: Some(solo), ..Config::default() }).unwrap();
    assert_eq!(json_body(&solo_app, "/api/v1/engines").await["default"], "openbof3");
    assert_eq!(bytes(get(&solo_app, "/engines/latest/").await).await, "<!doctype html><title>Solo OpenBOF3</title>");
}

#[test]
fn invalid_native_editor_does_not_create_workspace_or_fall_back() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("workspace");
    let editor = || NativeEditor { library: dir.path().join("missing-host"), game_module: dir.path().join("missing-module"), source: None };
    let err = router(Config { native_editor: Some(editor()), ..Config::default() }).unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
    assert!(router(Config { workspace_dir: Some(workspace.clone()), native_editor: Some(editor()), ..Config::default() }).is_err());
    assert!(!workspace.exists());
}

#[cfg(all(feature = "editor-ffi", unix))]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn live_stage3_editor_ffi_over_studio_server() {
    let Some(library) = std::env::var_os("OPENBOF_EDITOR_HOST").filter(|path| !path.is_empty()) else {
        return;
    };
    let dir = tempdir().unwrap();
    let native_editor = std::env::var_os("OPENBOF_EDITOR_STARTER").map(|module| {
        let source = dir.path().join("source");
        fs::create_dir(&source).unwrap();
        fs::write(source.join("CHECK.TXT"), b"fixture").unwrap();
        NativeEditor { library: library.into(), game_module: module.into(), source: Some(bof3_studio_server::EditorSource::Disc(source)) }
    });
    let with_starter = native_editor.is_some();
    let app = router(Config { workspace_dir: Some(dir.path().join("workspace")), native_editor, ..Config::default() }).unwrap();

    let caps = json_body(&app, "/api/v1/capabilities").await;
    assert_eq!(caps["studio"], true);
    assert_eq!(caps["engine_backend"], "dynamic_ffi");
    let remote = Request::get("/api/v1/studio/engine/ws").header(header::HOST, "localhost").header(header::ORIGIN, "https://other.example").body(Body::empty()).unwrap();
    assert_eq!(send(&app, remote).await.status(), StatusCode::FORBIDDEN);
    assert_eq!(caps["binary_ws"], true);
    assert_eq!(caps["sse_events"], true);

    let post_json = |uri: &'static str, payload: &'static str| send(&app, Request::post(uri).header(header::CONTENT_TYPE, "application/json").body(Body::from(payload)).unwrap());

    assert_eq!(post_json("/api/v1/studio/engine/mode", r#"{"action":"play"}"#).await.status(), StatusCode::OK);
    assert_eq!(post_json("/api/v1/studio/engine/mode", r#"{"action":"step"}"#).await.status(), StatusCode::OK);
    let st = json_body(&app, "/api/v1/studio/engine/status").await;
    assert_eq!(st["mode"], "paused");
    assert!(st["metrics"]["frame_index"].as_u64().unwrap_or(0) >= 1);
    if with_starter {
        let frame = "/api/v1/studio/engine/frame?w=320&h=180";
        let before = bytes(get(&app, frame).await).await;
        assert_eq!(post_json("/api/v1/studio/engine/command", r#"{"command":"score_player"}"#).await.status(), StatusCode::OK);
        let state = json_body(&app, "/api/v1/studio/engine/state?domain=oracle").await;
        assert_eq!(state["player_score"], 1);
        assert_eq!(state["commands"], 1);
        assert_eq!(state["ticks"], st["metrics"]["frame_index"]);
        assert_ne!(bytes(get(&app, frame).await).await, before);
        let read = post_json("/api/v1/studio/engine/command", r#"{"command":"vfs_read disc/check.txt"}"#).await;
        assert_eq!(serde_json::from_slice::<Value>(&bytes(read).await).unwrap()["reply"], "fixture");
        assert_eq!(json_body(&app, "/api/v1/vfs/index").await["files"], json!([]));
        assert_eq!(caps["disc_attached"], false);
    }

    let routes = ["/api/v1/studio/engine/status", "/api/v1/studio/engine/entities", "/api/v1/studio/engine/frame?w=64&h=64"];
    let mut tasks = Vec::new();
    for path in routes.into_iter().cycle().take(8) {
        let app_c = app.clone();
        tasks.push(tokio::spawn(async move {
            let resp = get(&app_c, path).await;
            assert_eq!(resp.status(), StatusCode::OK, "concurrent request to {path} failed");
            assert!(!bytes(resp).await.is_empty(), "empty response from {path}");
        }));
    }
    for task in tasks {
        task.await.expect("join concurrent task");
    }

    assert_eq!(post_json("/api/v1/studio/engine/mode", r#"{"action":"stop"}"#).await.status(), StatusCode::OK);
}

fn setup_dual_router_fixtures(root: &std::path::Path, public_site_url: Option<String>) -> Config {
    let previews = root.join("previews");
    let private = root.join("private");
    let engines = root.join("engines");
    let disc = root.join("disc.bin");
    let slices = root.join("slices");
    let mods = root.join("mods");
    let vfs = root.join("vfs");
    let workspace = root.join("workspace");
    let remaster_work = root.join("remaster-work");
    let remaster_out = root.join("remaster-out");
    let modpacks = root.join("modpacks");
    let engine_bin = root.join("engine-bin");

    for dir in [
        previews.join("previews"),
        previews.join("studio"),
        previews.join("bof3-previews/studio"),
        previews.join("bof3-previews/private"),
        previews.join("mix"),
        previews.join("preview"),
        private.clone(),
        engines.join("bof3-enhanced"),
        slices.join("s1"),
        mods.join("p"),
        vfs.clone(),
        workspace.clone(),
        remaster_work.clone(),
        remaster_out.clone(),
        modpacks.clone(),
    ] {
        fs::create_dir_all(dir).unwrap();
    }
    fs::write(previews.join("index.html"), "<!doctype html><html><head><title>Site</title></head><body>ok</body></html>").unwrap();
    fs::write(previews.join("previews/catalog.json"), json!({"tracks": [{"id": "demo", "title": "Demo", "summary": "Public track"}]}).to_string()).unwrap();
    fs::write(previews.join("studio/index.html"), "studio-leak").unwrap();
    fs::write(previews.join("bof3-previews/studio/index.html"), "studio-leak").unwrap();
    fs::write(previews.join("bof3-previews/private/secret.png"), b"leak").unwrap();
    fs::write(previews.join("mix/index.html"), "mix-leak").unwrap();
    fs::write(previews.join("preview/images.zip"), b"zip-leak").unwrap();
    fs::write(private.join("secret.png"), b"private-bytes").unwrap();
    fs::write(engines.join("bof3-enhanced/index.html"), "<!doctype html><html><body>engine</body></html>").unwrap();
    fs::write(&disc, vec![0u8; 2352]).unwrap();
    fs::write(slices.join("s1/manifest.json"), "{}").unwrap();
    fs::write(mods.join("p/a"), b"mod-a").unwrap();
    fs::write(vfs.join("a"), b"vfs-a").unwrap();
    fs::write(&engine_bin, b"stub").unwrap();

    Config {
        disc: Some(disc),
        slices_dir: Some(slices),
        mods_dir: Some(mods),
        vfs_dir: Some(vfs),
        previews_dir: Some(previews),
        private_dir: Some(private),
        engine_dir: Some(engines),
        default_engine: Some("bof3-enhanced".into()),
        engine_bin: Some(engine_bin),
        workspace_dir: Some(workspace),
        public_url: Some("https://studio.lab.example".into()),
        public_site_url,
        cors_origins: vec!["https://previews.example".into()],
        remaster_work: Some(remaster_work),
        remaster_out: Some(remaster_out),
        modpacks_dir: Some(modpacks),
        ..Config::default()
    }
}

async fn assert_public_blocked_routes(public: &Router) {
    let blocked = [
        "/studio",
        "/studio/",
        "/studio/engine",
        "/studio/engine/",
        "/bof3-previews/studio",
        "/bof3-previews/studio/index.html",
        "/api/v1/studio/status",
        "/api/v1/studio/engine/views",
        "/api/v1/studio/engine/preview",
        "/api/v1/studio/engine/select",
        "/api/v1/studio/engine/status",
        "/api/v1/studio/engine/frame",
        "/api/v1/studio/engine/ws",
        "/api/v1/studio/engine/entities",
        "/api/v1/studio/engine/state",
        "/api/v1/studio/engine/command",
        "/api/v1/studio/engine/field",
        "/api/v1/studio/engine/field/mod",
        "/api/v1/capture",
        "/api/v1/disc/info",
        "/api/v1/disc/range",
        "/api/v1/disc/bin",
        "/api/v1/slices/s1/manifest",
        "/api/v1/slices/s1/state",
        "/api/v1/vfs/index",
        "/api/v1/vfs/file/a",
        "/api/v1/mods/list",
        "/api/v1/mods/catalog",
        "/api/v1/mods/state",
        "/api/v1/mods/install",
        "/api/v1/mods/p/a",
        "/api/v1/remaster/status",
        "/api/v1/modpacks/preview/images.zip",
        "/api/v1/modpacks/mix",
        "/mix",
        "/mix/subset",
        "/preview/images.zip",
        "/bof3-previews/private",
        "/bof3-previews/private/",
        "/bof3-previews/private/secret.png",
    ];
    for path in blocked {
        for method in [Method::GET, Method::HEAD] {
            let resp = send(public, Request::builder().method(method.clone()).uri(path).body(Body::empty()).unwrap()).await;
            assert_eq!(resp.status(), StatusCode::NOT_FOUND, "{method} {path} should be 404 on public router");
        }
        for method in [Method::POST, Method::PUT, Method::PATCH, Method::DELETE] {
            let resp = send(public, Request::builder().method(method.clone()).uri(path).body(Body::empty()).unwrap()).await;
            assert_eq!(resp.status(), StatusCode::METHOD_NOT_ALLOWED, "{method} {path} should be 405 on public router");
            assert_eq!(resp.headers()[header::ALLOW], "GET, HEAD, OPTIONS");
        }
    }
}

#[tokio::test]
async fn dual_routers_isolate_public_previews_from_studio_and_private_routes() {
    let root = tempdir().unwrap();
    let DualRouters { studio, public } = dual_routers(setup_dual_router_fixtures(root.path(), Some("https://previews.example".into()))).unwrap();

    // Private Studio router keeps every configured capability enabled.
    let studio_health = json_body(&studio, "/api/v1/health").await;
    assert_eq!(studio_health["ok"], true);
    assert_eq!(studio_health["studio"], true);
    assert_eq!(studio_health["disc"], true);
    assert_eq!(studio_health["capture"], true);
    assert_eq!(studio_health["slices"], true);
    assert_eq!(studio_health["mods"], true);
    assert_eq!(studio_health["default_engine"], "bof3-enhanced");

    let studio_caps = json_body(&studio, "/api/v1/capabilities").await;
    assert_eq!(studio_caps["studio"], true);
    assert_eq!(studio_caps["disc_attached"], true);
    assert!(studio_caps["workspaces"].as_array().unwrap().iter().any(|w| w == "pipeline"));

    for path in ["/studio/", "/api/v1/studio/engine/status", "/api/v1/disc/info", "/api/v1/mods/list", "/api/v1/slices/s1/manifest", "/api/v1/vfs/index", "/bof3-previews/private/secret.png"] {
        assert_eq!(get(&studio, path).await.status(), StatusCode::OK, "studio route {path} should be 200");
    }
    let studio_track = String::from_utf8(bytes(get(&studio, "/p/demo/").await).await.to_vec()).unwrap();
    assert!(studio_track.contains("https://studio.lab.example/p/demo/"));

    // Public router reports studio/disc/capture/slices/mods false and serves only public routes.
    for health_path in ["/health", "/api/v1/health"] {
        let resp = get(&public, health_path).await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(resp.headers()[header::CACHE_CONTROL].to_str().unwrap().contains("no-store"));
        let body: Value = serde_json::from_slice(&bytes(resp).await).unwrap();
        assert_eq!(body["ok"], true);
        assert_eq!(body["studio"], false);
        assert_eq!(body["disc"], false);
        assert_eq!(body["capture"], false);
        assert_eq!(body["slices"], false);
        assert_eq!(body["mods"], false);
        assert!(body.get("native_editor").is_none());
        assert_eq!(body["default_engine"], "bof3-enhanced");
        assert_eq!(body["engine_url"], "/engines/latest/");
    }

    let pub_caps = json_body(&public, "/api/v1/capabilities").await;
    assert_eq!(pub_caps, json!({"schema": 1, "studio": false, "workspaces": [], "disc_attached": false, "static_ui": true, "binary_ws": false, "sse_events": false}));

    for path in ["/", "/bof3-previews/", "/p/demo/", "/play/", "/api/v1/engines", "/engines/latest/"] {
        assert_eq!(get(&public, path).await.status(), StatusCode::OK, "public route {path} should be 200");
    }
    assert_eq!(send(&public, Request::head("/").body(Body::empty()).unwrap()).await.status(), StatusCode::OK);

    let pub_track = String::from_utf8(bytes(get(&public, "/p/demo/").await).await.to_vec()).unwrap();
    assert!(pub_track.contains("https://previews.example/p/demo/"));
    assert!(!pub_track.contains("studio.lab.example"));

    let pub_play = String::from_utf8(bytes(get(&public, "/play/").await).await.to_vec()).unwrap();
    assert!(pub_play.contains("https://previews.example/play/"));
    assert!(!pub_play.contains("studio.lab.example"));

    assert_public_blocked_routes(&public).await;

    for mounted in ["/", "/health", "/api/v1/health", "/api/v1/capabilities", "/api/v1/engines", "/play/"] {
        for method in [Method::POST, Method::PUT, Method::PATCH, Method::DELETE] {
            let resp = send(&public, Request::builder().method(method.clone()).uri(mounted).body(Body::empty()).unwrap()).await;
            assert_eq!(resp.status(), StatusCode::METHOD_NOT_ALLOWED, "{method} {mounted} should be 405 on public router");
            assert_eq!(resp.headers()[header::ALLOW], "GET, HEAD, OPTIONS");
        }
    }

    let api_opt = send(&public, Request::builder().method(Method::OPTIONS).uri("/api/v1/health").header(header::ORIGIN, "https://previews.example").body(Body::empty()).unwrap()).await;
    assert_eq!(api_opt.status(), StatusCode::NO_CONTENT);
    assert_eq!(api_opt.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN], "https://previews.example");
    assert_eq!(api_opt.headers()[header::ACCESS_CONTROL_ALLOW_METHODS], "GET, HEAD, OPTIONS");

    let root_opt = send(&public, Request::builder().method(Method::OPTIONS).uri("/").body(Body::empty()).unwrap()).await;
    assert_eq!(root_opt.status(), StatusCode::NO_CONTENT);
    assert_eq!(root_opt.headers()[header::ALLOW], "GET, HEAD, OPTIONS");

    // Without public_site_url, public OG tags derive origin from request headers and never leak Studio URL.
    let fallback_root = tempdir().unwrap();
    let DualRouters { public: fallback_public, .. } = dual_routers(setup_dual_router_fixtures(fallback_root.path(), None)).unwrap();
    let req = Request::get("/p/demo/").header(header::HOST, "previews.bof3.example").header("x-forwarded-proto", "https").body(Body::empty()).unwrap();
    let fallback_html = String::from_utf8(bytes(send(&fallback_public, req).await).await.to_vec()).unwrap();
    assert!(fallback_html.contains("https://previews.bof3.example/p/demo/"));
    assert!(!fallback_html.contains("studio.lab.example"));
}

async fn post_json_zip(app: &Router, uri: &str, body: &Value) -> zip::ZipArchive<std::io::Cursor<Vec<u8>>> {
    let resp = app.clone().oneshot(Request::builder().method("POST").uri(uri).header("content-type", "application/json").body(Body::from(body.to_string())).unwrap()).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let raw = bytes(resp).await;
    zip::ZipArchive::new(std::io::Cursor::new(raw.to_vec())).unwrap()
}

async fn assert_legacy_pk4_mix_emits_zip(app: &Router) {
    let legacy_recipe = json!({
        "version": 1,
        "edition": "hd",
        "profile": "4x",
        "groups": ["areas"],
        "addons": ["faithful-items"]
    });
    let mut zip = post_json_zip(app, "/api/v1/modpacks/mix", &legacy_recipe).await;
    assert!(zip.file_names().all(|name| !name.unwrap().ends_with(".pk4")), "legacy .pk4 mix output must emit canonical .zip");
    for entry in ["mods/hd-4x.zip", "mods/hd-areas-000.zip", "mods/faithful-items.zip"] {
        assert!(zip.by_name(entry).is_ok(), "missing {entry}");
    }
}

async fn assert_subset_emits_zip(app: &Router, mix_recipe: &Value, k2: &str) {
    for payload in [json!({ "id": "area:area000", "recipe": mix_recipe }), json!({ "keys": [k2], "recipe": mix_recipe })] {
        let mut zip = post_json_zip(app, "/api/v1/modpacks/mix/subset", &payload).await;
        for entry in ["selection.json", "recipe.json", "README.txt"] {
            assert!(zip.by_name(entry).is_ok(), "missing {entry}");
        }
        assert!(
            zip.file_names().any(|name| {
                let name = name.unwrap();
                name.starts_with("mods/subset-") && name.ends_with(".zip")
            }),
            "subset output must emit canonical .zip"
        );
        assert!(zip.file_names().all(|name| !name.unwrap().ends_with(".pk4")), "subset output must not emit .pk4");
    }
}

#[tokio::test]
async fn mods_prefer_zip_primary_with_transparent_pk4_fallback() {
    let (_root, work, out) = remaster_fixture();
    let mods = out.join("mods");
    fs::create_dir_all(&mods).unwrap();
    write_test_zip(&mods.join("alpha.zip"), &[("a", b"zip-data")]);
    write_test_zip(&mods.join("legacy.pk4"), &[("a", b"pk4-data")]);
    fs::write(
        mods.join("catalog.toml"),
        "schema = 1\nversion = 1\n[[packs]]\nid = \"alpha\"\nname = \"Alpha\"\nversion = \"1\"\ncategory = \"mod\"\nurl = \"alpha\"\n[[packs]]\nid = \"legacy\"\nname = \"Legacy\"\nversion = \"1\"\ncategory = \"mod\"\nurl = \"legacy\"\n[[packs]]\nid = \"absent\"\nname = \"Absent\"\nversion = \"1\"\ncategory = \"mod\"\nurl = \"absent\"\n",
    )
    .unwrap();

    let t4 = out.join("t4-packages");
    let zip_pkg = t4.join("modern.zip");
    let pk4_pkg = t4.join("compat.pk4");
    let (zip_bytes, zip_sha) = write_test_zip(&zip_pkg, &[("mod.toml", b"id = \"modern\"\n")]);
    let (pk4_bytes, pk4_sha) = write_test_zip(&pk4_pkg, &[("mod.toml", b"id = \"compat\"\n")]);
    fs::write(
        t4.join("packages.json"),
        json!({
            "packs": [
                { "zip_path": zip_pkg.to_string_lossy(), "bytes": zip_bytes, "sha256": zip_sha },
                { "pk4_path": pk4_pkg.to_string_lossy(), "bytes": pk4_bytes, "sha256": pk4_sha }
            ]
        })
        .to_string(),
    )
    .unwrap();

    let app = router(Config { mods_dir: Some(mods), remaster_work: Some(work), remaster_out: Some(out), ..Config::default() }).unwrap();

    assert_eq!(json_body(&app, "/api/v1/mods/list").await, json!({ "packs": ["alpha.zip", "legacy.pk4"] }));
    let catalog = json_body(&app, "/api/v1/mods/catalog").await;
    let packs = catalog["packs"].as_array().unwrap();
    assert_eq!(packs.iter().find(|p| p["id"] == "alpha").unwrap()["installed"], true);
    assert_eq!(packs.iter().find(|p| p["id"] == "legacy").unwrap()["installed"], true);
    assert_eq!(packs.iter().find(|p| p["id"] == "absent").unwrap()["installed"], false);

    assert_eq!(bytes(get(&app, "/api/v1/mods/alpha.zip/a").await).await, "zip-data");
    assert_eq!(bytes(get(&app, "/api/v1/mods/legacy.pk4/a").await).await, "pk4-data");
    assert_eq!(bytes(get(&app, "/api/v1/vfs/alpha.zip/a").await).await, "zip-data");
    assert_eq!(bytes(get(&app, "/api/v1/vfs/legacy.pk4/a").await).await, "pk4-data");

    let remaster_idx = json_body(&app, "/api/v1/remaster/index").await;
    let names: Vec<&str> = remaster_idx["summary"]["t4"]["packs"].as_array().unwrap().iter().map(|p| p["name"].as_str().unwrap()).collect();
    assert_eq!(names, vec!["modern.zip", "compat.pk4"]);
}

#[tokio::test]
async fn studio_openbof3_all_states_preview_and_engine_switching() {
    let root = tempdir().unwrap();
    let cfg = setup_dual_router_fixtures(root.path(), Some("https://previews.example".into()));
    fs::create_dir_all(cfg.engine_dir.as_ref().unwrap().join("openbof3")).unwrap();
    fs::write(cfg.engine_dir.as_ref().unwrap().join("openbof3/index.html"), b"<!doctype html><title>OpenBOF3</title>").unwrap();
    let DualRouters { studio, public } = dual_routers(cfg).unwrap();

    // Views catalog lists all 10 OpenBOF3 preview views and both mounted WASM engines.
    let catalog = json_body(&studio, "/api/v1/studio/engine/views").await;
    let view_ids: Vec<&str> = catalog["views"].as_array().unwrap().iter().map(|v| v["id"].as_str().unwrap()).collect();
    assert_eq!(view_ids, vec!["field", "battle", "spells", "camp", "dialogue", "fishing", "fairy_village", "dragon_forms", "shaders_mods", "menus_ui"]);
    assert_eq!(catalog["engines"], json!(["bof3-enhanced", "openbof3"]));
    assert_eq!(catalog["active_engine"], "bof3-enhanced");
    assert_eq!(catalog["state_domains"].as_array().unwrap().len(), 12);

    // Every preview view applies cleanly on the Studio router.
    for view in view_ids {
        let payload = json!({ "view": view, "area_id": 24, "camera_offset_y": -16, "lighting": true, "ao": true, "shadows": true });
        let resp = send(&studio, Request::post("/api/v1/studio/engine/preview").header(header::CONTENT_TYPE, "application/json").body(Body::from(payload.to_string())).unwrap()).await;
        assert_eq!(resp.status(), StatusCode::OK, "preview view {view} failed");
        let body: Value = serde_json::from_slice(&bytes(resp).await).unwrap();
        assert_eq!(body["ok"], true);
        assert_eq!(body["view"], view);
    }

    // Combined state patch, asset reload, spell parameters, and play mode update apply atomically.
    let rich_payload = json!({
        "view": "spells",
        "encounter_id": 12,
        "spell_id": 42,
        "caster": "ryu",
        "state_domain": "party",
        "state_patch": { "zenny": 7777 },
        "reload_asset": "textures/hero.png",
        "mode": "play",
    });
    let rich_resp = send(&studio, Request::post("/api/v1/studio/engine/preview").header(header::CONTENT_TYPE, "application/json").body(Body::from(rich_payload.to_string())).unwrap()).await;
    assert_eq!(rich_resp.status(), StatusCode::OK);
    let rich_body: Value = serde_json::from_slice(&bytes(rich_resp).await).unwrap();
    assert_eq!(rich_body["mode"], "playing");
    assert_eq!(rich_body["state"]["party"]["zenny"], 7777);
    let applied: Vec<&str> = rich_body["applied"].as_array().unwrap().iter().map(|v| v.as_str().unwrap()).collect();
    for expected in ["state:party", "reload:textures/hero.png", "mode:playing"] {
        assert!(applied.contains(&expected), "missing {expected} in applied={applied:?}");
    }

    // Invalid preview parameters fail closed with 400.
    for bad in [
        json!({ "view": "unknown" }),
        json!({ "view": "field", "area_id": 200 }),
        json!({ "view": "battle", "encounter_id": 0 }),
        json!({ "view": "spells", "spell_id": 228 }),
        json!({ "view": "spells", "caster": "invalid_caster" }),
        json!({ "view": "field", "camera_offset_y": 4096 }),
        json!({ "view": "field", "state_domain": "bogus" }),
        json!({ "view": "field", "state_patch": { "zoom": 1.2 } }),
        json!({ "view": "shaders_mods", "reload_asset": "../escape.png" }),
        json!({ "view": "field", "mode": "warp" }),
    ] {
        let resp = send(&studio, Request::post("/api/v1/studio/engine/preview").header(header::CONTENT_TYPE, "application/json").body(Body::from(bad.to_string())).unwrap()).await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "expected 400 for {bad}");
    }

    // Switching Studio's active engine leaves the public listener pinned to the configured default.
    let switch_resp = send(&studio, Request::post("/api/v1/studio/engine/select").header(header::CONTENT_TYPE, "application/json").body(Body::from(r#"{"engine":"openbof3"}"#)).unwrap()).await;
    assert_eq!(switch_resp.status(), StatusCode::OK);
    let switched: Value = serde_json::from_slice(&bytes(switch_resp).await).unwrap();
    assert_eq!(switched["engine"], "openbof3");
    assert_eq!(json_body(&studio, "/api/v1/health").await["default_engine"], "openbof3");
    assert_eq!(json_body(&studio, "/api/v1/engines").await["default"], "openbof3");
    assert_eq!(bytes(get(&studio, "/engines/latest/").await).await, "<!doctype html><title>OpenBOF3</title>");
    assert_eq!(json_body(&public, "/api/v1/health").await["default_engine"], "bof3-enhanced");
    assert_eq!(json_body(&public, "/api/v1/engines").await["default"], "bof3-enhanced");

    let missing_resp = send(&studio, Request::post("/api/v1/studio/engine/select").header(header::CONTENT_TYPE, "application/json").body(Body::from(r#"{"engine":"missing"}"#)).unwrap()).await;
    assert_eq!(missing_resp.status(), StatusCode::NOT_FOUND);
    let bad_resp = send(&studio, Request::post("/api/v1/studio/engine/select").header(header::CONTENT_TYPE, "application/json").body(Body::from(r#"{"engine":"../escape"}"#)).unwrap()).await;
    assert_eq!(bad_resp.status(), StatusCode::BAD_REQUEST);

    // Read-only mode blocks both mutating Studio endpoints with 403.
    let ro_dir = tempdir().unwrap();
    let mut ro_cfg = setup_dual_router_fixtures(ro_dir.path(), None);
    ro_cfg.read_only = true;
    let ro_app = router(ro_cfg).unwrap();
    for (uri, body) in [("/api/v1/studio/engine/preview", r#"{"view":"field"}"#), ("/api/v1/studio/engine/select", r#"{"engine":"bof3-enhanced"}"#)] {
        let resp = send(&ro_app, Request::post(uri).header(header::CONTENT_TYPE, "application/json").body(Body::from(body)).unwrap()).await;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN, "read-only POST {uri} should be 403");
    }
}

fn summarize_latencies(label: &str, mut samples_us: Vec<u128>, total_secs: f64, bytes_per_req: usize) {
    samples_us.sort_unstable();
    let count = samples_us.len();
    let p50 = samples_us[count / 2];
    let p99 = samples_us[(count * 99) / 100];
    let rps = count as f64 / total_secs;
    let mib_s = (count * bytes_per_req) as f64 / (1024.0 * 1024.0) / total_secs;
    println!("BENCH {label}: req/s={rps:.0} MiB/s={mib_s:.1} p50={p50}us p99={p99}us n={count}");
}

async fn bench_disc_warm(app: &Router, blocks: usize, iters: usize) {
    let mut samples = Vec::with_capacity(iters);
    // Warm the target block set into the SIEVE cache.
    for b in 0..blocks {
        let start = b * 65536;
        let end = start + 65535;
        let resp = send(app, Request::get(DISC).header(header::RANGE, format!("bytes={start}-{end}")).body(Body::empty()).unwrap()).await;
        assert_eq!(resp.status(), StatusCode::PARTIAL_CONTENT);
        let _ = to_bytes(resp.into_body(), 128 * 1024).await.unwrap();
    }
    let t0 = std::time::Instant::now();
    for i in 0..iters {
        let b = (i * 37) % blocks;
        let start = b * 65536;
        let end = start + 65535;
        let s = std::time::Instant::now();
        let resp = send(app, Request::get(DISC).header(header::RANGE, format!("bytes={start}-{end}")).body(Body::empty()).unwrap()).await;
        assert_eq!(resp.status(), StatusCode::PARTIAL_CONTENT);
        let body = to_bytes(resp.into_body(), 128 * 1024).await.unwrap();
        assert_eq!(body.len(), 65536);
        samples.push(s.elapsed().as_micros());
    }
    summarize_latencies(&format!("disc_warm_{blocks}blk_64k"), samples, t0.elapsed().as_secs_f64(), 65536);
}

struct BenchCase<'a> {
    label: &'a str,
    uri: &'a str,
    range_hdr: Option<&'a str>,
    iters: usize,
    expected_bytes: usize,
}

async fn bench_get(app: &Router, case: BenchCase<'_>) -> usize {
    for _ in 0..16 {
        let mut req = Request::get(case.uri);
        if let Some(r) = case.range_hdr {
            req = req.header(header::RANGE, r);
        }
        let resp = send(app, req.body(Body::empty()).unwrap()).await;
        let _ = to_bytes(resp.into_body(), 256 * 1024).await.unwrap();
    }
    let mut samples = Vec::with_capacity(case.iters);
    let t0 = std::time::Instant::now();
    for _ in 0..case.iters {
        let mut req = Request::get(case.uri);
        if let Some(r) = case.range_hdr {
            req = req.header(header::RANGE, r);
        }
        let s = std::time::Instant::now();
        let resp = send(app, req.body(Body::empty()).unwrap()).await;
        let body = to_bytes(resp.into_body(), 256 * 1024).await.unwrap();
        assert_eq!(body.len(), case.expected_bytes);
        samples.push(s.elapsed().as_micros());
    }
    summarize_latencies(case.label, samples, t0.elapsed().as_secs_f64(), case.expected_bytes);
    case.iters
}

#[tokio::test]
#[ignore = "manual release hot-path benchmark"]
async fn perf_hot_paths() {
    let root = tempdir().unwrap();
    let disc_path = root.path().join("disc.bin");
    {
        let mut file = File::create(&disc_path).unwrap();
        let block = vec![0x5Au8; 65536];
        for _ in 0..1024 {
            file.write_all(&block).unwrap();
        }
    }
    let vfs_dir = root.path().join("vfs");
    fs::create_dir_all(&vfs_dir).unwrap();
    let data_4k = vec![0x41u8; 4096];
    let data_64k = vec![0x42u8; 65536];
    write_test_zip(&vfs_dir.join("stored.zip"), &[("small.bin", &data_4k), ("chunk.bin", &data_64k)]);

    let engines_dir = root.path().join("engines");
    fs::create_dir_all(engines_dir.join("bof3-enhanced")).unwrap();
    fs::create_dir_all(engines_dir.join("openbof3")).unwrap();
    fs::write(engines_dir.join("bof3-enhanced/index.html"), b"<!doctype html>").unwrap();
    fs::write(engines_dir.join("openbof3/index.html"), b"<!doctype html>").unwrap();

    let app = router(Config { disc: Some(disc_path), vfs_dir: Some(vfs_dir), engine_dir: Some(engines_dir), cache_mb: Some(64), ..Config::default() }).unwrap();

    bench_disc_warm(&app, 256, 2000).await;
    bench_disc_warm(&app, 1024, 2000).await;
    let health_len = bytes(get(&app, "/api/v1/health").await).await.len();
    let engines_len = bytes(get(&app, "/api/v1/engines").await).await.len();
    let mut total_iters = 0usize;
    for case in [
        BenchCase { label: "vfs_zip_full_4k", uri: "/api/v1/vfs/stored.zip/small.bin", range_hdr: None, iters: 1000, expected_bytes: 4096 },
        BenchCase { label: "vfs_zip_range_4k", uri: "/api/v1/vfs/stored.zip/small.bin", range_hdr: Some("bytes=0-4095"), iters: 1000, expected_bytes: 4096 },
        BenchCase { label: "vfs_zip_full_64k", uri: "/api/v1/vfs/stored.zip/chunk.bin", range_hdr: None, iters: 1000, expected_bytes: 65536 },
        BenchCase { label: "vfs_zip_range_64k", uri: "/api/v1/vfs/stored.zip/chunk.bin", range_hdr: Some("bytes=0-65535"), iters: 1000, expected_bytes: 65536 },
        BenchCase { label: "api_health", uri: "/api/v1/health", range_hdr: None, iters: 2000, expected_bytes: health_len },
        BenchCase { label: "api_engines", uri: "/api/v1/engines", range_hdr: None, iters: 2000, expected_bytes: engines_len },
    ] {
        total_iters += bench_get(&app, case).await;
    }
    assert_eq!(total_iters, 8000);
}
