use std::{
    collections::HashSet,
    convert::Infallible,
    fs,
    io::Write,
    path::{Path, PathBuf},
    str::FromStr,
    sync::Arc,
    time::Duration,
};

use axum::{
    body::Bytes,
    extract::{DefaultBodyLimit, Path as AxumPath, Query, State},
    http::{header, StatusCode},
    response::{
        sse::{Event, Sse},
        IntoResponse, Response,
    },
    routing::{get, post},
    Json, Router,
};
use futures::{stream, Stream, StreamExt};
use prost::Message;
use serde::{Deserialize, Serialize};
use tokio::sync::broadcast::error::RecvError;

use crate::{
    api::{parse_content_url, ContentRef, EpisodeInfo, Season},
    archive::{find_mkv_files, probe_mkv, resolve_ffprobe, Archive, ArchiveEntry},
    auth,
    config::Config,
    download::Selection,
    error::CrdlError,
    mux,
    util::{
        clean_season_title, expand_tilde, find_in_path, parse_duration, render_output_template,
        EpisodeSpec, OutputMeta, SeasonSpec,
    },
    web::state::{
        clean_etp_rt, display_dir, normalize_metadata_locale, parse_different_cuts,
        parse_filename_chars, parse_optional_episode_number, parse_track_name_lang,
        parse_video_codec, resolve_template_preset, sanitize_upload_filename,
        validate_output_template, ConfigView, EnqueueOptions, JobStatus, LogEntry,
        ResolvedJobOptions, SseEvent, WebJob, WebJobView, WebState, MAX_PARALLEL_EPISODES,
    },
    widevine::{self, ClientIdentification},
};

const INDEX_HTML: &str = include_str!("assets/index.html");
const STYLE_CSS: &str = include_str!("assets/style.css");
const APP_JS: &str = include_str!("assets/app.js");
const MAX_UPLOAD_BYTES: usize = 25 * 1024 * 1024;

pub fn build_router(state: Arc<WebState>) -> Router {
    let upload_route = post(api_upload).layer(DefaultBodyLimit::max(MAX_UPLOAD_BYTES));

    Router::new()
        .route("/", get(serve_index))
        .route("/assets/style.css", get(serve_css))
        .route("/style.css", get(serve_css))
        .route("/assets/app.js", get(serve_js))
        .route("/app.js", get(serve_js))
        .route("/api/bootstrap", get(api_bootstrap))
        .route("/api/events", get(api_events))
        .route("/api/search", get(api_search))
        .route("/api/browse", get(api_browse))
        .route("/api/preview", post(api_preview))
        .route("/api/queue/enqueue", post(api_queue_enqueue))
        .route("/api/queue/pause", post(api_queue_pause))
        .route("/api/queue/retry-all", post(api_queue_retry_all))
        .route("/api/queue/clear", post(api_queue_clear))
        .route("/api/queue/{id}/cancel", post(api_queue_cancel))
        .route("/api/queue/{id}/retry", post(api_queue_retry))
        .route("/api/queue/{id}/move", post(api_queue_move))
        .route("/api/queue/{id}/delete", post(api_queue_delete))
        .route("/api/config", get(api_config_get).put(api_config_put))
        .route("/api/upload", upload_route)
        .route("/api/doctor", post(api_doctor))
        .route("/api/archive", get(api_archive_list))
        .route("/api/archive/prune", post(api_archive_prune))
        .route("/api/archive/delete", post(api_archive_delete))
        .route("/api/archive/fonts", post(api_archive_fonts))
        .route("/api/import", post(api_import))
        .route("/api/logs/clear", post(api_logs_clear))
        .route("/api/fs/list", get(api_fs_list))
        .route("/api/fs/mkdir", post(api_fs_mkdir))
        .with_state(state)
}

// ---------------------------------------------------------------------------
// Error Handling
// ---------------------------------------------------------------------------

#[derive(Debug)]
struct ApiError {
    status: StatusCode,
    message: String,
}

impl ApiError {
    fn bad_request(msg: impl Into<String>) -> Self {
        Self {
            status: StatusCode::BAD_REQUEST,
            message: msg.into(),
        }
    }

    fn not_found(msg: impl Into<String>) -> Self {
        Self {
            status: StatusCode::NOT_FOUND,
            message: msg.into(),
        }
    }

    fn internal(msg: impl Into<String>) -> Self {
        Self {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            message: msg.into(),
        }
    }
}

impl From<CrdlError> for ApiError {
    fn from(err: CrdlError) -> Self {
        let status = match &err {
            CrdlError::InvalidInput(_) | CrdlError::Config(_) => StatusCode::BAD_REQUEST,
            CrdlError::Auth(_) => StatusCode::UNAUTHORIZED,
            CrdlError::RateLimited(..) | CrdlError::StreamLimit(_) => StatusCode::TOO_MANY_REQUESTS,
            _ => StatusCode::INTERNAL_SERVER_ERROR,
        };
        Self {
            status,
            message: err.to_string(),
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (
            self.status,
            Json(serde_json::json!({ "error": self.message })),
        )
            .into_response()
    }
}

type ApiResult<T> = std::result::Result<Json<T>, ApiError>;

// ---------------------------------------------------------------------------
// Embedded Static Assets
// ---------------------------------------------------------------------------

async fn serve_index() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
        INDEX_HTML,
    )
}

async fn serve_css() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "text/css; charset=utf-8")],
        STYLE_CSS,
    )
}

async fn serve_js() -> impl IntoResponse {
    (
        [(
            header::CONTENT_TYPE,
            "application/javascript; charset=utf-8",
        )],
        APP_JS,
    )
}

// ---------------------------------------------------------------------------
// 1. Bootstrap & 2. SSE Events
// ---------------------------------------------------------------------------

#[derive(Serialize)]
struct BootstrapResponse {
    version: &'static str,
    config_path: String,
    config: ConfigView,
    queue: Vec<WebJobView>,
    paused: bool,
    next_start_secs: u64,
    logs: Vec<LogEntry>,
    initial_url: Option<String>,
}

async fn api_bootstrap(State(state): State<Arc<WebState>>) -> ApiResult<BootstrapResponse> {
    let inner = state.inner.lock().await;
    Ok(Json(BootstrapResponse {
        version: env!("CARGO_PKG_VERSION"),
        config_path: state.config_path.display().to_string(),
        config: ConfigView::from_config(&inner.config),
        queue: inner.queue.iter().map(WebJob::to_view).collect(),
        paused: inner.paused,
        next_start_secs: inner.next_start_secs(),
        logs: inner.logs.iter().cloned().collect(),
        initial_url: state.initial_url.clone(),
    }))
}

async fn api_events(
    State(state): State<Arc<WebState>>,
) -> Sse<impl Stream<Item = std::result::Result<Event, Infallible>>> {
    let rx = state.subscribe_events();
    let shutdown_rx = state.subscribe_shutdown();

    let stream = stream::unfold(
        (rx, shutdown_rx, state, false),
        |(mut rx, mut shutdown_rx, state, sent_initial)| async move {
            if *shutdown_rx.borrow() {
                return None;
            }
            if !sent_initial {
                let snapshot = {
                    let inner = state.inner.lock().await;
                    inner.queue_snapshot_event()
                };
                let ev = sse_event_to_axum(&snapshot);
                return Some((Ok(ev), (rx, shutdown_rx, state, true)));
            }

            let next = tokio::select! {
                _ = async { let _ = shutdown_rx.wait_for(|v| *v).await; } => return None,
                recv = tokio::time::timeout(Duration::from_secs(15), rx.recv()) => recv,
            };
            match next {
                Ok(Ok(payload)) => {
                    let ev = sse_event_to_axum(&payload);
                    Some((Ok(ev), (rx, shutdown_rx, state, true)))
                }
                Ok(Err(RecvError::Lagged(_))) => {
                    let snapshot = {
                        let inner = state.inner.lock().await;
                        inner.queue_snapshot_event()
                    };
                    let ev = sse_event_to_axum(&snapshot);
                    Some((Ok(ev), (rx, shutdown_rx, state, true)))
                }
                Ok(Err(RecvError::Closed)) => None,
                Err(_) => {
                    let ev = sse_event_to_axum(&SseEvent::Ping);
                    Some((Ok(ev), (rx, shutdown_rx, state, true)))
                }
            }
        },
    );

    Sse::new(stream)
}

fn sse_event_to_axum(payload: &SseEvent) -> Event {
    let data = serde_json::to_string(payload).unwrap_or_else(|_| r#"{"type":"ping"}"#.to_string());
    Event::default().data(data)
}

// ---------------------------------------------------------------------------
// 3. Search & 4. Browse
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct SearchQuery {
    #[serde(default)]
    q: String,
    #[serde(default)]
    limit: Option<usize>,
}

#[derive(Serialize)]
struct SearchResultView {
    id: String,
    kind: &'static str,
    title: String,
    description: String,
    url: String,
    season_count: Option<u32>,
    episode_count: Option<u32>,
    thumbnail_url: String,
}

#[derive(Serialize)]
struct SearchResponse {
    results: Vec<SearchResultView>,
}

async fn api_search(
    State(state): State<Arc<WebState>>,
    Query(query): Query<SearchQuery>,
) -> ApiResult<SearchResponse> {
    let q = query.q.trim();
    if q.is_empty() {
        return Err(ApiError::bad_request("Search query 'q' must not be empty"));
    }
    let limit = query.limit.unwrap_or(20).clamp(1, 50);
    let config = state.config_snapshot().await;
    let client = state.cached_client().await?;
    let locale = config.request_locale();
    let results = client.search(q, &locale, limit).await?;

    let views = results
        .into_iter()
        .map(|item| SearchResultView {
            id: item.id,
            kind: match item.kind {
                ContentRef::Series(_) => "series",
                ContentRef::Episode(_) => "episode",
            },
            title: item.title,
            description: item.description,
            url: item.url,
            season_count: item.season_count,
            episode_count: item.episode_count,
            thumbnail_url: item.thumbnail_url,
        })
        .collect();

    Ok(Json(SearchResponse { results: views }))
}

#[derive(Deserialize)]
struct BrowseQuery {
    #[serde(default)]
    url: String,
    #[serde(default)]
    metadata_lang: Option<String>,
}

#[derive(Serialize)]
struct AudioVersionView {
    locale: String,
    guid: String,
}

#[derive(Serialize)]
struct EpisodeView {
    id: String,
    series_id: String,
    season_id: String,
    series_title: String,
    season_title: String,
    season_number: i32,
    episode_number: String,
    title: String,
    description: String,
    thumbnail_url: String,
    audio_locales: Vec<String>,
    audio_versions: Vec<AudioVersionView>,
    subtitle_locales: Vec<String>,
    closed_captions_available: bool,
    cc_candidates: Vec<String>,
    archived: bool,
    queued: bool,
}

#[derive(Serialize)]
struct SeasonView {
    id: String,
    number: i32,
    title: String,
    clean_title: String,
    episodes: Vec<EpisodeView>,
}

#[derive(Serialize)]
struct BrowseResponse {
    series_title: String,
    source_url: String,
    locale: String,
    audio_langs: Vec<String>,
    sub_langs: Vec<String>,
    cc_langs: Vec<String>,
    seasons: Vec<SeasonView>,
}

async fn api_browse(
    State(state): State<Arc<WebState>>,
    Query(query): Query<BrowseQuery>,
) -> ApiResult<BrowseResponse> {
    let url = query.url.trim();
    if url.is_empty() {
        return Err(ApiError::bad_request("Query parameter 'url' is required"));
    }
    let content_ref = parse_content_url(url)?;
    let config = state.config_snapshot().await;
    let client = state.cached_client().await?;
    let preferred_audio = config.request_audio_locale();
    let locale = query
        .metadata_lang
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(normalize_metadata_locale)
        .unwrap_or_else(|| config.request_locale());

    let archived_ids = Archive::new(&config.output_dir_path())
        .existing_ids()
        .unwrap_or_default();
    let queued_ids = {
        let inner = state.inner.lock().await;
        inner.active_queued_episode_ids()
    };

    let mut all_audio = Vec::new();
    let mut all_subs = Vec::new();
    let mut all_cc = Vec::new();
    let mut episodes_to_cache = Vec::new();
    let mut seasons_out = Vec::new();
    let mut series_title = String::new();

    match content_ref {
        ContentRef::Episode(ep_id) => {
            let ep = client
                .episode_info(&ep_id, &preferred_audio, &locale)
                .await?;
            series_title = if !ep.series_title.trim().is_empty() {
                ep.series_title.clone()
            } else {
                ep.title.clone()
            };
            let season_title = if !ep.season_title.trim().is_empty() {
                ep.season_title.clone()
            } else {
                format!("Season {}", ep.season_number.max(1))
            };
            let view = build_episode_view(
                &ep,
                &archived_ids,
                &queued_ids,
                &mut all_audio,
                &mut all_subs,
                &mut all_cc,
            );
            let season_id = ep.season_id.clone();
            let season_num = ep.season_number.max(1);
            episodes_to_cache.push(ep);
            seasons_out.push(SeasonView {
                id: season_id,
                number: season_num,
                clean_title: clean_season_title(&season_title).to_string(),
                title: season_title,
                episodes: vec![view],
            });
        }
        ContentRef::Series(series_id) => {
            let mut seasons = client
                .seasons(&series_id, &preferred_audio, &locale)
                .await?;
            seasons.sort_by_key(Season::number);

            for season in seasons {
                let mut episodes = client
                    .season_episodes(&season.id, &preferred_audio, &locale)
                    .await?;
                for ep in &mut episodes {
                    ep.fill_from_season(&season, &series_id);
                    if series_title.is_empty() && !ep.series_title.trim().is_empty() {
                        series_title = ep.series_title.clone();
                    }
                }
                episodes.sort_by_key(|e| e.episode_number);

                let mut ep_views = Vec::with_capacity(episodes.len());
                for ep in episodes {
                    ep_views.push(build_episode_view(
                        &ep,
                        &archived_ids,
                        &queued_ids,
                        &mut all_audio,
                        &mut all_subs,
                        &mut all_cc,
                    ));
                    episodes_to_cache.push(ep);
                }

                seasons_out.push(SeasonView {
                    id: season.id.clone(),
                    number: season.number(),
                    clean_title: clean_season_title(&season.title).to_string(),
                    title: season.title,
                    episodes: ep_views,
                });
            }
            if series_title.is_empty() {
                series_title = seasons_out
                    .first()
                    .map(|s| s.clean_title.clone())
                    .filter(|s| !s.is_empty())
                    .unwrap_or(series_id);
            }
        }
    }

    {
        let mut inner = state.inner.lock().await;
        for ep in episodes_to_cache {
            if !ep.id.trim().is_empty() {
                inner.episode_cache.insert(ep.id.clone(), ep);
            }
        }
    }

    Ok(Json(BrowseResponse {
        series_title,
        source_url: url.to_string(),
        locale,
        audio_langs: all_audio,
        sub_langs: all_subs,
        cc_langs: all_cc,
        seasons: seasons_out,
    }))
}

fn build_episode_view(
    ep: &EpisodeInfo,
    archived_ids: &HashSet<String>,
    queued_ids: &HashSet<String>,
    all_audio: &mut Vec<String>,
    all_subs: &mut Vec<String>,
    all_cc: &mut Vec<String>,
) -> EpisodeView {
    let audio_versions: Vec<AudioVersionView> = ep
        .audio_versions(None)
        .into_iter()
        .map(|(locale, guid)| AudioVersionView { locale, guid })
        .collect();
    let audio_locales: Vec<String> = audio_versions.iter().map(|v| v.locale.clone()).collect();
    let subtitle_locales = ep.available_subtitle_locales();
    let cc_candidates = ep.cc_candidates(None);

    extend_unique_ci(all_audio, &audio_locales);
    extend_unique_ci(all_subs, &subtitle_locales);
    extend_unique_ci(all_cc, &cc_candidates);

    let all_ids = ep.all_ids();
    let archived = all_ids.iter().any(|id| archived_ids.contains(id));
    let queued = all_ids.iter().any(|id| queued_ids.contains(id));

    EpisodeView {
        id: ep.id.clone(),
        series_id: ep.series_id.clone(),
        season_id: ep.season_id.clone(),
        series_title: ep.series_title.clone(),
        season_title: ep.season_title.clone(),
        season_number: ep.season_number,
        episode_number: ep.episode_number.to_string(),
        title: ep.title.clone(),
        description: ep.description.clone(),
        thumbnail_url: ep.thumbnail_url.clone(),
        audio_locales,
        audio_versions,
        subtitle_locales,
        closed_captions_available: ep.closed_captions_available,
        cc_candidates,
        archived,
        queued,
    }
}

fn extend_unique_ci(target: &mut Vec<String>, items: &[String]) {
    for item in items {
        let trimmed = item.trim();
        if trimmed.is_empty() {
            continue;
        }
        if !target
            .iter()
            .any(|existing| existing.eq_ignore_ascii_case(trimmed))
        {
            target.push(trimmed.to_string());
        }
    }
}

// ---------------------------------------------------------------------------
// 5. Template Preview
// ---------------------------------------------------------------------------

#[derive(Deserialize, Default)]
#[serde(default)]
struct PreviewRequest {
    episode_id: Option<String>,
    series_title: Option<String>,
    season_number: Option<i32>,
    season_title: Option<String>,
    episode_number: Option<String>,
    title: Option<String>,
    series_id: Option<String>,
    season_id: Option<String>,
    output_dir: Option<String>,
    output_template: Option<String>,
    clean_season_titles: Option<bool>,
    filename_chars: Option<String>,
    video_quality: Option<String>,
}

#[derive(Serialize)]
struct PreviewResponse {
    path: String,
}

async fn api_preview(
    State(state): State<Arc<WebState>>,
    Json(req): Json<PreviewRequest>,
) -> ApiResult<PreviewResponse> {
    let config = state.config_snapshot().await;

    let series = req
        .series_title
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Solo Leveling");
    let season = req.season_number.unwrap_or(1);
    let raw_season_title = req
        .season_title
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(series);
    let clean_season = req
        .clean_season_titles
        .unwrap_or(config.clean_season_titles);
    let season_title = if clean_season {
        clean_season_title(raw_season_title)
    } else {
        raw_season_title
    };
    let episode = parse_optional_episode_number(req.episode_number.as_deref())?;
    let title = req
        .title
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("I'm Used to It");
    let series_id = req
        .series_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("GDKHZEJ0K");
    let season_id = req
        .season_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("GR19V7816");
    let episode_id = req
        .episode_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("GE001");
    let quality = req
        .video_quality
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&config.video_quality);
    let filename_chars = match req.filename_chars.as_deref() {
        Some(s) if !s.trim().is_empty() => parse_filename_chars(s)?,
        _ => config.filename_chars,
    };

    let template = resolve_template_preset(
        req.output_template
            .as_deref()
            .unwrap_or(&config.output_template),
    );
    let rendered = render_output_template(
        template,
        &OutputMeta {
            series,
            season,
            season_title,
            episode,
            title,
            series_id,
            season_id,
            episode_id,
            quality,
            filename_chars,
        },
    )?;

    let out_dir_str = req
        .output_dir
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&config.output_dir);
    let rendered_path = PathBuf::from(&rendered);
    let full_path = if rendered_path.is_absolute() {
        rendered_path
    } else {
        expand_tilde(out_dir_str).join(rendered_path)
    };

    Ok(Json(PreviewResponse {
        path: display_dir(&full_path),
    }))
}

// ---------------------------------------------------------------------------
// 6-12. Queue Management
// ---------------------------------------------------------------------------

#[derive(Deserialize, Default)]
#[serde(default)]
struct EnqueueRequest {
    episode_ids: Vec<String>,
    #[allow(dead_code)]
    source_url: Option<String>,
    urls: Vec<String>,
    season: Option<String>,
    all_seasons: bool,
    episode: Option<String>,
    options: EnqueueOptions,
}

#[derive(Serialize)]
struct EnqueueResponse {
    added: usize,
    skipped_already_queued: usize,
    errors: Vec<String>,
}

async fn api_queue_enqueue(
    State(state): State<Arc<WebState>>,
    Json(req): Json<EnqueueRequest>,
) -> ApiResult<EnqueueResponse> {
    if req.episode_ids.is_empty() && req.urls.is_empty() {
        return Err(ApiError::bad_request(
            "Provide at least one episode_id or url to enqueue",
        ));
    }

    let season_spec = match req
        .season
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(s) => Some(SeasonSpec::from_str(s)?),
        None => None,
    };
    let episode_spec = match req
        .episode
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(s) => Some(EpisodeSpec::from_str(s)?),
        None => None,
    };
    let selection = Selection {
        season: season_spec,
        all_seasons: req.all_seasons,
        episode: episode_spec,
    };
    selection.validate()?;

    let config = state.config_snapshot().await;
    let resolved_opts = ResolvedJobOptions::from_enqueue(&req.options, &config)?;
    let preferred_audio = resolved_opts
        .audio_langs
        .iter()
        .find(|l| !l.eq_ignore_ascii_case("all"))
        .cloned()
        .or_else(|| resolved_opts.main_audio_lang.clone())
        .unwrap_or_else(|| config.request_audio_locale());
    let locale = resolved_opts.metadata_lang.clone();

    let mut episodes_to_add: Vec<EpisodeInfo> = Vec::new();
    let mut errors: Vec<String> = Vec::new();

    // Resolve episode_ids from cache first, falling back to API.
    let mut uncached_ids = Vec::new();
    {
        let inner = state.inner.lock().await;
        for raw_id in &req.episode_ids {
            let id = raw_id.trim();
            if id.is_empty() {
                continue;
            }
            if let Some(ep) = inner.episode_cache.get(id) {
                episodes_to_add.push(ep.clone());
            } else {
                uncached_ids.push(id.to_string());
            }
        }
    }

    if !uncached_ids.is_empty() || !req.urls.is_empty() {
        match state.cached_client().await {
            Ok(client) => {
                for id in uncached_ids {
                    match client.episode_info(&id, &preferred_audio, &locale).await {
                        Ok(ep) => {
                            state.cache_episode(ep.clone()).await;
                            episodes_to_add.push(ep);
                        }
                        Err(e) => errors.push(format!("Episode {id}: {e}")),
                    }
                }

                for raw_url in &req.urls {
                    let url = raw_url.trim();
                    if url.is_empty() || url.starts_with('#') {
                        continue;
                    }
                    match parse_content_url(url) {
                        Ok(ContentRef::Episode(ep_id)) => {
                            let cached = {
                                let inner = state.inner.lock().await;
                                inner.episode_cache.get(&ep_id).cloned()
                            };
                            if let Some(ep) = cached {
                                episodes_to_add.push(ep);
                            } else {
                                match client.episode_info(&ep_id, &preferred_audio, &locale).await {
                                    Ok(ep) => {
                                        state.cache_episode(ep.clone()).await;
                                        episodes_to_add.push(ep);
                                    }
                                    Err(e) => errors.push(format!("{url}: {e}")),
                                }
                            }
                        }
                        Ok(ContentRef::Series(series_id)) => {
                            match resolve_series_episodes(
                                &client,
                                &series_id,
                                &selection,
                                &preferred_audio,
                                &locale,
                            )
                            .await
                            {
                                Ok(eps) => {
                                    for ep in eps {
                                        state.cache_episode(ep.clone()).await;
                                        episodes_to_add.push(ep);
                                    }
                                }
                                Err(e) => errors.push(format!("{url}: {e}")),
                            }
                        }
                        Err(e) => errors.push(format!("{url}: {e}")),
                    }
                }
            }
            Err(e) => {
                errors.push(e.to_string());
            }
        }
    }

    let mut added = 0usize;
    let mut skipped_already_queued = 0usize;

    let snapshot = {
        let mut inner = state.inner.lock().await;
        let mut active_ids = inner.active_queued_episode_ids();

        for ep in episodes_to_add {
            let ep_ids = ep.all_ids();
            if ep_ids.iter().any(|id| active_ids.contains(id)) {
                skipped_already_queued += 1;
                continue;
            }
            for id in ep_ids {
                active_ids.insert(id);
            }
            let job_id = inner.next_job_id;
            inner.next_job_id += 1;
            inner.queue.push(WebJob {
                id: job_id,
                episode: ep,
                options: resolved_opts.clone(),
                status: JobStatus::Waiting,
                stage: "Queued".to_string(),
                cooldown: 0,
                tracks: Default::default(),
                output: None,
                error: None,
                missing_fonts: Vec::new(),
            });
            added += 1;
        }
        (added > 0).then(|| inner.queue_snapshot_event())
    };

    if let Some(snap) = snapshot {
        state.broadcast(snap);
        state.notify.notify_one();
        state
            .log(
                "info",
                format!(
                    "Queued {added} episode(s){}",
                    if skipped_already_queued > 0 {
                        format!(" ({skipped_already_queued} already queued)")
                    } else {
                        String::new()
                    }
                ),
            )
            .await;
    }

    Ok(Json(EnqueueResponse {
        added,
        skipped_already_queued,
        errors,
    }))
}

async fn resolve_series_episodes(
    client: &crate::api::CrunchyrollClient,
    series_id: &str,
    selection: &Selection,
    preferred_audio: &str,
    locale: &str,
) -> crate::error::Result<Vec<EpisodeInfo>> {
    let mut seasons = client.seasons(series_id, preferred_audio, locale).await?;
    if seasons.is_empty() {
        return Err(CrdlError::Download(format!(
            "No seasons found for series {series_id}"
        )));
    }
    seasons.sort_by_key(Season::number);
    if !selection.all_seasons {
        let wanted = selection
            .season
            .clone()
            .unwrap_or_else(|| SeasonSpec::single(1));
        let display_numbers: HashSet<i32> =
            seasons.iter().filter_map(Season::display_number).collect();
        let available: Vec<String> = seasons
            .iter()
            .map(|s| format!("{} ({})", s.number(), s.title))
            .collect();
        seasons.retain(|s| match s.display_number() {
            Some(d) => wanted.matches(d),
            None => {
                let n = s.number();
                wanted.matches(n) && !display_numbers.contains(&n)
            }
        });
        if seasons.is_empty() {
            return Err(CrdlError::InvalidInput(format!(
                "Season {wanted} was not found for series {series_id} (available: {})",
                available.join(", ")
            )));
        }
    }

    let mut out = Vec::new();
    for season in seasons {
        let mut episodes = client
            .season_episodes(&season.id, preferred_audio, locale)
            .await?;
        for ep in &mut episodes {
            ep.fill_from_season(&season, series_id);
        }
        if let Some(ep_spec) = &selection.episode {
            episodes.retain(|e| ep_spec.matches(e.episode_number));
        }
        episodes.sort_by_key(|e| e.episode_number);
        out.extend(episodes);
    }
    if out.is_empty() {
        return Err(CrdlError::Download(format!(
            "No matching episodes found for series {series_id}"
        )));
    }
    Ok(out)
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct PauseRequest {
    paused: Option<bool>,
}

#[derive(Serialize)]
struct PauseResponse {
    paused: bool,
}

async fn api_queue_pause(
    State(state): State<Arc<WebState>>,
    body: Option<Json<PauseRequest>>,
) -> ApiResult<PauseResponse> {
    let req = body.map(|b| b.0).unwrap_or_default();
    let (paused, snapshot) = {
        let mut inner = state.inner.lock().await;
        let next = req.paused.unwrap_or(!inner.paused);
        inner.paused = next;
        inner.auto_paused = false;
        if !next {
            inner.consecutive_failures = 0;
        }
        (inner.paused, inner.queue_snapshot_event())
    };
    state.broadcast(snapshot);
    if !paused {
        state.notify.notify_one();
    }
    state
        .log(
            "info",
            if paused {
                "Queue paused"
            } else {
                "Queue resumed"
            },
        )
        .await;
    Ok(Json(PauseResponse { paused }))
}

#[derive(Serialize)]
struct RetryAllResponse {
    retried: usize,
}

async fn api_queue_retry_all(State(state): State<Arc<WebState>>) -> ApiResult<RetryAllResponse> {
    let (retried, snapshot) = {
        let mut inner = state.inner.lock().await;
        let mut count = 0usize;
        for job in &mut inner.queue {
            if matches!(job.status, JobStatus::Failed | JobStatus::Cancelled) {
                job.status = JobStatus::Waiting;
                job.stage = "Queued".to_string();
                job.cooldown = 0;
                job.tracks.clear();
                job.output = None;
                job.error = None;
                job.missing_fonts.clear();
                count += 1;
            }
        }
        if count > 0 {
            inner.consecutive_failures = 0;
            if inner.auto_paused {
                inner.paused = false;
                inner.auto_paused = false;
            }
        }
        (count, inner.queue_snapshot_event())
    };
    if retried > 0 {
        state.broadcast(snapshot);
        state.notify.notify_one();
        state
            .log(
                "info",
                format!("Re-queued {retried} failed/cancelled job(s)"),
            )
            .await;
    }
    Ok(Json(RetryAllResponse { retried }))
}

#[derive(Serialize)]
struct ClearResponse {
    removed: usize,
}

async fn api_queue_clear(State(state): State<Arc<WebState>>) -> ApiResult<ClearResponse> {
    let (removed, snapshot) = {
        let mut inner = state.inner.lock().await;
        let before = inner.queue.len();
        inner.queue.retain(|j| !j.status.is_terminal());
        let removed = before - inner.queue.len();
        (removed, inner.queue_snapshot_event())
    };
    if removed > 0 {
        state.broadcast(snapshot);
    }
    Ok(Json(ClearResponse { removed }))
}

#[derive(Serialize)]
struct JobActionResponse {
    ok: bool,
    job: WebJobView,
}

async fn api_queue_cancel(
    State(state): State<Arc<WebState>>,
    AxumPath(id): AxumPath<u64>,
) -> ApiResult<JobActionResponse> {
    let (job_view, snapshot, cancel_tx) = {
        let mut inner = state.inner.lock().await;
        let Some(pos) = inner.queue.iter().position(|j| j.id == id) else {
            return Err(ApiError::not_found(format!("Job #{id} not found")));
        };
        let mut trigger = None;
        match inner.queue[pos].status {
            JobStatus::Waiting => {
                inner.queue[pos].status = JobStatus::Cancelled;
                inner.queue[pos].stage = "Cancelled".to_string();
                inner.queue[pos].cooldown = 0;
            }
            JobStatus::Running => {
                inner.queue[pos].status = JobStatus::Cancelling;
                inner.queue[pos].stage = "Cancelling...".to_string();
                trigger = inner.active_cancels.get(&id).cloned();
            }
            JobStatus::Cancelling => {
                trigger = inner.active_cancels.get(&id).cloned();
            }
            _ => {
                return Err(ApiError::bad_request(format!(
                    "Job #{id} is already finished"
                )));
            }
        }
        let view = inner.queue[pos].to_view();
        (view, inner.queue_snapshot_event(), trigger)
    };

    if let Some(tx) = cancel_tx {
        let _ = tx.send(true);
    }
    state.broadcast(SseEvent::JobUpdated {
        job: Box::new(job_view.clone()),
    });
    state.broadcast(snapshot);
    Ok(Json(JobActionResponse {
        ok: true,
        job: job_view,
    }))
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct RetryRequest {
    overwrite: bool,
}

async fn api_queue_retry(
    State(state): State<Arc<WebState>>,
    AxumPath(id): AxumPath<u64>,
    body: Option<Json<RetryRequest>>,
) -> ApiResult<JobActionResponse> {
    let overwrite = body.map(|b| b.0.overwrite).unwrap_or(false);
    let (job_view, snapshot) = {
        let mut inner = state.inner.lock().await;
        let Some(pos) = inner.queue.iter().position(|j| j.id == id) else {
            return Err(ApiError::not_found(format!("Job #{id} not found")));
        };
        if matches!(
            inner.queue[pos].status,
            JobStatus::Running | JobStatus::Cancelling
        ) {
            return Err(ApiError::bad_request(format!(
                "Cannot retry active job #{id}"
            )));
        }
        let job = &mut inner.queue[pos];
        job.status = JobStatus::Waiting;
        job.stage = "Queued".to_string();
        job.cooldown = 0;
        job.tracks.clear();
        job.output = None;
        job.error = None;
        job.missing_fonts.clear();
        if overwrite {
            job.options.overwrite = true;
        }
        let view = job.to_view();
        inner.consecutive_failures = 0;
        if inner.auto_paused {
            inner.paused = false;
            inner.auto_paused = false;
        }
        (view, inner.queue_snapshot_event())
    };
    state.broadcast(SseEvent::JobUpdated {
        job: Box::new(job_view.clone()),
    });
    state.broadcast(snapshot);
    state.notify.notify_one();
    Ok(Json(JobActionResponse {
        ok: true,
        job: job_view,
    }))
}

#[derive(Deserialize)]
struct MoveRequest {
    direction: String,
}

#[derive(Serialize)]
struct OkResponse {
    ok: bool,
}

async fn api_queue_move(
    State(state): State<Arc<WebState>>,
    AxumPath(id): AxumPath<u64>,
    Json(req): Json<MoveRequest>,
) -> ApiResult<OkResponse> {
    let dir = req.direction.trim().to_ascii_lowercase();
    if dir != "up" && dir != "down" {
        return Err(ApiError::bad_request(
            "direction must be either 'up' or 'down'",
        ));
    }

    let snapshot = {
        let mut inner = state.inner.lock().await;
        let Some(pos) = inner.queue.iter().position(|j| j.id == id) else {
            return Err(ApiError::not_found(format!("Job #{id} not found")));
        };
        if inner.queue[pos].status != JobStatus::Waiting {
            return Err(ApiError::bad_request("Only waiting jobs can be reordered"));
        }

        let target = if dir == "up" {
            (0..pos)
                .rev()
                .find(|&i| inner.queue[i].status == JobStatus::Waiting)
        } else {
            ((pos + 1)..inner.queue.len()).find(|&i| inner.queue[i].status == JobStatus::Waiting)
        };

        if let Some(other) = target {
            inner.queue.swap(pos, other);
            Some(inner.queue_snapshot_event())
        } else {
            None
        }
    };

    if let Some(snap) = snapshot {
        state.broadcast(snap);
    }
    Ok(Json(OkResponse { ok: true }))
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct DeleteDownloadRequest {
    delete_file: bool,
}

#[derive(Serialize)]
struct DeleteDownloadResponse {
    ok: bool,
    file_deleted: bool,
    archive_removed: bool,
    path: Option<String>,
    removed_ids: Vec<String>,
}

/// Safely removes a downloaded media file (never following symlinks or deleting
/// directories) and cleans up empty parent directories strictly beneath `root_dir`.
fn delete_downloaded_file_and_empty_parents(
    file: &Path,
    root_dir: &Path,
) -> std::result::Result<bool, ApiError> {
    let meta = match fs::symlink_metadata(file) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => {
            return Err(ApiError::internal(format!(
                "Could not inspect {}: {e}",
                file.display()
            )))
        }
    };
    if !meta.file_type().is_file() {
        return Err(ApiError::bad_request(format!(
            "Refusing to delete non-regular file: {}",
            file.display()
        )));
    }
    fs::remove_file(file).map_err(|e| {
        ApiError::internal(format!("Could not delete file {}: {e}", file.display()))
    })?;

    // Remove empty parent directories strictly inside root_dir (e.g. Season / Series).
    if let Ok(canon_root) = fs::canonicalize(root_dir) {
        let mut cursor = file.parent().map(Path::to_path_buf);
        while let Some(dir) = cursor {
            let Ok(canon_dir) = fs::canonicalize(&dir) else {
                break;
            };
            if canon_dir == canon_root || !canon_dir.starts_with(&canon_root) {
                break;
            }
            if fs::remove_dir(&dir).is_err() {
                break;
            }
            cursor = dir.parent().map(Path::to_path_buf);
        }
    }
    Ok(true)
}

async fn api_queue_delete(
    State(state): State<Arc<WebState>>,
    AxumPath(id): AxumPath<u64>,
    body: Option<Json<DeleteDownloadRequest>>,
) -> ApiResult<DeleteDownloadResponse> {
    let delete_file = body.map(|b| b.0.delete_file).unwrap_or(false);
    let (removed_job, snapshot, default_out_dir) = {
        let mut inner = state.inner.lock().await;
        let Some(pos) = inner.queue.iter().position(|j| j.id == id) else {
            return Err(ApiError::not_found(format!("Job #{id} not found")));
        };
        if matches!(
            inner.queue[pos].status,
            JobStatus::Running | JobStatus::Cancelling
        ) {
            return Err(ApiError::bad_request(format!(
                "Cannot delete active job #{id}; cancel it first"
            )));
        }
        let job = inner.queue.remove(pos);
        let out_dir = inner.config.output_dir_path();
        (job, inner.queue_snapshot_event(), out_dir)
    };

    let mut file_deleted = false;
    let mut archive_removed = false;
    let mut removed_ids = Vec::new();
    let output_path = removed_job.output.as_ref().map(PathBuf::from);

    if delete_file {
        if let Some(ref path) = output_path {
            file_deleted =
                delete_downloaded_file_and_empty_parents(path, &removed_job.options.output_dir)?;
            let ids = vec![removed_job.episode.id.clone()];
            if let Some(entry) =
                Archive::new(&removed_job.options.output_dir).remove_entry(Some(path), &ids)?
            {
                archive_removed = true;
                removed_ids.extend(entry.ids);
            }
            if default_out_dir != removed_job.options.output_dir {
                if let Some(entry) =
                    Archive::new(&default_out_dir).remove_entry(Some(path), &ids)?
                {
                    archive_removed = true;
                    for eid in entry.ids {
                        if !removed_ids.contains(&eid) {
                            removed_ids.push(eid);
                        }
                    }
                }
            }
            if !removed_ids.contains(&removed_job.episode.id) {
                removed_ids.push(removed_job.episode.id.clone());
            }
            state
                .log(
                    "info",
                    format!(
                        "Deleted downloaded file for job #{id} ({}): {}",
                        removed_job.episode.title,
                        path.display()
                    ),
                )
                .await;
        }
    }

    state.broadcast(snapshot);
    Ok(Json(DeleteDownloadResponse {
        ok: true,
        file_deleted,
        archive_removed,
        path: removed_job.output,
        removed_ids,
    }))
}

// ---------------------------------------------------------------------------
// 13-14. Config Read & Update
// ---------------------------------------------------------------------------

#[derive(Serialize)]
struct ConfigGetResponse {
    config_path: String,
    config: ConfigView,
}

#[derive(Serialize)]
struct ConfigPutResponse {
    config: ConfigView,
}

async fn api_config_get(State(state): State<Arc<WebState>>) -> ApiResult<ConfigGetResponse> {
    let view = {
        let mut inner = state.inner.lock().await;
        if state.config_path.is_file() {
            let loaded = Config::load(&state.config_path)?;
            inner.stored = loaded.clone();
            inner.config = loaded;
        }
        ConfigView::from_config(&inner.config)
    };
    Ok(Json(ConfigGetResponse {
        config_path: state.config_path.display().to_string(),
        config: view,
    }))
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct ConfigUpdateRequest {
    etp_rt: Option<String>,
    clear_etp_rt: Option<bool>,
    device_id: Option<String>,
    api_base_url: Option<String>,
    wvd: Option<String>,
    client_id: Option<String>,
    private_key: Option<String>,
    audio_lang: Option<String>,
    subs_lang: Option<String>,
    cc_lang: Option<String>,
    main_language: Option<String>,
    main_audio_lang: Option<String>,
    main_subs_lang: Option<String>,
    track_name_lang: Option<String>,
    metadata_lang: Option<String>,
    #[allow(dead_code)]
    request_locale: Option<String>,
    output_dir: Option<String>,
    output_template: Option<String>,
    clean_season_titles: Option<bool>,
    filename_chars: Option<String>,
    different_cuts: Option<String>,
    video_quality: Option<String>,
    video_codec: Option<String>,
    audio_quality: Option<String>,
    embed_chapters: Option<bool>,
    embed_cover: Option<bool>,
    auto_fonts: Option<bool>,
    ffmpeg: Option<String>,
    font_dirs: Option<Vec<String>>,
    attachments: Option<Vec<String>>,
    workers: Option<usize>,
    parallel_episodes: Option<usize>,
    parallel_tracks: Option<usize>,
    max_retries: Option<u32>,
    download_delay: Option<String>,
    cooldown: Option<String>,
    segment_retry_base_ms: Option<u64>,
    resume: Option<bool>,
    autosave: Option<bool>,
}

async fn api_config_put(
    State(state): State<Arc<WebState>>,
    Json(req): Json<ConfigUpdateRequest>,
) -> ApiResult<ConfigPutResponse> {
    let mut candidate = state.config_snapshot().await;

    if req.clear_etp_rt == Some(true) {
        candidate.etp_rt.clear();
    } else if let Some(raw_rt) = &req.etp_rt {
        let cleaned = clean_etp_rt(raw_rt);
        if !cleaned.is_empty() {
            candidate.etp_rt = cleaned;
        }
    }

    if let Some(v) = req.device_id {
        candidate.device_id = v.trim().to_string();
    }
    if let Some(v) = req.api_base_url {
        let trimmed = v.trim();
        if trimmed.is_empty() {
            return Err(ApiError::bad_request("api_base_url must not be empty"));
        }
        candidate.api_base_url = trimmed.to_string();
    }
    if let Some(v) = req.wvd {
        candidate.wvd = v.trim().to_string();
    }
    if let Some(v) = req.client_id {
        candidate.client_id = v.trim().to_string();
    }
    if let Some(v) = req.private_key {
        candidate.private_key = v.trim().to_string();
    }
    if let Some(v) = req.audio_lang {
        candidate.audio_lang = v.trim().to_string();
    }
    if let Some(v) = req.subs_lang {
        candidate.subs_lang = v.trim().to_string();
    }
    if let Some(v) = req.cc_lang {
        candidate.cc_lang = v.trim().to_string();
    }
    if let Some(v) = req.main_language {
        candidate.main_language = v.trim().to_string();
    }
    if let Some(v) = req.main_audio_lang {
        candidate.main_audio_lang = v.trim().to_string();
    }
    if let Some(v) = req.main_subs_lang {
        candidate.main_subs_lang = v.trim().to_string();
    }
    if let Some(v) = req.track_name_lang {
        candidate.track_name_lang = parse_track_name_lang(&v)?;
    }
    if let Some(v) = req.metadata_lang {
        candidate.metadata_lang = v.trim().to_string();
    }
    if let Some(v) = req.output_dir {
        let trimmed = v.trim();
        candidate.output_dir = if trimmed.is_empty() {
            ".".to_string()
        } else {
            trimmed.to_string()
        };
    }
    if let Some(v) = req.output_template {
        let trimmed = v.trim();
        let next = if trimmed.is_empty() {
            "default".to_string()
        } else {
            trimmed.to_string()
        };
        validate_output_template(&next)?;
        candidate.output_template = next;
    }
    if let Some(v) = req.clean_season_titles {
        candidate.clean_season_titles = v;
    }
    if let Some(v) = req.filename_chars {
        candidate.filename_chars = parse_filename_chars(&v)?;
    }
    if let Some(v) = req.different_cuts {
        candidate.different_cuts = parse_different_cuts(&v)?;
    }
    if let Some(v) = req.video_quality {
        let trimmed = v.trim();
        if !trimmed.is_empty() {
            candidate.video_quality = trimmed.to_string();
        }
    }
    if let Some(v) = req.video_codec {
        let parsed = parse_video_codec(&v)?;
        candidate.video_codec = parsed.as_str().to_string();
    }
    if let Some(v) = req.audio_quality {
        let trimmed = v.trim();
        if !trimmed.is_empty() {
            candidate.audio_quality = trimmed.to_string();
        }
    }
    if let Some(v) = req.embed_chapters {
        candidate.embed_chapters = v;
    }
    if let Some(v) = req.embed_cover {
        candidate.embed_cover = v;
    }
    if let Some(v) = req.auto_fonts {
        candidate.auto_fonts = v;
    }
    if let Some(v) = req.ffmpeg {
        candidate.ffmpeg = v.trim().to_string();
    }
    if let Some(v) = req.font_dirs {
        candidate.font_dirs = v
            .into_iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
    }
    if let Some(v) = req.attachments {
        candidate.attachments = v
            .into_iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
    }
    if let Some(v) = req.workers {
        if !(1..=12).contains(&v) {
            return Err(ApiError::bad_request("workers must be between 1 and 12"));
        }
        candidate.workers = v;
    }
    if let Some(v) = req.parallel_episodes {
        if !(1..=MAX_PARALLEL_EPISODES).contains(&v) {
            return Err(ApiError::bad_request(format!(
                "parallel_episodes must be between 1 and {MAX_PARALLEL_EPISODES}"
            )));
        }
        candidate.parallel_episodes = v;
    }
    if let Some(v) = req.parallel_tracks {
        if !(1..=8).contains(&v) {
            return Err(ApiError::bad_request(
                "parallel_tracks must be between 1 and 8",
            ));
        }
        candidate.parallel_tracks = v;
    }
    if let Some(v) = req.max_retries {
        candidate.max_retries = v;
    }
    if let Some(v) = req.download_delay {
        parse_duration(&v)?;
        candidate.download_delay = v.trim().to_string();
    }
    if let Some(v) = req.cooldown {
        parse_duration(&v)?;
        candidate.cooldown = v.trim().to_string();
    }
    if let Some(v) = req.segment_retry_base_ms {
        candidate.segment_retry_base_ms = v.max(50);
    }
    if let Some(v) = req.resume {
        candidate.resume = v;
    }
    if let Some(v) = req.autosave {
        candidate.autosave = v;
    }

    // Final cross-field validation.
    validate_output_template(&candidate.output_template)?;
    parse_duration(&candidate.download_delay)?;
    parse_duration(&candidate.cooldown)?;
    candidate.ensure_device_id();

    candidate.save(&state.config_path)?;

    let view = {
        let mut inner = state.inner.lock().await;
        inner.stored = candidate.clone();
        inner.config = candidate.clone();
        ConfigView::from_config(&inner.config)
    };
    {
        let mut runtime = state.runtime.lock().await;
        runtime.invalidate_client();
        runtime.invalidate_device();
    }

    state.broadcast(SseEvent::ConfigUpdated {
        config: Box::new(view.clone()),
    });
    // A higher `parallel_episodes` may allow the next job to start right away.
    state.notify.notify_one();
    state.log("info", "Configuration saved").await;

    Ok(Json(ConfigPutResponse { config: view }))
}

// ---------------------------------------------------------------------------
// 15. Upload (.wvd / client_id / private_key / attachment)
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct UploadQuery {
    kind: String,
    #[serde(default)]
    filename: String,
}

#[derive(Serialize)]
struct UploadResponse {
    path: String,
    config: ConfigView,
}

async fn api_upload(
    State(state): State<Arc<WebState>>,
    Query(query): Query<UploadQuery>,
    body: Bytes,
) -> ApiResult<UploadResponse> {
    let kind = query.kind.trim().to_ascii_lowercase();
    if !matches!(
        kind.as_str(),
        "wvd" | "client_id" | "private_key" | "attachment"
    ) {
        return Err(ApiError::bad_request(
            "Invalid upload kind (expected: wvd, client_id, private_key, attachment)",
        ));
    }
    if body.is_empty() {
        return Err(ApiError::bad_request("Uploaded file is empty"));
    }

    // Validate Widevine assets before persisting to disk.
    match kind.as_str() {
        "wvd" => {
            widevine::parse_wvd(&body)
                .map_err(|e| ApiError::bad_request(format!("Invalid .wvd file: {e}")))?;
        }
        "client_id" => {
            ClientIdentification::decode(body.as_ref()).map_err(|e| {
                ApiError::bad_request(format!(
                    "Invalid client_id.bin (not a valid ClientIdentification protobuf): {e}"
                ))
            })?;
        }
        "private_key" => {
            widevine::parse_private_key(&body)
                .map_err(|e| ApiError::bad_request(format!("Invalid private key: {e}")))?;
        }
        _ => {}
    }

    let safe_name = sanitize_upload_filename(&query.filename, &kind);
    let uploads_dir = state
        .config_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
        .join("uploads");
    fs::create_dir_all(&uploads_dir).map_err(|e| {
        ApiError::internal(format!(
            "Could not create uploads directory {}: {e}",
            uploads_dir.display()
        ))
    })?;

    let dest = uploads_dir.join(&safe_name);
    write_private_file(&dest, &body)?;
    let dest_str = dest.display().to_string();

    let mut candidate = state.config_snapshot().await;
    match kind.as_str() {
        "wvd" => candidate.wvd = dest_str.clone(),
        "client_id" => candidate.client_id = dest_str.clone(),
        "private_key" => candidate.private_key = dest_str.clone(),
        "attachment" if !candidate.attachments.contains(&dest_str) => {
            candidate.attachments.push(dest_str.clone());
        }
        _ => {}
    }
    candidate.ensure_device_id();
    candidate.save(&state.config_path)?;

    let view = {
        let mut inner = state.inner.lock().await;
        inner.stored = candidate.clone();
        inner.config = candidate.clone();
        ConfigView::from_config(&inner.config)
    };
    {
        let mut runtime = state.runtime.lock().await;
        runtime.invalidate_device();
    }

    state.broadcast(SseEvent::ConfigUpdated {
        config: Box::new(view.clone()),
    });
    state
        .log("info", format!("Uploaded {kind} asset -> {dest_str}"))
        .await;

    Ok(Json(UploadResponse {
        path: dest_str,
        config: view,
    }))
}

fn write_private_file(dest: &Path, bytes: &[u8]) -> std::result::Result<(), ApiError> {
    let tmp = dest.with_extension(format!(
        "upload.tmp.{}.{}",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    {
        let mut opts = fs::OpenOptions::new();
        opts.create(true).truncate(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts.open(&tmp).map_err(|e| {
            ApiError::internal(format!(
                "Could not create temp upload {}: {e}",
                tmp.display()
            ))
        })?;
        f.write_all(bytes)
            .map_err(|e| ApiError::internal(format!("Failed writing upload: {e}")))?;
        f.sync_all()
            .map_err(|e| ApiError::internal(format!("Failed syncing upload: {e}")))?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600));
    }
    fs::rename(&tmp, dest).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        ApiError::internal(format!(
            "Could not save uploaded file to {}: {e}",
            dest.display()
        ))
    })?;
    Ok(())
}

// ---------------------------------------------------------------------------
// 16. Doctor Diagnostics
// ---------------------------------------------------------------------------

#[derive(Deserialize, Default)]
#[serde(default)]
struct DoctorRequest {
    offline: bool,
}

#[derive(Serialize)]
struct DoctorCheck {
    name: &'static str,
    status: &'static str,
    detail: String,
}

#[derive(Serialize)]
struct DoctorResponse {
    ok: bool,
    checks: Vec<DoctorCheck>,
}

async fn api_doctor(
    State(state): State<Arc<WebState>>,
    body: Option<Json<DoctorRequest>>,
) -> ApiResult<DoctorResponse> {
    let offline = body.map(|b| b.0.offline).unwrap_or(false);
    let config = state.config_snapshot().await;
    let path = &state.config_path;

    let mut checks = Vec::with_capacity(8);

    // 1. Config file
    let cfg_check = if path.is_file() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            match fs::metadata(path) {
                Ok(meta) => {
                    let mode = meta.permissions().mode() & 0o777;
                    if !config.etp_rt.trim().is_empty() && (mode & 0o077) != 0 {
                        DoctorCheck {
                            name: "Config file",
                            status: "warn",
                            detail: format!(
                                "{} (permissions {:04o} are looser than 0600)",
                                path.display(),
                                mode
                            ),
                        }
                    } else {
                        DoctorCheck {
                            name: "Config file",
                            status: "ok",
                            detail: path.display().to_string(),
                        }
                    }
                }
                Err(e) => DoctorCheck {
                    name: "Config file",
                    status: "fail",
                    detail: format!("{} ({e})", path.display()),
                },
            }
        }
        #[cfg(not(unix))]
        {
            DoctorCheck {
                name: "Config file",
                status: "ok",
                detail: path.display().to_string(),
            }
        }
    } else if !path.exists() {
        DoctorCheck {
            name: "Config file",
            status: "warn",
            detail: format!("{} (does not exist yet; using defaults)", path.display()),
        }
    } else {
        DoctorCheck {
            name: "Config file",
            status: "fail",
            detail: format!("{} (exists but is not a regular file)", path.display()),
        }
    };
    checks.push(cfg_check);

    // 2. etp_rt cookie
    let cookie_check = if config.etp_rt.trim().is_empty() {
        DoctorCheck {
            name: "etp_rt cookie",
            status: "fail",
            detail: "Not set (configure in Settings or `crdl auth --etp-rt <cookie>`)".to_string(),
        }
    } else if offline {
        DoctorCheck {
            name: "etp_rt cookie",
            status: "ok",
            detail: "Set (online verification skipped via offline mode)".to_string(),
        }
    } else {
        let device_id = (!config.device_id.trim().is_empty()).then_some(config.device_id.as_str());
        match auth::verify_etp_rt_with_device_id(&config.api_base_url, &config.etp_rt, device_id)
            .await
        {
            Ok(()) => DoctorCheck {
                name: "etp_rt cookie",
                status: "ok",
                detail: "Valid".to_string(),
            },
            Err(e) => DoctorCheck {
                name: "etp_rt cookie",
                status: "fail",
                detail: e.to_string(),
            },
        }
    };
    checks.push(cookie_check);

    // 3. Widevine device
    let wv_check = match widevine::load_device(&config) {
        Ok(device) => DoctorCheck {
            name: "Widevine device",
            status: "ok",
            detail: format!(
                "Loaded (type {}, security level L{})",
                device.device_type, device.security_level
            ),
        },
        Err(e) => DoctorCheck {
            name: "Widevine device",
            status: "fail",
            detail: e.to_string(),
        },
    };
    checks.push(wv_check);

    // 4. FFmpeg
    let (ffmpeg_check, resolved_ffmpeg) = match mux::resolve_ffmpeg(&config) {
        Ok(ffmpeg) => match mux::ffmpeg_version(&ffmpeg).await {
            Ok(version) => (
                DoctorCheck {
                    name: "FFmpeg",
                    status: "ok",
                    detail: format!("{} ({version})", ffmpeg.display()),
                },
                Some(ffmpeg),
            ),
            Err(e) => (
                DoctorCheck {
                    name: "FFmpeg",
                    status: "fail",
                    detail: e.to_string(),
                },
                None,
            ),
        },
        Err(e) => (
            DoctorCheck {
                name: "FFmpeg",
                status: "fail",
                detail: e.to_string(),
            },
            None,
        ),
    };
    checks.push(ffmpeg_check);

    // 5. FFprobe
    let ffprobe_res = match &resolved_ffmpeg {
        Some(ffmpeg) => resolve_ffprobe(ffmpeg),
        None => find_in_path("ffprobe")
            .ok_or_else(|| CrdlError::Mux("ffprobe was not found in PATH".into())),
    };
    checks.push(match ffprobe_res {
        Ok(ffprobe) => DoctorCheck {
            name: "FFprobe",
            status: "ok",
            detail: ffprobe.display().to_string(),
        },
        Err(e) => DoctorCheck {
            name: "FFprobe",
            status: "warn",
            detail: e.to_string(),
        },
    });

    // 6. mp4decrypt (optional fallback)
    checks.push(match find_in_path("mp4decrypt") {
        Some(mp4decrypt) => DoctorCheck {
            name: "mp4decrypt",
            status: "ok",
            detail: format!("{} (optional fallback)", mp4decrypt.display()),
        },
        None => DoctorCheck {
            name: "mp4decrypt",
            status: "warn",
            detail: "Not installed (optional fallback)".to_string(),
        },
    });

    // 7. Output directory
    let out_dir = config.output_dir_path();
    let out_check = if !out_dir.exists() {
        DoctorCheck {
            name: "Output directory",
            status: "warn",
            detail: format!("{} (does not exist yet)", out_dir.display()),
        }
    } else if !out_dir.is_dir() {
        DoctorCheck {
            name: "Output directory",
            status: "fail",
            detail: format!("{} (not a directory)", out_dir.display()),
        }
    } else {
        let probe = out_dir.join(format!(
            ".crdl-doctor-probe.{}.{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        match fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&probe)
        {
            Ok(_) => {
                let _ = fs::remove_file(&probe);
                DoctorCheck {
                    name: "Output directory",
                    status: "ok",
                    detail: format!("{} (writable)", out_dir.display()),
                }
            }
            Err(e) => DoctorCheck {
                name: "Output directory",
                status: "fail",
                detail: format!("{} is not writable ({e})", out_dir.display()),
            },
        }
    };
    checks.push(out_check);

    // 8. Archive
    checks.push(match Archive::new(&out_dir).existing_ids() {
        Ok(ids) => DoctorCheck {
            name: "Archive",
            status: "ok",
            detail: format!("{} recorded episode ID(s)", ids.len()),
        },
        Err(e) => DoctorCheck {
            name: "Archive",
            status: "fail",
            detail: e.to_string(),
        },
    });

    let ok = !checks.iter().any(|c| c.status == "fail");
    Ok(Json(DoctorResponse { ok, checks }))
}

// ---------------------------------------------------------------------------
// 17-19. Archive & Parallel MKV Import
// ---------------------------------------------------------------------------

#[derive(Serialize)]
struct ArchiveEntryView {
    ids: Vec<String>,
    path: String,
    resolved_path: String,
    audio: Vec<String>,
    subtitles: Vec<String>,
    cc: Vec<String>,
    missing_fonts: Vec<String>,
    /// Audio languages whose version is cut differently.
    other_cuts: Vec<String>,
    is_other_cut: bool,
    exists: bool,
}

#[derive(Serialize)]
struct ArchiveListResponse {
    output_dir: String,
    entries: Vec<ArchiveEntryView>,
}

async fn api_archive_list(State(state): State<Arc<WebState>>) -> ApiResult<ArchiveListResponse> {
    let config = state.config_snapshot().await;
    let out_dir = config.output_dir_path();
    let archive = Archive::new(&out_dir);
    let listed = archive.list()?;

    let entries = listed
        .into_iter()
        .map(|(entry, exists)| {
            let resolved_path = archive.resolve(&entry).display().to_string();
            ArchiveEntryView {
                ids: entry.ids,
                path: entry.path.display().to_string(),
                resolved_path,
                audio: entry.audio,
                subtitles: entry.subtitles,
                cc: entry.cc,
                missing_fonts: entry.missing_fonts,
                other_cuts: entry.other_cuts,
                is_other_cut: entry.is_other_cut,
                exists,
            }
        })
        .collect();

    Ok(Json(ArchiveListResponse {
        output_dir: display_dir(&out_dir),
        entries,
    }))
}

#[derive(Serialize)]
struct ArchivePruneResponse {
    removed: usize,
}

async fn api_archive_prune(State(state): State<Arc<WebState>>) -> ApiResult<ArchivePruneResponse> {
    let config = state.config_snapshot().await;
    let out_dir = config.output_dir_path();
    let removed = Archive::new(&out_dir).remove_missing()?;
    if removed > 0 {
        state
            .log("info", format!("Pruned {removed} missing archive entry(s)"))
            .await;
    }
    Ok(Json(ArchivePruneResponse { removed }))
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct ArchiveDeleteRequest {
    path: String,
    ids: Vec<String>,
    delete_file: bool,
}

async fn api_archive_delete(
    State(state): State<Arc<WebState>>,
    Json(req): Json<ArchiveDeleteRequest>,
) -> ApiResult<DeleteDownloadResponse> {
    let config = state.config_snapshot().await;
    let out_dir = config.output_dir_path();
    let archive = Archive::new(&out_dir);

    let req_path = req.path.trim();
    let lookup_path = if req_path.is_empty() {
        None
    } else {
        Some(Path::new(req_path))
    };

    // Only delete files actually recorded in the archive.
    let Some(removed_entry) = archive.remove_entry(lookup_path, &req.ids)? else {
        return Err(ApiError::not_found("Archive entry not found"));
    };

    let resolved = archive.resolve(&removed_entry);
    let mut file_deleted = false;
    if req.delete_file {
        file_deleted = delete_downloaded_file_and_empty_parents(&resolved, &out_dir)?;
        state
            .log(
                "info",
                format!("Deleted archived file: {}", resolved.display()),
            )
            .await;
    } else {
        state
            .log(
                "info",
                format!(
                    "Removed archive entry (file kept): {}",
                    removed_entry.path.display()
                ),
            )
            .await;
    }

    Ok(Json(DeleteDownloadResponse {
        ok: true,
        file_deleted,
        archive_removed: true,
        path: Some(resolved.display().to_string()),
        // The episode itself is still there.
        removed_ids: if removed_entry.is_other_cut {
            Vec::new()
        } else {
            removed_entry.ids
        },
    }))
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct ImportRequest {
    dir: Option<String>,
    output_dir: Option<String>,
    force: bool,
}

#[derive(Serialize)]
struct ImportResponse {
    imported: usize,
    skipped: usize,
    ignored: usize,
    details: Vec<String>,
}

async fn api_import(
    State(state): State<Arc<WebState>>,
    Json(req): Json<ImportRequest>,
) -> ApiResult<ImportResponse> {
    let config = state.config_snapshot().await;
    let output_dir = req
        .output_dir
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(expand_tilde)
        .unwrap_or_else(|| config.output_dir_path());
    let scan_dir = req
        .dir
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(expand_tilde)
        .unwrap_or_else(|| output_dir.clone());

    let ffprobe = match mux::resolve_ffmpeg(&config) {
        Ok(ffmpeg) => resolve_ffprobe(&ffmpeg)?,
        Err(_) => find_in_path("ffprobe").ok_or_else(|| {
            CrdlError::Mux("ffprobe was not found. It is part of the FFmpeg package.".into())
        })?,
    };

    let archive = Archive::new(&output_dir);
    let files = find_mkv_files(&scan_dir)?;

    let mut to_probe: Vec<PathBuf> = Vec::new();
    let mut skipped = 0usize;
    for file in files {
        if !req.force && archive.is_taken_by_other(&file, &[])? {
            skipped += 1;
            continue;
        }
        to_probe.push(file);
    }

    let mut probed: Vec<(PathBuf, crate::error::Result<Option<ArchiveEntry>>)> =
        stream::iter(to_probe)
            .map(|file| {
                let ffprobe = ffprobe.clone();
                async move {
                    let res = probe_mkv(&ffprobe, &file).await;
                    (file, res)
                }
            })
            .buffer_unordered(8)
            .collect()
            .await;
    probed.sort_by(|a, b| a.0.cmp(&b.0));

    let mut imported = 0usize;
    let mut ignored = 0usize;
    let mut details = Vec::new();
    for (file, result) in probed {
        match result {
            Ok(Some(entry)) => {
                archive.record(entry)?;
                imported += 1;
                details.push(format!("Imported: {}", file.display()));
            }
            Ok(None) => {
                ignored += 1;
                details.push(format!(
                    "Ignored (no Crunchyroll episode ID): {}",
                    file.display()
                ));
            }
            Err(e) => {
                ignored += 1;
                details.push(format!("Warning: {e}"));
            }
        }
    }

    state
        .log(
            "info",
            format!(
                "MKV import complete: {imported} imported, {skipped} skipped, {ignored} ignored"
            ),
        )
        .await;

    Ok(Json(ImportResponse {
        imported,
        skipped,
        ignored,
        details,
    }))
}

// ---------------------------------------------------------------------------
// 20. Logs Clear
// ---------------------------------------------------------------------------

async fn api_logs_clear(State(state): State<Arc<WebState>>) -> ApiResult<OkResponse> {
    let mut inner = state.inner.lock().await;
    inner.logs.clear();
    Ok(Json(OkResponse { ok: true }))
}

// ---------------------------------------------------------------------------
// Folder browser (directory picker for the output directory etc.)
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
struct FsListQuery {
    path: Option<String>,
    #[serde(default)]
    hidden: bool,
}

#[derive(Debug, Serialize)]
struct FsDirEntry {
    name: String,
    path: String,
}

#[derive(Debug, Serialize)]
struct FsPlace {
    label: String,
    path: String,
}

#[derive(Debug, Serialize)]
struct FsListResponse {
    path: String,
    parent: Option<String>,
    writable: bool,
    entries: Vec<FsDirEntry>,
    places: Vec<FsPlace>,
}

fn path_string(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

/// Makes `path` absolute (relative to the working directory) and resolves
/// `..`/symlinks where possible.
fn absolutize_path(path: &Path) -> PathBuf {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().unwrap_or_default().join(path)
    };
    fs::canonicalize(&abs).unwrap_or(abs)
}

fn dir_is_writable(dir: &Path) -> bool {
    let probe = dir.join(format!(".crdl-write-test-{}", uuid::Uuid::new_v4()));
    match fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe)
    {
        Ok(_) => {
            let _ = fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

fn fs_places(config: &Config) -> Vec<FsPlace> {
    let mut candidates: Vec<(String, PathBuf)> = vec![
        ("Output directory".to_string(), config.output_dir_path()),
        ("Working directory".to_string(), PathBuf::from(".")),
        ("Home".to_string(), expand_tilde("~")),
    ];
    if cfg!(windows) {
        for letter in b'A'..=b'Z' {
            let drive = format!("{}:\\", letter as char);
            candidates.push((drive.clone(), PathBuf::from(drive)));
        }
    } else {
        for (label, path) in [
            ("/downloads", "/downloads"),
            ("/mnt", "/mnt"),
            ("/media", "/media"),
            ("/", "/"),
        ] {
            candidates.push((label.to_string(), PathBuf::from(path)));
        }
    }

    let mut seen = HashSet::new();
    let mut places = Vec::new();
    for (label, path) in candidates {
        let abs = absolutize_path(&path);
        if abs.is_dir() && seen.insert(abs.clone()) {
            places.push(FsPlace {
                label,
                path: path_string(&abs),
            });
        }
    }
    places
}

async fn api_fs_list(
    State(state): State<Arc<WebState>>,
    Query(query): Query<FsListQuery>,
) -> ApiResult<FsListResponse> {
    let config = state.config_snapshot().await;
    let requested = query
        .path
        .as_deref()
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .map(expand_tilde)
        .unwrap_or_else(|| config.output_dir_path());

    // A folder that does not exist (yet) opens its nearest existing parent.
    let mut dir = absolutize_path(&requested);
    while !dir.is_dir() {
        match dir.parent() {
            Some(parent) => dir = parent.to_path_buf(),
            None => {
                return Err(ApiError::not_found(format!(
                    "Folder not found: {}",
                    requested.display()
                )))
            }
        }
    }

    let reader = fs::read_dir(&dir)
        .map_err(|e| ApiError::bad_request(format!("Cannot open {}: {e}", dir.display())))?;
    let mut entries: Vec<FsDirEntry> = reader
        .filter_map(|entry| entry.ok())
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            if !query.hidden && name.starts_with('.') {
                return None;
            }
            let path = entry.path();
            // fs::metadata follows symlinks, so linked folders show up too.
            fs::metadata(&path).ok().filter(|m| m.is_dir())?;
            Some(FsDirEntry {
                name,
                path: path_string(&path),
            })
        })
        .collect();
    entries.sort_by_key(|e| e.name.to_lowercase());

    Ok(Json(FsListResponse {
        parent: dir.parent().map(path_string),
        writable: dir_is_writable(&dir),
        path: path_string(&dir),
        entries,
        places: fs_places(&config),
    }))
}

#[derive(Debug, Deserialize)]
struct FsMkdirRequest {
    parent: String,
    name: String,
}

#[derive(Debug, Serialize)]
struct FsMkdirResponse {
    path: String,
}

async fn api_fs_mkdir(Json(req): Json<FsMkdirRequest>) -> ApiResult<FsMkdirResponse> {
    let name = req.name.trim();
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.contains('/')
        || name.contains('\\')
        || name.contains('\0')
    {
        return Err(ApiError::bad_request(
            "Invalid folder name (no slashes, not empty).",
        ));
    }
    let parent = absolutize_path(&expand_tilde(req.parent.trim()));
    if !parent.is_dir() {
        return Err(ApiError::not_found(format!(
            "Folder not found: {}",
            parent.display()
        )));
    }
    let path = parent.join(name);
    fs::create_dir(&path)
        .map_err(|e| ApiError::bad_request(format!("Could not create {}: {e}", path.display())))?;
    Ok(Json(FsMkdirResponse {
        path: path_string(&path),
    }))
}

// ---------------------------------------------------------------------------
// Font repair: add missing subtitle fonts to finished MKVs
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
struct ArchiveFontsRequest {
    /// Archive paths (as listed by /api/archive) or full file paths to
    /// repair. Empty: every entry
    /// with missing fonts, or every existing file when `all` is set.
    #[serde(default)]
    paths: Vec<String>,
    #[serde(default)]
    all: bool,
}

#[derive(Debug, Serialize)]
struct ArchiveFontsResult {
    path: String,
    added: Vec<String>,
    replaced: Vec<String>,
    missing_fonts: Vec<String>,
    error: Option<String>,
}

#[derive(Debug, Serialize)]
struct ArchiveFontsResponse {
    results: Vec<ArchiveFontsResult>,
}

/// Only one repair at a time: each one rewrites whole MKV files.
fn font_repair_lock() -> &'static tokio::sync::Mutex<()> {
    static LOCK: std::sync::OnceLock<tokio::sync::Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

async fn api_archive_fonts(
    State(state): State<Arc<WebState>>,
    Json(req): Json<ArchiveFontsRequest>,
) -> ApiResult<ArchiveFontsResponse> {
    let Ok(_guard) = font_repair_lock().try_lock() else {
        return Err(ApiError::bad_request(
            "A font repair is already running; wait until it has finished.",
        ));
    };
    let config = state.config_snapshot().await;
    let archive = Archive::new(&config.output_dir_path());
    let listed = archive.list()?;

    let targets: Vec<ArchiveEntry> = listed
        .into_iter()
        .filter(|(_, exists)| *exists)
        .map(|(entry, _)| entry)
        .filter(|entry| {
            if !req.paths.is_empty() {
                // Accept the archive path as well as the full file path
                // (queue jobs only know the latter).
                let stored = entry.path.display().to_string();
                let resolved = archive.resolve(entry);
                let canonical = fs::canonicalize(&resolved).ok();
                req.paths.iter().any(|p| {
                    *p == stored
                        || Path::new(p) == resolved
                        || canonical.is_some() && fs::canonicalize(p).ok() == canonical
                })
            } else {
                req.all || !entry.missing_fonts.is_empty()
            }
        })
        .collect();
    if targets.is_empty() {
        return Ok(Json(ArchiveFontsResponse {
            results: Vec::new(),
        }));
    }

    // Files of jobs that are still running must not be rewritten.
    let busy: HashSet<String> = {
        let inner = state.inner.lock().await;
        inner
            .queue
            .iter()
            .filter(|j| matches!(j.status, JobStatus::Running))
            .filter_map(|j| j.output.clone())
            .collect()
    };

    state
        .log(
            "info",
            format!("Font repair: checking {} file(s)...", targets.len()),
        )
        .await;
    let mut results = Vec::new();
    for entry in targets {
        let path = archive.resolve(&entry);
        let shown = entry.path.display().to_string();
        if busy.contains(&path.display().to_string()) {
            results.push(ArchiveFontsResult {
                path: shown,
                added: Vec::new(),
                replaced: Vec::new(),
                missing_fonts: entry.missing_fonts,
                error: Some("File is still being downloaded.".into()),
            });
            continue;
        }
        match crate::fontfix::repair_fonts(&config, &path).await {
            Ok(report) => {
                if let Err(e) = archive.set_missing_fonts(&path, report.missing_fonts.clone()) {
                    state
                        .log("warn", format!("Could not update the archive: {e}"))
                        .await;
                }
                let mut msg = format!("Font repair: {shown}: ");
                let mut changes = Vec::new();
                if !report.added.is_empty() {
                    changes.push(format!("added {}", report.added.join(", ")));
                }
                if !report.replaced.is_empty() {
                    changes.push(format!(
                        "updated {} to the new version",
                        report.replaced.join(", ")
                    ));
                }
                if !report.corrected.is_empty() {
                    changes.push(format!(
                        "corrected font name typo(s) {}",
                        report.corrected.join(", ")
                    ));
                }
                if changes.is_empty() {
                    msg.push_str("no new fonts found");
                } else {
                    msg.push_str(&changes.join(", "));
                }
                if report.missing_fonts.is_empty() {
                    msg.push_str("; all fonts present.");
                } else {
                    msg.push_str(&format!(
                        "; still not original: {}.",
                        report.missing_fonts.join(", ")
                    ));
                }
                let level = if report.missing_fonts.is_empty() {
                    "info"
                } else {
                    "warn"
                };
                state.log(level, msg).await;
                results.push(ArchiveFontsResult {
                    path: shown,
                    added: report.added,
                    replaced: report.replaced,
                    missing_fonts: report.missing_fonts,
                    error: None,
                });
            }
            Err(e) => {
                state
                    .log("error", format!("Font repair failed for {shown}: {e}"))
                    .await;
                results.push(ArchiveFontsResult {
                    path: shown,
                    added: Vec::new(),
                    replaced: Vec::new(),
                    missing_fonts: entry.missing_fonts,
                    error: Some(e.to_string()),
                });
            }
        }
    }
    Ok(Json(ArchiveFontsResponse { results }))
}
