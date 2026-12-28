# crdl-rs (`crdl`) – Crunchyroll downloader (CLI & Web UI)

`crdl-rs` is a standalone Rust CLI and local Web UI downloader for Crunchyroll
videos on Linux, Windows and macOS.
It uses your own Crunchyroll account (`etp_rt` cookie) and your own Widevine L3
device (`.wvd` or `client_id.bin` + `private_key.pem`), decrypts CENC/CBCS
content with native Rust code and muxes video, audio, subtitles and closed
captions into an MKV with FFmpeg.

Playback and license sessions run strictly sequentially: only one
playback/license request is active per process at any time, streams are released
immediately after loading the manifest/license, and on
`TOO_MANY_ACTIVE_STREAMS` or HTTP 429 the same episode is retried after a
cooldown/backoff – the next episode is never moved ahead.

> **Legal notice:** Only use this for content and accounts you are personally
> authorized to use (your own account, your own recordings; observe local laws
> and the Crunchyroll terms of service). Do not use shared or third-party
> CDM/`.wvd` material. This project does not circumvent any access restrictions
> and is provided without warranty.

## Features

- **CLI** with `clap`: `auth`, `doctor`, `search`, `list`, `download`, `web`, `import`, `config`.
- **Embedded Local Web UI** (`crdl web`, single binary with `axum` + SSE):
  direct Crunchyroll search with poster artwork, URL & batch-URL browsing,
  collapsible season/episode picker with range selection, metadata-only track
  inspector, audio/subtitle/CC picker with default track marking, live SSE
  download queue with per-track progress & speed (MB/s), reorder/cancel/retry/overwrite,
  library archive viewer & parallel MKV import, grouped settings with `.wvd`/key/font
  upload, live Doctor diagnostics and streaming logs. Works on Linux, Windows, macOS
  and remotely over LAN/NAS.
- **Metadata-only listing** via `list`, `--dry-run` and `--list-tracks`: shows
  available audio, subtitle and CC languages without opening a playback or
  license session.
- **Language selection**: `ALL`, explicit language lists and a main language
  including default track marking. If the main language is missing, you get a
  clear warning and a defined fallback instead of silent skipping.
- **Track names in English, German or the original language**: configurable via
  `track_name_lang`, e.g. `German (de-DE)`, `Deutsch (de-DE)`, `日本語 (ja-JP)`.
- **Archive**: downloaded episodes are recognized by their Crunchyroll ID, even
  after changing the file name template, the title language or the folder.
- **Robust series runs**: a failed episode does not stop the series; a summary
  lists everything that failed.
- **Native Widevine L3 in Rust**: `.wvd` v1/v2 or raw files, PSSH from the MPD,
  signed license challenge (Protobuf, RSA-PSS/SHA-1), license verification
  (RSA-OAEP-SHA-1, CMAC/HMAC-SHA-256), AES-128-CBC decryption of the content keys.
- **DASH MPD**: segmented `SegmentTemplate` manifests and `SegmentBase` single
  files, multi-period selection, video codec preference (`auto`, `avc`, `hevc`, `av1`);
  parallel tracks (1–8) and segment workers per track (1–12), retries/backoff,
  read timeouts, and stable hashed resume state as JSON (surviving rotating CDN tokens).
- **Decryption**: built-in streaming Rust decryptor for CENC/CBCS (decrypts
  fragmented MP4 box-by-box with low RAM usage); fallback to FFmpeg
  (`-decryption_keys`/`-decryption_key`) and optionally `mp4decrypt`.
- **Muxing**: MKV with language/title tags, default flags, episode metadata,
  intro/outro chapters (`skip-events`), optional cover art and font attachments
  (manual or automatic ASS font discovery).
- **Batch**: multiple URLs via `--file` or multiple invocations; `--resume`,
  `--overwrite`, `--no-resume`, `--debug-manifest`, `--verbose`, `--quiet`.

## Installation (Linux, Windows & macOS)

Requirements:

- `rustup`/Rust (stable toolchain; `rustc`/`cargo`)
- `ffmpeg` and `ffprobe` in `PATH` (muxing and verification)
- C linker/build tools (`base-devel` on Arch, Xcode CLT on macOS, MSVC Build Tools on Windows)
- Optional: `mp4decrypt` from Bento4 (only as an additional decryption fallback;
  the built-in Rust decryptor and the FFmpeg fallback work without it)
- `protoc` and Node.js are **not** required; Widevine Protobuf structs are defined
  in Rust and the Web UI assets are embedded directly into the `crdl` binary.

```sh
# Arch / CachyOS:
sudo pacman -S --needed base-devel rustup ffmpeg
# macOS (Homebrew):
# brew install rustup-init ffmpeg
# Windows (winget):
# winget install Rustlang.Rustup Gyan.FFmpeg

rustup default stable

git clone https://github.com/weneten/CrunchyRustDownloader.git
cd CrunchyRustDownloader
cargo build --release
./target/release/crdl --version
```

Installation into the user path (optional):

```sh
cargo install --path .
# or
install -Dm755 target/release/crdl ~/.local/bin/crdl
```

The release binary is then located at `target/release/crdl`.

## Setting up the cookie and Widevine device

### Getting the `etp_rt` cookie

1. Sign in to Crunchyroll in your browser.
2. Open the developer tools (F12) → **Network** → select a request to
   `crunchyroll.com` → look at the `Cookie` request header and copy the value of
   `etp_rt`. Alternatively, copy the `etp_rt` entry under **Application/Storage →
   Cookies → `https://www.crunchyroll.com`**.
3. Save and verify the cookie:

```sh
crdl auth --etp-rt 'YOUR_ETP_RT_COOKIE'
```

`crdl auth` verifies the cookie against the token endpoint and saves it in
`~/.config/crdl-rs/config.toml` (file permissions `0600`). With `--no-verify` it
is only saved. The cookie is a secret: do not share it in shell histories,
screenshots or repositories. Alternatively, you can set it via the
`CRUNCHYROLL_ETP_RT` environment variable or directly in the configuration file.

### Widevine L3 device (`.wvd` or `client_id.bin` + `private_key.pem`)

Use your own Widevine L3 device for your own account. There are two equivalent
options:

1. **`.wvd` file** (version 1 or 2):

```sh
crdl auth --etp-rt '...' --wvd ~/.config/crdl-rs/my-device.wvd
# or for each download:
crdl download <URL> --wvd ~/.config/crdl-rs/my-device.wvd
```

2. **Raw files** `client_id.bin` and `private_key.pem` (PKCS#1 or PKCS#8):

```sh
crdl download <URL> \
  --client-id ~/.config/crdl-rs/client_id.bin \
  --private-key ~/.config/crdl-rs/private_key.pem
```

The paths can be stored permanently in `config.toml` (`wvd` or
`client_id`/`private_key`) or set via `CRDL_WVD`. You can also edit the cookie,
upload a `.wvd`/key file directly, and test your setup in the Web UI under
**Settings**.

## Configuration

Default path: `~/.config/crdl-rs/config.toml` on Linux/macOS (or
`$XDG_CONFIG_HOME/crdl-rs/config.toml`), `%APPDATA%\crdl-rs\config.toml` on
Windows, overridable with `--config` or `CRDL_CONFIG`.

```toml
etp_rt = ""
wvd = "/home/YOURUSER/.config/crdl-rs/my-device.wvd"
# Alternative to wvd:
# client_id = "/home/YOURUSER/.config/crdl-rs/client_id.bin"
# private_key = "/home/YOURUSER/.config/crdl-rs/private_key.pem"

api_base_url = "https://www.crunchyroll.com"

# Default languages and quality
audio_lang = "ja-JP"
subs_lang = "de-DE"
cc_lang = ""
main_language = ""
main_audio_lang = ""
main_subs_lang = ""
track_name_lang = "english"  # track names in the MKV: "english", "german" or "native"
metadata_lang = ""           # titles: "en-US", "de-DE", ...; empty = automatic
video_quality = "1080p"
video_codec = "auto"         # "auto", "avc" (h264), "hevc" (h265), or "av1"
audio_quality = "192k"

# Output
output_template = "{series}/Season {season:02}/{series} - S{season:02}E{episode:02} - {title}.mkv"
clean_season_titles = true   # {season_title} without "(Korean Version)", "(1156-current)"
filename_chars = "native"    # or "windows", see below
different_cuts = "separate"  # dubs with a different cut: "separate" file or "skip", see below
output_dir = "."
embed_chapters = true        # embed intro/ending/recap chapters from skip-events
embed_cover = false          # attach episode thumbnail as cover image
auto_fonts = false           # auto-discover and attach fonts referenced in ASS subtitles
font_dirs = []               # extra font directories searched when auto_fonts = true
attachments = []

# Timing and robustness
download_delay = "0s"     # minimum delay between episodes
cooldown = "60s"          # base cooldown for TOO_MANY_ACTIVE_STREAMS/429
max_retries = 5
workers = 10              # segment workers within a track, 1-12
parallel_episodes = 1     # episodes the Web UI queue downloads at the same time, 1-4
parallel_tracks = 3       # video/audio tracks downloaded at the same time, 1-8
segment_retry_base_ms = 500
resume = true
autosave = true           # UI: save settings after every change

# Optional: custom FFmpeg path (empty = ffmpeg from PATH)
ffmpeg = ""
```

Useful commands:

```sh
crdl doctor               # checks config, cookie, Widevine device, FFmpeg, FFprobe, output dir & archive
crdl doctor --offline     # same without contacting Crunchyroll
crdl search "Solo Leveling" # searches Crunchyroll series and episodes
crdl config path          # shows the configuration path in use
crdl config show          # shows settings; cookie masked, key contents never printed
```

Environment variables: `CRUNCHYROLL_ETP_RT`, `CRDL_WVD`,
`CRDL_API_BASE_URL`, `CRDL_FFMPEG`, `CRDL_CONFIG`.

Supported placeholders in `output_template`: `{series}`, `{season}`,
`{season:02}`, `{season_title}`, `{episode}`, `{episode:02}`, `{title}`/`{episode_title}`,
`{series_id}`, `{season_id}`, `{episode_id}`, `{quality}`. Invalid or unknown
placeholders cause a clear error. A relative output path is combined with
`output_dir` (or `--output-dir`).

`output_template` also accepts presets: `default`, `jellyfin` or `plex` for
`{series}/Season {season:02}/{series} - S{season:02}E{episode:02} - {title}.mkv`
and `short` for `{series}/Season {season:02}/{episode:02} - {title}.mkv`.

`{season}` is the season number shown on the website. Crunchyroll's internal
number can have gaps: season 2 of Solo Leveling is internally season 3.
`{episode}` always counts from 1 within a season, even if Crunchyroll continues the
numbering of the previous one: episode 13 as the start of season 2 becomes
`S2E1`. `--episode` uses the same numbers.
`{episode}` can be fractional for recaps, e.g. `07.5` with `{episode:02}`. Media
servers may not support fractional numbers.

`{season_title}` is the season name from Crunchyroll (fallback: `Season N`), e.g.
`output_template = "{series}/{season_title}/{episode:02} - {title}.mkv"`. If
several seasons of a series share the same name, add `{season}` to keep them in
separate folders. With `clean_season_titles = true`, trailing variant and
episode range suffixes such as `(Korean Version)`, `(English Dub)` or
`(1156-current)` are removed.

`filename_chars` controls which characters of the titles are replaced with `_`:

- `native` (default): only what the current system forbids. On Linux that is `/` and
  control characters, so `Re:ZERO` and `Are You?` stay as they are.
- `windows`: also `\ : * ? " < > |` and trailing dots. Use this if the files end up
  on Windows, a Samba share or a FAT/exFAT drive.

`different_cuts` is about dubs whose version of the episode is cut differently. Every
dub has its own video on Crunchyroll, and crdl puts all audio tracks over the picture
of the main audio language. That only fits if the versions are cut the same, so crdl
compares their sound after the download (a few seconds per episode):

- `separate` (default): a dub that runs out of step is saved next to the episode with
  its own picture, subtitles and chapters, e.g. `Title.mkv` and `Title [ko-KR].mkv`.
- `skip`: the dub is left out, with a warning in the log.

Dubs that are only longer at the end, e.g. for their own credits, stay in the same file.
Shifts of less than a second, or ones that last only a minute or two, can go unnoticed.

`metadata_lang` sets the language of series, season and episode titles (file
names and MKV metadata), independently of the downloaded tracks. When empty, the
first explicit subtitle language is used, then the main subtitle language, then
`en-US`. `en`/`english` and `de`/`german` are accepted as shorthands. Crunchyroll
decides which titles are actually translated. Changing the title language or the
template only affects new downloads, see [Archive](#archive).

Default values (if not set): audio `ja-JP`, subtitles `de-DE`, track names
`english`, video `1080p`, audio `192k`, `download_delay = 0s`, `cooldown = 60s`,
`max_retries = 5`, `workers = 10`, `parallel_tracks = 3`, `resume = true`, `autosave = true`. No main
language is set by default.

## CLI usage

### Listing metadata (without a playback/license session)

```sh
crdl list https://www.crunchyroll.com/series/GY... --season 1
crdl list https://www.crunchyroll.com/series/GY... --all-seasons
crdl list https://www.crunchyroll.com/watch/GE... --episode 1

crdl download https://www.crunchyroll.com/watch/GE... --dry-run
crdl download https://www.crunchyroll.com/watch/GE... --list-tracks
```

`list`, `--dry-run` and `--list-tracks` only query metadata endpoints. They do
not open playback, do not request a Widevine license, do not load a manifest and
need neither a Widevine device nor FFmpeg (a valid cookie for the metadata API
is required). The output contains the available audio versions, subtitle
languages and CC availability.

### Downloading an episode, season or series

```sh
# Single episode
crdl download https://www.crunchyroll.com/watch/GE...

# Season 2, episode 5 only (recaps: e.g. --episode 7.5)
crdl download https://www.crunchyroll.com/series/GY... --season 2 --episode 5

# All seasons
crdl download https://www.crunchyroll.com/series/GY... --all-seasons

# Episode with explicit languages
crdl download https://www.crunchyroll.com/watch/GE... \
  --audio-lang ja-JP --subs-lang de-DE

# All dubs/subtitles, German as main language (default track, first)
crdl download https://www.crunchyroll.com/watch/GE... \
  --audio-lang ALL --subs-lang ALL --cc-lang ALL \
  --main-lang de-DE
# Equivalent to calling it with --main-subs-lang de-DE:
crdl download https://www.crunchyroll.com/watch/GE... \
  --audio-lang ALL --main-lang de-DE \
  --subs-lang ALL --main-subs-lang de-DE

# Explicit order; separate main audio language
crdl download https://www.crunchyroll.com/watch/GE... \
  --audio-lang ja-JP,de-DE --main-audio-lang de-DE \
  --subs-lang de-DE,en-US --main-subs-lang de-DE

# Only specific CC languages
crdl download https://www.crunchyroll.com/watch/GE... --cc-lang en-US

# German track names ("Deutsch (de-DE)" instead of "German (de-DE)")
crdl download https://www.crunchyroll.com/watch/GE... --track-name-lang german

# Device and output options
crdl download https://www.crunchyroll.com/watch/GE... \
  --wvd ~/.config/crdl-rs/my-device.wvd \
  --output-template "{series}/Season {season:02}/{episode:02} - {title}.mkv" \
  --output-dir ~/Videos/Crunchyroll \
  --attachment ~/Fonts/FiraSans.ttf

# Or with separate key files
crdl download https://www.crunchyroll.com/watch/GE... \
  --client-id ~/.config/crdl-rs/client_id.bin \
  --private-key ~/.config/crdl-rs/private_key.pem

# Multiple URLs from a file (one URL per line, # comments allowed)
crdl download --file urls.txt --download-delay 30s

# Very careful with rate limits
crdl download https://www.crunchyroll.com/watch/GE... \
  --download-delay 60s --cooldown 120s --max-retries 8

# Debug/resume/overwrite
crdl download https://www.crunchyroll.com/watch/GE... --verbose --debug-manifest
crdl download https://www.crunchyroll.com/watch/GE... --resume
crdl download https://www.crunchyroll.com/watch/GE... --no-resume
crdl download https://www.crunchyroll.com/watch/GE... --overwrite
crdl download https://www.crunchyroll.com/watch/GE... --quiet
```

Important language patterns:

- `--audio-lang ALL` selects all available dubs. Explicitly named languages come
  first, followed by the remaining available dubs.
- `--main-lang LANG` sets the main language for audio **and** subtitles; it takes
  precedence over `--main-audio-lang` and `--main-subs-lang`.
- `--main-audio-lang` and `--main-subs-lang` set the main language separately.
- The main language is sorted first and marked as the default track (video is
  always default; first main audio track is default; first main full subtitle
  track is default **only** when the default audio track is in a different
  language, so players do not auto-enable German dialogue subtitles over a
  German dub, while enabling them automatically for Japanese audio). When a dub
  provides a separate **Signs & Songs** track (distinct URL from the full
  subtitles), **both** tracks are kept: the full subtitle and a `[Signs & Songs]`
  track marked `forced` (and `default+forced` when its language matches the
  default audio dub, so on-screen text is translated automatically). CC tracks
  are never `default` or `forced`. If the main language is not available,
  `crdl` warns and uses the first available/selected track as default.
- Subtitle and CC languages are handled separately: `--subs-lang` loads regular
  subtitles, `--cc-lang` additionally loads closed captions.
- For MKV, language tags are written as ISO 639-2 codes; track titles contain the
  language and locale, e.g. `German (de-DE)`, `Japanese (ja-JP)`, with an
  additional `[CC]` for CC. `track_name_lang`/`--track-name-lang` controls the
  language of these names (`english`, `german` or `native`). It does not
  affect which tracks are downloaded.

`--audio-lang ALL --main-lang de-DE ... --main-subs-lang de-DE`: since
`--main-lang` takes precedence, `--main-lang` wins if the values differ. For
separate main languages, use `--main-audio-lang`/`--main-subs-lang` instead.

### More options

| Option | Meaning |
| --- | --- |
| `--season SPEC`, `--all-seasons`, `--episode SPEC` | Selection for series URLs, incl. ranges & lists (e.g. `--season 1,2`, `--episode 1-12,7.5`); default is season 1 |
| `--video-quality`, `--audio-quality` | e.g. `1080p`, `720p`, `best`, `worst`; `192k`, `128k`, `best`, `worst` |
| `--video-codec CODEC` | preferred video codec when multiple exist: `auto` (default), `avc`/`h264`, `hevc`/`h265`, `av1` |
| `--no-chapters` | disable embedding intro/outro chapters from Crunchyroll skip-events |
| `--embed-cover` / `--no-embed-cover` | attach (or skip) episode thumbnail as MKV cover art |
| `--auto-fonts` | auto-discover local ASS subtitle fonts, download & cache missing fonts (Crunchyroll font CDN + Google Fonts) into `~/.config/crdl-rs/fonts`, and fall back to metric-compatible local fonts |
| `--track-name-lang LANG` | language of the track names in the MKV: `english` (default), `german` or `native` |
| `--filename-chars MODE` | replaced characters in file names: `native` (default) or `windows` |
| `--different-cuts MODE` | dubs with a different cut: own file with its own picture (`separate`, default) or `skip` |
| `--metadata-lang LANG` | language of series, season and episode titles, e.g. `en-US` or `de-DE` |
| `--workers N` | parallel segment workers within a track, 1–12 (default 10) |
| `--parallel-tracks N` | video/audio tracks downloaded at the same time, 1–8 (default 3) |
| `--download-delay 30s` | pause between episodes (not before the first one) |
| `--cooldown 60s` | base cooldown for stream/rate limits; exponential backoff |
| `--max-retries N` | maximum retries after a rate/stream limit |
| `--resume` / `--no-resume` | skip existing output files / discard resume state |
| `--overwrite` | overwrite an existing output file and discard resume state |
| `--dry-run`, `--list-tracks` | only list metadata, no download |
| `--web` | start the local Web UI in your browser (optionally with a URL) |
| `--verbose`, `--quiet`, `--debug-manifest` | debug output, less output, MPD debug files |
| `--attachment FILE` | additional MKV attachment, e.g. a font for ASS; may be repeated |
| `--file FILE` | URL list, one URL per line; `#` comments and whitespace allowed |

`--debug-manifest` saves loaded manifests under
`<output_dir>/.crdl-rs-debug/<episode_id>_<content_id>_manifest.mpd`.
`--verbose` additionally prints the manifest content, among other things.

## Web UI

Start the embedded local Web UI and open the printed URL in your browser.
No browser is launched automatically (headless servers and containers stay
quiet); pass `--open` (or set `CRDL_OPEN_BROWSER=1`) if you want that:

```sh
crdl web
crdl web --open
crdl web https://www.crunchyroll.com/series/GY...
crdl download https://www.crunchyroll.com/watch/GE... --web

# Custom port or LAN/NAS access (also via CRDL_HOST / CRDL_PORT):
crdl web --port 9000
crdl web --host 0.0.0.0 --port 8787
```

### Docker

A `Dockerfile` and `docker-compose.yml` are included. The container runs the
Web UI on port 8787, keeps `config.toml`, uploaded `.wvd` files and the font
cache in `./config`, and writes downloads (plus the archive) to `./downloads`:

```sh
docker compose up -d --build
# then open http://<server-ip>:8787
```

Set the cookie and Widevine device in the Web UI settings (upload the `.wvd`
there). The container creates both folders itself and runs as UID/GID
`1000:1000`; set `PUID`/`PGID` in `docker-compose.yml` if your host user
differs. The Web UI has no authentication: only expose it on trusted
networks or behind a reverse proxy with auth.

Machine-specific settings belong in a `.env` file next to the compose file
(it is git-ignored), for example:

```sh
CRDL_DOWNLOADS=/path/to/your/media   # host folder mounted as /downloads
TZ=Europe/Berlin                     # container time zone (default UTC)
```

Leave the output directory in the Web UI empty to use this folder; the page
shows which host folder that is. A path set there takes precedence over `.env`.
Run `docker compose up -d` after changing `.env`.

The output directory can also be picked in the Web UI with **Browse…**, which
opens a folder browser for the machine (or container) running crdl. Inside a
container it only sees mounted folders; to make more of a disk selectable, add
a `docker-compose.override.yml` (also git-ignored), ideally mounting the folder
under the same path as on the host so paths look identical:

```yaml
services:
  crdl:
    volumes:
      - /path/to/your/disk:/path/to/your/disk
```

The image includes Microsoft's Core Fonts (Arial, Trebuchet MS, Comic Sans MS,
Times New Roman, Georgia, Verdana, Impact, ...), which Crunchyroll uses for its
ASS subtitles, so the original fonts are attached instead of fallbacks.
Building the image accepts the Microsoft Core Fonts EULA; to leave them out,
build with `docker compose build --build-arg MS_CORE_FONTS=false`.

CLI commands work too:

```sh
docker compose run --rm crdl doctor
```

The Web UI exposes every CLI feature plus visual browsing in one offline-ready
single-page app:

- **Discover & Download**: unified search & URL bar (type a title to search
  Crunchyroll with poster cards, or paste a `/series/` or `/watch/` link),
  **Batch URLs** dialog (`--file` equivalent with season/episode ranges),
  collapsible seasons, quick selection (`All`, `None`, `Not Downloaded`, range
  input like `1-12,7.5`), inline metadata-only **Tracks** inspector, and a
  full-height options panel with **Languages**, **Quality** and **Files** tabs.
  The output path preview and download button always stay visible.
- **Queue**: live SSE updates with combined and per-track progress bars, bytes
  downloaded and speed (`MB/s`), cooldown/delay countdowns, pause/resume, move
  up/down, cancel, retry, retry-all and retry-with-overwrite.
- **Library / Archive**: browse and filter archived episodes, prune missing
  entries, and run parallel MKV imports (`dir`, `--output-dir`, `--force`).
- **Settings**: edit and validate all settings, switch presets
  (`default`, `jellyfin`, `plex`), upload `.wvd` / `client_id.bin` /
  `private_key.pem` / font files directly from the browser, and run online or
  offline **Diagnostics** (`crdl doctor`).
- **Logs**: real-time streaming logs with level & text filters, copy and clear.

Press `Ctrl+C` in the terminal to shut down the server gracefully: any active
download is cancelled, its playback stream is released, and resume state is
flushed before exiting.

## Archive

Downloaded episodes are recorded in `<output_dir>/.crdl-rs-archive.json` with
their Crunchyroll IDs, path and tracks. An episode is skipped as long as its
recorded file exists, regardless of the current template or title language. If the
file lacks a requested audio language, `crdl` points this out; `--overwrite`
downloads it again. Existing files are never renamed or deleted.

To register existing files, e.g. from before the archive existed or after moving
or renaming them:

```sh
crdl import                             # searches the output directory (parallel ffprobe, skips already archived)
crdl import ~/Videos/Anime              # or a specific directory
crdl import ~/Videos/Anime --output-dir ~/Archive --force
```

This reads the episode ID from the MKV tags and therefore only works with files
created by `crdl`.

If two different episodes render to the same file name, the ID is appended to the
second one.

## Resume, integrity and rate limit behavior

- **Series and batch runs**: if an episode fails, the run continues with the next
  one and ends with a summary and a non-zero exit code. It stops early on rate
  limits that persist after all retries, on authentication, configuration and I/O
  errors, and after three failed episodes in a row.
- **Parallel episodes** (Web UI queue only; CLI series runs stay sequential):
  with `parallel_episodes` > 1 the next episode opens its playback sessions as
  soon as the previous one has closed all of its own, and the media downloads
  overlap. During a rate-limit cooldown no other episode opens sessions.
  `download_delay` then also separates the starts. The number of playback
  requests stays the same, so limits are reached sooner.
- **Parallel tracks**: playback and license sessions are still opened one after
  another. Only the media downloads run at the same time, after all streams have
  been released. If you see HTTP 429 during downloads, lower `parallel_tracks`.
- **Muxing** writes to a temporary file that is renamed when finished, so an
  interrupted run leaves no incomplete MKV under the final name.

- **Resume**: `resume = true` is the default. Existing, non-empty output files are
  skipped. While an episode is downloading, its progress is stored in
  `<output_dir>/.crdl-rs-work/<episode_id>/state.json` and in the temporary track
  files. The state is saved atomically after each downloaded sequence. After
  successful muxing, the working directory is removed. `--overwrite` or
  `--no-resume` discard it and start over.
- **Integrity**: sequence downloads check byte ranges for their exact length;
  single-file downloads check `Content-Length` and reject empty responses. On
  resume, saved byte sizes are checked against the file size on disk; incomplete
  or oversized files are truncated to the saved state or downloaded again.
  Segments are retried with exponential delays.
- **Rate/stream limits**: `TOO_MANY_ACTIVE_STREAMS` (playback or license response)
  and HTTP 429 are treated as a separate error. The affected episode is retried
  after `cooldown * 2^attempt` (starting at 0); the run only aborts with an error
  once `max_retries` is exceeded. Languages that were already opened are kept, so
  a retry continues with the missing ones and starts counting again. The next episode only starts after the current
  one has finished. Playback streams are released via `DELETE` even on errors,
  before the session gate is opened for others. Multiple engines in the same process share
  the same global gate and never run playback/license requests in parallel. In
  addition, `download_delay` keeps a delay between episodes. Every audio version
  needs its own playback request, and with `ALL` subtitles or CC all versions are
  opened even if only some audio languages are selected. Series runs with `ALL`
  therefore reach the limit much sooner.

## Troubleshooting

| Symptom / message | Cause and solution |
| --- | --- |
| `Authentication failed` | Cookie invalid/expired or copied incorrectly. Sign in to Crunchyroll again, copy `etp_rt` again and run `crdl auth --etp-rt ...`. |
| `No Widevine device file configured` | Neither `wvd` nor `client_id`/`private_key` is set. Specify your own `.wvd` or key files in `config.toml` or via the CLI. |
| `WVD file ... is invalid` | The file is not a valid WVD v1/v2 or is corrupt. Export your own device again, or use `client_id.bin` + `private_key.pem` instead. |
| `FFmpeg was not found` / `FFmpeg ... does not exist` | Install it with `sudo pacman -S ffmpeg` or set `ffmpeg` in `config.toml` or `CRDL_FFMPEG` to a valid path. `ffprobe` is needed for verification tests. |
| `Widevine error ... 403` / DRM error | The license was denied, e.g. wrong/blocked device, missing entitlement, region or a changed service. Check your own valid L3 device and account; use `--verbose` for details. The stream is released regardless. |
| `Rate limit reached` / `TOO_MANY_ACTIVE_STREAMS` despite retries | Close other clients/sessions, increase `--cooldown` and `--max-retries`, set `--download-delay 30s` or similar. The order stays strictly sequential; an episode is never skipped. |
| `main language 'xx-XX' is not available` | Normal warning with a defined fallback to the first available/selected track. Check the language in the requested list or adjust the main language. `--list-tracks` shows available languages beforehand. |
| Download aborts on a network error | Continue with `--resume`; for persistent problems use `--no-resume`/`--overwrite` for a clean restart. `--verbose` shows details. |
| `mp4decrypt` missing / decryption error | The built-in Rust decryptor runs first, then FFmpeg. `mp4decrypt` (Bento4) is optional; the FFmpeg fallback needs an `ffmpeg` with `-decryption_keys`/`-decryption_key`. |

`crdl config show` displays the active settings without cookie or key contents.
`--quiet` suppresses progress/logs; errors stay visible on `stderr`.

## Tests and development

```sh
cargo test                 # unit tests + integration tests (mock API, mock license)
cargo test --lib           # unit tests only
cargo test --test e2e      # end-to-end tests against a local Axum mock server
cargo clippy --all-targets
cargo fmt --check
cargo build --release
```

The integration tests in `tests/e2e.rs` start a local mock server
(`tests/common/mod.rs`) and cover, among other things:

- metadata-only `--dry-run`/`--list-tracks` (no playback/license/media requests),
- a complete CLI download with `ALL`, main language, CC, font attachment and
  FFprobe verification of the MKV language/default tags and metadata,
- `TOO_MANY_ACTIVE_STREAMS`, HTTP 429, backoff and retrying the same episode
  without skipping ahead to the next one,
- continuing after a failed episode, archive, import and name collisions,
- displayed season numbers and fractional episode numbers,
- serialization of parallel engines (at most one active playback/license request),
- warning and fallback when the main language is missing,
- clear errors for auth, device, FFmpeg and DRM as well as saving via `crdl auth`,
- Web UI: REST & SSE endpoints, config validation/masking, `.wvd` upload,
  search, browse, doctor, archive and end-to-end queue download with FFprobe
  verification,
- cancelling a download releases its playback stream.

The tests use no real credentials, no real Widevine device and no live network
access to Crunchyroll. The FFprobe checks require `ffmpeg` and `ffprobe` in
`PATH`. Widevine protocol structures are implemented as `prost` types without
`protoc`/`build.rs`.

## Assumptions and API details

This tool uses the unofficial Crunchyroll web API. Endpoints and response formats
may change without notice:

- Token: `POST /auth/v1/token` (web Basic Auth, `etp_rt` cookie; the access token
  is renewed once on HTTP 401),
- Metadata: `GET /content/v2/cms/series/{series_id}/seasons`,
  `GET /content/v2/cms/seasons/{season_id}/episodes`,
  `GET /content/v2/cms/objects/{episode_id}`,
- Playback: `GET /playback/v3/{content_id}/web/firefox/play`,
- Stream release: `DELETE /playback/v1/token/{content_id}/{token}`,
- Widevine license: `POST /license/v1/license/widevine` (response as Base64 JSON
  field `license`),
- Manifest: fetching the MPD URL provided by playback with a bearer token; media
  segments are loaded via the manifest URLs.

The manifest is parsed as a DASH MPD; segmented `SegmentTemplate` representations
and `SegmentBase` single files are supported. The Widevine PSSH is extracted from
`ContentProtection`, preferring the Widevine system ID (also with a Widevine
payload under a different identifier). Widevine L3 devices are loaded from `.wvd`
v1/v2 or `client_id.bin` + `private_key.pem`. The challenge uses `LicenseType
AUTOMATIC` (`0`), protocol version `21` and an RSA-PSS/SHA-1 signature; the
license response is verified using the RSA-OAEP/SHA-1 session key, CMAC key
derivation and the HMAC-SHA-256 signature, after which the KeyContainers are
decrypted with AES-128-CBC/PKCS#7.

Since live credentials and a real device are not part of the repository, the
behavior was tested against a mock server; the actual live API may differ.
Changes to Crunchyroll's API, DRM behavior or manifests may require adjustments.
Before downloading, use `crdl list`/`--dry-run` to check which languages your
account offers for the episode.
