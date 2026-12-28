#![allow(dead_code)]

use std::{
    collections::{HashMap, HashSet, VecDeque},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};

use aes::Aes128;
use axum::{
    body::Bytes,
    extract::{Path as AxumPath, Query, State},
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{delete, get, post},
    Json, Router,
};
use base64::Engine;
use cbc::cipher::{block_padding::Pkcs7, BlockEncryptMut, KeyIvInit};
use cmac::Cmac;
use crdl_rs::{
    manifest::{build_pssh_box, WIDEVINE_SYSTEM_ID},
    widevine::{
        encode_wvd_v2, ClientIdentification, KeyContainer, License, LicenseIdentification,
        LicenseRequest, NameValue, SignedMessage,
    },
};
use hmac::{Hmac, Mac};
use prost::Message;
use rand::rngs::OsRng;
use rsa::{pkcs8::EncodePrivateKey, Oaep, RsaPrivateKey, RsaPublicKey};
use sha1::Sha1;
use sha2::Sha256;
use tokio::net::TcpListener;

pub const FIXTURE_KID: [u8; 16] = [
    0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0xff, 0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99,
];
pub const FIXTURE_KEY: [u8; 16] = [
    0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0xff,
];

type HmacSha256 = Hmac<Sha256>;

#[derive(Debug, Clone)]
pub enum MockFailure {
    /// Playback returns 200 with the JSON error TOO_MANY_ACTIVE_STREAMS.
    PlaybackStreamLimit,
    /// Playback returns HTTP 429 with a rate limit error.
    PlaybackRateLimit,
    /// Playback returns HTTP 429 with a `Retry-After: <secs>` header.
    PlaybackRateLimitRetryAfter(u64),
    /// License returns HTTP 429.
    LicenseRateLimit,
    /// License returns 400 with TOO_MANY_ACTIVE_STREAMS in the body.
    LicenseStreamLimit,
    /// License returns a generic DRM error.
    LicenseDrmError,
}

#[derive(Debug, Clone)]
pub struct PlaybackRequest {
    pub content_id: String,
    pub at: Instant,
}

#[derive(Debug, Clone)]
pub struct LicenseRequestRecord {
    pub content_id: String,
    pub at: Instant,
    pub pssh_len: usize,
    pub client_id_len: usize,
}

#[derive(Debug, Clone, Default)]
pub struct MockInner {
    pub auth_requests: usize,
    pub metadata_requests: usize,
    pub manifest_requests: usize,
    pub playback_requests: Vec<PlaybackRequest>,
    pub license_requests: Vec<LicenseRequestRecord>,
    pub delete_requests: Vec<(String, String)>,
    pub media_requests: Vec<String>,
    pub active_tokens: HashSet<String>,
    pub max_active_streams: usize,
    pub playback_failures: VecDeque<MockFailure>,
    /// Numbers (from 1) of the playback requests answered with HTTP 429.
    pub rate_limited_playbacks: HashSet<usize>,
    /// Media answers HTTP 403 until this many manifests were requested.
    pub media_needs_manifests: usize,
    pub license_failures: VecDeque<MockFailure>,
    pub playback_delay: Duration,
    pub license_delay: Duration,
    pub rotate_segment_tokens: bool,
    pub dub_forced_subtitles: bool,
    pub ass_subtitles: bool,
    /// Content IDs with this ending get a longer video and audio track.
    pub other_cut: Option<String>,
}

pub struct MockState {
    pub base_url: String,
    pub public_key: RsaPublicKey,
    pub pssh_b64: String,
    pub inner: Mutex<MockInner>,
    pub playback_in_flight: AtomicUsize,
    pub playback_max_in_flight: AtomicUsize,
    pub license_in_flight: AtomicUsize,
    pub license_max_in_flight: AtomicUsize,
}

pub struct MockServer {
    pub base_url: String,
    pub state: Arc<MockState>,
    pub wvd_bytes: Vec<u8>,
    handle: tokio::task::JoinHandle<()>,
    _dir: tempfile::TempDir,
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

struct InFlight<'a> {
    current: &'a AtomicUsize,
}

impl<'a> InFlight<'a> {
    fn enter(current: &'a AtomicUsize, max: &AtomicUsize) -> Self {
        let now = current.fetch_add(1, Ordering::SeqCst) + 1;
        max.fetch_max(now, Ordering::SeqCst);
        Self { current }
    }
}

impl Drop for InFlight<'_> {
    fn drop(&mut self) {
        self.current.fetch_sub(1, Ordering::SeqCst);
    }
}

impl MockServer {
    pub async fn start() -> Self {
        let mut rng = OsRng;
        let private_key = RsaPrivateKey::new(&mut rng, 2048).expect("RSA key");
        let public_key = RsaPublicKey::from(&private_key);
        let client = ClientIdentification {
            r#type: Some(1),
            token: Some(b"mock-device-certificate".to_vec()),
            client_info: vec![NameValue {
                name: Some("company_name".into()),
                value: Some("Mock".into()),
            }],
            provider_client_token: None,
            license_counter: Some(1),
            client_capabilities: Some(vec![0x08, 0x01]),
            vmp_data: None,
            device_credentials: vec![],
        };
        let client_id_bytes = client.encode_to_vec();
        let key_der = private_key.to_pkcs8_der().expect("PKCS8");
        let wvd_bytes = encode_wvd_v2(1, 3, key_der.as_bytes(), &client_id_bytes);

        let dir = tempfile::tempdir().expect("tempdir");
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
        let addr = listener.local_addr().expect("local addr");
        let base_url = format!("http://{addr}");
        let pssh = build_pssh_box(&WIDEVINE_SYSTEM_ID, b"mock-widevine-pssh-payload");
        let state = Arc::new(MockState {
            base_url: base_url.clone(),
            public_key,
            pssh_b64: base64::engine::general_purpose::STANDARD.encode(pssh),
            inner: Mutex::new(MockInner::default()),
            playback_in_flight: AtomicUsize::new(0),
            playback_max_in_flight: AtomicUsize::new(0),
            license_in_flight: AtomicUsize::new(0),
            license_max_in_flight: AtomicUsize::new(0),
        });
        let app = router(state.clone());
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        Self {
            base_url,
            state,
            wvd_bytes,
            handle,
            _dir: dir,
        }
    }

    pub fn write_device(&self, dir: &Path) -> PathBuf {
        let path = dir.join("mock_device.wvd");
        std::fs::write(&path, &self.wvd_bytes).expect("write WVD");
        path
    }

    pub fn push_playback_failures(&self, failures: impl IntoIterator<Item = MockFailure>) {
        self.state
            .inner
            .lock()
            .unwrap()
            .playback_failures
            .extend(failures);
    }

    pub fn push_license_failures(&self, failures: impl IntoIterator<Item = MockFailure>) {
        self.state
            .inner
            .lock()
            .unwrap()
            .license_failures
            .extend(failures);
    }

    pub fn set_delays(&self, playback: Duration, license: Duration) {
        let mut inner = self.state.inner.lock().unwrap();
        inner.playback_delay = playback;
        inner.license_delay = license;
    }

    pub fn set_rotate_segment_tokens(&self, rotate: bool) {
        self.state.inner.lock().unwrap().rotate_segment_tokens = rotate;
    }

    pub fn set_dub_forced_subtitles(&self, enabled: bool) {
        self.state.inner.lock().unwrap().dub_forced_subtitles = enabled;
    }

    pub fn set_other_cut(&self, id_suffix: &str) {
        self.state.inner.lock().unwrap().other_cut = Some(id_suffix.into());
    }

    pub fn set_ass_subtitles(&self, enabled: bool) {
        self.state.inner.lock().unwrap().ass_subtitles = enabled;
    }
}

pub fn router(state: Arc<MockState>) -> Router {
    Router::new()
        .route("/auth/v1/token", post(auth_token))
        .route("/content/v2/discover/search", get(discover_search))
        .route(
            "/content/v2/cms/series/{series_id}/seasons",
            get(series_seasons),
        )
        .route(
            "/content/v2/cms/seasons/{season_id}/episodes",
            get(season_episodes),
        )
        .route("/content/v2/cms/objects/{episode_id}", get(episode_object))
        .route("/skip-events/production/{file}", get(skip_events))
        .route("/playback/v3/{content_id}/web/firefox/play", get(playback))
        .route(
            "/playback/v1/token/{content_id}/{token}",
            delete(delete_stream),
        )
        .route("/manifest/{file}", get(manifest))
        .route("/license/v1/license/widevine", post(license))
        .route("/media/video/init.mp4", get(media_video_init))
        .route("/media/video/seg_1.m4s", get(media_video_seg))
        .route("/media/audio/init.m4a", get(media_audio_init))
        .route("/media/audio/seg_1.m4s", get(media_audio_seg))
        .route("/media/{kind}/{file}", get(media_long))
        .route("/media/subs/{file}", get(media_subtitle))
        .route("/media/cc/{file}", get(media_cc))
        .route("/media/cover.png", get(media_cover))
        .route(
            "/vilos-v2/web/vilos/assets/libass-fonts/{file}",
            get(media_font),
        )
        .with_state(state)
}

fn json_response(status: StatusCode, value: serde_json::Value) -> Response {
    (status, Json(value)).into_response()
}

fn authorized(headers: &HeaderMap) -> bool {
    headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .map(|v| v == "Bearer mock-access-token")
        .unwrap_or(false)
}

fn unauthorized() -> Response {
    json_response(
        StatusCode::UNAUTHORIZED,
        serde_json::json!({"error": "invalid_token"}),
    )
}

async fn auth_token(State(state): State<Arc<MockState>>, headers: HeaderMap) -> Response {
    state.inner.lock().unwrap().auth_requests += 1;
    let cookie = headers
        .get(header::COOKIE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if !cookie.contains("etp_rt=valid-cookie") {
        return json_response(
            StatusCode::UNAUTHORIZED,
            serde_json::json!({"error": "invalid_grant", "error_description": "bad cookie"}),
        );
    }
    json_response(
        StatusCode::OK,
        serde_json::json!({"access_token": "mock-access-token", "expires_in": 3600, "token_type": "Bearer"}),
    )
}

async fn discover_search(
    State(state): State<Arc<MockState>>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    if !authorized(&headers) {
        return unauthorized();
    }
    state.inner.lock().unwrap().metadata_requests += 1;
    let q = query
        .get("q")
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_default();

    let all_series = [
        ("GSER1", "Mock Series", "A mock anime series", 1u32, 2u32),
        (
            "GSER2",
            "Gap Series",
            "A series with gapped season numbers",
            2u32,
            5u32,
        ),
    ];
    let series_items: Vec<serde_json::Value> = all_series
        .into_iter()
        .filter(|(_, title, _, _, _)| title.to_ascii_lowercase().contains(&q))
        .map(|(id, title, description, seasons, episodes)| {
            serde_json::json!({
                "id": id,
                "type": "series",
                "title": title,
                "description": description,
                "series_metadata": {
                    "season_count": seasons,
                    "episode_count": episodes
                }
            })
        })
        .collect();

    let all_episodes = [("GE001", "Episode One", "Description of Episode One")];
    let episode_items: Vec<serde_json::Value> = all_episodes
        .into_iter()
        .filter(|(_, title, _)| title.to_ascii_lowercase().contains(&q))
        .map(|(id, title, description)| {
            serde_json::json!({
                "id": id,
                "type": "episode",
                "title": title,
                "description": description
            })
        })
        .collect();

    json_response(
        StatusCode::OK,
        serde_json::json!({
            "data": [
                {"type": "series", "items": series_items},
                {"type": "episode", "items": episode_items}
            ]
        }),
    )
}

async fn skip_events(AxumPath(file): AxumPath<String>) -> Response {
    let episode_id = file.strip_suffix(".json").unwrap_or("");
    if episode_id == "GE001" {
        json_response(
            StatusCode::OK,
            serde_json::json!({
                "intro": {"start": 0.0, "end": 1.5},
                "credits": {"start": 2.5, "end": 4.0}
            }),
        )
    } else {
        StatusCode::NOT_FOUND.into_response()
    }
}

async fn series_seasons(
    State(state): State<Arc<MockState>>,
    headers: HeaderMap,
    AxumPath(series_id): AxumPath<String>,
) -> Response {
    if !authorized(&headers) {
        return unauthorized();
    }
    state.inner.lock().unwrap().metadata_requests += 1;
    let data = if series_id == "GSER2" {
        // As on the real API: the internal number has a gap, the displayed one does not.
        serde_json::json!([
            {"id": "SSEA2", "season_number": 3, "season_display_number": "2", "title": "Gap Series Season 2"},
            {"id": "SSEA1", "season_number": 1, "season_display_number": "1", "title": "Gap Series"}
        ])
    } else if series_id == "GSER1" {
        serde_json::json!([{
            "id": "SSEA1",
            "season_number": 1,
            "title": "Season 1",
            "audio_locales": ["ja-JP", "de-DE", "en-US"],
            "subtitle_locales": ["de-DE", "en-US"],
            "versions": []
        }])
    } else {
        serde_json::json!([])
    };
    json_response(StatusCode::OK, serde_json::json!({"data": data}))
}

fn episode_json(id: &str, number: i32, title: &str, base_url: &str) -> serde_json::Value {
    let mut obj = serde_json::json!({
        "id": id,
        "title": title,
        "description": format!("Description of {title}"),
        "episode_number": number,
        "season_number": 1,
        "series_title": "Mock Series",
        "series_id": "GSER1",
        "season_id": "SSEA1",
        "season_title": "Mock Season Title",
        "audio_locale": "ja-JP",
        "versions": [
            {"audio_locale": "ja-JP", "guid": format!("GCONTENT_{id}_JA")},
            {"audio_locale": "de-DE", "guid": format!("GCONTENT_{id}_DE")},
            {"audio_locale": "en-US", "guid": format!("GCONTENT_{id}_EN")}
        ],
        "subtitle_locales": ["de-DE", "en-US"],
        "closed_captions_available": true
    });
    if id == "GE001" {
        obj["images"] = serde_json::json!({
            "thumbnail": [[{
                "source": format!("{base_url}/media/cover.png"),
                "width": 160,
                "height": 90
            }]]
        });
    }
    obj
}

/// Episode of a second season that continues the numbering of the first one.
fn continued_episode(
    id: &str,
    number: &str,
    sequence: i32,
    title: &str,
    base_url: &str,
) -> serde_json::Value {
    let whole = number.split('.').next().unwrap().parse().unwrap();
    let mut episode = episode_json(id, whole, title, base_url);
    episode["episode"] = number.into();
    episode["sequence_number"] = sequence.into();
    episode["season_id"] = "SSEA2".into();
    episode["season_number"] = 3.into();
    episode["season_display_number"] = "2".into();
    episode
}

async fn season_episodes(
    State(state): State<Arc<MockState>>,
    headers: HeaderMap,
    AxumPath(season_id): AxumPath<String>,
) -> Response {
    if !authorized(&headers) {
        return unauthorized();
    }
    state.inner.lock().unwrap().metadata_requests += 1;
    let base = &state.base_url;
    let data = if season_id == "SSEA1" {
        serde_json::json!([
            episode_json("GE001", 1, "Episode One", base),
            episode_json("GE002", 2, "Episode Two", base)
        ])
    } else if season_id == "SSEA2" {
        serde_json::json!([
            continued_episode("GE0145", "14.5", 3, "Recap", base),
            continued_episode("GE013", "13", 1, "Regular", base),
            continued_episode("GE014", "14", 2, "Second", base)
        ])
    } else {
        serde_json::json!([])
    };
    json_response(StatusCode::OK, serde_json::json!({"data": data}))
}

async fn episode_object(
    State(state): State<Arc<MockState>>,
    headers: HeaderMap,
    AxumPath(episode_id): AxumPath<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    if !authorized(&headers) {
        return unauthorized();
    }
    state.inner.lock().unwrap().metadata_requests += 1;
    let base = &state.base_url;
    let data = match episode_id.as_str() {
        "GE001" if query.get("locale").map(String::as_str) == Some("fr-FR") => {
            serde_json::json!([episode_json("GE001", 1, "Premier Episode", base)])
        }
        "GE001" => serde_json::json!([episode_json("GE001", 1, "Episode One", base)]),
        "GE002" => serde_json::json!([episode_json("GE002", 2, "Episode Two", base)]),
        "GESPECIAL" => serde_json::json!([episode_json("GESPECIAL", 1, "Re:Start?", base)]),
        "GE014" => serde_json::json!([continued_episode("GE014", "14", 2, "Second", base)]),
        _ => serde_json::json!([]),
    };
    json_response(StatusCode::OK, serde_json::json!({"data": data}))
}

async fn playback(
    State(state): State<Arc<MockState>>,
    headers: HeaderMap,
    AxumPath(content_id): AxumPath<String>,
) -> Response {
    if !authorized(&headers) {
        return unauthorized();
    }
    let _inflight = InFlight::enter(&state.playback_in_flight, &state.playback_max_in_flight);
    let (failure, delay) = {
        let mut inner = state.inner.lock().unwrap();
        inner.playback_requests.push(PlaybackRequest {
            content_id: content_id.clone(),
            at: Instant::now(),
        });
        let number = inner.playback_requests.len();
        let failure = if inner.rate_limited_playbacks.contains(&number) {
            Some(MockFailure::PlaybackRateLimit)
        } else {
            inner.playback_failures.pop_front()
        };
        let delay = inner.playback_delay;
        (failure, delay)
    };
    if !delay.is_zero() {
        tokio::time::sleep(delay).await;
    }
    match failure {
        Some(MockFailure::PlaybackStreamLimit) => json_response(
            StatusCode::OK,
            serde_json::json!({
                "error": "TOO_MANY_ACTIVE_STREAMS",
                "reason": "simulated stream limiter"
            }),
        ),
        Some(MockFailure::PlaybackRateLimit) => json_response(
            StatusCode::TOO_MANY_REQUESTS,
            serde_json::json!({"error": "429 Too Many Requests", "reason": "simulated"}),
        ),
        Some(MockFailure::PlaybackRateLimitRetryAfter(secs)) => {
            let mut resp = json_response(
                StatusCode::TOO_MANY_REQUESTS,
                serde_json::json!({"error": "429 Too Many Requests", "reason": "simulated"}),
            );
            resp.headers_mut()
                .insert(header::RETRY_AFTER, secs.to_string().parse().unwrap());
            resp
        }
        Some(MockFailure::LicenseRateLimit)
        | Some(MockFailure::LicenseStreamLimit)
        | Some(MockFailure::LicenseDrmError) => {
            json_response(StatusCode::OK, serde_json::json!({}))
        }
        None => {
            let token = format!("tok-{content_id}");
            let (dub_forced, use_ass) = {
                let mut inner = state.inner.lock().unwrap();
                inner.active_tokens.insert(token.clone());
                inner.max_active_streams = inner.max_active_streams.max(inner.active_tokens.len());
                (inner.dub_forced_subtitles, inner.ass_subtitles)
            };
            let base = &state.base_url;
            let (sub_fmt, sub_ext) = if use_ass {
                ("ass", "ass")
            } else {
                ("vtt", "vtt")
            };
            let de_sub_url = if dub_forced && content_id.ends_with("_DE") {
                format!("{base}/media/subs/de-DE-signs.{sub_ext}")
            } else {
                format!("{base}/media/subs/de-DE.{sub_ext}")
            };
            let en_sub_url = if dub_forced && content_id.ends_with("_EN") {
                format!("{base}/media/subs/en-US-signs.{sub_ext}")
            } else {
                format!("{base}/media/subs/en-US.{sub_ext}")
            };
            json_response(
                StatusCode::OK,
                serde_json::json!({
                    "url": format!("{base}/manifest/{content_id}.mpd"),
                    "token": token,
                    "subtitles": {
                        "de-DE": {
                            "language": "de-DE",
                            "format": sub_fmt,
                            "url": de_sub_url
                        },
                        "en-US": {
                            "language": "en-US",
                            "format": sub_fmt,
                            "url": en_sub_url
                        }
                    },
                    "captions": {
                        "de-DE": {
                            "language": "de-DE",
                            "format": "vtt",
                            "url": format!("{base}/media/cc/de-DE.vtt")
                        }
                    }
                }),
            )
        }
    }
}

async fn delete_stream(
    State(state): State<Arc<MockState>>,
    headers: HeaderMap,
    AxumPath((content_id, token)): AxumPath<(String, String)>,
) -> Response {
    if !authorized(&headers) {
        return unauthorized();
    }
    {
        let mut inner = state.inner.lock().unwrap();
        inner.delete_requests.push((content_id, token.clone()));
        inner.active_tokens.remove(&token);
    }
    StatusCode::NO_CONTENT.into_response()
}

async fn manifest(
    State(state): State<Arc<MockState>>,
    headers: HeaderMap,
    AxumPath(file): AxumPath<String>,
) -> Response {
    if !authorized(&headers) {
        return unauthorized();
    }
    let content_id = file.trim_end_matches(".mpd");
    let (manifest_req, rotate, other_cut) = {
        let mut inner = state.inner.lock().unwrap();
        inner.manifest_requests += 1;
        let other_cut = inner
            .other_cut
            .as_ref()
            .is_some_and(|suffix| content_id.ends_with(suffix.as_str()));
        (
            inner.manifest_requests,
            inner.rotate_segment_tokens,
            other_cut,
        )
    };
    let long = if other_cut { "-long" } else { "" };
    let query_suffix = if rotate {
        format!("?sig=token-{manifest_req}")
    } else {
        String::new()
    };
    let xml = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" xmlns:cenc="urn:mpeg:cenc:2013" type="static" mediaPresentationDuration="PT4S">
  <Period id="p0" duration="PT4S">
    <AdaptationSet contentType="video" mimeType="video/mp4">
      <ContentProtection schemeIdUri="urn:uuid:edef8ba9-79d6-4ace-a3c8-27dcd51d21ed">
        <cenc:pssh>{pssh}</cenc:pssh>
      </ContentProtection>
      <Representation id="v1080" bandwidth="5000000" width="160" height="1080" codecs="avc1.640028">
        <SegmentTemplate timescale="1000" duration="4000" startNumber="1"
          initialization="/media/video{long}/init.mp4{query_suffix}"
          media="/media/video{long}/seg_$Number$.m4s{query_suffix}"/>
      </Representation>
    </AdaptationSet>
    <AdaptationSet contentType="audio" mimeType="audio/mp4" lang="ja">
      <ContentProtection schemeIdUri="urn:uuid:edef8ba9-79d6-4ace-a3c8-27dcd51d21ed">
        <cenc:pssh>{pssh}</cenc:pssh>
      </ContentProtection>
      <Representation id="a192" bandwidth="192000" codecs="mp4a.40.2">
        <SegmentTemplate timescale="1000" duration="4000" startNumber="1"
          initialization="/media/audio{long}/init.m4a{query_suffix}"
          media="/media/audio{long}/seg_$Number$.m4s{query_suffix}"/>
      </Representation>
    </AdaptationSet>
  </Period>
</MPD>
<!-- content_id: {content_id} -->"#,
        pssh = state.pssh_b64
    );
    (
        [(header::CONTENT_TYPE, "application/dash+xml; charset=utf-8")],
        xml,
    )
        .into_response()
}

fn derive_context_cmac(
    session_key: &[u8],
    label: &[u8],
    request: &[u8],
    counter: u8,
    key_bits: u32,
) -> [u8; 16] {
    let mut cmac = Cmac::<Aes128>::new_from_slice(session_key).expect("CMAC key");
    cmac.update(&[counter]);
    cmac.update(label);
    cmac.update(request);
    cmac.update(&key_bits.to_be_bytes());
    let tag = cmac.finalize().into_bytes();
    let mut out = [0u8; 16];
    out.copy_from_slice(&tag);
    out
}

fn build_mock_license(
    public_key: &RsaPublicKey,
    request_bytes: &[u8],
    request_id: &[u8],
) -> Vec<u8> {
    let session_key = [0x42u8; 16];
    let enc_key = derive_context_cmac(&session_key, b"ENCRYPTION\0", request_bytes, 1, 128);
    let mac1 = derive_context_cmac(&session_key, b"AUTHENTICATION\0", request_bytes, 1, 512);
    let mac2 = derive_context_cmac(&session_key, b"AUTHENTICATION\0", request_bytes, 2, 512);
    let mut mac_key = mac1.to_vec();
    mac_key.extend_from_slice(&mac2);

    let iv = [0x11u8; 16];
    let cipher = cbc::Encryptor::<Aes128>::new_from_slices(&enc_key, &iv).expect("AES CBC");
    let buf = FIXTURE_KEY.to_vec();
    let ciphertext = cipher.encrypt_padded_vec_mut::<Pkcs7>(&buf);
    let license = License {
        id: Some(LicenseIdentification {
            request_id: Some(request_id.to_vec()),
            session_id: Some(vec![1, 2, 3, 4]),
        }),
        key: vec![KeyContainer {
            id: Some(FIXTURE_KID.to_vec()),
            iv: Some(iv.to_vec()),
            key: Some(ciphertext),
            r#type: Some(2),
        }],
        protection_scheme: None,
    };
    let msg = license.encode_to_vec();
    let mut mac = HmacSha256::new_from_slice(&mac_key).expect("HMAC");
    mac.update(&msg);
    let signature = mac.finalize().into_bytes().to_vec();
    let mut rng = OsRng;
    let encrypted_session_key = public_key
        .encrypt(&mut rng, Oaep::new::<Sha1>(), &session_key)
        .expect("RSA OAEP");
    SignedMessage {
        r#type: Some(2),
        msg: Some(msg),
        signature: Some(signature),
        session_key: Some(encrypted_session_key),
        session_key_type: Some(1),
        oemcrypto_core_message: None,
    }
    .encode_to_vec()
}

async fn license(State(state): State<Arc<MockState>>, headers: HeaderMap, body: Bytes) -> Response {
    if !authorized(&headers) {
        return unauthorized();
    }
    let _inflight = InFlight::enter(&state.license_in_flight, &state.license_max_in_flight);
    let content_id = headers
        .get("x-cr-content-id")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let parsed = SignedMessage::decode(body.as_ref())
        .ok()
        .and_then(|signed| {
            let msg = signed.msg?;
            let request = LicenseRequest::decode(msg.as_slice()).ok()?;
            let client_len = request.client_id.as_ref().map(|c| c.len()).unwrap_or(0);
            let widevine = request.content_id?.widevine_pssh_data?;
            Some((msg, widevine, client_len))
        });
    let (msg, request_id, pssh_len, client_len) = match parsed {
        Some((msg, widevine, client_len)) => (
            msg,
            widevine.request_id.unwrap_or_default(),
            widevine.pssh_data.iter().map(|d| d.len()).sum::<usize>(),
            client_len,
        ),
        None => {
            return json_response(
                StatusCode::BAD_REQUEST,
                serde_json::json!({"error": "bad_challenge"}),
            )
        }
    };
    let (failure, delay) = {
        let mut inner = state.inner.lock().unwrap();
        inner.license_requests.push(LicenseRequestRecord {
            content_id,
            at: Instant::now(),
            pssh_len,
            client_id_len: client_len,
        });
        let failure = inner.license_failures.pop_front();
        let delay = inner.license_delay;
        (failure, delay)
    };
    if !delay.is_zero() {
        tokio::time::sleep(delay).await;
    }
    match failure {
        Some(MockFailure::LicenseRateLimit) => {
            (StatusCode::TOO_MANY_REQUESTS, "Too Many Requests").into_response()
        }
        Some(MockFailure::LicenseStreamLimit) => (
            StatusCode::BAD_REQUEST,
            "TOO_MANY_ACTIVE_STREAMS: simulated stream limit",
        )
            .into_response(),
        Some(MockFailure::LicenseDrmError) => {
            (StatusCode::FORBIDDEN, "DRM error: license denied by mock").into_response()
        }
        Some(MockFailure::PlaybackStreamLimit)
        | Some(MockFailure::PlaybackRateLimit)
        | Some(MockFailure::PlaybackRateLimitRetryAfter(_)) => {
            (StatusCode::INTERNAL_SERVER_ERROR, "unexpected mock failure").into_response()
        }
        None => {
            let license_bytes = build_mock_license(&state.public_key, &msg, &request_id);
            json_response(
                StatusCode::OK,
                serde_json::json!({
                    "license": base64::engine::general_purpose::STANDARD.encode(license_bytes)
                }),
            )
        }
    }
}

fn split_fixture(name: &str) -> (Vec<u8>, Vec<u8>) {
    let data = std::fs::read(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures")
            .join(name),
    )
    .expect("read fixture");
    let mut offset = 0usize;
    let moof_offset = loop {
        assert!(offset + 8 <= data.len(), "no moof in {name}");
        let size = u32::from_be_bytes(data[offset..offset + 4].try_into().unwrap()) as usize;
        let typ = &data[offset + 4..offset + 8];
        if typ == b"moof" {
            break offset;
        }
        assert!(size >= 8);
        offset += size;
    };
    (data[..moof_offset].to_vec(), data[moof_offset..].to_vec())
}

async fn media_video_init(State(state): State<Arc<MockState>>) -> Response {
    state
        .inner
        .lock()
        .unwrap()
        .media_requests
        .push("video-init".into());
    let (init, _) = split_fixture("enc_video.mp4");
    ([(header::CONTENT_TYPE, "video/mp4")], init).into_response()
}

async fn media_video_seg(State(state): State<Arc<MockState>>) -> Response {
    state
        .inner
        .lock()
        .unwrap()
        .media_requests
        .push("video-seg1".into());
    let (_, seg) = split_fixture("enc_video.mp4");
    ([(header::CONTENT_TYPE, "video/iso.segment")], seg).into_response()
}

async fn media_audio_init(State(state): State<Arc<MockState>>) -> Response {
    state
        .inner
        .lock()
        .unwrap()
        .media_requests
        .push("audio-init".into());
    {
        let inner = state.inner.lock().unwrap();
        if inner.manifest_requests < inner.media_needs_manifests {
            return StatusCode::FORBIDDEN.into_response();
        }
    }
    let (init, _) = split_fixture("enc_audio.m4a");
    ([(header::CONTENT_TYPE, "audio/mp4")], init).into_response()
}

async fn media_audio_seg(State(state): State<Arc<MockState>>) -> Response {
    state
        .inner
        .lock()
        .unwrap()
        .media_requests
        .push("audio-seg1".into());
    let (_, seg) = split_fixture("enc_audio.m4a");
    ([(header::CONTENT_TYPE, "audio/iso.segment")], seg).into_response()
}

/// The tracks of a version with a different cut (3 s instead of 1 s).
async fn media_long(
    State(state): State<Arc<MockState>>,
    AxumPath((kind, file)): AxumPath<(String, String)>,
) -> Response {
    let name = match kind.as_str() {
        "video-long" => "enc_video_long.mp4",
        "audio-long" => "enc_audio_long.m4a",
        _ => return StatusCode::NOT_FOUND.into_response(),
    };
    state
        .inner
        .lock()
        .unwrap()
        .media_requests
        .push(format!("{kind}:{file}"));
    let (init, segment) = split_fixture(name);
    if file.starts_with("init") {
        init.into_response()
    } else {
        segment.into_response()
    }
}

fn vtt_for(name: &str) -> &'static str {
    if name.contains("de-DE") {
        "WEBVTT\n\n00:00:00.000 --> 00:00:02.000\nHallo aus dem Mock\n"
    } else {
        "WEBVTT\n\n00:00:00.000 --> 00:00:02.000\nHello from mock\n"
    }
}

async fn media_subtitle(
    State(state): State<Arc<MockState>>,
    AxumPath(file): AxumPath<String>,
) -> Response {
    state
        .inner
        .lock()
        .unwrap()
        .media_requests
        .push(format!("sub:{file}"));
    if file.ends_with(".ass") {
        let ass = "[Script Info]\nScriptType: v4.00+\n\n[V4+ Styles]\nFormat: Name, Fontname, Fontsize\nStyle: Default,Trebuchet MS,48\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:00.00,0:00:02.00,Default,,0,0,0,,Hallo aus dem Mock\n";
        return ([(header::CONTENT_TYPE, "text/plain; charset=utf-8")], ass).into_response();
    }
    (
        [(header::CONTENT_TYPE, "text/vtt; charset=utf-8")],
        vtt_for(&file),
    )
        .into_response()
}

fn mock_synthetic_ttf(family: &str) -> Vec<u8> {
    let utf16: Vec<u8> = family
        .encode_utf16()
        .flat_map(|u| u.to_be_bytes())
        .collect();
    let mut name_table = Vec::new();
    name_table.extend_from_slice(&0u16.to_be_bytes());
    name_table.extend_from_slice(&1u16.to_be_bytes());
    name_table.extend_from_slice(&18u16.to_be_bytes());
    name_table.extend_from_slice(&3u16.to_be_bytes());
    name_table.extend_from_slice(&1u16.to_be_bytes());
    name_table.extend_from_slice(&0x0409u16.to_be_bytes());
    name_table.extend_from_slice(&1u16.to_be_bytes());
    name_table.extend_from_slice(&(utf16.len() as u16).to_be_bytes());
    name_table.extend_from_slice(&0u16.to_be_bytes());
    name_table.extend_from_slice(&utf16);

    let table_offset: u32 = 28;
    let mut out = Vec::new();
    out.extend_from_slice(&[0x00, 0x01, 0x00, 0x00]);
    out.extend_from_slice(&1u16.to_be_bytes());
    out.extend_from_slice(&16u16.to_be_bytes());
    out.extend_from_slice(&0u16.to_be_bytes());
    out.extend_from_slice(&0u16.to_be_bytes());
    out.extend_from_slice(b"name");
    out.extend_from_slice(&0u32.to_be_bytes());
    out.extend_from_slice(&table_offset.to_be_bytes());
    out.extend_from_slice(&(name_table.len() as u32).to_be_bytes());
    out.extend_from_slice(&name_table);
    out
}

async fn media_font(
    State(state): State<Arc<MockState>>,
    AxumPath(file): AxumPath<String>,
) -> Response {
    state
        .inner
        .lock()
        .unwrap()
        .media_requests
        .push(format!("font:{file}"));
    if file == "trebuc.ttf" {
        return (
            [(header::CONTENT_TYPE, "application/x-truetype-font")],
            mock_synthetic_ttf("Trebuchet MS"),
        )
            .into_response();
    }
    StatusCode::NOT_FOUND.into_response()
}

async fn media_cc(
    State(state): State<Arc<MockState>>,
    AxumPath(file): AxumPath<String>,
) -> Response {
    state
        .inner
        .lock()
        .unwrap()
        .media_requests
        .push(format!("cc:{file}"));
    (
        [(header::CONTENT_TYPE, "text/vtt; charset=utf-8")],
        vtt_for(&file),
    )
        .into_response()
}

/// Minimal valid 1x1 transparent RGBA PNG (67 bytes).
const MINIMAL_1X1_PNG: &[u8] = &[
    0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F, 0x15, 0xC4,
    0x89, 0x00, 0x00, 0x00, 0x0A, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0x00, 0x01, 0x00, 0x00,
    0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE,
    0x42, 0x60, 0x82,
];

async fn media_cover(State(state): State<Arc<MockState>>) -> Response {
    state
        .inner
        .lock()
        .unwrap()
        .media_requests
        .push("cover.png".into());
    ([(header::CONTENT_TYPE, "image/png")], MINIMAL_1X1_PNG).into_response()
}
