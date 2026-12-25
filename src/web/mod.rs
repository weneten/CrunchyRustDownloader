pub mod routes;
pub mod state;

use std::{path::PathBuf, sync::Arc, time::Duration};

use tokio::net::TcpListener;

use crate::{
    config::Config,
    error::{CrdlError, Result},
    util,
};

pub use routes::build_router;
pub use state::WebState;

#[derive(Debug, Clone)]
pub struct WebOptions {
    pub host: String,
    pub port: u16,
    pub open_browser: bool,
    pub initial_url: Option<String>,
}

/// Starts the local Web UI HTTP/SSE server and sequential download queue worker.
pub async fn run(config: Config, config_path: PathBuf, opts: WebOptions) -> Result<()> {
    let state = WebState::new(config, config_path, opts.initial_url.clone());
    let worker_handle = tokio::spawn(state::run_queue_worker(Arc::clone(&state)));

    let listener = TcpListener::bind((opts.host.as_str(), opts.port))
        .await
        .map_err(|e| {
            CrdlError::Message(format!(
                "Could not bind Web UI server to {}:{}: {e}",
                opts.host, opts.port
            ))
        })?;
    let actual_addr = listener.local_addr()?;
    let is_wildcard =
        opts.host == "0.0.0.0" || opts.host == "::" || actual_addr.ip().is_unspecified();
    let display_host = if is_wildcard {
        "127.0.0.1".to_string()
    } else if opts.host.contains(':') && !opts.host.starts_with('[') {
        format!("[{}]", opts.host)
    } else {
        opts.host.clone()
    };
    let browser_url = format!("http://{display_host}:{}", actual_addr.port());

    println!("crdl Web UI running at {browser_url}");
    if is_wildcard {
        println!(
            "LAN access is enabled (listening on {actual_addr}). \
             Warning: the local Web UI API has no authentication — only expose on trusted networks!"
        );
    }

    if opts.open_browser {
        if let Err(e) = util::open_browser(&browser_url) {
            tracing::warn!("Could not open browser for {browser_url}: {e}");
        }
    }

    let app = build_router(Arc::clone(&state));
    let server_state = Arc::clone(&state);
    let mut server_task = tokio::spawn(async move {
        axum::serve(listener, app)
            .with_graceful_shutdown(async move {
                let mut rx = server_state.subscribe_shutdown();
                let _ = rx.wait_for(|v| *v).await;
            })
            .await
    });

    tokio::select! {
        res = &mut server_task => {
            state.cancel_active().await;
            if tokio::time::timeout(Duration::from_secs(10), worker_handle)
                .await
                .is_err()
            {
                tracing::warn!("Queue worker did not finish within 10 seconds during shutdown");
            }
            let serve_result = res.map_err(|e| CrdlError::Message(format!("Web UI server task failed: {e}")))?;
            serve_result.map_err(|e| CrdlError::Message(format!("Web UI server error: {e}")))?;
        }
        _ = tokio::signal::ctrl_c() => {
            println!("\nShutting down Web UI (releasing active playback stream if any; press Ctrl+C again to force quit)...");
            tokio::spawn(async {
                if tokio::signal::ctrl_c().await.is_ok() {
                    std::process::exit(130);
                }
            });
            // Signals all open SSE streams to close AND cancels any active download.
            state.cancel_active().await;
            if tokio::time::timeout(Duration::from_secs(10), worker_handle)
                .await
                .is_err()
            {
                tracing::warn!("Queue worker did not finish within 10 seconds during shutdown");
            }
            if tokio::time::timeout(Duration::from_secs(2), &mut server_task)
                .await
                .is_err()
            {
                server_task.abort();
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    use futures::StreamExt;
    use prost::Message;
    use reqwest::{header, Client, StatusCode};
    use rsa::{pkcs8::EncodePrivateKey, rand_core::OsRng, RsaPrivateKey};
    use serde_json::{json, Value};
    use tempfile::TempDir;

    use crate::{
        api::EpisodeInfo,
        archive::{Archive, ArchiveEntry},
        util::EpisodeNumber,
        widevine::{encode_wvd_v2, ClientIdentification},
    };

    struct TestServer {
        _dir: TempDir,
        base_url: String,
        config_path: PathBuf,
        output_dir: PathBuf,
        state: Arc<WebState>,
        client: Client,
        handle: tokio::task::JoinHandle<()>,
    }

    impl Drop for TestServer {
        fn drop(&mut self) {
            self.handle.abort();
        }
    }

    async fn spawn_test_server(mut config: Config) -> TestServer {
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.toml");
        let output_dir = dir.path().join("downloads");
        fs::create_dir_all(&output_dir).unwrap();
        config.output_dir = output_dir.display().to_string();

        let state = WebState::new(config, config_path.clone(), None);
        let app = build_router(Arc::clone(&state));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let client = Client::builder()
            .timeout(Duration::from_secs(10))
            .build()
            .unwrap();

        TestServer {
            _dir: dir,
            base_url: format!("http://{addr}"),
            config_path,
            output_dir,
            state,
            client,
            handle,
        }
    }

    async fn get_json(srv: &TestServer, path: &str) -> (StatusCode, Value) {
        let resp = srv
            .client
            .get(format!("{}{path}", srv.base_url))
            .send()
            .await
            .unwrap();
        let status = resp.status();
        let bytes = resp.bytes().await.unwrap();
        let val = serde_json::from_slice(&bytes).unwrap();
        (status, val)
    }

    async fn post_json(srv: &TestServer, path: &str, body: Value) -> (StatusCode, Value) {
        let resp = srv
            .client
            .post(format!("{}{path}", srv.base_url))
            .header(header::CONTENT_TYPE, "application/json")
            .body(serde_json::to_vec(&body).unwrap())
            .send()
            .await
            .unwrap();
        let status = resp.status();
        let bytes = resp.bytes().await.unwrap();
        let val = serde_json::from_slice(&bytes).unwrap();
        (status, val)
    }

    async fn put_json(srv: &TestServer, path: &str, body: Value) -> (StatusCode, Value) {
        let resp = srv
            .client
            .put(format!("{}{path}", srv.base_url))
            .header(header::CONTENT_TYPE, "application/json")
            .body(serde_json::to_vec(&body).unwrap())
            .send()
            .await
            .unwrap();
        let status = resp.status();
        let bytes = resp.bytes().await.unwrap();
        let val = serde_json::from_slice(&bytes).unwrap();
        (status, val)
    }

    fn make_episode(id: &str, num: i32, title: &str) -> EpisodeInfo {
        EpisodeInfo {
            id: id.to_string(),
            title: title.to_string(),
            series_title: "Solo Leveling".to_string(),
            series_id: "GDKHZEJ0K".to_string(),
            season_id: "GR19V7816".to_string(),
            season_number: 1,
            season_title: "Solo Leveling".to_string(),
            episode_number: EpisodeNumber::from(num),
            audio_locale: "ja-JP".to_string(),
            subtitle_locales: vec!["de-DE".to_string(), "en-US".to_string()],
            ..Default::default()
        }
    }

    fn build_valid_wvd_v2() -> Vec<u8> {
        let key = RsaPrivateKey::new(&mut OsRng, 512).unwrap();
        let der = key.to_pkcs8_der().unwrap();
        let client_id = ClientIdentification {
            r#type: Some(1),
            token: Some(vec![1, 2, 3, 4]),
            ..Default::default()
        }
        .encode_to_vec();
        encode_wvd_v2(1, 3, der.as_bytes(), &client_id)
    }

    #[tokio::test]
    async fn static_assets_return_expected_content_types() {
        let srv = spawn_test_server(Config::default()).await;

        for (path, expected_ct) in [
            ("/", "text/html"),
            ("/assets/style.css", "text/css"),
            ("/style.css", "text/css"),
            ("/assets/app.js", "application/javascript"),
            ("/app.js", "application/javascript"),
        ] {
            let resp = srv
                .client
                .get(format!("{}{path}", srv.base_url))
                .send()
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::OK, "path {path}");
            let ct = resp
                .headers()
                .get(header::CONTENT_TYPE)
                .unwrap()
                .to_str()
                .unwrap();
            assert!(
                ct.contains(expected_ct),
                "path {path}: got {ct}, expected {expected_ct}"
            );
            assert!(!resp.bytes().await.unwrap().is_empty());
        }
    }

    #[tokio::test]
    async fn bootstrap_masks_etp_rt_secret() {
        let cfg = Config {
            etp_rt: "super-secret-cookie-value".to_string(),
            ..Config::default()
        };
        let srv = spawn_test_server(cfg).await;

        let resp = srv
            .client
            .get(format!("{}/api/bootstrap", srv.base_url))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let text = resp.text().await.unwrap();
        assert!(
            !text.contains("super-secret-cookie-value"),
            "raw etp_rt must never leak in bootstrap response"
        );
        let body: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(body["config"]["etp_rt_set"], json!(true));
        assert!(body["config"].get("etp_rt").is_none());
    }

    #[tokio::test]
    async fn config_put_validates_and_persists_with_0600() {
        let srv = spawn_test_server(Config::default()).await;

        // Invalid template rejected with 400.
        let (status, err) = put_json(
            &srv,
            "/api/config",
            json!({ "output_template": "{series}/{bogus}.mkv" }),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(err["error"].as_str().unwrap().contains("bogus"));

        // Invalid worker count rejected with 400.
        let (status, _) = put_json(&srv, "/api/config", json!({ "workers": 99 })).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);

        // Valid config update + cookie prefix stripping.
        let (status, resp) = put_json(
            &srv,
            "/api/config",
            json!({
                "etp_rt": "etp_rt=my-cookie-123; path=/",
                "workers": 6,
                "parallel_tracks": 4,
                "video_codec": "hevc",
                "output_template": "jellyfin",
                "download_delay": "5s",
                "cooldown": "30s"
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(resp["config"]["etp_rt_set"], json!(true));
        assert_eq!(resp["config"]["workers"], json!(6));
        assert_eq!(resp["config"]["video_codec"], json!("hevc"));
        assert!(!resp["config"]["device_id"].as_str().unwrap().is_empty());
        assert!(resp["config"].get("etp_rt").is_none());

        // Persisted cleanly to disk with stripped cookie and 0600 permissions.
        let saved = Config::load(&srv.config_path).unwrap();
        assert_eq!(saved.etp_rt, "my-cookie-123");
        assert_eq!(saved.workers, 6);
        assert_eq!(saved.video_codec, "hevc");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&srv.config_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
    }

    #[tokio::test]
    async fn preview_renders_presets_and_rejects_unknown_placeholders() {
        let srv = spawn_test_server(Config::default()).await;

        let (status, resp) = post_json(
            &srv,
            "/api/preview",
            json!({
                "series_title": "Solo Leveling",
                "season_number": 1,
                "episode_number": "2",
                "title": "If I Had One More Chance",
                "output_dir": "/media/anime",
                "output_template": "jellyfin",
                "filename_chars": "windows"
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            resp["path"].as_str().unwrap(),
            "/media/anime/Solo Leveling/Season 01/Solo Leveling - S01E02 - If I Had One More Chance.mkv"
        );

        let (status, err) = post_json(
            &srv,
            "/api/preview",
            json!({ "output_template": "{series}/{does_not_exist}.mkv" }),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(err["error"].as_str().unwrap().contains("does_not_exist"));
    }

    #[tokio::test]
    async fn doctor_offline_returns_eight_structured_checks() {
        let srv = spawn_test_server(Config::default()).await;
        let (status, resp) = post_json(&srv, "/api/doctor", json!({ "offline": true })).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(resp["ok"], json!(false)); // Missing etp_rt & Widevine device
        let checks = resp["checks"].as_array().unwrap();
        assert_eq!(checks.len(), 8);
        assert_eq!(checks[0]["name"], json!("Config file"));
        assert_eq!(checks[1]["name"], json!("etp_rt cookie"));
        assert_eq!(checks[7]["name"], json!("Archive"));
    }

    #[tokio::test]
    async fn upload_validates_wvd_and_updates_config() {
        let srv = spawn_test_server(Config::default()).await;

        // Corrupt WVD is rejected.
        let bad = srv
            .client
            .post(format!(
                "{}/api/upload?kind=wvd&filename=broken.wvd",
                srv.base_url
            ))
            .body(b"not-a-valid-wvd".to_vec())
            .send()
            .await
            .unwrap();
        assert_eq!(bad.status(), StatusCode::BAD_REQUEST);

        // Valid WVD v2 is accepted and saved under <config_dir>/uploads/.
        let wvd_bytes = build_valid_wvd_v2();
        let good = srv
            .client
            .post(format!(
                "{}/api/upload?kind=wvd&filename=../../my_device.wvd",
                srv.base_url
            ))
            .body(wvd_bytes)
            .send()
            .await
            .unwrap();
        assert_eq!(good.status(), StatusCode::OK);
        let body: Value = serde_json::from_slice(&good.bytes().await.unwrap()).unwrap();
        let saved_path = PathBuf::from(body["path"].as_str().unwrap());
        assert!(saved_path.is_file());
        assert_eq!(saved_path.file_name().unwrap(), "my_device.wvd");
        assert_eq!(
            body["config"]["wvd"],
            json!(saved_path.display().to_string())
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&saved_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
    }

    #[tokio::test]
    async fn folder_browser_lists_and_creates_folders() {
        let srv = spawn_test_server(Config::default()).await;
        fs::create_dir_all(srv.output_dir.join("Beta")).unwrap();
        fs::create_dir_all(srv.output_dir.join("alpha")).unwrap();
        fs::create_dir_all(srv.output_dir.join(".hidden")).unwrap();
        fs::write(srv.output_dir.join("file.mkv"), b"x").unwrap();
        let out = fs::canonicalize(&srv.output_dir).unwrap();

        // Without a path the configured output directory is opened.
        let (status, body) = get_json(&srv, "/api/fs/list").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["path"], json!(out.display().to_string()));
        assert_eq!(body["writable"], json!(true));
        let names: Vec<&str> = body["entries"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, ["alpha", "Beta"], "dirs only, sorted, no hidden");
        assert!(body["places"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["label"] == "Output directory"));

        let (_, hidden) = get_json(&srv, "/api/fs/list?hidden=true").await;
        assert_eq!(hidden["entries"].as_array().unwrap().len(), 3);

        // A missing folder opens its nearest existing parent.
        let missing = out.join("does/not/exist");
        let (status, body) = get_json(
            &srv,
            &format!(
                "/api/fs/list?path={}",
                url::form_urlencoded::byte_serialize(missing.display().to_string().as_bytes())
                    .collect::<String>()
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["path"], json!(out.display().to_string()));

        // mkdir creates a subfolder and rejects path traversal.
        let (status, body) = post_json(
            &srv,
            "/api/fs/mkdir",
            json!({ "parent": out.display().to_string(), "name": "New Show" }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(out.join("New Show").is_dir());
        for bad in ["..", "a/b", "  "] {
            let (status, _) = post_json(
                &srv,
                "/api/fs/mkdir",
                json!({ "parent": out.display().to_string(), "name": bad }),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "name {bad:?}");
        }
    }

    #[tokio::test]
    async fn archive_font_retry_adds_fonts_and_updates_the_archive() {
        let fonts_dir = tempfile::tempdir().unwrap();
        fs::write(
            fonts_dir.path().join("CrdlTestFont.ttf"),
            crate::fonts::tests::synthetic_ttf("CrdlTestFont"),
        )
        .unwrap();
        let config = Config {
            font_dirs: vec![fonts_dir.path().display().to_string()],
            api_base_url: "http://127.0.0.1:9".into(),
            ..Config::default()
        };
        let srv = spawn_test_server(config).await;

        let ass = "[Script Info]\nScriptType: v4.00+\n\n[V4+ Styles]\n\
Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n\
Style: Default,CrdlTestFont,20,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,0,2,10,10,10,1\n\n\
[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n\
Dialogue: 0,0:00:00.00,0:00:01.00,Default,,0,0,0,,Hi\n";
        let ass_path = srv.output_dir.join("sub.ass");
        fs::write(&ass_path, ass).unwrap();
        let mkv = srv.output_dir.join("Show - S01E01.mkv");
        let status = std::process::Command::new("ffmpeg")
            .args([
                "-v",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "color=c=black:s=64x64:d=1",
                "-i",
            ])
            .arg(&ass_path)
            .args(["-map", "0", "-map", "1", "-c:v", "ffv1", "-c:s", "copy"])
            .arg(&mkv)
            .status()
            .expect("ffmpeg must be installed");
        assert!(status.success());
        Archive::new(&srv.output_dir)
            .record(ArchiveEntry {
                ids: vec!["GE001".into()],
                path: mkv.clone(),
                missing_fonts: vec!["CrdlTestFont".into()],
                ..Default::default()
            })
            .unwrap();

        let (_, listed) = get_json(&srv, "/api/archive").await;
        assert_eq!(
            listed["entries"][0]["missing_fonts"],
            json!(["CrdlTestFont"])
        );

        // No paths: every entry with missing fonts is retried.
        let (status, body) = post_json(&srv, "/api/archive/fonts", json!({})).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["results"][0]["added"], json!(["CrdlTestFont.ttf"]));
        assert_eq!(body["results"][0]["missing_fonts"], json!([]));
        assert_eq!(body["results"][0]["error"], Value::Null);

        let (_, listed) = get_json(&srv, "/api/archive").await;
        assert_eq!(listed["entries"][0]["missing_fonts"], json!([]));

        // Nothing left to retry.
        let (_, body) = post_json(&srv, "/api/archive/fonts", json!({})).await;
        assert_eq!(body["results"], json!([]));
    }

    #[tokio::test]
    async fn archive_list_and_prune_work() {
        let srv = spawn_test_server(Config::default()).await;
        let archive = Archive::new(&srv.output_dir);

        let keep_file = srv.output_dir.join("ep1.mkv");
        let missing_file = srv.output_dir.join("ep2.mkv");
        fs::write(&keep_file, b"video-data").unwrap();
        fs::write(&missing_file, b"video-data").unwrap();

        archive
            .record(ArchiveEntry {
                ids: vec!["GE001".into()],
                path: keep_file,
                audio: vec!["ja-JP".into()],
                ..Default::default()
            })
            .unwrap();
        archive
            .record(ArchiveEntry {
                ids: vec!["GE002".into()],
                path: missing_file.clone(),
                ..Default::default()
            })
            .unwrap();
        fs::remove_file(&missing_file).unwrap();

        let (status, list) = get_json(&srv, "/api/archive").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(list["entries"].as_array().unwrap().len(), 2);

        let (status, pruned) = post_json(&srv, "/api/archive/prune", json!({})).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(pruned["removed"], json!(1));

        let (status, list_after) = get_json(&srv, "/api/archive").await;
        assert_eq!(status, StatusCode::OK);
        let entries = list_after["entries"].as_array().unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0]["ids"], json!(["GE001"]));
        assert_eq!(entries[0]["exists"], json!(true));
    }

    #[tokio::test]
    async fn queue_lifecycle_and_sse_streaming_work() {
        let srv = spawn_test_server(Config::default()).await;
        srv.state
            .cache_episode(make_episode("GE001", 1, "Ep One"))
            .await;
        srv.state
            .cache_episode(make_episode("GE002", 2, "Ep Two"))
            .await;

        // Open SSE stream before mutating queue.
        let sse_resp = srv
            .client
            .get(format!("{}/api/events", srv.base_url))
            .send()
            .await
            .unwrap();
        assert_eq!(sse_resp.status(), StatusCode::OK);
        let mut sse_stream = sse_resp.bytes_stream();

        // First SSE event should be initial queue_snapshot.
        let first_chunk = tokio::time::timeout(Duration::from_secs(3), sse_stream.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let first_text = String::from_utf8_lossy(&first_chunk);
        assert!(
            first_text.contains(r#""type":"queue_snapshot""#),
            "unexpected initial SSE frame: {first_text}"
        );

        // Enqueue 2 episodes (and verify duplicate is skipped).
        let (status, enq) = post_json(
            &srv,
            "/api/queue/enqueue",
            json!({ "episode_ids": ["GE001", "GE002", "GE001"] }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(enq["added"], json!(2));
        assert_eq!(enq["skipped_already_queued"], json!(1));

        // SSE stream receives live queue_snapshot with the enqueued jobs.
        let mut saw_ge002 = false;
        for _ in 0..5 {
            let chunk = tokio::time::timeout(Duration::from_secs(3), sse_stream.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            let text = String::from_utf8_lossy(&chunk);
            if text.contains("GE002") {
                saw_ge002 = true;
                break;
            }
        }
        assert!(saw_ge002, "expected SSE update containing GE002");

        // Pause queue.
        let (status, paused) = post_json(&srv, "/api/queue/pause", json!({ "paused": true })).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(paused["paused"], json!(true));

        // Move job #2 up -> order becomes [2, 1].
        let (status, _) = post_json(&srv, "/api/queue/2/move", json!({ "direction": "up" })).await;
        assert_eq!(status, StatusCode::OK);
        let (_, boot) = get_json(&srv, "/api/bootstrap").await;
        assert_eq!(boot["queue"][0]["id"], json!(2));
        assert_eq!(boot["queue"][1]["id"], json!(1));

        // Move job #2 down -> order returns to [1, 2].
        let (status, _) =
            post_json(&srv, "/api/queue/2/move", json!({ "direction": "down" })).await;
        assert_eq!(status, StatusCode::OK);
        let (_, boot) = get_json(&srv, "/api/bootstrap").await;
        assert_eq!(boot["queue"][0]["id"], json!(1));
        assert_eq!(boot["queue"][1]["id"], json!(2));

        // Cancel job #1 -> transitions to cancelled, then clear removes it.
        let (status, cancelled) = post_json(&srv, "/api/queue/1/cancel", json!({})).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(cancelled["job"]["status"], json!("cancelled"));

        let (status, cleared) = post_json(&srv, "/api/queue/clear", json!({})).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(cleared["removed"], json!(1));

        let (_, boot_final) = get_json(&srv, "/api/bootstrap").await;
        let remaining = boot_final["queue"].as_array().unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0]["id"], json!(2));
    }

    #[tokio::test]
    async fn sse_stream_closes_promptly_on_shutdown() {
        let srv = spawn_test_server(Config::default()).await;
        let sse_resp = srv
            .client
            .get(format!("{}/api/events", srv.base_url))
            .send()
            .await
            .unwrap();
        assert_eq!(sse_resp.status(), StatusCode::OK);
        let mut sse_stream = sse_resp.bytes_stream();

        // Read the initial snapshot so the stream is actively waiting on events.
        let first = tokio::time::timeout(Duration::from_secs(3), sse_stream.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(String::from_utf8_lossy(&first).contains("queue_snapshot"));

        // Trigger shutdown -> the SSE stream must end promptly instead of hanging.
        srv.state.cancel_active().await;
        let ended = tokio::time::timeout(Duration::from_secs(2), async {
            while sse_stream.next().await.is_some() {}
        })
        .await;
        assert!(
            ended.is_ok(),
            "SSE stream did not close promptly on shutdown"
        );
    }

    #[tokio::test]
    async fn archive_delete_removes_file_empty_parents_and_entry_safely() {
        let srv = spawn_test_server(Config::default()).await;
        let out_dir = srv.state.config_snapshot().await.output_dir_path();
        let ep_dir = out_dir.join("Solo Leveling").join("Season 01");
        std::fs::create_dir_all(&ep_dir).unwrap();
        let mkv = ep_dir.join("Solo Leveling - S01E01 - Test.mkv");
        std::fs::write(&mkv, b"fake-mkv-payload").unwrap();

        let archive = crate::archive::Archive::new(&out_dir);
        archive
            .record(crate::archive::ArchiveEntry {
                ids: vec!["G14U41855".into()],
                path: mkv.clone(),
                audio: vec!["de-DE".into()],
                subtitles: vec!["de-DE".into()],
                cc: vec![],
                ..Default::default()
            })
            .unwrap();

        // Untracked file must never be deleted via /api/archive/delete.
        let untracked = out_dir.join("keep-me.mkv");
        std::fs::write(&untracked, b"keep").unwrap();
        let (status, _) = post_json(
            &srv,
            "/api/archive/delete",
            json!({
                "path": "keep-me.mkv",
                "ids": [],
                "delete_file": true
            }),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert!(untracked.is_file());

        // Tracked archive entry + file + empty parent folders are removed cleanly.
        let (status, res) = post_json(
            &srv,
            "/api/archive/delete",
            json!({
                "path": "Solo Leveling/Season 01/Solo Leveling - S01E01 - Test.mkv",
                "ids": ["G14U41855"],
                "delete_file": true
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(res["ok"], json!(true));
        assert_eq!(res["file_deleted"], json!(true));
        assert_eq!(res["archive_removed"], json!(true));
        assert!(!mkv.exists());
        assert!(!ep_dir.exists(), "empty Season 01 dir should be cleaned up");
        assert!(
            !out_dir.join("Solo Leveling").exists(),
            "empty Series dir should be cleaned up"
        );
        assert!(out_dir.is_dir(), "output_dir itself must remain intact");
        assert!(archive.list().unwrap().is_empty());
    }
}
