mod common;

use std::{
    path::{Path, PathBuf},
    process::Output,
    time::Duration,
};

use common::{MockFailure, MockServer};
use crdl_rs::{
    config::Config,
    download::{DownloadEngine, DownloadEvent, DownloadOptions, Selection, TrackStatus},
    error::CrdlError,
    manifest::Mpd,
    mux,
};
use serde_json::Value;

fn base_config(server: &MockServer, dir: &Path) -> Config {
    let device = server.write_device(dir);
    Config {
        etp_rt: "valid-cookie".into(),
        wvd: device.to_string_lossy().to_string(),
        api_base_url: server.base_url.clone(),
        output_dir: dir.join("out").to_string_lossy().to_string(),
        output_template: "{series}/{episode:02} - {title}.mkv".into(),
        download_delay: "0s".into(),
        cooldown: "80ms".into(),
        max_retries: 4,
        workers: 4,
        segment_retry_base_ms: 10,
        resume: true,
        ..Config::default()
    }
}

fn save_config(config: &Config, dir: &Path) -> PathBuf {
    let path = dir.join("config.toml");
    config.save(&path).expect("save config");
    path
}

async fn run_cli(args: &[&str]) -> Output {
    tokio::process::Command::new(env!("CARGO_BIN_EXE_crdl"))
        .args(args)
        .output()
        .await
        .expect("start crdl")
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).to_string()
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).to_string()
}

fn assert_success(out: &Output) {
    assert!(
        out.status.success(),
        "crdl failed (exit {:?})\nSTDOUT:\n{}\nSTDERR:\n{}",
        out.status.code(),
        stdout(out),
        stderr(out)
    );
}

fn ffprobe(path: &Path) -> Value {
    let out = std::process::Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-show_streams",
            "-show_format",
            "-show_chapters",
            "-of",
            "json",
        ])
        .arg(path)
        .output()
        .expect("start ffprobe");
    assert!(
        out.status.success(),
        "ffprobe failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).expect("ffprobe JSON")
}

fn ffprobe_chapters(path: &Path) -> Vec<Value> {
    ffprobe(path)["chapters"]
        .as_array()
        .cloned()
        .unwrap_or_default()
}

fn streams_by_type<'a>(probe: &'a Value, kind: &str) -> Vec<&'a Value> {
    probe["streams"]
        .as_array()
        .expect("streams")
        .iter()
        .filter(|s| s["codec_type"].as_str() == Some(kind))
        .collect()
}

fn default_flag(stream: &Value) -> i64 {
    stream["disposition"]["default"].as_i64().unwrap_or(-1)
}

fn tag<'a>(stream: &'a Value, key: &str) -> &'a str {
    stream["tags"][key].as_str().unwrap_or("")
}

#[tokio::test]
async fn dry_run_and_list_tracks_are_metadata_only() {
    let server = MockServer::start().await;
    let dir = tempfile::tempdir().unwrap();
    let config = base_config(&server, dir.path());
    let cfg_path = save_config(&config, dir.path());
    let cfg = cfg_path.to_string_lossy().to_string();

    let out = run_cli(&[
        "download",
        "https://www.crunchyroll.com/watch/GE001",
        "--config",
        &cfg,
        "--dry-run",
    ])
    .await;
    assert_success(&out);
    let text = stdout(&out);
    assert!(text.contains("Metadata query"), "{text}");
    assert!(text.contains("Audio: ja-JP, de-DE, en-US"), "{text}");
    assert!(text.contains("Subtitles: de-DE, en-US"), "{text}");
    assert!(text.contains("CC: available"), "{text}");

    let out = run_cli(&[
        "list",
        "https://www.crunchyroll.com/series/GSER1",
        "--season",
        "1",
        "--config",
        &cfg,
    ])
    .await;
    assert_success(&out);
    let text = stdout(&out);
    assert!(text.contains("S1E1 - Episode One"), "{text}");
    assert!(text.contains("S1E2 - Episode Two"), "{text}");

    let out = run_cli(&[
        "download",
        "https://www.crunchyroll.com/watch/GE001",
        "--config",
        &cfg,
        "--list-tracks",
    ])
    .await;
    assert_success(&out);
    assert!(stdout(&out).contains("Subtitles: de-DE, en-US"));

    let inner = server.state.inner.lock().unwrap();
    assert_eq!(inner.auth_requests, 3);
    assert!(inner.metadata_requests >= 3);
    assert!(
        inner.playback_requests.is_empty(),
        "dry-run must not open playback"
    );
    assert!(
        inner.license_requests.is_empty(),
        "dry-run must not request a license"
    );
    assert_eq!(inner.manifest_requests, 0);
    assert!(inner.media_requests.is_empty());
}

#[tokio::test]
async fn full_cli_download_all_audio_subs_main_language_mkv() {
    let server = MockServer::start().await;
    let dir = tempfile::tempdir().unwrap();
    let config = base_config(&server, dir.path());
    let cfg_path = save_config(&config, dir.path());
    let cfg = cfg_path.to_string_lossy().to_string();
    let font = dir.path().join("font.ttf");
    std::fs::write(&font, b"fake-font-bytes").unwrap();
    let font = font.to_string_lossy().to_string();

    let out = run_cli(&[
        "download",
        "https://www.crunchyroll.com/watch/GE001",
        "--config",
        &cfg,
        "--audio-lang",
        "ALL",
        "--subs-lang",
        "ALL",
        "--cc-lang",
        "ALL",
        "--main-lang",
        "de-DE",
        "--main-subs-lang",
        "de-DE",
        "--output-template",
        "{series}/Season {season:02}/{episode:02} - {title}.mkv",
        "--attachment",
        &font,
    ])
    .await;
    assert_success(&out);
    let text = stdout(&out);
    assert!(
        text.contains("Audio: ALL") || text.contains("Muxing"),
        "{text}"
    );

    let output = dir
        .path()
        .join("out")
        .join("Mock Series")
        .join("Season 01")
        .join("01 - Episode One.mkv");
    assert!(output.is_file(), "MKV missing: {}", output.display());

    let probe = ffprobe(&output);
    let video = streams_by_type(&probe, "video");
    assert_eq!(video.len(), 1);
    assert_eq!(video[0]["codec_name"], "h264");
    assert_eq!(default_flag(video[0]), 1);

    let audios = streams_by_type(&probe, "audio");
    assert_eq!(audios.len(), 3, "expected 3 audio dubs: {audios:?}");
    let audio_langs: Vec<&str> = audios.iter().map(|s| tag(s, "language")).collect();
    assert_eq!(audio_langs, vec!["ger", "jpn", "eng"]);
    let audio_defaults: Vec<i64> = audios.iter().map(|s| default_flag(s)).collect();
    assert_eq!(audio_defaults, vec![1, 0, 0]);
    assert_eq!(tag(audios[0], "title"), "German (de-DE)");
    assert_eq!(tag(audios[1], "title"), "Japanese (ja-JP)");
    assert_eq!(tag(audios[2], "title"), "English (en-US)");

    let subs = streams_by_type(&probe, "subtitle");
    assert_eq!(subs.len(), 3, "expected 2 subtitles + 1 CC: {subs:?}");
    let sub_langs: Vec<&str> = subs.iter().map(|s| tag(s, "language")).collect();
    assert_eq!(sub_langs, vec!["ger", "eng", "ger"]);
    let sub_defaults: Vec<i64> = subs.iter().map(|s| default_flag(s)).collect();
    // Default audio is already German (ger), so German subtitles are not auto-enabled.
    assert_eq!(sub_defaults, vec![0, 0, 0]);
    assert_eq!(tag(subs[0], "title"), "German (de-DE)");
    assert_eq!(tag(subs[2], "title"), "German (de-DE) [CC]");

    let attachments = streams_by_type(&probe, "attachment");
    assert_eq!(attachments.len(), 1, "expected font attachment");
    assert_eq!(tag(attachments[0], "filename"), "font.ttf");
    assert_eq!(
        tag(attachments[0], "mimetype"),
        "application/x-truetype-font"
    );

    // Matroska/FFmpeg writes most custom tags in upper case.
    let format_tags = &probe["format"]["tags"];
    assert_eq!(format_tags["title"], "Episode One");
    assert_eq!(format_tags["SHOW"], "Mock Series");
    assert_eq!(format_tags["SERIES"], "Mock Series");
    assert_eq!(format_tags["SERIES_ID"], "GSER1");
    assert_eq!(format_tags["SEASON_NUMBER"], "1");
    assert_eq!(format_tags["EPISODE_NUMBER"], "1");
    assert_eq!(format_tags["EPISODE_ID"], "GE001");
    assert_eq!(format_tags["DESCRIPTION"], "Description of Episode One");

    let inner = server.state.inner.lock().unwrap();
    assert_eq!(inner.license_requests.len(), 3);
    let licensed_ids: Vec<&str> = inner
        .license_requests
        .iter()
        .map(|r| r.content_id.as_str())
        .collect();
    assert_eq!(
        licensed_ids,
        vec![
            "GCONTENT_GE001_DE",
            "GCONTENT_GE001_JA",
            "GCONTENT_GE001_EN"
        ]
    );
    assert!(inner.license_requests.iter().all(|r| r.pssh_len > 0));
    assert!(inner.license_requests.iter().all(|r| r.client_id_len > 0));
    assert_eq!(inner.playback_requests.len(), 3);
    assert_eq!(inner.delete_requests.len(), 3);
    assert!(inner.active_tokens.is_empty());
    assert_eq!(inner.max_active_streams, 1);
    assert_eq!(
        server
            .state
            .playback_max_in_flight
            .load(std::sync::atomic::Ordering::SeqCst),
        1
    );
    assert_eq!(
        server
            .state
            .license_max_in_flight
            .load(std::sync::atomic::Ordering::SeqCst),
        1
    );
}

#[tokio::test]
async fn series_download_retries_same_episode_and_never_skips_ahead() {
    let server = MockServer::start().await;
    let dir = tempfile::tempdir().unwrap();
    let mut config = base_config(&server, dir.path());
    config.audio_lang = "ja-JP".into();
    config.subs_lang = "de-DE".into();
    config.main_language.clear();
    config.cooldown = "80ms".into();
    config.max_retries = 4;
    config.output_template = "{series}/{episode:02}.mkv".into();
    let cfg_path = save_config(&config, dir.path());
    let cfg = cfg_path.to_string_lossy().to_string();

    server.push_playback_failures([
        MockFailure::PlaybackStreamLimit,
        MockFailure::PlaybackRateLimit,
    ]);

    let out = run_cli(&[
        "download",
        "https://www.crunchyroll.com/series/GSER1",
        "--season",
        "1",
        "--config",
        &cfg,
    ])
    .await;
    assert_success(&out);
    let text = stdout(&out);
    assert!(text.contains("TOO_MANY_ACTIVE_STREAMS"), "{text}");
    assert!(
        text.contains("429") || text.contains("Rate limit"),
        "{text}"
    );

    let ep1 = dir.path().join("out/Mock Series/01.mkv");
    let ep2 = dir.path().join("out/Mock Series/02.mkv");
    assert!(ep1.is_file(), "episode 1 missing");
    assert!(ep2.is_file(), "episode 2 missing");

    {
        let inner = server.state.inner.lock().unwrap();
        assert_eq!(
            inner
                .playback_requests
                .iter()
                .map(|r| r.content_id.as_str())
                .collect::<Vec<_>>(),
            vec![
                "GCONTENT_GE001_JA",
                "GCONTENT_GE001_JA",
                "GCONTENT_GE001_JA",
                "GCONTENT_GE002_JA"
            ],
            "the same episode must be retried before the next one"
        );
        let first_gap = inner.playback_requests[1]
            .at
            .duration_since(inner.playback_requests[0].at);
        let second_gap = inner.playback_requests[2]
            .at
            .duration_since(inner.playback_requests[1].at);
        assert!(
            first_gap >= Duration::from_millis(60),
            "first cooldown too short: {first_gap:?}"
        );
        assert!(
            second_gap >= Duration::from_millis(140),
            "exponential backoff too short: {second_gap:?}"
        );
        assert_eq!(inner.license_requests.len(), 2);
        assert_eq!(inner.delete_requests.len(), 2);
        assert!(inner.active_tokens.is_empty());
        assert_eq!(inner.max_active_streams, 1);
    }

    let probe = ffprobe(&ep1);
    let audios = streams_by_type(&probe, "audio");
    assert_eq!(audios.len(), 1);
    assert_eq!(tag(audios[0], "language"), "jpn");
    assert_eq!(default_flag(audios[0]), 1);
    let subs = streams_by_type(&probe, "subtitle");
    assert_eq!(subs.len(), 1);
    assert_eq!(tag(subs[0], "language"), "ger");
    assert_eq!(default_flag(subs[0]), 1);
}

#[tokio::test]
async fn retry_after_header_extends_the_cooldown() {
    let server = MockServer::start().await;
    let dir = tempfile::tempdir().unwrap();
    let mut config = base_config(&server, dir.path());
    config.main_language.clear();
    // The configured cooldown is far shorter than what the server asks for.
    config.cooldown = "50ms".into();
    config.max_retries = 3;
    config.output_template = "{series}/{episode:02}.mkv".into();
    let cfg_path = save_config(&config, dir.path());
    let cfg = cfg_path.to_string_lossy().to_string();

    server.push_playback_failures([MockFailure::PlaybackRateLimitRetryAfter(1)]);

    let out = run_cli(&[
        "download",
        "https://www.crunchyroll.com/watch/GE001",
        "--config",
        &cfg,
    ])
    .await;
    assert_success(&out);
    let text = stdout(&out);
    assert!(text.contains("server asked for"), "{text}");

    let inner = server.state.inner.lock().unwrap();
    assert_eq!(inner.playback_requests.len(), 2, "one retry expected");
    let gap = inner.playback_requests[1]
        .at
        .duration_since(inner.playback_requests[0].at);
    assert!(
        gap >= Duration::from_millis(950),
        "Retry-After of 1s was not honoured: {gap:?}"
    );
}

#[tokio::test]
async fn concurrent_engine_downloads_are_serialized_and_retry_license_429() {
    let server = MockServer::start().await;
    let dir = tempfile::tempdir().unwrap();
    let mut config = base_config(&server, dir.path());
    config.audio_lang = "ja-JP".into();
    config.subs_lang = "de-DE".into();
    config.cooldown = "40ms".into();
    config.max_retries = 3;
    config.output_template = "{series}/{episode:02}.mkv".into();
    let cfg_path = save_config(&config, dir.path());
    let cfg = cfg_path.to_string_lossy().to_string();
    server.set_delays(Duration::from_millis(25), Duration::from_millis(80));
    server.push_license_failures([MockFailure::LicenseRateLimit]);

    let out = run_cli(&[
        "download",
        "https://www.crunchyroll.com/watch/GE001",
        "--config",
        &cfg,
    ])
    .await;
    assert_success(&out);

    // Additionally run two engines in parallel against the same process gate:
    // the license requests must never overlap.
    let mut parallel_cfg = config.clone();
    parallel_cfg.output_dir = dir
        .path()
        .join("parallel-out")
        .to_string_lossy()
        .to_string();
    parallel_cfg.cooldown = "30ms".into();
    let ffmpeg = mux::resolve_ffmpeg(&parallel_cfg).unwrap();
    let mut opts = DownloadOptions::from_config(&parallel_cfg, ffmpeg).unwrap();
    opts.quiet = true;
    let engine = DownloadEngine::new(&parallel_cfg, opts).unwrap();
    let sel = Selection::default();
    let (r1, r2) = tokio::join!(
        engine.download_url("https://www.crunchyroll.com/watch/GE001", &sel),
        engine.download_url("https://www.crunchyroll.com/watch/GE002", &sel)
    );
    r1.unwrap();
    r2.unwrap();
    assert!(dir.path().join("parallel-out/Mock Series/01.mkv").is_file());
    assert!(dir.path().join("parallel-out/Mock Series/02.mkv").is_file());

    let inner = server.state.inner.lock().unwrap();
    assert!(inner.license_requests.len() >= 3, "429 retry + 2 episodes");
    assert_eq!(inner.max_active_streams, 1, "never parallel streams");
    assert_eq!(
        server
            .state
            .playback_max_in_flight
            .load(std::sync::atomic::Ordering::SeqCst),
        1,
        "playback requests never parallel"
    );
    assert_eq!(
        server
            .state
            .license_max_in_flight
            .load(std::sync::atomic::Ordering::SeqCst),
        1,
        "license requests never parallel"
    );
    assert!(inner.active_tokens.is_empty());
    drop(inner);

    let probe = ffprobe(&dir.path().join("parallel-out/Mock Series/01.mkv"));
    let audios = streams_by_type(&probe, "audio");
    assert_eq!(tag(audios[0], "language"), "jpn");
    assert_eq!(default_flag(audios[0]), 1);
}

#[tokio::test]
async fn missing_main_language_warns_and_falls_back() {
    let server = MockServer::start().await;
    let dir = tempfile::tempdir().unwrap();
    let mut config = base_config(&server, dir.path());
    config.audio_lang = "ja-JP,de-DE".into();
    config.subs_lang = "de-DE".into();
    config.main_language.clear();
    config.main_audio_lang.clear();
    config.main_subs_lang.clear();
    let cfg_path = save_config(&config, dir.path());
    let cfg = cfg_path.to_string_lossy().to_string();

    let out = run_cli(&[
        "download",
        "https://www.crunchyroll.com/watch/GE001",
        "--config",
        &cfg,
        "--metadata-lang",
        "fr-FR",
        "--output-template",
        "{series}/{season_title}/{episode:02} - {title}.mkv",
        "--main-audio-lang",
        "fr-FR",
        "--track-name-lang",
        "german",
    ])
    .await;
    assert_success(&out);
    let text = stdout(&out);
    assert!(
        text.contains("main language 'fr-FR' is not available")
            && text.contains("Falling back to 'ja-JP'"),
        "warning missing: {text}"
    );
    let output = dir
        .path()
        .join("out/Mock Series/Mock Season Title/01 - Premier Episode.mkv");
    assert!(output.is_file());
    let probe = ffprobe(&output);
    let audios = streams_by_type(&probe, "audio");
    assert_eq!(audios.len(), 2);
    let langs: Vec<&str> = audios.iter().map(|s| tag(s, "language")).collect();
    assert_eq!(langs, vec!["jpn", "ger"]);
    assert_eq!(tag(audios[0], "title"), "Japanisch (ja-JP)");
    assert_eq!(tag(audios[1], "title"), "Deutsch (de-DE)");
    assert_eq!(default_flag(audios[0]), 1);
    assert_eq!(default_flag(audios[1]), 0);
}

#[tokio::test]
async fn cli_clean_errors_for_auth_device_ffmpeg_drm_and_auth_command() {
    let server = MockServer::start().await;
    let dir = tempfile::tempdir().unwrap();

    // auth saves a valid cookie and verifies it.
    let auth_cfg = dir.path().join("auth-config.toml");
    let auth_cfg_s = auth_cfg.to_string_lossy().to_string();
    let out = run_cli(&[
        "auth",
        "--etp-rt",
        "valid-cookie",
        "--api-base-url",
        &server.base_url,
        "--config",
        &auth_cfg_s,
    ])
    .await;
    assert_success(&out);
    assert!(auth_cfg.is_file());
    assert!(stdout(&out).contains("verified and saved"));

    // auth with an invalid cookie: clear error, no file.
    let bad_auth_cfg = dir.path().join("bad-auth-config.toml");
    let bad_auth_cfg_s = bad_auth_cfg.to_string_lossy().to_string();
    let out = run_cli(&[
        "auth",
        "--etp-rt",
        "invalid-cookie",
        "--api-base-url",
        &server.base_url,
        "--config",
        &bad_auth_cfg_s,
    ])
    .await;
    assert!(!out.status.success());
    assert!(
        stderr(&out).contains("Authentication failed"),
        "{}",
        stderr(&out)
    );
    assert!(!bad_auth_cfg.exists());

    // Invalid cookie on download (dry-run) -> clean auth error.
    let mut bad_cookie_cfg = base_config(&server, dir.path());
    bad_cookie_cfg.etp_rt = "invalid-cookie".into();
    let bad_dir = dir.path().join("bad");
    std::fs::create_dir_all(&bad_dir).unwrap();
    let bad_cfg_path = save_config(&bad_cookie_cfg, &bad_dir);
    let bad_cfg_s = bad_cfg_path.to_string_lossy().to_string();
    let out = run_cli(&[
        "download",
        "https://www.crunchyroll.com/watch/GE001",
        "--config",
        &bad_cfg_s,
        "--dry-run",
    ])
    .await;
    assert!(!out.status.success());
    let err = stderr(&out);
    assert!(err.contains("Authentication failed"), "{err}");
    assert!(err.contains("rejected") || err.contains("401"), "{err}");

    // Missing Widevine file: dry-run works, download does not (before playback).
    let mut no_device = base_config(&server, dir.path());
    no_device.wvd.clear();
    no_device.client_id.clear();
    no_device.private_key.clear();
    let no_device_s = save_config(&no_device, &dir.path().join("nodev"))
        .to_string_lossy()
        .to_string();
    let out = run_cli(&[
        "download",
        "https://www.crunchyroll.com/watch/GE001",
        "--config",
        &no_device_s,
        "--dry-run",
    ])
    .await;
    assert_success(&out);
    let out = run_cli(&[
        "download",
        "https://www.crunchyroll.com/watch/GE001",
        "--config",
        &no_device_s,
    ])
    .await;
    assert!(!out.status.success());
    assert!(
        stderr(&out).contains("No Widevine device file configured"),
        "{}",
        stderr(&out)
    );
    assert!(server
        .state
        .inner
        .lock()
        .unwrap()
        .playback_requests
        .is_empty());

    // Corrupt WVD file.
    let corrupt_dir = dir.path().join("corrupt");
    std::fs::create_dir_all(&corrupt_dir).unwrap();
    let corrupt_wvd = corrupt_dir.join("bad.wvd");
    std::fs::write(&corrupt_wvd, b"definitely not a wvd").unwrap();
    let mut corrupt_cfg = base_config(&server, &corrupt_dir);
    corrupt_cfg.wvd = corrupt_wvd.to_string_lossy().to_string();
    let corrupt_cfg_s = corrupt_dir.join("config.toml");
    corrupt_cfg.save(&corrupt_cfg_s).unwrap();
    let out = run_cli(&[
        "download",
        "https://www.crunchyroll.com/watch/GE001",
        "--config",
        &corrupt_cfg_s.to_string_lossy(),
    ])
    .await;
    assert!(!out.status.success());
    assert!(
        stderr(&out).contains("WVD file") && stderr(&out).contains("invalid"),
        "{}",
        stderr(&out)
    );
    assert!(server
        .state
        .inner
        .lock()
        .unwrap()
        .playback_requests
        .is_empty());

    // Missing FFmpeg.
    let ff_dir = dir.path().join("ff");
    std::fs::create_dir_all(&ff_dir).unwrap();
    let mut ff_cfg = base_config(&server, &ff_dir);
    ff_cfg.ffmpeg = "/nonexistent/crdl-ffmpeg".into();
    let ff_cfg_s = save_config(&ff_cfg, &ff_dir);
    let out = run_cli(&[
        "download",
        "https://www.crunchyroll.com/watch/GE001",
        "--config",
        &ff_cfg_s.to_string_lossy(),
    ])
    .await;
    assert!(!out.status.success());
    assert!(
        stderr(&out).contains("FFmpeg") && stderr(&out).contains("does not exist"),
        "{}",
        stderr(&out)
    );
    assert!(server
        .state
        .inner
        .lock()
        .unwrap()
        .playback_requests
        .is_empty());

    // DRM/license error: clear Widevine error + stream is released.
    server.push_license_failures([MockFailure::LicenseDrmError]);
    let drm_dir = dir.path().join("drm");
    std::fs::create_dir_all(&drm_dir).unwrap();
    let drm_cfg = base_config(&server, &drm_dir);
    let drm_cfg_s = save_config(&drm_cfg, &drm_dir);
    let out = run_cli(&[
        "download",
        "https://www.crunchyroll.com/watch/GE001",
        "--config",
        &drm_cfg_s.to_string_lossy(),
    ])
    .await;
    assert!(!out.status.success());
    let err = stderr(&out);
    assert!(
        err.contains("Widevine error") && err.contains("403"),
        "{err}"
    );
    let inner = server.state.inner.lock().unwrap();
    assert!(!inner.playback_requests.is_empty());
    assert!(!inner.delete_requests.is_empty());
    assert!(inner.active_tokens.is_empty());
}

#[tokio::test]
async fn displayed_season_and_fractional_episode_numbers_are_used() {
    let server = MockServer::start().await;
    let dir = tempfile::tempdir().unwrap();
    let config = base_config(&server, dir.path());
    let cfg = save_config(&config, dir.path())
        .to_string_lossy()
        .to_string();
    let url = "https://www.crunchyroll.com/series/GSER2";

    let out = run_cli(&["list", url, "--season", "2", "--config", &cfg]).await;
    assert_success(&out);
    let text = stdout(&out);
    assert!(text.contains("S2E1 - Regular"), "{text}");
    assert!(text.contains("S2E2.5 - Recap"), "{text}");
    assert!(!text.contains("S1E"), "{text}");

    let out = run_cli(&[
        "list",
        url,
        "--season",
        "2",
        "--episode",
        "2",
        "--config",
        &cfg,
    ])
    .await;
    assert_success(&out);
    assert!(stdout(&out).contains("S2E2 - Second"));
    assert!(!stdout(&out).contains("Recap"));

    let watch = "https://www.crunchyroll.com/watch/GE014";
    let out = run_cli(&["list", watch, "--config", &cfg]).await;
    assert_success(&out);
    assert!(stdout(&out).contains("S2E2 - Second"), "{}", stdout(&out));

    let out = run_cli(&["list", url, "--season", "3", "--config", &cfg]).await;
    assert!(!out.status.success());
    assert!(
        stderr(&out).contains("2 (Gap Series Season 2)"),
        "{}",
        stderr(&out)
    );
}

#[tokio::test]
async fn failed_episode_does_not_stop_the_series() {
    let server = MockServer::start().await;
    let dir = tempfile::tempdir().unwrap();
    let mut config = base_config(&server, dir.path());
    config.audio_lang = "ja-JP".into();
    config.subs_lang = "de-DE".into();
    config.main_language.clear();
    let cfg = save_config(&config, dir.path())
        .to_string_lossy()
        .to_string();
    server.push_license_failures([MockFailure::LicenseDrmError]);

    let args = [
        "download",
        "https://www.crunchyroll.com/series/GSER1",
        "--config",
        &cfg,
    ];
    let out = run_cli(&args).await;
    assert!(!out.status.success());
    assert!(
        stdout(&out).contains("1 downloaded, 0 skipped, 1 failed"),
        "{}",
        stdout(&out)
    );
    assert!(
        stderr(&out).contains("Failed: S1E1 Episode One"),
        "{}",
        stderr(&out)
    );
    assert!(!dir
        .path()
        .join("out/Mock Series/01 - Episode One.mkv")
        .exists());
    assert!(dir
        .path()
        .join("out/Mock Series/02 - Episode Two.mkv")
        .is_file());

    let out = run_cli(&args).await;
    assert_success(&out);
    assert!(
        stdout(&out).contains("1 downloaded, 1 skipped, 0 failed"),
        "{}",
        stdout(&out)
    );
}

#[tokio::test]
async fn archive_recognizes_episodes_after_template_change_and_import() {
    let server = MockServer::start().await;
    let dir = tempfile::tempdir().unwrap();
    let mut config = base_config(&server, dir.path());
    config.audio_lang = "ja-JP".into();
    config.subs_lang = "de-DE".into();
    config.main_language.clear();
    let cfg = save_config(&config, dir.path())
        .to_string_lossy()
        .to_string();
    let run = |template: &'static str, audio: &'static str| {
        let cfg = cfg.clone();
        async move {
            let out = run_cli(&[
                "download",
                "https://www.crunchyroll.com/watch/GE001",
                "--config",
                &cfg,
                "--output-template",
                template,
                "--audio-lang",
                audio,
            ])
            .await;
            assert_success(&out);
            stdout(&out)
        }
    };
    let playbacks = || {
        let inner = server.state.inner.lock().unwrap();
        inner.playback_requests.len()
    };
    let out_dir = dir.path().join("out");

    run("old/{title}.mkv", "ja-JP").await;
    assert_eq!(playbacks(), 1);
    let text = run("jellyfin", "ja-JP,de-DE").await;
    assert!(text.contains("already exists"), "{text}");
    assert!(text.contains("lacks the requested audio de-DE"), "{text}");
    assert_eq!(playbacks(), 1);

    // Another episode that renders to the same name must not be skipped.
    let out = run_cli(&[
        "download",
        "https://www.crunchyroll.com/watch/GE002",
        "--config",
        &cfg,
        "--output-template",
        "old/Episode One.mkv",
    ])
    .await;
    assert_success(&out);
    assert!(out_dir.join("old/Episode One [GE002].mkv").is_file());
    assert_eq!(playbacks(), 2);

    // Without an archive, `import` restores it from the tags of a moved file.
    std::fs::rename(
        out_dir.join("old/Episode One.mkv"),
        out_dir.join("moved.mkv"),
    )
    .unwrap();
    std::fs::remove_file(out_dir.join(".crdl-rs-archive.json")).unwrap();
    let out = run_cli(&["import", "--config", &cfg]).await;
    assert_success(&out);
    assert!(
        stdout(&out).contains("2 episode(s) imported"),
        "{}",
        stdout(&out)
    );
    let text = run("jellyfin", "ja-JP").await;
    assert!(text.contains("moved.mkv"), "{text}");
    assert_eq!(playbacks(), 2);

    let leftovers: Vec<_> = std::fs::read_dir(out_dir.join("old"))
        .unwrap()
        .filter_map(|e| e.ok()?.file_name().into_string().ok())
        .filter(|name| name.ends_with(".part"))
        .collect();
    assert!(leftovers.is_empty(), "{leftovers:?}");
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn special_characters_in_file_names_follow_the_setting() {
    let server = MockServer::start().await;
    let dir = tempfile::tempdir().unwrap();
    let mut config = base_config(&server, dir.path());
    config.audio_lang = "ja-JP".into();
    config.subs_lang = "de-DE".into();
    config.main_language.clear();
    config.output_template = "{series}/{title}.mkv".into();
    let cfg = save_config(&config, dir.path())
        .to_string_lossy()
        .to_string();
    let url = "https://www.crunchyroll.com/watch/GESPECIAL";

    let out = run_cli(&["download", url, "--config", &cfg]).await;
    assert_success(&out);
    assert!(dir.path().join("out/Mock Series/Re:Start?.mkv").is_file());

    let out = run_cli(&[
        "download",
        url,
        "--config",
        &cfg,
        "--filename-chars",
        "windows",
        "--overwrite",
    ])
    .await;
    assert_success(&out);
    assert!(dir.path().join("out/Mock Series/Re_Start_.mkv").is_file());
}

#[tokio::test]
async fn cancelling_releases_the_stream_and_the_download_can_continue() {
    let server = MockServer::start().await;
    let dir = tempfile::tempdir().unwrap();
    let mut config = base_config(&server, dir.path());
    config.audio_lang = "ja-JP".into();
    config.subs_lang = "de-DE".into();
    config.main_language.clear();
    let url = "https://www.crunchyroll.com/watch/GE001";
    let playbacks = || server.state.inner.lock().unwrap().playback_requests.len();

    // Cancel while the stream is being opened, then while the license is requested.
    for (playback, license) in [(400, 0), (0, 3000)] {
        server.set_delays(
            Duration::from_millis(playback),
            Duration::from_millis(license),
        );
        let before = playbacks();
        let (cancel, receiver) = tokio::sync::watch::channel(false);
        let ffmpeg = mux::resolve_ffmpeg(&config).unwrap();
        let mut opts = DownloadOptions::from_config(&config, ffmpeg).unwrap();
        opts.quiet = true;
        opts.cancel = Some(receiver);
        let engine = DownloadEngine::new(&config, opts).unwrap();
        let selection = Selection::default();
        let (result, ()) = tokio::join!(engine.download_url(url, &selection), async {
            while playbacks() == before {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            tokio::time::sleep(Duration::from_millis(150)).await;
            cancel.send(true).unwrap();
        });
        assert!(matches!(result, Err(CrdlError::Cancelled)), "{result:?}");
        let inner = server.state.inner.lock().unwrap();
        assert_eq!(inner.delete_requests.len(), inner.playback_requests.len());
    }

    server.set_delays(Duration::ZERO, Duration::ZERO);
    let ffmpeg = mux::resolve_ffmpeg(&config).unwrap();
    let opts = DownloadOptions::from_config(&config, ffmpeg).unwrap();
    let engine = DownloadEngine::new(&config, opts).unwrap();
    engine
        .download_url(url, &Selection::default())
        .await
        .unwrap();
}

#[tokio::test]
async fn doctor_command_checks_setup_and_reports_failures() {
    let server = MockServer::start().await;
    let dir = tempfile::tempdir().unwrap();
    let config = base_config(&server, dir.path());
    std::fs::create_dir_all(dir.path().join("out")).unwrap();
    let cfg = save_config(&config, dir.path())
        .to_string_lossy()
        .to_string();

    // --offline skips live cookie verification.
    let out = run_cli(&["doctor", "--offline", "--config", &cfg]).await;
    assert_success(&out);
    let text = stdout(&out);
    assert!(text.contains("[OK]   etp_rt cookie:"), "{text}");
    assert!(text.contains("--offline"), "{text}");
    assert_eq!(server.state.inner.lock().unwrap().auth_requests, 0);

    // Valid config online check passes all required sections.
    let out = run_cli(&["doctor", "--config", &cfg]).await;
    assert_success(&out);
    let text = stdout(&out);
    assert!(text.contains("[OK]   etp_rt cookie: valid"), "{text}");
    assert!(text.contains("[OK]   Widevine device:"), "{text}");
    assert!(text.contains("[OK]   FFmpeg:"), "{text}");
    assert!(text.contains("[OK]   FFprobe:"), "{text}");
    assert!(text.contains("[OK]   Archive:"), "{text}");
    assert_eq!(server.state.inner.lock().unwrap().auth_requests, 1);

    // Bad cookie fails doctor with [FAIL].
    let bad_cookie_dir = dir.path().join("bad-cookie");
    std::fs::create_dir_all(&bad_cookie_dir).unwrap();
    let mut bad_cookie = base_config(&server, &bad_cookie_dir);
    bad_cookie.etp_rt = "invalid-cookie".into();
    let bad_cookie_cfg = save_config(&bad_cookie, &bad_cookie_dir)
        .to_string_lossy()
        .to_string();
    let out = run_cli(&["doctor", "--config", &bad_cookie_cfg]).await;
    assert!(!out.status.success());
    let text = stdout(&out);
    assert!(text.contains("[FAIL] etp_rt cookie:"), "{text}");

    // Missing Widevine device fails doctor with [FAIL].
    let no_dev_dir = dir.path().join("no-device");
    std::fs::create_dir_all(&no_dev_dir).unwrap();
    let mut no_dev = base_config(&server, &no_dev_dir);
    no_dev.wvd.clear();
    no_dev.client_id.clear();
    no_dev.private_key.clear();
    let no_dev_cfg = save_config(&no_dev, &no_dev_dir)
        .to_string_lossy()
        .to_string();
    let out = run_cli(&["doctor", "--offline", "--config", &no_dev_cfg]).await;
    assert!(!out.status.success());
    let text = stdout(&out);
    assert!(text.contains("[FAIL] Widevine device:"), "{text}");
}

#[tokio::test]
async fn search_command_lists_series_and_episodes() {
    let server = MockServer::start().await;
    let dir = tempfile::tempdir().unwrap();
    let config = base_config(&server, dir.path());
    let cfg = save_config(&config, dir.path())
        .to_string_lossy()
        .to_string();

    let out = run_cli(&["search", "Mock", "--config", &cfg]).await;
    assert_success(&out);
    let text = stdout(&out);
    assert!(text.contains("[series] Mock Series"), "{text}");
    assert!(
        text.contains("https://www.crunchyroll.com/series/GSER1"),
        "{text}"
    );
    assert!(!text.contains("Gap Series"), "{text}");

    let out = run_cli(&["search", "Episode", "--config", &cfg]).await;
    assert_success(&out);
    let text = stdout(&out);
    assert!(text.contains("[episode] Episode One"), "{text}");
    assert!(
        text.contains("https://www.crunchyroll.com/watch/GE001"),
        "{text}"
    );

    let out = run_cli(&["search", "nonexistent", "--config", &cfg]).await;
    assert_success(&out);
    assert!(
        stdout(&out).contains("No results found"),
        "{}",
        stdout(&out)
    );
    assert!(server
        .state
        .inner
        .lock()
        .unwrap()
        .playback_requests
        .is_empty());
}

#[tokio::test]
async fn episode_and_season_ranges_work_in_list_and_download() {
    let server = MockServer::start().await;
    let dir = tempfile::tempdir().unwrap();
    let mut config = base_config(&server, dir.path());
    config.audio_lang = "ja-JP".into();
    config.subs_lang = "de-DE".into();
    config.main_language.clear();
    let cfg = save_config(&config, dir.path())
        .to_string_lossy()
        .to_string();
    let url = "https://www.crunchyroll.com/series/GSER2";

    // Season range 1,2 lists both seasons.
    let out = run_cli(&["list", url, "--season", "1,2", "--config", &cfg]).await;
    assert_success(&out);
    let text = stdout(&out);
    assert!(text.contains("S1E1 - Episode One"), "{text}");
    assert!(text.contains("S1E2 - Episode Two"), "{text}");
    assert!(text.contains("S2E1 - Regular"), "{text}");
    assert!(text.contains("S2E2 - Second"), "{text}");
    assert!(text.contains("S2E2.5 - Recap"), "{text}");

    // Episode range 1-2 lists S2E1 and S2E2, excluding S2E2.5 Recap.
    let out = run_cli(&[
        "list",
        url,
        "--season",
        "2",
        "--episode",
        "1-2",
        "--config",
        &cfg,
    ])
    .await;
    assert_success(&out);
    let text = stdout(&out);
    assert!(text.contains("S2E1 - Regular"), "{text}");
    assert!(text.contains("S2E2 - Second"), "{text}");
    assert!(!text.contains("S2E2.5"), "{text}");
    assert!(!text.contains("Recap"), "{text}");

    // Episode list 1,2.5 lists S2E1 and S2E2.5, excluding S2E2.
    let out = run_cli(&[
        "list",
        url,
        "--season",
        "2",
        "--episode",
        "1,2.5",
        "--config",
        &cfg,
    ])
    .await;
    assert_success(&out);
    let text = stdout(&out);
    assert!(text.contains("S2E1 - Regular"), "{text}");
    assert!(text.contains("S2E2.5 - Recap"), "{text}");
    assert!(!text.contains("S2E2 - Second"), "{text}");

    // Download with episode list 1,2.5 downloads only S2E1 and S2E2.5.
    let out = run_cli(&[
        "download",
        url,
        "--season",
        "2",
        "--episode",
        "1,2.5",
        "--output-template",
        "{series}/S{season}E{episode} - {title}.mkv",
        "--config",
        &cfg,
    ])
    .await;
    assert_success(&out);
    assert!(
        stdout(&out).contains("2 downloaded, 0 skipped, 0 failed"),
        "{}",
        stdout(&out)
    );
    let series_dir = dir.path().join("out/Mock Series");
    assert!(series_dir.join("S2E1 - Regular.mkv").is_file());
    assert!(series_dir.join("S2E2.5 - Recap.mkv").is_file());
    assert!(!series_dir.join("S2E2 - Second.mkv").exists());
}

#[tokio::test]
async fn a_differently_cut_dub_gets_its_own_file() {
    let server = MockServer::start().await;
    server.set_other_cut("_EN");
    let dir = tempfile::tempdir().unwrap();
    let mut config = base_config(&server, dir.path());
    config.audio_lang = "ja-JP,de-DE,en-US".into();
    config.subs_lang = "de-DE".into();
    config.main_language.clear();
    let cfg = save_config(&config, dir.path())
        .to_string_lossy()
        .to_string();
    let url = "https://www.crunchyroll.com/watch/GE001";
    let main = dir.path().join("out/Mock Series/01 - Episode One.mkv");
    let other = dir
        .path()
        .join("out/Mock Series/01 - Episode One [en-US].mkv");
    let languages = |probe: &Value, kind: &str| -> Vec<String> {
        probe["streams"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|s| s["codec_type"] == kind)
            .map(|s| tag(s, "language").to_string())
            .collect()
    };
    let seconds = |probe: &Value| -> f64 {
        probe["format"]["duration"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap()
    };

    let out = run_cli(&["download", url, "--config", &cfg]).await;
    assert_success(&out);
    let (main_probe, other_probe) = (ffprobe(&main), ffprobe(&other));
    assert_eq!(languages(&main_probe, "audio"), ["jpn", "ger"]);
    assert_eq!(languages(&other_probe, "audio"), ["eng"]);
    // Each file has the picture of its own version, and only its own chapters.
    assert!(seconds(&main_probe) < 2.5, "{}", seconds(&main_probe));
    assert!(seconds(&other_probe) > 2.8, "{}", seconds(&other_probe));
    assert_eq!(ffprobe_chapters(&main).len(), 2);
    assert!(ffprobe_chapters(&other).is_empty());
    assert_eq!(languages(&other_probe, "subtitle"), ["ger"]);

    // The next run finds the episode complete, without asking for English again.
    let requests = server.state.inner.lock().unwrap().playback_requests.len();
    let out = run_cli(&["download", url, "--config", &cfg]).await;
    assert_success(&out);
    let text = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(!text.contains("en-US"), "{text}");
    assert_eq!(
        server.state.inner.lock().unwrap().playback_requests.len(),
        requests
    );

    // An import recognises both files again.
    std::fs::remove_file(dir.path().join("out/.crdl-rs-archive.json")).unwrap();
    assert_success(&run_cli(&["import", "--config", &cfg]).await);
    let archive: Value = serde_json::from_slice(
        &std::fs::read(dir.path().join("out/.crdl-rs-archive.json")).unwrap(),
    )
    .unwrap();
    let entries = archive["episodes"].as_array().unwrap();
    assert_eq!(entries.len(), 2, "{archive}");
    assert_eq!(
        entries.iter().filter(|e| e["is_other_cut"] == true).count(),
        1,
        "{archive}"
    );

    // With "skip" the dub is only left out.
    std::fs::remove_file(&other).unwrap();
    let out = run_cli(&[
        "download",
        url,
        "--config",
        &cfg,
        "--different-cuts",
        "skip",
        "--overwrite",
    ])
    .await;
    assert_success(&out);
    assert_eq!(languages(&ffprobe(&main), "audio"), ["jpn", "ger"]);
    assert!(!other.exists());
}

#[tokio::test]
async fn chapters_and_cover_art_are_embedded_in_mkv() {
    let server = MockServer::start().await;
    let dir = tempfile::tempdir().unwrap();
    let mut config = base_config(&server, dir.path());
    config.audio_lang = "ja-JP".into();
    config.subs_lang = "de-DE".into();
    config.main_language.clear();
    let cfg = save_config(&config, dir.path())
        .to_string_lossy()
        .to_string();
    let url = "https://www.crunchyroll.com/watch/GE001";
    let output = dir.path().join("out/Mock Series/01 - Episode One.mkv");

    // Download with chapters (default on) + --embed-cover.
    let out = run_cli(&["download", url, "--config", &cfg, "--embed-cover"]).await;
    assert_success(&out);
    assert!(output.is_file(), "MKV missing: {}", output.display());

    let probe = ffprobe(&output);
    let chapters = ffprobe_chapters(&output);
    assert_eq!(chapters.len(), 2, "expected 2 chapters: {chapters:?}");
    let chapter_titles: Vec<&str> = chapters
        .iter()
        .map(|c| c["tags"]["title"].as_str().unwrap_or(""))
        .collect();
    assert_eq!(chapter_titles, vec!["Opening", "Ending"]);

    let cover_streams: Vec<&Value> = probe["streams"]
        .as_array()
        .expect("streams")
        .iter()
        .filter(|s| s["codec_type"] == "attachment" || s["disposition"]["attached_pic"] == 1)
        .collect();
    assert_eq!(
        cover_streams.len(),
        1,
        "expected cover art attachment: {:?}",
        probe["streams"]
    );
    assert_eq!(tag(cover_streams[0], "filename"), "cover.png");
    assert_eq!(tag(cover_streams[0], "mimetype"), "image/png");

    // Re-download with --no-chapters --overwrite (without --embed-cover).
    let out = run_cli(&[
        "download",
        url,
        "--config",
        &cfg,
        "--no-chapters",
        "--overwrite",
    ])
    .await;
    assert_success(&out);

    let probe = ffprobe(&output);
    let chapters = ffprobe_chapters(&output);
    assert!(
        chapters.is_empty(),
        "expected 0 chapters with --no-chapters: {chapters:?}"
    );
    let cover_streams: Vec<&Value> = probe["streams"]
        .as_array()
        .expect("streams")
        .iter()
        .filter(|s| s["codec_type"] == "attachment" || s["disposition"]["attached_pic"] == 1)
        .collect();
    assert!(
        cover_streams.is_empty(),
        "expected no cover attachment without --embed-cover: {cover_streams:?}"
    );
}

#[tokio::test]
async fn resume_survives_rotating_cdn_query_tokens() {
    let server = MockServer::start().await;
    server.set_rotate_segment_tokens(true);
    let dir = tempfile::tempdir().unwrap();
    let mut config = base_config(&server, dir.path());
    config.audio_lang = "ja-JP".into();
    config.subs_lang = "de-DE".into();
    config.main_language.clear();
    let cfg = save_config(&config, dir.path())
        .to_string_lossy()
        .to_string();
    let url = "https://www.crunchyroll.com/watch/GE001";

    // First attempt fetches manifest #1 (?sig=token-1) and fails at license so
    // manifest_requests advances to 1 before we seed the resume state.
    server.push_license_failures([MockFailure::LicenseDrmError]);
    let out = run_cli(&["download", url, "--config", &cfg]).await;
    assert!(!out.status.success());
    assert_eq!(server.state.inner.lock().unwrap().manifest_requests, 1);

    // Compute the stable fingerprint for the video track using ?sig=token-1.
    let manifest_url = format!("{}/manifest/GCONTENT_GE001_JA.mpd", server.base_url);
    let make_mpd = |token: &str| {
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" xmlns:cenc="urn:mpeg:cenc:2013" type="static" mediaPresentationDuration="PT4S">
  <Period id="p0" duration="PT4S">
    <AdaptationSet contentType="video" mimeType="video/mp4">
      <Representation id="v1080" bandwidth="5000000" width="160" height="1080" codecs="avc1.640028">
        <SegmentTemplate timescale="1000" duration="4000" startNumber="1"
          initialization="/media/video/init.mp4?sig={token}"
          media="/media/video/seg_$Number$.m4s?sig={token}"/>
      </Representation>
    </AdaptationSet>
  </Period>
</MPD>"#
        )
    };
    let track1 = Mpd::parse(&make_mpd("token-1"), &manifest_url)
        .unwrap()
        .select_video_track("1080p")
        .unwrap();
    let track2 = Mpd::parse(&make_mpd("token-2"), &manifest_url)
        .unwrap()
        .select_video_track("1080p")
        .unwrap();
    let fingerprint = track1.source.stable_fingerprint(&track1.representation_id);
    assert_eq!(
        fingerprint,
        track2.source.stable_fingerprint(&track2.representation_id)
    );

    // Seed <output_dir>/.crdl-rs-work/GE001/ with already-downloaded video.mp4 + state.json.
    let work_dir = dir.path().join("out/.crdl-rs-work/GE001");
    std::fs::create_dir_all(&work_dir).unwrap();
    let fixture_video =
        std::fs::read(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/enc_video.mp4"))
            .expect("read enc_video.mp4");
    std::fs::write(work_dir.join("video.mp4"), &fixture_video).unwrap();
    let state_json = serde_json::json!({
        "episode_id": "GE001",
        "tracks": {
            "video": {
                "fingerprint": fingerprint,
                "init_done": true,
                "segments_done": 1,
                "bytes_written": fixture_video.len(),
                "complete": true,
                "decrypted": false
            }
        }
    });
    std::fs::write(
        work_dir.join("state.json"),
        serde_json::to_vec_pretty(&state_json).unwrap(),
    )
    .unwrap();

    // Resume download: server now returns manifest #2 with ?sig=token-2.
    let out = run_cli(&["download", url, "--config", &cfg]).await;
    assert_success(&out);

    let output = dir.path().join("out/Mock Series/01 - Episode One.mkv");
    assert!(output.is_file(), "MKV missing: {}", output.display());
    let probe = ffprobe(&output);
    assert_eq!(streams_by_type(&probe, "video").len(), 1);
    assert_eq!(streams_by_type(&probe, "audio").len(), 1);

    let inner = server.state.inner.lock().unwrap();
    assert_eq!(inner.manifest_requests, 2);
    assert!(
        !inner.media_requests.iter().any(|r| r == "video-init"),
        "video-init must not be re-downloaded across rotating tokens: {:?}",
        inner.media_requests
    );
    assert!(
        !inner.media_requests.iter().any(|r| r == "video-seg1"),
        "video-seg1 must not be re-downloaded across rotating tokens: {:?}",
        inner.media_requests
    );
    assert!(
        inner.media_requests.iter().any(|r| r == "audio-init"),
        "audio-init should be downloaded: {:?}",
        inner.media_requests
    );
    assert!(
        inner.media_requests.iter().any(|r| r == "audio-seg1"),
        "audio-seg1 should be downloaded: {:?}",
        inner.media_requests
    );
}

#[tokio::test]
async fn import_skips_already_archived_and_supports_output_dir_and_force() {
    let server = MockServer::start().await;
    let dir = tempfile::tempdir().unwrap();
    let dir_a = dir.path().join("dirA");
    let dir_b = dir.path().join("dirB");
    let dir_c = dir.path().join("dirC");
    std::fs::create_dir_all(&dir_b).unwrap();
    std::fs::create_dir_all(&dir_c).unwrap();

    let mut config = base_config(&server, dir.path());
    config.output_dir = dir_a.to_string_lossy().to_string();
    config.audio_lang = "ja-JP".into();
    config.subs_lang = "de-DE".into();
    config.main_language.clear();
    let cfg = save_config(&config, dir.path())
        .to_string_lossy()
        .to_string();

    // Download GE001 into dir A.
    let out = run_cli(&[
        "download",
        "https://www.crunchyroll.com/watch/GE001",
        "--config",
        &cfg,
    ])
    .await;
    assert_success(&out);
    let src_mkv = dir_a.join("Mock Series/01 - Episode One.mkv");
    assert!(src_mkv.is_file());

    // Move the MKV to dir B.
    let moved_mkv = dir_b.join("Episode One.mkv");
    std::fs::rename(&src_mkv, &moved_mkv).unwrap();

    let dir_b_s = dir_b.to_string_lossy().to_string();
    let dir_c_s = dir_c.to_string_lossy().to_string();

    // First import into dir C archive -> imports 1 episode.
    let out = run_cli(&[
        "import",
        &dir_b_s,
        "--output-dir",
        &dir_c_s,
        "--config",
        &cfg,
    ])
    .await;
    assert_success(&out);
    let text = stdout(&out);
    assert!(text.contains("1 episode(s) imported"), "{text}");
    assert!(dir_c.join(".crdl-rs-archive.json").is_file());

    // Second import without --force -> skips already archived (0 imported).
    let out = run_cli(&[
        "import",
        &dir_b_s,
        "--output-dir",
        &dir_c_s,
        "--config",
        &cfg,
    ])
    .await;
    assert_success(&out);
    let text = stdout(&out);
    assert!(
        text.contains("0 episode(s) imported, 1 already in archive"),
        "{text}"
    );

    // Third import with --force -> re-imports 1 episode.
    let out = run_cli(&[
        "import",
        &dir_b_s,
        "--output-dir",
        &dir_c_s,
        "--force",
        "--config",
        &cfg,
    ])
    .await;
    assert_success(&out);
    let text = stdout(&out);
    assert!(text.contains("1 episode(s) imported"), "{text}");
    assert!(!text.contains("already in archive"), "{text}");
}

#[tokio::test]
async fn web_ui_search_browse_doctor_and_end_to_end_download() {
    let server = MockServer::start().await;
    let dir = tempfile::tempdir().unwrap();
    let mut config = base_config(&server, dir.path());
    config.audio_lang = "ja-JP".into();
    config.subs_lang = "de-DE".into();
    config.main_language.clear();
    let cfg_path = save_config(&config, dir.path());

    let web_state = crdl_rs::web::WebState::new(config, cfg_path, None);
    let worker = tokio::spawn(crdl_rs::web::state::run_queue_worker(
        std::sync::Arc::clone(&web_state),
    ));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = crdl_rs::web::build_router(std::sync::Arc::clone(&web_state));
    let srv = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let base = format!("http://{addr}");
    let http = reqwest::Client::new();
    let get_json = |url: String| {
        let http = http.clone();
        async move {
            let resp = http.get(url).send().await.unwrap();
            assert!(resp.status().is_success(), "GET status: {}", resp.status());
            serde_json::from_slice::<Value>(&resp.bytes().await.unwrap()).unwrap()
        }
    };
    let post_json = |url: String, payload: Value| {
        let http = http.clone();
        async move {
            let resp = http
                .post(url)
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .body(serde_json::to_vec(&payload).unwrap())
                .send()
                .await
                .unwrap();
            assert!(resp.status().is_success(), "POST status: {}", resp.status());
            serde_json::from_slice::<Value>(&resp.bytes().await.unwrap()).unwrap()
        }
    };

    // 1. Online doctor check passes against MockServer.
    let doctor = post_json(
        format!("{base}/api/doctor"),
        serde_json::json!({ "offline": false }),
    )
    .await;
    assert_eq!(doctor["ok"], true, "doctor failed: {doctor}");

    // 2. Search returns mock series & episode.
    let search = get_json(format!("{base}/api/search?q=Mock&limit=10")).await;
    let results = search["results"].as_array().unwrap();
    assert!(
        results.iter().any(|r| r["id"] == "GSER1"),
        "expected GSER1 in search: {search}"
    );

    // 3. Browse series returns episodes without opening playback.
    let browse = get_json(format!(
        "{base}/api/browse?url=https://www.crunchyroll.com/series/GSER1"
    ))
    .await;
    assert_eq!(browse["seasons"][0]["episodes"][0]["id"], "GE001");
    assert!(server
        .state
        .inner
        .lock()
        .unwrap()
        .playback_requests
        .is_empty());

    // 4. Enqueue GE001 with chapters & cover via Web UI API and wait for completion.
    let enqueue = post_json(
        format!("{base}/api/queue/enqueue"),
        serde_json::json!({
            "episode_ids": ["GE001"],
            "options": {
                "audio_langs": ["ja-JP", "de-DE"],
                "subs_langs": ["de-DE"],
                "cc_langs": [],
                "main_audio_lang": "de-DE",
                "main_subs_lang": "de-DE",
                "embed_chapters": true,
                "embed_cover": true,
                "overwrite": false,
                "no_resume": false
            }
        }),
    )
    .await;
    assert_eq!(enqueue["added"], 1, "enqueue failed: {enqueue}");

    let mut finished_job = Value::Null;
    for _ in 0..100 {
        let boot = get_json(format!("{base}/api/bootstrap")).await;
        let job = &boot["queue"][0];
        if job["status"] == "done" || job["status"] == "failed" {
            finished_job = job.clone();
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(
        finished_job["status"], "done",
        "Web UI job did not finish cleanly: {finished_job}"
    );

    let output = dir.path().join("out/Mock Series/01 - Episode One.mkv");
    assert!(output.is_file(), "MKV missing: {}", output.display());
    let probe = ffprobe(&output);
    let audios = streams_by_type(&probe, "audio");
    assert_eq!(audios.len(), 2);
    assert_eq!(tag(audios[0], "language"), "ger");
    assert_eq!(default_flag(audios[0]), 1);
    assert_eq!(ffprobe_chapters(&output).len(), 2);

    // 5. Archive endpoint lists the newly downloaded episode.
    let archive = get_json(format!("{base}/api/archive")).await;
    assert_eq!(archive["entries"].as_array().unwrap().len(), 1);
    assert_eq!(archive["entries"][0]["exists"], true);

    web_state.cancel_active().await;
    let _ = tokio::time::timeout(Duration::from_secs(5), worker).await;
    srv.abort();
}

#[tokio::test]
async fn all_selection_keeps_both_full_and_dub_forced_signs_subtitles() {
    let server = MockServer::start().await;
    server.set_dub_forced_subtitles(true);
    let dir = tempfile::tempdir().unwrap();
    let config = base_config(&server, dir.path());
    let cfg = save_config(&config, dir.path())
        .to_string_lossy()
        .to_string();

    let out = run_cli(&[
        "download",
        "https://www.crunchyroll.com/watch/GE001",
        "--config",
        &cfg,
        "--audio-lang",
        "ALL",
        "--subs-lang",
        "ALL",
        "--cc-lang",
        "ALL",
        "--main-lang",
        "de-DE",
    ])
    .await;
    assert_success(&out);

    let output = dir.path().join("out/Mock Series/01 - Episode One.mkv");
    let probe = ffprobe(&output);
    let subs = streams_by_type(&probe, "subtitle");
    // Expected: German full, German Signs & Songs (forced+default), English full,
    // English Signs & Songs (forced), German CC.
    assert_eq!(subs.len(), 5, "expected all 5 subtitle tracks: {subs:?}");
    let titles: Vec<&str> = subs.iter().map(|s| tag(s, "title")).collect();
    assert_eq!(
        titles,
        vec![
            "German (de-DE)",
            "German (de-DE) [Signs & Songs]",
            "English (en-US)",
            "English (en-US) [Signs & Songs]",
            "German (de-DE) [CC]",
        ]
    );
    let defaults: Vec<i64> = subs.iter().map(|s| default_flag(s)).collect();
    let forced: Vec<i64> = subs
        .iter()
        .map(|s| s["disposition"]["forced"].as_i64().unwrap_or(-1))
        .collect();
    assert_eq!(defaults, vec![0, 1, 0, 0, 0]);
    assert_eq!(forced, vec![0, 1, 0, 1, 0]);
}

#[tokio::test]
async fn auto_fonts_downloads_caches_and_attaches_ass_fonts_to_mkv() {
    let server = MockServer::start().await;
    server.set_ass_subtitles(true);
    let dir = tempfile::tempdir().unwrap();
    let mut config = base_config(&server, dir.path());
    config.audio_lang = "ja-JP".into();
    config.subs_lang = "de-DE".into();
    config.main_language.clear();
    let cfg_path = save_config(&config, dir.path());

    // Isolate the font cache inside the tempdir via CRDL_CONFIG so host
    // ~/.config/crdl-rs/fonts is never touched.
    let out = tokio::process::Command::new(env!("CARGO_BIN_EXE_crdl"))
        .env("CRDL_CONFIG", &cfg_path)
        .args([
            "download",
            "https://www.crunchyroll.com/watch/GE001",
            "--auto-fonts",
        ])
        .output()
        .await
        .expect("start crdl");
    assert_success(&out);

    let output = dir.path().join("out/Mock Series/01 - Episode One.mkv");
    let probe = ffprobe(&output);
    let attachments = streams_by_type(&probe, "attachment");
    assert!(
        !attachments.is_empty(),
        "expected auto-attached font in MKV: {probe:?}"
    );
}

#[tokio::test]
async fn all_tracks_are_announced_before_the_first_one_is_opened() {
    let server = MockServer::start().await;
    let dir = tempfile::tempdir().unwrap();
    let mut config = base_config(&server, dir.path());
    config.audio_lang = "ja-JP,de-DE".into();
    config.parallel_tracks = 1;
    let ffmpeg = mux::resolve_ffmpeg(&config).unwrap();
    let mut opts = DownloadOptions::from_config(&config, ffmpeg).unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    opts.event_tx = Some(tx);
    let engine = DownloadEngine::new(&config, opts).unwrap();
    engine
        .download_url(
            "https://www.crunchyroll.com/watch/GE001",
            &Selection::default(),
        )
        .await
        .unwrap();
    drop(engine);

    let mut plans = Vec::new();
    let mut done = Vec::new();
    while let Some(event) = rx.recv().await {
        match event {
            DownloadEvent::TracksPlanned { tracks } => plans.push(tracks),
            DownloadEvent::TrackStatus { key, status } => {
                assert!(!plans.is_empty(), "{key} started before the plan");
                if status == TrackStatus::Done {
                    done.push(key);
                }
            }
            DownloadEvent::Progress { key, .. } => {
                assert_eq!(plans.len(), 2, "progress before sizes are known");
                assert!(plans[1].iter().any(|t| t.key == key), "unplanned {key}");
            }
            _ => {}
        }
    }
    let keys = |i: usize| -> Vec<&str> { plans[i].iter().map(|t| t.key.as_str()).collect() };
    assert_eq!(keys(0), ["video", "audio-0", "audio-1"]);
    assert_eq!(keys(1), keys(0));
    assert!(plans[1].iter().all(|t| t.bandwidth > 0));
    done.sort();
    assert_eq!(done, ["audio-0", "audio-1", "video"]);
}

fn requested_playbacks(server: &MockServer) -> Vec<String> {
    let inner = server.state.inner.lock().unwrap();
    assert!(inner.active_tokens.is_empty());
    assert_eq!(inner.max_active_streams, 1);
    let ids = inner.playback_requests.iter();
    ids.map(|r| r.content_id.clone()).collect()
}

#[tokio::test]
async fn rate_limit_retry_keeps_the_languages_that_were_already_opened() {
    let server = MockServer::start().await;
    let dir = tempfile::tempdir().unwrap();
    let mut config = base_config(&server, dir.path());
    config.audio_lang = "ja-JP,de-DE".into();
    config.subs_lang = "all".into();
    // Each limit is a new one, so a single retry per limit is enough.
    config.max_retries = 1;
    server.state.inner.lock().unwrap().rate_limited_playbacks = [2, 4].into();
    let ffmpeg = mux::resolve_ffmpeg(&config).unwrap();
    let opts = DownloadOptions::from_config(&config, ffmpeg).unwrap();
    let engine = DownloadEngine::new(&config, opts).unwrap();
    engine
        .download_url(
            "https://www.crunchyroll.com/watch/GE001",
            &Selection::default(),
        )
        .await
        .unwrap();

    assert_eq!(
        requested_playbacks(&server),
        [
            "GCONTENT_GE001_JA",
            "GCONTENT_GE001_DE",
            "GCONTENT_GE001_DE",
            "GCONTENT_GE001_EN",
            "GCONTENT_GE001_EN",
        ]
    );
    let probe = ffprobe(&dir.path().join("out/Mock Series/01 - Episode One.mkv"));
    assert_eq!(streams_by_type(&probe, "audio").len(), 2);
}

#[tokio::test]
async fn expired_links_after_a_cooldown_are_requested_again() {
    let server = MockServer::start().await;
    let dir = tempfile::tempdir().unwrap();
    let mut config = base_config(&server, dir.path());
    config.audio_lang = "ja-JP,de-DE".into();
    config.max_retries = 1;
    {
        let mut inner = server.state.inner.lock().unwrap();
        inner.rate_limited_playbacks = [2].into();
        inner.media_needs_manifests = 4;
    }
    let ffmpeg = mux::resolve_ffmpeg(&config).unwrap();
    let opts = DownloadOptions::from_config(&config, ffmpeg).unwrap();
    let engine = DownloadEngine::new(&config, opts).unwrap();
    engine
        .download_url(
            "https://www.crunchyroll.com/watch/GE001",
            &Selection::default(),
        )
        .await
        .unwrap();
    assert_eq!(
        requested_playbacks(&server),
        [
            "GCONTENT_GE001_JA",
            "GCONTENT_GE001_DE",
            "GCONTENT_GE001_DE",
            "GCONTENT_GE001_JA",
            "GCONTENT_GE001_DE",
        ]
    );
}

#[tokio::test]
async fn parallel_episodes_overlap_downloads_but_never_playback_sessions() {
    let server = MockServer::start().await;
    let dir = tempfile::tempdir().unwrap();
    let mut config = base_config(&server, dir.path());
    config.audio_lang = "ja-JP".into();
    // Both episodes render to the same name.
    config.output_template = "{series}/episode.mkv".into();
    config.max_retries = 8;
    config.segment_retry_base_ms = 100;
    assert_eq!(config.parallel_episodes, 1);
    {
        let mut inner = server.state.inner.lock().unwrap();
        inner.rate_limited_playbacks = [1].into();
        // The first episode can only finish once the second one was opened.
        inner.media_needs_manifests = 2;
    }
    let cfg_path = save_config(&config, dir.path());
    let web_state = crdl_rs::web::WebState::new(config, cfg_path.clone(), None);
    let worker = tokio::spawn(crdl_rs::web::state::run_queue_worker(
        std::sync::Arc::clone(&web_state),
    ));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let app = crdl_rs::web::build_router(std::sync::Arc::clone(&web_state));
    let srv = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let http = reqwest::Client::new();
    let send = |method: reqwest::Method, path: &str, body: Value| {
        http.request(method, format!("{base}{path}"))
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(body.to_string())
            .send()
    };

    let resp = send(
        reqwest::Method::POST,
        "/api/queue/enqueue",
        serde_json::json!({ "episode_ids": ["GE001", "GE002"] }),
    )
    .await
    .unwrap();
    assert!(resp.status().is_success());
    let too_many = serde_json::json!({ "parallel_episodes": 5 });
    let resp = send(reqwest::Method::PUT, "/api/config", too_many).await;
    assert_eq!(resp.unwrap().status(), 400);
    // Raising the limit starts the waiting job without any other trigger.
    let two = serde_json::json!({ "parallel_episodes": 2 });
    let resp = send(reqwest::Method::PUT, "/api/config", two).await;
    assert!(resp.unwrap().status().is_success());
    assert_eq!(Config::load(&cfg_path).unwrap().parallel_episodes, 2);

    let mut outputs = Vec::new();
    for _ in 0..300 {
        tokio::time::sleep(Duration::from_millis(100)).await;
        let inner = web_state.inner.lock().await;
        if inner.queue.iter().all(|j| j.status.is_terminal()) {
            for job in &inner.queue {
                assert_eq!(job.error, None);
                outputs.push(job.output.clone().unwrap());
            }
            assert!(inner.active_cancels.is_empty());
            break;
        }
    }
    assert_eq!(outputs.len(), 2, "jobs did not finish");
    assert_ne!(outputs[0], outputs[1]);
    assert!(outputs.iter().all(|o| Path::new(o).is_file()));

    // During the cooldown of the first episode the second one does not ask.
    assert_eq!(
        requested_playbacks(&server),
        [
            "GCONTENT_GE001_JA",
            "GCONTENT_GE001_JA",
            "GCONTENT_GE002_JA"
        ]
    );
    let archive = crdl_rs::archive::Archive::new(&dir.path().join("out"));
    assert_eq!(archive.list().unwrap().len(), 2);

    web_state.cancel_active().await;
    let _ = tokio::time::timeout(Duration::from_secs(5), worker).await;
    srv.abort();
}
