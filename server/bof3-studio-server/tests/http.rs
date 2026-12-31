use std::fs::{self, File};
use std::io::{Seek, SeekFrom, Write};

use axum::Router;
use axum::body::{Body, Bytes, to_bytes};
use axum::http::{Request, StatusCode, header};
use axum::response::Response;
use bof3_studio_server::{Config, router};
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

    for uri in [DISC, DISC_BIN] {
        let head = send(&app, Request::head(uri).body(Body::empty()).unwrap()).await;
        assert_eq!(head.status(), StatusCode::OK);
        assert_eq!(head.headers()[header::CONTENT_LENGTH], "262148");
        assert_eq!(head.headers()[header::ETAG], tag);

        let matched = Request::get(uri).header(header::RANGE, "bytes=262143-262146").header(header::IF_MATCH, &tag).body(Body::empty()).unwrap();
        let response = send(&app, matched).await;
        assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(response.headers()[header::CONTENT_RANGE], "bytes 262143-262146/262148");
        assert_eq!(response.headers()[header::ETAG], tag);
        assert_eq!(bytes(response).await, "bcde");

        for bad in ["\"stale\"", "W/\"stale\"", "bogus"] {
            let mismatch = Request::get(uri).header(header::RANGE, "bytes=262143-262146").header(header::IF_MATCH, bad).body(Body::empty()).unwrap();
            assert_eq!(send(&app, mismatch).await.status(), StatusCode::PRECONDITION_FAILED);

            let stale_range = Request::get(uri).header(header::RANGE, "bytes=262143-262146").header(header::IF_RANGE, bad).body(Body::empty()).unwrap();
            assert_eq!(send(&app, stale_range).await.status(), StatusCode::PRECONDITION_FAILED);
        }

        let matched_range = Request::get(uri).header(header::RANGE, "bytes=262143-262146").header(header::IF_RANGE, &tag).body(Body::empty()).unwrap();
        let response = send(&app, matched_range).await;
        assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(bytes(response).await, "bcde");
    }

    assert_eq!(get(&app, DISC).await.status(), StatusCode::RANGE_NOT_SATISFIABLE);
    assert_eq!(get(&app, DISC_BIN).await.status(), StatusCode::RANGE_NOT_SATISFIABLE);
    for invalid in ["bytes=262148-", "bytes=0-1,4-5", "bytes=-0", "bogus"] {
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

    for prefix in ["/api/v1/vfs", "/api/v1/vfs/file"] {
        let full = get(&app, &format!("{prefix}/emi/bin/test.emi/1")).await;
        assert_eq!(full.status(), StatusCode::OK);
        assert_eq!(full.headers()[header::CONTENT_LENGTH], "2048");
        assert_eq!(bytes(full).await, emi_entry);

        let slice = send(&app, Request::get(format!("{prefix}/emi/bin/test.emi/1")).header(header::RANGE, "bytes=10-19").body(Body::empty()).unwrap()).await;
        assert_eq!(slice.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(slice.headers()[header::CONTENT_RANGE], "bytes 10-19/2048");
        assert_eq!(bytes(slice).await, &emi_entry[10..20]);

        assert_eq!(bytes(get(&app, &format!("{prefix}/art/a%20b")).await).await, "hello!");
        assert_eq!(bytes(get(&app, &format!("{prefix}/top.bin")).await).await, "topdata");
        let top_slice = send(&app, Request::get(format!("{prefix}/top.bin")).header(header::RANGE, "bytes=3-6").body(Body::empty()).unwrap()).await;
        assert_eq!(top_slice.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(bytes(top_slice).await, "data");

        assert_eq!(bytes(get(&app, &format!("{prefix}/pack.pk4/ui/icon")).await).await, "pk4icon");
        let zip_slice = send(&app, Request::get(format!("{prefix}/pack.pk4/stored")).header(header::RANGE, "bytes=1-3").body(Body::empty()).unwrap()).await;
        assert_eq!(zip_slice.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(bytes(zip_slice).await, "tor");

        assert_eq!(get(&app, &format!("{prefix}/pack.pk4")).await.status(), StatusCode::NOT_FOUND);
        assert_eq!(get(&app, &format!("{prefix}/%2e%2e/secret")).await.status(), StatusCode::BAD_REQUEST);
        assert_eq!(get(&app, &format!("{prefix}/pack.pk4/%2e%2e/secret")).await.status(), StatusCode::BAD_REQUEST);
        #[cfg(unix)]
        {
            assert_eq!(get(&app, &format!("{prefix}/escape")).await.status(), StatusCode::FORBIDDEN);
            assert_eq!(get(&app, &format!("{prefix}/emi/escape")).await.status(), StatusCode::FORBIDDEN);
        }
    }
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
    fs::create_dir(&engines).unwrap();
    fs::write(engines.join("engine.wasm"), b"wasm").unwrap();
    let app = router(Config { previews_dir: Some(root.path().to_owned()), engine_dir: Some(engines), ..Config::default() }).unwrap();
    assert_eq!(json_body(&app, "/api/v1/health").await, json!({"ok":true,"disc":false,"capture":false,"studio":false,"default_engine":"engine.wasm","engine_url":"/engines/latest/"}));
    assert_eq!(get(&app, DISC).await.status(), StatusCode::NOT_FOUND);
    assert_eq!(get(&app, "/api/v1/disc/info").await.status(), StatusCode::NOT_FOUND);
    assert_eq!(bytes(get(&app, "/").await).await, "preview");
    assert_eq!(
        json_body(&app, "/api/v1/engines").await,
        json!({"engines":["engine.wasm"],"default":"engine.wasm","latest":"/engines/latest/","entries":[{"id":"engine.wasm","label":"engine.wasm","url":"/engines/engine.wasm/","latest":true}]})
    );
    let wasm = get(&app, "/engines/engine.wasm").await;
    assert_eq!(wasm.headers()[header::CONTENT_TYPE], "application/wasm");
    assert_eq!(bytes(wasm).await, "wasm");
    for uri in ["/", "/bof3-previews/", "/engines/engine.wasm", "/bof3-previews/assets/app-abc123.js"] {
        let response = send(&app, Request::get(uri).header(header::ACCEPT_ENCODING, "gzip").body(Body::empty()).unwrap()).await;
        assert_eq!(response.headers()[header::CONTENT_ENCODING], "gzip");
        assert_eq!(response.headers()[header::VARY], "accept-encoding");
        assert_eq!(response.headers()[header::CACHE_CONTROL], if uri.contains("/assets/") { "public, max-age=31536000, immutable" } else { "public, no-cache" });
        let tag = &response.headers()[header::ETAG];
        let cached = Request::get(uri).header(header::IF_NONE_MATCH, tag).header(header::ACCEPT_ENCODING, "gzip").body(Body::empty()).unwrap();
        assert_eq!(send(&app, cached).await.status(), StatusCode::NOT_MODIFIED);
        assert_ne!(get(&app, uri).await.headers()[header::ETAG], tag);
    }
    let uri = "/bof3-previews/clip.mp4";
    let head = send(&app, Request::head(uri).body(Body::empty()).unwrap()).await;
    assert_eq!(head.headers()[header::CONTENT_LENGTH], "10");
    assert_eq!(head.headers()[header::ACCEPT_RANGES], "bytes");
    assert_eq!(head.headers()[header::CACHE_CONTROL], "public, no-cache");
    let tag = head.headers()[header::ETAG].clone();
    assert!(bytes(head).await.is_empty());
    let partial = Request::get(uri).header(header::RANGE, "bytes=3-5").header(header::IF_RANGE, tag).header(header::ACCEPT_ENCODING, "zstd").body(Body::empty()).unwrap();
    let response = send(&app, partial).await;
    assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(response.headers()[header::CONTENT_RANGE], "bytes 3-5/10");
    assert!(!response.headers().contains_key(header::CONTENT_ENCODING));
    assert_eq!(bytes(response).await, "345");
    let whole = send(&app, Request::get(uri).header(header::ACCEPT_ENCODING, "gzip").body(Body::empty()).unwrap()).await;
    assert!(!whole.headers().contains_key(header::CONTENT_ENCODING));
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

    let health_v1 = send(&app, Request::get("/api/v1/health").body(Body::empty()).unwrap()).await;
    assert_eq!(health_v1.status(), StatusCode::OK);
    let health_json: serde_json::Value = serde_json::from_slice(&bytes(health_v1).await).unwrap();
    assert_eq!(health_json["default_engine"], "bof3-enhanced");
    assert_eq!(health_json["engine_url"], "/engines/latest/");

    let engines_res = send(&app, Request::get("/api/v1/engines").body(Body::empty()).unwrap()).await;
    assert_eq!(engines_res.status(), StatusCode::OK);
    let engines_json: serde_json::Value = serde_json::from_slice(&bytes(engines_res).await).unwrap();
    assert_eq!(engines_json["engines"], json!(["bof3-enhanced"]));
    assert_eq!(engines_json["default"], "bof3-enhanced");
    assert_eq!(engines_json["latest"], "/engines/latest/");
    assert_eq!(engines_json["entries"][0]["latest"], true);

    let latest_redirect = send(&app, Request::get("/engines/latest?embed=studio").body(Body::empty()).unwrap()).await;
    assert_eq!(latest_redirect.status(), StatusCode::TEMPORARY_REDIRECT);
    assert_eq!(latest_redirect.headers()[header::LOCATION], "/engines/latest/?embed=studio");

    let latest_index = send(&app, Request::get("/engines/latest/?embed=studio").body(Body::empty()).unwrap()).await;
    assert_eq!(latest_index.status(), StatusCode::OK);
    assert_eq!(latest_index.headers()["cross-origin-opener-policy"], "same-origin");
    assert_eq!(latest_index.headers()["cross-origin-embedder-policy"], "require-corp");
    assert_eq!(bytes(latest_index).await, "<!doctype html><title>BOF3</title>");

    let latest_wasm = send(&app, Request::get("/engines/latest/bof3-enhanced.wasm").body(Body::empty()).unwrap()).await;
    assert_eq!(latest_wasm.status(), StatusCode::OK);
    assert_eq!(latest_wasm.headers()[header::CONTENT_TYPE], "application/wasm");
    assert_eq!(bytes(latest_wasm).await, b"\0asm\x01\0\0\0".as_slice());

    let alt_dir = root.path().join("openbof3");
    fs::create_dir(&alt_dir).unwrap();
    fs::write(alt_dir.join("index.html"), "<!doctype html><title>OpenBOF3</title>").unwrap();
    let custom_app = router(Config { engine_dir: Some(root.path().to_owned()), default_engine: Some("openbof3".to_owned()), ..Config::default() }).unwrap();
    let custom_latest = send(&custom_app, Request::get("/engines/latest/").body(Body::empty()).unwrap()).await;
    assert_eq!(custom_latest.status(), StatusCode::OK);
    assert_eq!(bytes(custom_latest).await, "<!doctype html><title>OpenBOF3</title>");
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
