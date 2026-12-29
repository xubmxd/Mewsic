use crossterm::{
    event::{self, Event, KeyCode, KeyModifiers},
    execute,
    terminal::{
        disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen, SetTitle,
    },
};
use directories::ProjectDirs;
use image::DynamicImage;
use libmpv2::Mpv;
use ratatui::{
    backend::CrosstermBackend,
    layout::{Alignment, Constraint, Direction, Layout},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, BorderType, Borders, Gauge, List, ListItem, ListState, Paragraph},
    Terminal,
};
use ratatui_image::{picker::Picker, protocol::StatefulProtocol, Resize, StatefulImage};
use rs_ytmusic_api::MusicClient;
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    error::Error,
    fs, io,
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
    sync::Arc,
    sync::Mutex as StdMutex,
    time::{Duration, Instant, SystemTime},
};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use zbus::{
    interface,
    zvariant::{ObjectPath, OwnedValue, Value},
    Connection, SignalContext,
};

/// Explicitly requests the allocator to return currently unused heap pages
/// back to the Linux kernel. This is primarily used as a diagnostic mechanism
/// for reclaiming RSS after dropping large objects like decoded artwork.
fn trim_memory() {
    #[cfg(target_os = "linux")]
    unsafe {
        libc::malloc_trim(0);
    }
}

// ============================================================================
// Custom logo font (IcoMoon build of the Mewsic cat, codepoint U+F8000).
//
// The header glyph only renders if the terminal can fall back to this font,
// which is why it used to show as a box "every other time": nothing ever
// installed the font — it just sat in `fonts/` waiting for a manual setup.
// The fix: the binary carries the TTF embedded and installs it into the
// user's fontconfig fonts dir on startup, plus a fallback snippet so
// fontconfig-based terminals (foot, kitty, alacritty, ghostty, wezterm)
// actually pick the glyph up for PUA codepoints.
// ============================================================================

/// Embedded IcoMoon TTF containing the cat logo at U+F8000 (Supplementary
/// PUA-A — verified unclaimed by every installed font, unlike U+E900 which
/// 113 fonts cover and U+F0001 which 222 cover, mostly Nerd Fonts builds
/// that would shadow our glyph in foot).
const ICOMOON_TTF: &[u8] = include_bytes!("../fonts/fonts/icomoon.ttf");

/// The logo codepoint inside the embedded font (`\f8000` in `fonts/style.css`).
const LOGO_GLYPH: char = '\u{F8000}';

/// Header text when the custom font can't be used. Plain ASCII cat face —
/// renders in every monospace font, no install needed.
const LOGO_FALLBACK: &str = "=^..^=";

/// Liked-track marker. U+2665 lives in normal monospace fonts, unlike the
/// old FontAwesome PUA heart which needed a patched font just like the logo.
const LIKED_HEART: char = '\u{2665}';

/// Appends the `icomoon` family as a fallback so PUA codepoints resolve to
/// the embedded font instead of rendering as boxes.
///
/// Unconditional (no `family` test): foot queries fontconfig with its actual
/// primary family (e.g. "Terminess Nerd Font"), not "monospace", so a
/// monospace-only rule never fires there. Safe to apply globally — icomoon
/// only carries PUA glyphs, so it can never hijack normal text shaping.
const FONTCONFIG_SNIPPET: &str = r#"<?xml version="1.0"?>
<!DOCTYPE fontconfig SYSTEM "fonts.dtd">
<fontconfig>
  <!-- Installed by mewsic_rs: fall back to the bundled logo font. -->
  <match target="pattern">
    <edit name="family" mode="append"><string>icomoon</string></edit>
  </match>
</fontconfig>
"#;

#[derive(Debug, PartialEq, Clone, Copy)]
enum FontSetup {
    /// Font file with matching bytes was already installed before this run,
    /// so the already-running terminal had a chance to see it — use glyph.
    Ready,
    /// Font was (re)installed just now. The running terminal likely hasn't
    /// picked it up via fontconfig yet — show ASCII this run, glyph after
    /// a terminal restart.
    Installed,
    /// No HOME, unwritable dirs, etc. — stick to ASCII permanently.
    Unavailable,
}

fn font_file_candidates(home: &std::path::Path) -> Vec<PathBuf> {
    vec![
        home.join(".local/share/fonts/mewsic-icomoon.ttf"),
        home.join(".local/share/fonts/icomoon.ttf"),
        home.join(".fonts/mewsic-icomoon.ttf"),
        home.join(".fonts/icomoon.ttf"),
    ]
}

fn ensure_fontconfig_snippet(home: &std::path::Path) {
    // Best effort — a missing fc-cache or unwritable fontconfig dir must
    // never break startup. Runs on every launch (not just fresh installs)
    // so a manually-installed font still gets a working fallback chain.
    let snippet_path = home.join(".config/fontconfig/conf.d/99-mewsic-icomoon.conf");
    if let Some(parent) = snippet_path.parent() {
        if fs::create_dir_all(parent).is_ok() {
            let stale = fs::read_to_string(&snippet_path)
                .map(|s| s != FONTCONFIG_SNIPPET)
                .unwrap_or(true);
            if stale {
                let _ = fs::write(&snippet_path, FONTCONFIG_SNIPPET);
            }
        }
    }
    let _ = std::process::Command::new("fc-cache")
        .arg("-f")
        .arg(home.join(".local/share/fonts"))
        .output();
}

fn ensure_custom_font_at(home: &std::path::Path) -> FontSetup {
    // A byte-identical copy means the glyph data is available system-wide.
    let mut present = false;
    for candidate in font_file_candidates(home) {
        if let Ok(bytes) = fs::read(&candidate) {
            if bytes.as_slice() == ICOMOON_TTF {
                present = true;
                break;
            }
        }
    }

    // The fallback snippet must exist regardless of who installed the font:
    // without it, terminals querying with their own primary family never
    // resolve the PUA codepoint to icomoon (exactly the foot failure seen).
    ensure_fontconfig_snippet(home);

    if present {
        return FontSetup::Ready;
    }

    let target = home.join(".local/share/fonts/mewsic-icomoon.ttf");
    let dir_ready = target
        .parent()
        .map(fs::create_dir_all)
        .is_some_and(|r| r.is_ok());
    if !dir_ready || fs::write(&target, ICOMOON_TTF).is_err() {
        return FontSetup::Unavailable;
    }

    FontSetup::Installed
}

/// Installs/checks the bundled logo font under the real `$HOME`.
/// Returns `Unavailable` (ASCII header) when `$HOME` is missing so startup
/// never fails because of font handling.
fn ensure_custom_font() -> FontSetup {
    match std::env::var("HOME") {
        Ok(home) => ensure_custom_font_at(std::path::Path::new(&home)),
        Err(_) => FontSetup::Unavailable,
    }
}

#[derive(Debug, PartialEq, Clone, Copy)]
enum PlaybackState {
    Idle,
    Loading,
    Playing,
    Failed,
}

/// A manual skip landing before this many seconds of playback counts as an
/// implicit dislike of the artist, not just "move along" — see the
/// skip_track_bind handler and `disliked_artists`.
const SKIP_DISLIKE_THRESHOLD_SECS: f64 = 20.0;

/// Once the up-next queue has fewer than this many tracks left, top it up
/// (extend-fetch) instead of waiting for it to run dry entirely.
const QUEUE_REFILL_THRESHOLD: usize = 3;

/// How long a track may sit in `Loading` with a URL handed to mpv before the
/// UI assumes the load is dead and retries it. Resolution has its own
/// per-attempt timeouts and sets `load_start_time = None` while running, so
/// this only covers mpv actually opening an already-resolved stream.
const LOAD_TIMEOUT_SECS: u64 = 20;

/// Maximum number of times a playback failure (bad load, failed resolve) is
/// retried before skipping the track.
const MAX_PLAYBACK_RETRIES: u8 = 3;

#[derive(Debug, PartialEq, Clone, Copy)]
enum ActiveList {
    Search,
    Liked,
}

enum AppEvent {
    SearchCompleted(Vec<SongResult>),
    SearchError(String),
    PlayingArtLoaded(String, DynamicImage),
    PreviewArtLoaded(String, DynamicImage),
    RecommendationsLoaded(String, Vec<SongResult>, bool),
    CommandCompleted(String, Vec<SongResult>),
    ShowLikedSongs,
    CommandError(String),
    /// Result of a background stream-URL resolution (see `resolve_stream_url`).
    /// Carries the track id it was resolved for so a result that lands after
    /// the user already moved on can be dropped (or kept as a prefetch).
    StreamResolved(String, Result<String, String>),
}

#[derive(Clone, Serialize, Deserialize, Debug, PartialEq)]
struct SongResult {
    title: String,
    artist: String,
    id: String,
    #[serde(default)]
    artwork_url: Option<String>,
}

#[derive(Debug, Deserialize, Serialize, Clone)]
#[serde(default)]
struct AppConfig {
    pub search_limit: usize,
    pub recommendation_limit: usize,
    pub volume_up_bind: char,
    pub volume_down_bind: char,
    pub play_pause_bind: char,
    pub seek_forward_bind: char,
    pub seek_backward_bind: char,
    pub skip_track_bind: char,
    pub set_next_bind: char,
    pub play_previous_bind: char,
    pub repeat_bind: char,
    pub like_list_bind: char,
    pub like_current_bind: char,
    pub custom_logo_glyph: bool,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            search_limit: 12,
            recommendation_limit: 12,
            volume_up_bind: '=',
            volume_down_bind: '-',
            play_pause_bind: ' ',
            seek_forward_bind: ']',
            seek_backward_bind: '[',
            skip_track_bind: 's',
            set_next_bind: 'n',
            play_previous_bind: 'p',
            repeat_bind: 'r',
            like_list_bind: 'L',
            like_current_bind: 'l',
            custom_logo_glyph: true,
        }
    }
}

#[derive(Debug, Deserialize, Serialize, Clone)]
struct SavedState {
    pub volume: f64,
    pub last_track: Option<SongResult>,
    #[serde(default)]
    pub play_history: VecDeque<String>,
}

impl Default for SavedState {
    fn default() -> Self {
        Self {
            volume: 100.0,
            last_track: None,
            play_history: VecDeque::new(),
        }
    }
}

#[derive(Clone, Copy)]
struct AppTheme {
    background: Color,
    foreground: Color,
    primary: Color,
    accent: Color,
}

impl Default for AppTheme {
    fn default() -> Self {
        Self {
            background: Color::Reset,
            foreground: Color::White,
            primary: Color::Cyan,
            accent: Color::Yellow,
        }
    }
}

fn hex_to_rgb(hex: &str) -> Option<Color> {
    if hex.len() == 7 && hex.starts_with('#') {
        let r = u8::from_str_radix(&hex[1..3], 16).ok()?;
        let g = u8::from_str_radix(&hex[3..5], 16).ok()?;
        let b = u8::from_str_radix(&hex[5..7], 16).ok()?;
        Some(Color::Rgb(r, g, b))
    } else {
        None
    }
}

fn extract_color(json: &str, key: &str) -> Option<Color> {
    let search_key = format!("\"{}\": \"#", key);
    let start = json.find(&search_key)? + search_key.len() - 1;
    let end = start + 7;
    if end <= json.len() {
        hex_to_rgb(&json[start..end])
    } else {
        None
    }
}

fn load_pywal_theme() -> Option<(AppTheme, SystemTime)> {
    let home = std::env::var("HOME").ok()?;
    let wal_path = PathBuf::from(home).join(".cache/wal/colors.json");

    let metadata = fs::metadata(&wal_path).ok()?;
    let mtime = metadata.modified().ok()?;

    let content = fs::read_to_string(&wal_path).ok()?;

    let background = Color::Reset;
    let foreground = extract_color(&content, "foreground").unwrap_or(Color::White);
    let primary = extract_color(&content, "color2").unwrap_or(Color::Cyan);
    let accent = extract_color(&content, "color6").unwrap_or(Color::Yellow);

    Some((
        AppTheme {
            background,
            foreground,
            primary,
            accent,
        },
        mtime,
    ))
}

struct AppState {
    input_mode: bool,
    input_text: String,
    search_results: Vec<SongResult>,
    active_list: ActiveList,

    needs_list_rebuild: bool,
    cached_list_width: usize,
    cached_list_text: Vec<String>,

    status_msg: String,
    config: AppConfig,
    list_state: ListState,
    mpv: Mpv,
    saved_state: SavedState,
    liked_songs: Vec<SongResult>,
    liked_loaded: bool,
    liked_last_used: Instant,
    liked_ids: HashSet<String>,
    picker: Picker,
    client: Arc<MusicClient>,
    http_client: Arc<reqwest::Client>,
    current_track_id: Option<String>,
    playing_art: Option<StatefulProtocol>,
    preview_art: Option<StatefulProtocol>,
    playing_task: Option<JoinHandle<()>>,
    preview_task: Option<JoinHandle<()>>,
    search_task: Option<JoinHandle<()>>,
    last_nav_time: Option<Instant>,
    preview_target_id: Option<String>,
    preview_requested: bool,
    playback_position: f64,
    playback_duration: f64,
    playback_state: PlaybackState,
    repeating: bool,
    // Mirrors YT Music's own "Up next" list: populated in the order YT's
    // watch-queue returns, consumed from the front as tracks play, and
    // topped up (not replaced) while we're just following it. Only
    // replaced outright on a deliberate jump to a new context.
    upcoming_queue: VecDeque<SongResult>,
    play_history: Arc<HashSet<Arc<str>>>,
    play_history_queue: VecDeque<Arc<str>>,
    previous_tracks: Vec<SongResult>,
    rec_task: Option<JoinHandle<()>>,
    // Artists the user visibly rejected (skipped within seconds of the
    // track starting), most recent at back. Hard exclude in
    // filter_preserve_order — a real dislike signal YT's own queue has no
    // way to know about, so it's the one thing we still filter for
    // ourselves. Cap 20 so it fades out rather than blacklisting forever.
    disliked_artists: VecDeque<Arc<str>>,
    theme: AppTheme,
    wal_mtime: Option<SystemTime>,
    /// Whether the header may use the U+E900 custom glyph (font was already
    /// installed before this run) or must use the ASCII fallback.
    logo_glyph: bool,
    last_theme_check: Instant,
    preview_gen: Arc<AtomicU64>,
    playing_gen: Arc<AtomicU64>,
    pending_auto_advance: bool,
    retry_count: u8,
    load_start_time: Option<Instant>,
    /// Resolved direct-audio URLs, keyed by track id. A hit means we can
    /// hand mpv a URL it can open in well under a second instead of paying
    /// for another yt-dlp round trip (or, before, a watch URL mpv has to
    /// extract all over again).
    stream_cache: HashMap<String, CachedStream>,
    resolve_task: Option<JoinHandle<()>>,
    /// Whether yt-dlp is on PATH. Never changes during a run; without it we
    /// fall back to handing mpv the watch URL and letting its ytdl hook try.
    ytdlp_available: bool,
    /// Track id a background prefetch is currently resolving for, so the same
    /// next track isn't resolved twice in parallel.
    prefetch_id: Option<String>,
    // Set on any discontinuous position change (seek, track change, stop)
    // so the next sync_mpris call emits MPRIS Seeked, telling clients that
    // interpolate Position locally (lyrics widgets, playerctl, etc.) to
    // resync immediately instead of drifting.
    mpris_seek_pending: bool,
}

impl AppState {
    fn active_results(&self) -> &[SongResult] {
        match self.active_list {
            ActiveList::Search => &self.search_results,
            ActiveList::Liked => &self.liked_songs,
        }
    }

    fn clamp_selection(&mut self) {
        let len = self.active_results().len();
        if len == 0 {
            self.list_state.select(None);
        } else if let Some(i) = self.list_state.selected() {
            if i >= len {
                self.list_state.select(Some(len - 1));
            }
        } else {
            self.list_state.select(Some(0));
        }
    }

    fn clear_preview(&mut self) {
        let mut dropped_memory = false;

        if let Some(task) = self.preview_task.take() {
            task.abort();
            dropped_memory = true;
        }
        
        if self.preview_art.take().is_some() {
            dropped_memory = true;
        }

        self.last_nav_time = None;
        self.preview_target_id = None;
        self.preview_requested = false;
        self.preview_gen.fetch_add(1, Ordering::Relaxed);

        if dropped_memory {
            trim_memory();
        }
    }

    fn update_selection_and_preview(&mut self) {
        let new_target_id = self
            .list_state
            .selected()
            .and_then(|i| self.active_results().get(i))
            .map(|t| t.id.clone());

        if self.preview_target_id != new_target_id {
            self.preview_target_id = new_target_id;
            self.preview_requested = false;
            self.preview_gen.fetch_add(1, Ordering::Relaxed);
            
            let mut dropped_memory = false;
            if let Some(task) = self.preview_task.take() {
                task.abort();
                dropped_memory = true;
            }
            if self.preview_art.take().is_some() {
                dropped_memory = true;
            }
            
            if dropped_memory {
                trim_memory();
            }
        }

        self.last_nav_time = Some(Instant::now());
    }
}

/// Opt-in playback log (`MEWSIC_DEBUG=1`), appended to the cache dir.
///
/// Playback failures are intermittent and the status bar forgets them the
/// moment the next message arrives, so a line per resolve / load / retry is
/// what makes "it failed again" actually diagnosable. Off by default so a
/// normal run writes nothing.
fn debug_log(msg: &str) {
    if std::env::var_os("MEWSIC_DEBUG").is_none() {
        return;
    }
    let Some(dir) = ProjectDirs::from("com", "mewsic", "mewsic_rs")
        .map(|d| d.cache_dir().to_path_buf())
    else {
        return;
    };
    let _ = fs::create_dir_all(&dir);
    let path = dir.join("playback.log");
    if let Ok(mut file) = fs::OpenOptions::new().create(true).append(true).open(&path) {
        use std::io::Write;
        let _ = writeln!(file, "{}", msg);
    }
}

fn load_config() -> AppConfig {
    if let Some(proj_dirs) = ProjectDirs::from("com", "mewsic", "mewsic_rs") {
        let config_dir = proj_dirs.config_dir();
        let config_file: PathBuf = config_dir.join("config.toml");

        if config_file.exists() {
            if let Ok(config_str) = fs::read_to_string(config_file) {
                if let Ok(config) = toml::from_str(&config_str) {
                    return config;
                }
            }
        } else {
            let _ = fs::create_dir_all(config_dir);
            let default_config = AppConfig::default();
            if let Ok(toml_str) = toml::to_string_pretty(&default_config) {
                let _ = fs::write(config_file, toml_str);
            }
        }
    }
    AppConfig::default()
}

fn state_file_path() -> Option<PathBuf> {
    ProjectDirs::from("com", "mewsic", "mewsic_rs")
        .map(|proj_dirs| proj_dirs.data_local_dir().join("state.toml"))
}

fn liked_file_path() -> Option<PathBuf> {
    ProjectDirs::from("com", "mewsic", "mewsic_rs")
        .map(|proj_dirs| proj_dirs.data_local_dir().join("liked.json"))
}

fn load_saved_state() -> SavedState {
    if let Some(path) = state_file_path() {
        if path.exists() {
            if let Ok(content) = fs::read_to_string(&path) {
                if let Ok(state) = toml::from_str(&content) {
                    return state;
                }
            }
        }
    }
    SavedState::default()
}

fn load_liked_songs() -> Vec<SongResult> {
    if let Some(path) = liked_file_path() {
        if path.exists() {
            if let Ok(content) = fs::read_to_string(&path) {
                if let Ok(songs) = serde_json::from_str(&content) {
                    return songs;
                }
            }
        }
    }
    Vec::new()
}

fn save_state(state: &SavedState) {
    if let Some(path) = state_file_path() {
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        if let Ok(content) = toml::to_string_pretty(state) {
            let _ = fs::write(path, content);
        }
    }
}

fn save_liked_songs(songs: &[SongResult]) {
    if let Some(path) = liked_file_path() {
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        if let Ok(content) = serde_json::to_string_pretty(songs) {
            let _ = fs::write(path, content);
        }
    }
}

fn process_artwork(mut img: DynamicImage) -> DynamicImage {
    let w = img.width();
    let h = img.height();

    if w != h {
        let art_dim = if (w * 3).abs_diff(h * 4) <= 10 {
            w * 9 / 16
        } else if (w * 9).abs_diff(h * 16) <= 10 {
            h
        } else {
            w.min(h)
        };

        let x = (w - art_dim) / 2;
        let y = (h - art_dim) / 2;
        img = img.crop_imm(x, y, art_dim, art_dim);
    }

    img.resize_exact(256, 256, image::imageops::FilterType::Triangle)
}

fn fetch_playing_art(
    client: Arc<reqwest::Client>,
    track_id: String,
    url: String,
    tx: mpsc::Sender<AppEvent>,
    gen_tracker: Arc<AtomicU64>,
    my_gen: u64,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        if gen_tracker.load(Ordering::Relaxed) != my_gen {
            return;
        }

        if let Ok(resp) = client.get(&url).send().await {
            if gen_tracker.load(Ordering::Relaxed) != my_gen {
                return;
            }

            if let Ok(bytes) = resp.bytes().await {
                if gen_tracker.load(Ordering::Relaxed) != my_gen {
                    return;
                }

                let gen_clone = gen_tracker.clone();
                let result = tokio::task::spawn_blocking(move || {
                    if gen_clone.load(Ordering::Relaxed) != my_gen {
                        return None;
                    }
                    let img = image::load_from_memory(&bytes).ok()?;
                    if gen_clone.load(Ordering::Relaxed) != my_gen {
                        return None;
                    }
                    Some(process_artwork(img))
                })
                .await;

                if let Ok(Some(processed)) = result {
                    if gen_tracker.load(Ordering::Relaxed) == my_gen {
                        let _ = tx
                            .send(AppEvent::PlayingArtLoaded(track_id, processed))
                            .await;
                    }
                }
            }
        }
    })
}

fn fetch_preview_art(
    client: Arc<reqwest::Client>,
    track_id: String,
    url: String,
    tx: mpsc::Sender<AppEvent>,
    gen_tracker: Arc<AtomicU64>,
    my_gen: u64,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        if gen_tracker.load(Ordering::Relaxed) != my_gen {
            return;
        }

        if let Ok(resp) = client.get(&url).send().await {
            if gen_tracker.load(Ordering::Relaxed) != my_gen {
                return;
            }

            if let Ok(bytes) = resp.bytes().await {
                if gen_tracker.load(Ordering::Relaxed) != my_gen {
                    return;
                }

                let gen_clone = gen_tracker.clone();
                let result = tokio::task::spawn_blocking(move || {
                    if gen_clone.load(Ordering::Relaxed) != my_gen {
                        return None;
                    }
                    let img = image::load_from_memory(&bytes).ok()?;
                    if gen_clone.load(Ordering::Relaxed) != my_gen {
                        return None;
                    }
                    Some(process_artwork(img))
                })
                .await;

                if let Ok(Some(processed)) = result {
                    if gen_tracker.load(Ordering::Relaxed) == my_gen {
                        let _ = tx
                            .send(AppEvent::PreviewArtLoaded(track_id, processed))
                            .await;
                    }
                }
            }
        }
    })
}

/// Fetches up to `cap` watch-queue items for one seed track and converts them
/// straight to `SongResult`. Pure, allocates nothing beyond the returned Vec
/// (freed as soon as the caller is done merging), same cost as the original
/// single-seed fetch.
async fn fetch_recs_for_seed(client: &MusicClient, seed_id: &str, cap: usize) -> Vec<SongResult> {
    let mut out = Vec::new();
    if let Ok(queue) = client.fetch_watch_queue(seed_id).await {
        for item in queue {
            if out.len() >= cap {
                break;
            }
            let vid = item.video_id;
            let artwork_url = item
                .thumbnails
                .into_iter()
                .max_by_key(|t| t.width)
                .map(|t| {
                    let mut url = t.url;
                    if url.contains("ggpht.com") || url.contains("googleusercontent.com") {
                        if let Some(idx) = url.find('=') {
                            url.truncate(idx);
                        }
                        url.push_str("=w400-h400-l90-rj");
                    }
                    url
                });
            out.push(SongResult {
                title: item.title,
                artist: item.artists.name,
                id: vid,
                artwork_url,
            });
        }
    }
    out
}

/// Filters a fetched watch-queue down to what's actually new, preserving
/// YT Music's own ordering — we're not reshuffling or re-ranking its
/// results, just removing what we already know shouldn't play: songs
/// already heard (`history`), songs already sitting further down our own
/// queue (`already_queued`, so an extend-fetch can't duplicate an item),
/// and artists the user visibly skipped away from (`disliked_artists`,
/// hard exclude — a real dislike signal that YT's own queue has no way to
/// know about). Everything else stays in the exact order YT returned it.
fn filter_preserve_order(
    tracks: Vec<SongResult>,
    history: &HashSet<Arc<str>>,
    disliked_artists: &VecDeque<Arc<str>>,
    already_queued: &VecDeque<SongResult>,
    limit: usize,
) -> Vec<SongResult> {
    let mut seen: HashSet<String> = HashSet::with_capacity(limit.min(tracks.len()));
    let mut out: Vec<SongResult> = Vec::with_capacity(limit.min(tracks.len()));

    for item in tracks {
        if out.len() >= limit {
            break;
        }
        if history.contains(item.id.as_str()) || seen.contains(item.id.as_str()) {
            continue;
        }
        if already_queued.iter().any(|q| q.id == item.id) {
            continue;
        }
        if disliked_artists
            .iter()
            .any(|a| a.as_ref() == item.artist.as_str())
        {
            continue;
        }
        seen.insert(item.id.clone());
        out.push(item);
    }

    out
}

// ============================================================================
// Stream URL resolution.
//
// Playback used to hand mpv the bare watch URL and let its ytdl_hook shell
// out to yt-dlp. Two things wrong with that:
//   * it is slow. mpv's hook waits 3s for the stream to "become available"
//     before it even invokes yt-dlp, and yt-dlp itself needs ~4-5s, so a
//     track took ~10s to open — right on top of the 10s load timeout the UI
//     enforced. Healthy tracks were declared failed and skipped.
//   * the extraction client was whatever yt-dlp picked, with no fallback of
//     our own. Pinning one (player_client=android) is a dead end: YouTube
//     periodically stops serving audio formats to any given client, which
//     is exactly the "Requested format is not available" failure that pin
//     produced.
//
// So resolve here instead: ask yt-dlp for the direct audio URL, walking a
// list of player clients (default first, since yt-dlp's own rotation tracks
// YouTube's changes, the rest as escape hatches), cache the signed URL, and
// give mpv the resolved URL directly. mpv then opens in well under a second.
// ============================================================================

/// Player clients to try, in order. `default` means "don't pass
/// extractor-args at all" and lets yt-dlp use its own rotation. Only clients
/// that actually serve audio formats belong here: pinning `android`, `ios`,
/// `tv` or `web_safari` currently fails with "Requested format is not
/// available", and retries that rotated onto those clients turned a single
/// transient failure into a guaranteed dead end. `mweb` is the one pinned
/// client that still works.
const YTDL_PLAYER_CLIENTS: &[&str] = &["default", "mweb"];

/// Cap on a single yt-dlp extraction attempt.
const YTDL_ATTEMPT_TIMEOUT_SECS: u64 = 20;

/// Total extraction+validation attempts one resolution may make before
/// giving up. Normally the first attempt succeeds immediately; the extras
/// cover a transient YouTube/network hiccup.
const YTDL_MAX_RESOLVE_ATTEMPTS: usize = 3;

/// googlevideo URLs are signed with an expiry hours away, so a 30 min cache
/// is comfortably inside it and makes replays / "back" free.
const STREAM_URL_TTL: Duration = Duration::from_secs(30 * 60);
const STREAM_CACHE_CAP: usize = 32;

/// How long to poll a freshly extracted googlevideo URL before declaring it
/// unusable. The 403 warm-up window is ~1-2s, so this leaves plenty of room
/// while still failing over to a fresh extraction reasonably quickly.
const STREAM_READY_TIMEOUT_SECS: u64 = 8;

#[derive(Clone)]
struct CachedStream {
    url: String,
    fetched_at: Instant,
}

/// Errors no other player client can fix — the video itself is gone or
/// restricted. Walking the rest of the client list would just burn ~25s.
fn is_permanent_extract_error(msg: &str) -> bool {
    let m = msg.to_ascii_lowercase();
    [
        "video unavailable",
        "private video",
        "has been removed",
        "confirm your age",
        "must sign in",
        "members-only",
        "copyright",
    ]
    .iter()
    .any(|needle| m.contains(needle))
}

/// One yt-dlp extraction attempt, pinned to a single player client.
///
/// NOTE: use `-g` (get-url) and never `--print "%(url)s"`. `--print` implies
/// `--simulate`, which hands back the *untransformed* URL: the throttling
/// nonce (`n=`) is left unsolved and googlevideo answers that with HTTP 403 —
/// the exact reason every track failed even though extraction "succeeded".
/// `-g` goes through the same path a real download does, so the URL it
/// prints is the one that actually plays.
async fn ytdlp_extract(track_id: &str, client: &str) -> Result<String, String> {
    let mut cmd = tokio::process::Command::new("yt-dlp");
    cmd.arg("--no-playlist")
        .arg("--no-warnings")
        .arg("--no-progress")
        .arg("-f")
        .arg("bestaudio/best")
        .arg("-g");
    if client != "default" {
        cmd.arg("--extractor-args")
            .arg(format!("youtube:player_client={}", client));
    }
    cmd.arg(format!("https://www.youtube.com/watch?v={}", track_id));

    let out = match tokio::time::timeout(
        Duration::from_secs(YTDL_ATTEMPT_TIMEOUT_SECS),
        cmd.output(),
    )
    .await
    {
        Ok(Ok(out)) => out,
        Ok(Err(e)) => return Err(format!("yt-dlp could not be started: {}", e)),
        Err(_) => {
            return Err(format!(
                "yt-dlp timed out after {}s",
                YTDL_ATTEMPT_TIMEOUT_SECS
            ))
        }
    };

    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let msg = stderr
            .lines()
            .find(|l| l.starts_with("ERROR"))
            .unwrap_or("yt-dlp failed with no error message")
            .trim()
            .to_string();
        return Err(msg);
    }

    let stdout = String::from_utf8_lossy(&out.stdout);
    // `-g` prints one URL per selected stream. `bestaudio/best` picks a
    // single audio format, so normally there is exactly one line; if a muxed
    // format were selected the audio URL is the one we want, and it is the
    // last line either way.
    let url = stdout
        .lines()
        .filter(|l| !l.trim().is_empty())
        .last()
        .unwrap_or("")
        .trim()
        .to_string();
    if !url.starts_with("http") {
        return Err(String::from("yt-dlp returned no audio URL"));
    }
    Ok(url)
}

fn stream_http_client() -> &'static reqwest::Client {
    static CLIENT: std::sync::OnceLock<reqwest::Client> = std::sync::OnceLock::new();
    CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .timeout(Duration::from_secs(5))
            .connect_timeout(Duration::from_secs(4))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new())
    })
}

/// Freshly extracted googlevideo URLs are not immediately usable: for the
/// first ~1-2 seconds YouTube's CDN answers them with HTTP 403, and then
/// starts serving 206. mpv gives up on the first 403, which is why tracks
/// resolved "successfully" and then failed to load.
///
/// Probe the URL with a 2-byte Range request until it returns a 2xx. This
/// both confirms the URL is playable and warms the edge so mpv's real
/// request succeeds first try.
async fn wait_for_stream_ready(client: &reqwest::Client, url: &str) -> Result<(), String> {
    let deadline = Instant::now() + Duration::from_secs(STREAM_READY_TIMEOUT_SECS);
    let mut delay_ms = 200u64;

    loop {
        let failure = match client
            .get(url)
            .header(reqwest::header::RANGE, "bytes=0-1")
            .send()
            .await
        {
            Ok(resp) => {
                let status = resp.status();
                if status.is_success() {
                    // Drain the tiny 2-byte range body so the connection can
                    // return to the pool cleanly.
                    let _ = resp.bytes().await;
                    return Ok(());
                }
                format!("HTTP {}", status.as_u16())
            }
            Err(e) => format!("request failed: {}", e),
        };

        if Instant::now() >= deadline {
            return Err(format!(
                "stream URL not ready after {}s ({})",
                STREAM_READY_TIMEOUT_SECS, failure
            ));
        }
        tokio::time::sleep(Duration::from_millis(delay_ms)).await;
        delay_ms = (delay_ms * 3 / 2).min(1000);
    }
}

/// Resolves a track to a verified, immediately playable direct audio URL.
///
/// Tries `default` first (yt-dlp's own maintained client rotation), then
/// falls back to `mweb` if extraction fails. A freshly extracted URL is
/// probed until the googlevideo 403 warm-up window clears; only URLs that
/// actually answer 2xx are handed to mpv.
async fn resolve_stream_url(track_id: &str) -> Result<String, String> {
    let http = stream_http_client();
    let mut last_err = String::from("no player client succeeded");

    for attempt in 0..YTDL_MAX_RESOLVE_ATTEMPTS {
        let client = YTDL_PLAYER_CLIENTS[attempt % YTDL_PLAYER_CLIENTS.len()];
        match ytdlp_extract(track_id, client).await {
            Ok(found) => match wait_for_stream_ready(http, &found).await {
                Ok(()) => return Ok(found),
                Err(e) => last_err = format!("{} (client {})", e, client),
            },
            Err(e) => {
                if is_permanent_extract_error(&e) {
                    return Err(e);
                }
                last_err = format!("{} (client {})", e, client);
            }
        }
        if attempt + 1 < YTDL_MAX_RESOLVE_ATTEMPTS {
            tokio::time::sleep(Duration::from_millis(400)).await;
        }
    }
    Err(last_err)
}

impl AppState {
    /// A still-valid resolved URL for `track_id`, if we have one.
    fn cached_stream(&mut self, track_id: &str) -> Option<CachedStream> {
        let fresh = match self.stream_cache.get(track_id) {
            Some(entry) if entry.fetched_at.elapsed() < STREAM_URL_TTL => true,
            Some(_) => false,
            None => return None,
        };
        if !fresh {
            self.stream_cache.remove(track_id);
            return None;
        }
        self.stream_cache.get(track_id).cloned()
    }

    fn remember_stream(&mut self, track_id: &str, url: String) {
        if self.stream_cache.len() >= STREAM_CACHE_CAP && !self.stream_cache.contains_key(track_id)
        {
            if let Some(oldest) = self
                .stream_cache
                .iter()
                .min_by_key(|(_, v)| v.fetched_at)
                .map(|(k, _)| k.clone())
            {
                self.stream_cache.remove(&oldest);
            }
        }
        self.stream_cache.insert(
            track_id.to_string(),
            CachedStream {
                url,
                fetched_at: Instant::now(),
            },
        );
    }
}

/// Hands mpv a resolved URL. Restarts the load timeout from here, so the
/// budget covers mpv actually opening the stream rather than the whole
/// resolution round trip.
fn load_stream_url(state: &mut AppState, url: &str) {
    state.playback_state = PlaybackState::Loading;
    state.load_start_time = Some(Instant::now());
    debug_log(&format!(
        "load_stream_url host={}",
        url.split('/').nth(2).unwrap_or("?")
    ));
    if let Err(e) = state.mpv.command("loadfile", &[url, "replace"]) {
        debug_log(&format!("loadfile command failed: {}", e));
        state.status_msg = format!("[PLAYBACK] Playback failed: {}", e);
        state.playback_state = PlaybackState::Failed;
    }
}

/// Kicks off a background resolution for `track_id`.
fn spawn_stream_resolution(
    state: &mut AppState,
    track_id: String,
    tx: mpsc::Sender<AppEvent>,
) {
    if let Some(task) = state.resolve_task.take() {
        task.abort();
    }
    // Resolution has its own per-attempt timeouts; don't let the mpv load
    // timeout fire while yt-dlp is still working and race a duplicate retry.
    state.load_start_time = None;
    state.resolve_task = Some(tokio::spawn(async move {
        let result = resolve_stream_url(&track_id).await;
        match &result {
            Ok(_) => debug_log(&format!("resolve ok id={}", track_id)),
            Err(e) => debug_log(&format!("resolve FAILED id={}: {}", track_id, e)),
        }
        let _ = tx.send(AppEvent::StreamResolved(track_id, result)).await;
    }));
}

/// Warms the URL for the head of the up-next queue in the background, so the
/// next skip or auto-advance is instant instead of another ~5s resolve.
/// Fired whenever a track starts and whenever the queue is (re)filled, since
/// a cache-hit start never gets a `StreamResolved` of its own to hook into.
fn prefetch_next_track(state: &mut AppState, tx: mpsc::Sender<AppEvent>) {
    if !state.ytdlp_available {
        return;
    }
    let Some(next) = state.upcoming_queue.front() else {
        return;
    };
    let next_id = next.id.clone();
    if state.stream_cache.contains_key(&next_id)
        || state.prefetch_id.as_deref() == Some(next_id.as_str())
    {
        return;
    }
    state.prefetch_id = Some(next_id.clone());
    tokio::spawn(async move {
        let resolved = resolve_stream_url(&next_id).await;
        let _ = tx.send(AppEvent::StreamResolved(next_id, resolved)).await;
    });
}

/// One retry of whatever track we last asked mpv to play: drop any cached
/// URL (the attempt that just failed makes it untrustworthy) and resolve
/// again, advancing through the client list so the retry doesn't repeat the
/// client that just failed. Without yt-dlp we fall back to reloading the
/// watch URL and letting mpv's ytdl hook try again.
fn retry_current_track(state: &mut AppState, tx: mpsc::Sender<AppEvent>) {
    let Some(track) = state.saved_state.last_track.as_ref() else {
        return;
    };
    let track_id = track.id.clone();
    debug_log(&format!(
        "retry id={} attempt={}",
        track_id, state.retry_count
    ));
    state.stream_cache.remove(&track_id);
    state.playback_state = PlaybackState::Loading;
    if state.ytdlp_available {
        spawn_stream_resolution(state, track_id, tx);
    } else {
        state.load_start_time = Some(Instant::now());
        let url = format!("https://www.youtube.com/watch?v={}", track_id);
        let _ = state.mpv.command("loadfile", &[&url, "replace"]);
    }
}

fn execute_play(
    state: &mut AppState,
    track: SongResult,
    tx: mpsc::Sender<AppEvent>,
    is_back: bool,
    start_paused: bool,
    // true: this is a deliberate jump to a new context (manual pick, replay,
    // going back) — wipe the up-next queue and reseed it from scratch, the
    // same way YT Music replaces its whole "Up next" list when you click a
    // different song. false: this track came from advancing through our
    // own queue (skip/auto-advance) — leave the rest of the queue alone and
    // only top it up once it's running low, the way YT just keeps playing
    // down its existing radio list until you interrupt it.
    reseed_queue: bool,
) {
    state.pending_auto_advance = false;
    let mut reused_art = None;
    if let Some(target_id) = &state.preview_target_id {
        if target_id == &track.id {
            reused_art = state.preview_art.take();
        }
    }

    state.clear_preview();

    if !is_back {
        if let Some(curr) = state.saved_state.last_track.clone() {
            state.previous_tracks.push(curr);
            if state.previous_tracks.len() > 50 {
                state.previous_tracks.remove(0);
            }
        }
    }

    // Arc<str> ids: one allocation shared (by refcount) between the queue
    // and the set, instead of a separate String copy in each. Membership
    // is checked by &str so replays of an already-known track never
    // allocate at all. Arc::make_mut only deep-copies the HashSet itself
    // (cheap: just refcounted pointers, no string data) and only if a
    // rec_task from a previous track is still holding a snapshot.
    if !state.play_history.contains(track.id.as_str()) {
        let id_arc: Arc<str> = Arc::from(track.id.as_str());
        if state.play_history_queue.len() == 500 {
            if let Some(old_id) = state.play_history_queue.pop_front() {
                Arc::make_mut(&mut state.play_history).remove(&old_id);
                state.saved_state.play_history.pop_front();
            }
        }
        state.play_history_queue.push_back(id_arc.clone());
        Arc::make_mut(&mut state.play_history).insert(id_arc);
        state.saved_state.play_history.push_back(track.id.clone());
    }

    state.status_msg = format!("[PLAYBACK] Requested: {} | id={}", track.title, track.id);

    state.playback_state = PlaybackState::Loading;
    state.retry_count = 0;
    state.load_start_time = None;

    // Resolve first, then hand mpv a direct audio URL. A cache hit (this
    // track was played or prefetched recently) skips the yt-dlp round trip
    // entirely; otherwise resolution happens in the background and the
    // main loop loads the track when StreamResolved lands. `load_stream_url`
    // starts the mpv load timeout once a verified URL is actually handed over.
    let playback_started = if state.ytdlp_available {
        match state.cached_stream(&track.id) {
            Some(cached) => {
                load_stream_url(state, &cached.url);
                state.playback_state != PlaybackState::Failed
            }
            None => {
                spawn_stream_resolution(state, track.id.clone(), tx.clone());
                state.status_msg = format!("[PLAYBACK] Resolving stream: {}", track.title);
                true
            }
        }
    } else {
        // No yt-dlp on PATH: fall back to giving mpv the watch URL and
        // letting its own ytdl hook try, which is the old behaviour.
        state.load_start_time = Some(Instant::now());
        let url = format!("https://www.youtube.com/watch?v={}", track.id);
        if let Err(e) = state.mpv.command("loadfile", &[&url, "replace"]) {
            state.status_msg = format!("[PLAYBACK] Playback failed: {}", e);
            state.playback_state = PlaybackState::Failed;
            false
        } else {
            true
        }
    };

    if playback_started {
        let _ = state.mpv.set_property("pause", start_paused);
        state.saved_state.last_track = Some(track.clone());
        save_state(&state.saved_state);

        // New track = position 0 immediately. Without this the old track's
        // stale playback_position sticks around (mpv hasn't reported the
        // new file's time-pos yet) and gets published over MPRIS paired
        // with the NEW title/artist for up to 1s — exactly the kind of
        // mismatch that throws off a lyrics-sync widget.
        state.playback_position = 0.0;
        state.playback_duration = 0.0;
        state.mpris_seek_pending = true;

        let mut dropped_memory = false;
        
        if let Some(task) = state.playing_task.take() {
            task.abort();
            dropped_memory = true;
        }
        if let Some(task) = state.rec_task.take() {
            task.abort();
            dropped_memory = true;
        }
        if state.playing_art.take().is_some() {
            dropped_memory = true;
        }
        
        if dropped_memory {
            trim_memory();
        }

        if reseed_queue {
            // Deliberate jump to a new context: the old queue belonged to
            // whatever we were playing before and doesn't apply anymore.
            state.upcoming_queue.clear();
        }
        state.current_track_id = Some(track.id.clone());

        state.playing_gen.fetch_add(1, Ordering::Relaxed);
        let my_gen = state.playing_gen.load(Ordering::Relaxed);

        if let Some(protocol) = reused_art {
            state.playing_art = Some(protocol);
        } else if let Some(art_url) = &track.artwork_url {
            state.playing_task = Some(fetch_playing_art(
                state.http_client.clone(),
                track.id.clone(),
                art_url.clone(),
                tx.clone(),
                state.playing_gen.clone(),
                my_gen,
            ));
        }

        let limit = state.config.recommendation_limit;
        // Only actually go fetch if we're reseeding (new context, need a
        // fresh list right away) or the existing queue is running low
        // enough that it needs topping up. Otherwise we're mid-way through
        // a queue YT already gave us — nothing to do, just keep playing
        // down it, exactly like YT Music does until you interrupt it.
        let needs_fetch = reseed_queue || state.upcoming_queue.len() < QUEUE_REFILL_THRESHOLD;
        if limit > 0 && needs_fetch {
            let client_clone = state.client.clone();
            // Arc::clone: bumps a refcount, doesn't copy the HashSet or any
            // of its strings. The rec task reads through the same backing
            // memory state holds; nothing is duplicated for the async move.
            let history_clone = state.play_history.clone();
            let disliked_artists_clone = state.disliked_artists.clone();
            // Snapshot of what's still queued, so an extend-fetch can't
            // hand back something already waiting later in the queue.
            // Empty on a reseed (queue was just cleared above), so this is
            // correct in both cases without a branch.
            let already_queued_clone = state.upcoming_queue.clone();
            let tx_rec = tx.clone();
            let source_track_id = track.id.clone();
            let replace = reseed_queue;

            state.rec_task = Some(tokio::spawn(async move {
                // Straight from YT Music's own watch-queue for this track,
                // in its own order — this *is* "copy YouTube's
                // recommendation engine". We only filter afterward, we
                // never re-rank it ourselves. Small buffer over `limit` to
                // absorb whatever the filter below removes.
                let fetched =
                    fetch_recs_for_seed(&client_clone, &source_track_id, limit + 6).await;
                let mut recs = filter_preserve_order(
                    fetched,
                    &history_clone,
                    &disliked_artists_clone,
                    &already_queued_clone,
                    limit,
                );

                // Autoplay must not starve: if everything got filtered out
                // (e.g. this seed's whole watch queue is already in
                // history), re-fetch ignoring history/queue-dedup so
                // there's always something to play next, even if it's a
                // repeat. Disliked artists stay hard-excluded even here —
                // better a repeat than another track from an artist the
                // user just skipped.
                if recs.is_empty() {
                    let fallback =
                        fetch_recs_for_seed(&client_clone, &source_track_id, limit).await;
                    recs = filter_preserve_order(
                        fallback,
                        &HashSet::<Arc<str>>::new(),
                        &disliked_artists_clone,
                        &VecDeque::<SongResult>::new(),
                        limit,
                    );
                }

                let _ = tx_rec
                    .send(AppEvent::RecommendationsLoaded(source_track_id, recs, replace))
                    .await;
            }));
        }

        // A cache-hit start gets no `StreamResolved` of its own, so warm the
        // next track from here as well (no-op when the queue is still empty —
        // the RecommendationsLoaded handler picks it up then).
        prefetch_next_track(state, tx);
    }
}

fn refresh_playback_position(state: &mut AppState) {
    state.playback_position = state.mpv.get_property::<f64>("time-pos").unwrap_or(0.0);
    state.playback_duration = state.mpv.get_property::<f64>("duration").unwrap_or(0.0);
}

// ============================================================================
// MPRIS (org.mpris.MediaPlayer2) support.
//
// Design goals, in line with the rest of this codebase:
//   - Zero extra threads/reactors: zbus is built with default-features = false
//     and only the "tokio" feature, so it piggybacks on the existing tokio
//     runtime instead of spinning up its own async-io executor thread.
//   - No polling: the main loop only touches D-Bus when `is_dirty` is already
//     true (i.e. something actually changed), and PropertiesChanged signals
//     are only emitted for fields that differ from the last emitted snapshot.
//   - The `Mpv`/`Picker`/etc. in `AppState` never cross into the D-Bus task;
//     only small owned/Copy data (`MprisSnapshot`) is shared, behind a plain
//     std::sync::Mutex that's only ever held for a few field assignments.
//   - Commands coming in from D-Bus (Play/Pause/Next/...) are pushed onto an
//     unbounded mpsc channel and drained from the main loop, exactly like the
//     existing `AppEvent` channel, so all actual mpv/state mutation still
//     happens on the single main-loop thread.
// ============================================================================

const MPRIS_PATH: &str = "/org/mpris/MediaPlayer2";
const MPRIS_BUS_NAME: &str = "org.mpris.MediaPlayer2.mewsic_rs";

/// Commands issued by MPRIS clients (media keys, shell widgets, playerctl, etc.)
/// that need to be applied to the real `AppState` on the main thread.
enum MprisCommand {
    Play,
    Pause,
    PlayPause,
    Stop,
    Next,
    Previous,
    Seek(i64),         // relative offset, microseconds
    SetPosition(i64),  // absolute position, microseconds
    SetVolume(f64),    // 0.0 - 1.0
    SetRepeat(bool),
    Quit,
}

/// The data an MPRIS client can observe. Cheap to clone, holds no handles to
/// mpv/tasks/UI state - just enough to answer D-Bus property reads.
#[derive(Clone)]
struct MprisSnapshot {
    status: &'static str, // "Playing" | "Paused" | "Stopped"
    can_go_next: bool,
    can_go_previous: bool,
    title: String,
    artist: String,
    track_id: String,
    art_url: Option<String>,
    length_us: i64,
    position_us: i64,
    // Wall-clock instant `position_us` was sampled at. Lets `position()`
    // extrapolate real current position between ticks instead of returning
    // a value up to 1s stale — no extra mpv polling needed for it.
    sampled_at: Instant,
    volume: f64,
    loop_status: &'static str, // "None" | "Track"
}

impl Default for MprisSnapshot {
    fn default() -> Self {
        Self {
            status: "Stopped",
            can_go_next: false,
            can_go_previous: false,
            title: String::new(),
            artist: String::new(),
            track_id: String::new(),
            art_url: None,
            length_us: 0,
            position_us: 0,
            sampled_at: Instant::now(),
            volume: 1.0,
            loop_status: "None",
        }
    }
}

/// The subset of `MprisSnapshot` that's worth diffing to decide whether to
/// emit `PropertiesChanged`. Position is deliberately excluded: per the MPRIS
/// spec, Position is not expected to be signaled and clients query it
/// directly, so signaling it every second would be pure wasted D-Bus traffic.
#[derive(Clone, PartialEq)]
struct MprisPublicFields {
    status: &'static str,
    can_go_next: bool,
    can_go_previous: bool,
    title: String,
    artist: String,
    track_id: String,
    art_url: Option<String>,
    length_us: i64,
    volume_milli: i64,
    loop_status: &'static str,
}

fn sanitize_object_path_segment(id: &str) -> String {
    let s: String = id
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    if s.is_empty() {
        "t".to_string()
    } else {
        s
    }
}

fn build_metadata(snap: &MprisSnapshot) -> HashMap<String, OwnedValue> {
    let mut map = HashMap::new();

    let track_path = if snap.track_id.is_empty() {
        "/org/mpris/MediaPlayer2/TrackList/NoTrack".to_string()
    } else {
        format!(
            "/com/mewsic/track/{}",
            sanitize_object_path_segment(&snap.track_id)
        )
    };
    if let Ok(op) = ObjectPath::try_from(track_path) {
        if let Ok(v) = OwnedValue::try_from(Value::from(op)) {
            map.insert("mpris:trackid".to_string(), v);
        }
    }

    if let Ok(v) = OwnedValue::try_from(Value::from(snap.length_us)) {
        map.insert("mpris:length".to_string(), v);
    }

    if let Some(art) = &snap.art_url {
        if let Ok(v) = OwnedValue::try_from(Value::from(art.clone())) {
            map.insert("mpris:artUrl".to_string(), v);
        }
    }

    if let Ok(v) = OwnedValue::try_from(Value::from(snap.title.clone())) {
        map.insert("xesam:title".to_string(), v);
    }

    if let Ok(v) = OwnedValue::try_from(Value::from(vec![snap.artist.clone()])) {
        map.insert("xesam:artist".to_string(), v);
    }

    map
}

/// org.mpris.MediaPlayer2 (the "root" interface).
struct MprisRoot {
    cmd_tx: mpsc::UnboundedSender<MprisCommand>,
}

#[interface(name = "org.mpris.MediaPlayer2")]
impl MprisRoot {
    #[zbus(property)]
    fn identity(&self) -> String {
        "Mewsic".to_string()
    }

    #[zbus(property)]
    fn desktop_entry(&self) -> String {
        String::new()
    }

    #[zbus(property)]
    fn can_quit(&self) -> bool {
        true
    }

    #[zbus(property)]
    fn can_raise(&self) -> bool {
        false
    }

    #[zbus(property)]
    fn has_track_list(&self) -> bool {
        false
    }

    #[zbus(property)]
    fn supported_uri_schemes(&self) -> Vec<String> {
        Vec::new()
    }

    #[zbus(property)]
    fn supported_mime_types(&self) -> Vec<String> {
        Vec::new()
    }

    fn quit(&self) {
        let _ = self.cmd_tx.send(MprisCommand::Quit);
    }

    fn raise(&self) {
        // No GUI to raise (TUI app, CanRaise = false), so this is a no-op.
    }
}

/// org.mpris.MediaPlayer2.Player.
struct MprisPlayer {
    snapshot: Arc<StdMutex<MprisSnapshot>>,
    cmd_tx: mpsc::UnboundedSender<MprisCommand>,
}

#[interface(name = "org.mpris.MediaPlayer2.Player")]
impl MprisPlayer {
    #[zbus(property)]
    fn playback_status(&self) -> String {
        self.snapshot.lock().unwrap().status.to_string()
    }

    #[zbus(property)]
    fn loop_status(&self) -> String {
        self.snapshot.lock().unwrap().loop_status.to_string()
    }

    #[zbus(property)]
    fn set_loop_status(&self, value: String) {
        let _ = self
            .cmd_tx
            .send(MprisCommand::SetRepeat(value == "Track"));
    }

    #[zbus(property)]
    fn rate(&self) -> f64 {
        1.0
    }

    #[zbus(property)]
    fn set_rate(&self, _value: f64) {
        // Playback rate control isn't wired into mpv here; treat as fixed 1.0.
    }

    #[zbus(property)]
    fn minimum_rate(&self) -> f64 {
        1.0
    }

    #[zbus(property)]
    fn maximum_rate(&self) -> f64 {
        1.0
    }

    #[zbus(property)]
    fn volume(&self) -> f64 {
        self.snapshot.lock().unwrap().volume
    }

    #[zbus(property)]
    fn set_volume(&self, value: f64) {
        let _ = self
            .cmd_tx
            .send(MprisCommand::SetVolume(value.clamp(0.0, 1.0)));
    }

    #[zbus(property)]
    fn position(&self) -> i64 {
        let snap = self.snapshot.lock().unwrap();
        if snap.status == "Playing" {
            let elapsed_us = snap.sampled_at.elapsed().as_micros() as i64;
            snap.position_us.saturating_add(elapsed_us)
        } else {
            snap.position_us
        }
    }

    #[zbus(property)]
    fn metadata(&self) -> HashMap<String, OwnedValue> {
        build_metadata(&self.snapshot.lock().unwrap())
    }

    #[zbus(property)]
    fn can_go_next(&self) -> bool {
        self.snapshot.lock().unwrap().can_go_next
    }

    #[zbus(property)]
    fn can_go_previous(&self) -> bool {
        self.snapshot.lock().unwrap().can_go_previous
    }

    #[zbus(property)]
    fn can_play(&self) -> bool {
        true
    }

    #[zbus(property)]
    fn can_pause(&self) -> bool {
        true
    }

    #[zbus(property)]
    fn can_seek(&self) -> bool {
        true
    }

    #[zbus(property)]
    fn can_control(&self) -> bool {
        true
    }

    fn next(&self) {
        let _ = self.cmd_tx.send(MprisCommand::Next);
    }

    fn previous(&self) {
        let _ = self.cmd_tx.send(MprisCommand::Previous);
    }

    fn pause(&self) {
        let _ = self.cmd_tx.send(MprisCommand::Pause);
    }

    fn play_pause(&self) {
        let _ = self.cmd_tx.send(MprisCommand::PlayPause);
    }

    fn stop(&self) {
        let _ = self.cmd_tx.send(MprisCommand::Stop);
    }

    fn play(&self) {
        let _ = self.cmd_tx.send(MprisCommand::Play);
    }

    fn seek(&self, offset: i64) {
        let _ = self.cmd_tx.send(MprisCommand::Seek(offset));
    }

    fn set_position(&self, _track_id: ObjectPath<'_>, position: i64) {
        let _ = self.cmd_tx.send(MprisCommand::SetPosition(position));
    }

    fn open_uri(&self, _uri: String) {
        // Not supported: this player only plays tracks resolved through
        // YT Music search/recommendations, not arbitrary URIs.
    }

    /// Per spec, emitted whenever position changes discontinuously (seek,
    /// track change, stop) so clients that interpolate Position locally
    /// resync instead of drifting until the next PropertiesChanged.
    #[zbus(signal)]
    async fn seeked(ctxt: &SignalContext<'_>, position: i64) -> zbus::Result<()>;
}

/// Connects to the session bus, publishes both MPRIS interfaces, and requests
/// the well-known MPRIS bus name. Returns `None` (never `Err`ing the whole
/// app) if no session bus is reachable, so MPRIS support degrades gracefully
/// on headless/minimal setups instead of preventing playback.
async fn setup_mpris(
    snapshot: Arc<StdMutex<MprisSnapshot>>,
    cmd_tx: mpsc::UnboundedSender<MprisCommand>,
) -> Option<Connection> {
    let root = MprisRoot {
        cmd_tx: cmd_tx.clone(),
    };
    let player = MprisPlayer { snapshot, cmd_tx };

    let connection = Connection::session().await.ok()?;
    connection.object_server().at(MPRIS_PATH, root).await.ok()?;
    connection
        .object_server()
        .at(MPRIS_PATH, player)
        .await
        .ok()?;
    connection.request_name(MPRIS_BUS_NAME).await.ok()?;

    Some(connection)
}

/// Pushes the current player state into the shared snapshot (always cheap:
/// a handful of field assignments behind a std Mutex) and, only when the
/// externally-visible fields actually changed since the last call, emits the
/// matching PropertiesChanged signals.
async fn sync_mpris(
    conn: &Connection,
    snapshot: &Arc<StdMutex<MprisSnapshot>>,
    last_fields: &mut Option<MprisPublicFields>,
    state: &AppState,
    seek_pending: bool,
) {
    let mpv_paused = state.mpv.get_property::<bool>("pause").unwrap_or(true);
    let has_track = state.saved_state.last_track.is_some();
    let status: &'static str = if !has_track {
        "Stopped"
    } else if mpv_paused {
        "Paused"
    } else {
        "Playing"
    };

    let (title, artist, track_id, art_url) = match &state.saved_state.last_track {
        Some(t) => (
            t.title.clone(),
            t.artist.clone(),
            t.id.clone(),
            t.artwork_url.clone(),
        ),
        None => (String::new(), String::new(), String::new(), None),
    };

    let length_us = (state.playback_duration.max(0.0) * 1_000_000.0) as i64;
    let position_us = (state.playback_position.max(0.0) * 1_000_000.0) as i64;
    let volume_frac = (state.saved_state.volume / 100.0).clamp(0.0, 1.0);
    let loop_status: &'static str = if state.repeating { "Track" } else { "None" };

    let fields = MprisPublicFields {
        status,
        can_go_next: !state.upcoming_queue.is_empty(),
        can_go_previous: !state.previous_tracks.is_empty(),
        title,
        artist,
        track_id,
        art_url,
        length_us,
        volume_milli: (volume_frac * 1000.0).round() as i64,
        loop_status,
    };

    {
        let mut snap = snapshot.lock().unwrap();
        snap.status = fields.status;
        snap.can_go_next = fields.can_go_next;
        snap.can_go_previous = fields.can_go_previous;
        snap.title = fields.title.clone();
        snap.artist = fields.artist.clone();
        snap.track_id = fields.track_id.clone();
        snap.art_url = fields.art_url.clone();
        snap.length_us = fields.length_us;
        snap.position_us = position_us;
        snap.sampled_at = Instant::now();
        snap.volume = volume_frac;
        snap.loop_status = fields.loop_status;
    }

    let (status_ch, metadata_ch, volume_ch, next_ch, prev_ch, loop_ch) = match last_fields {
        // Still bail out on the D-Bus round trip when nothing public changed
        // and this isn't a discontinuity — but a pending seek always needs
        // its own signal emitted below, so don't early-return in that case.
        Some(prev) if *prev == fields && !seek_pending => return,
        Some(prev) => (
            prev.status != fields.status,
            prev.title != fields.title
                || prev.artist != fields.artist
                || prev.track_id != fields.track_id
                || prev.art_url != fields.art_url
                || prev.length_us != fields.length_us,
            prev.volume_milli != fields.volume_milli,
            prev.can_go_next != fields.can_go_next,
            prev.can_go_previous != fields.can_go_previous,
            prev.loop_status != fields.loop_status,
        ),
        None => (true, true, true, true, true, true),
    };

    *last_fields = Some(fields);

    if let Ok(iface_ref) = conn
        .object_server()
        .interface::<_, MprisPlayer>(MPRIS_PATH)
        .await
    {
        let iface = iface_ref.get().await;
        let ctxt = iface_ref.signal_context();
        if status_ch {
            let _ = iface.playback_status_changed(&ctxt).await;
        }
        if metadata_ch {
            let _ = iface.metadata_changed(&ctxt).await;
        }
        if volume_ch {
            let _ = iface.volume_changed(&ctxt).await;
        }
        if next_ch {
            let _ = iface.can_go_next_changed(&ctxt).await;
        }
        if prev_ch {
            let _ = iface.can_go_previous_changed(&ctxt).await;
        }
        if loop_ch {
            let _ = iface.loop_status_changed(&ctxt).await;
        }
        if seek_pending {
            let _ = MprisPlayer::seeked(&ctxt, position_us).await;
        }
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen, SetTitle("Mewsic"))?;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;

    let config = load_config();
    let saved_state = load_saved_state();

    let temp_liked = load_liked_songs();
    let liked_ids: HashSet<String> = temp_liked.into_iter().map(|s| s.id).collect();

    // Restore cross-session play history so recommendations don't repeat
    // songs already heard in a previous run. Each id is allocated once as
    // an Arc<str> and shared (by refcount) between the queue and the set,
    // rather than stored as two independent String copies.
    let initial_play_history_queue: VecDeque<Arc<str>> = saved_state
        .play_history
        .iter()
        .map(|s| Arc::from(s.as_str()))
        .collect();
    let initial_play_history: Arc<HashSet<Arc<str>>> =
        Arc::new(initial_play_history_queue.iter().cloned().collect());

    let music_client = Arc::new(MusicClient::new().init().await.map_err(|e| e.to_string())?);
    let http_client = Arc::new(reqwest::Client::new());

    // yt-dlp is what turns a track id into a playable URL — see
    // `resolve_stream_url`. Detected once here; if it is missing we fall back
    // to handing mpv the watch URL and letting its own ytdl hook try.
    let ytdlp_available = std::process::Command::new("yt-dlp")
        .arg("--version")
        .output()
        .is_ok();

    let mpv = Mpv::new()?;
    // Tracks normally get a verified direct audio URL from `resolve_stream_url`,
    // so mpv's ytdl hook is unnecessary there — and on a genuine failure its
    // extra yt-dlp subprocess only delays the error event. Keep it enabled
    // solely for the fallback path where yt-dlp isn't installed on PATH.
    let use_mpv_ytdl = !ytdlp_available;
    mpv.set_property("ytdl", use_mpv_ytdl)?;
    if use_mpv_ytdl {
        mpv.set_property("ytdl-format", "bestaudio/best")?;
    }
    mpv.set_property("video", false)?;
    mpv.set_property("vo", "null")?;
    mpv.set_property("hwdec", "no")?;
    mpv.set_property("idle", "yes")?;
    mpv.set_property("cache", "yes")?;
    mpv.set_property("demuxer-max-bytes", 1_000_000_i64)?;
    mpv.set_property("demuxer-max-back-bytes", 0_i64)?;
    mpv.set_property("vd-lavc-threads", 1_i64)?;
    mpv.set_property("ad-lavc-threads", 1_i64)?;
    mpv.set_property("audio-buffer", 0.2)?;
    let _ = mpv.set_property("volume", saved_state.volume);
    // Same opt-in flag as `debug_log`: mpv's own log is what explains a track
    // that resolved fine but never loads.
    if std::env::var_os("MEWSIC_DEBUG").is_some() {
        let _ = mpv.set_property("msg-level", "all=info");
        if let Some(dir) = ProjectDirs::from("com", "mewsic", "mewsic_rs")
            .map(|d| d.cache_dir().to_path_buf())
        {
            let _ = fs::create_dir_all(&dir);
            let _ = mpv.set_property("log-file", dir.join("mpv.log").to_string_lossy().as_ref());
        }
    }

    let (tx, mut rx) = mpsc::channel::<AppEvent>(8);
    let picker = Picker::from_query_stdio().unwrap_or_else(|_| Picker::from_fontsize((8, 16)));

    let mut initial_theme = AppTheme::default();
    let mut initial_mtime = None;
    if let Some((theme, mtime)) = load_pywal_theme() {
        initial_theme = theme;
        initial_mtime = Some(mtime);
    }

    // Install (or verify) the bundled logo font. Only a font that predates
    // this run is safe to reference — a just-installed font isn't visible
    // to the already-running terminal yet, so the header falls back to
    // ASCII until the terminal restarts and picks it up via fontconfig.
    let font_setup = ensure_custom_font();
    let logo_glyph = config.custom_logo_glyph && font_setup == FontSetup::Ready;
    let status_msg = match font_setup {
        FontSetup::Installed => format!(
            "SYS_STATUS: LOGO FONT INSTALLED → restart terminal for glyph. [LIMIT: {}] Press 'i' to search, ':' for commands.",
            config.search_limit
        ),
        _ => format!(
            "SYS_STATUS: READY. [LIMIT: {}] Press 'i' to search, ':' for commands.",
            config.search_limit
        ),
    };

    let mut state = AppState {
        input_mode: false,
        input_text: String::new(),
        search_results: Vec::new(),
        active_list: ActiveList::Search,

        needs_list_rebuild: true,
        cached_list_width: 0,
        cached_list_text: Vec::new(),

        status_msg,
        config,
        list_state: ListState::default(),
        mpv,
        saved_state,

        liked_songs: Vec::new(),
        liked_loaded: false,
        liked_last_used: Instant::now(),
        liked_ids,

        picker,
        client: music_client,
        http_client,
        current_track_id: None,
        playing_art: None,
        preview_art: None,
        playing_task: None,
        preview_task: None,
        search_task: None,
        last_nav_time: None,
        preview_target_id: None,
        preview_requested: false,
        playback_position: 0.0,
        playback_duration: 0.0,
        playback_state: PlaybackState::Idle,
        repeating: false,
        upcoming_queue: VecDeque::new(),
        play_history: initial_play_history,
        play_history_queue: initial_play_history_queue,
        previous_tracks: Vec::new(),
        rec_task: None,
        disliked_artists: VecDeque::new(),
        theme: initial_theme,
        wal_mtime: initial_mtime,
        logo_glyph,
        last_theme_check: Instant::now(),
        preview_gen: Arc::new(AtomicU64::new(0)),
        playing_gen: Arc::new(AtomicU64::new(0)),
        pending_auto_advance: false,
        retry_count: 0,
        load_start_time: None,
        stream_cache: HashMap::new(),
        resolve_task: None,
        ytdlp_available,
        prefetch_id: None,
        mpris_seek_pending: false,
    };

    let mpris_snapshot = Arc::new(StdMutex::new(MprisSnapshot::default()));
    let (mpris_cmd_tx, mut mpris_cmd_rx) = mpsc::unbounded_channel::<MprisCommand>();
    let mpris_conn = setup_mpris(mpris_snapshot.clone(), mpris_cmd_tx).await;
    let mut last_mpris_fields: Option<MprisPublicFields> = None;
    let mut should_quit = false;

    let mut is_dirty = true;
    let mut last_progress_tick = Instant::now();

    // One-shot: trim heap once startup settles (config/theme/state parsing,
    // MPRIS setup, and — if a track is restored — its recommendations fetch
    // are all transient allocations we want back before steady-state RAM
    // is measured). If there's no track to restore there's nothing further
    // to wait on, so trim right away.
    let mut startup_trim_pending = state.saved_state.last_track.is_some();

    if let Some(track) = state.saved_state.last_track.clone() {
        execute_play(&mut state, track, tx.clone(), false, true, true);
        state.status_msg = format!(
            "SYS_STATUS: RESTORED -> {} // {} (PAUSED)",
            state.saved_state.last_track.as_ref().unwrap().title,
            state.saved_state.last_track.as_ref().unwrap().artist
        );
    } else {
        trim_memory();
    }

    loop {
        if let Some(task) = &state.preview_task {
            if task.is_finished() {
                state.preview_task = None;
            }
        }
        if let Some(task) = &state.playing_task {
            if task.is_finished() {
                state.playing_task = None;
            }
        }
        if let Some(task) = &state.search_task {
            if task.is_finished() {
                state.search_task = None;
            }
        }
        if let Some(task) = &state.rec_task {
            if task.is_finished() {
                state.rec_task = None;
            }
        }
        if let Some(task) = &state.resolve_task {
            if task.is_finished() {
                state.resolve_task = None;
            }
        }

        if state.last_theme_check.elapsed() >= Duration::from_secs(2) {
            state.last_theme_check = Instant::now();
            if let Some((new_theme, new_mtime)) = load_pywal_theme() {
                if Some(new_mtime) != state.wal_mtime {
                    state.theme = new_theme;
                    state.wal_mtime = Some(new_mtime);
                    state.status_msg = String::from("SYS_STATUS: PYWAL THEME SYNCED");
                    is_dirty = true;
                }
            }

            if state.liked_loaded
                && state.active_list != ActiveList::Liked
                && state.liked_last_used.elapsed() >= Duration::from_secs(30)
            {
                let had_items = !state.liked_songs.is_empty();
                state.liked_songs = Vec::new(); // Implicitly drops the old vec and its memory
                state.liked_loaded = false;
                
                if had_items {
                    trim_memory();
                }
            }
        }

        let mut auto_advance = false;
        let mut replay_current = false;
        let mut trigger_pending = false;

        if state.playback_state == PlaybackState::Loading {
            if let Some(start) = state.load_start_time {
                if start.elapsed() >= Duration::from_secs(LOAD_TIMEOUT_SECS) {
                    if state.retry_count < MAX_PLAYBACK_RETRIES {
                        state.retry_count += 1;
                        state.status_msg = format!(
                            "[PLAYBACK] Load timed out. Retrying ({}/{})...",
                            state.retry_count, MAX_PLAYBACK_RETRIES
                        );
                        retry_current_track(&mut state, tx.clone());
                        is_dirty = true;
                    } else {
                        state.status_msg =
                            String::from("[PLAYBACK] Track permanently failed. Skipping...");
                        state.playback_state = PlaybackState::Failed;
                        state.retry_count = 0;
                        state.load_start_time = None;
                        auto_advance = true;
                        is_dirty = true;
                    }
                }
            }
        }

        while let Some(event_result) = state.mpv.wait_event(0.0) {
            if let Ok(event) = event_result {
                let mut ui_changed = false;
                match event {
                    libmpv2::events::Event::EndFile(reason) => match { debug_log(&format!("EndFile reason={}", reason)); reason } {
                        0 => {
                            if state.playback_state == PlaybackState::Playing {
                                state.status_msg =
                                    String::from("[PLAYBACK] Normal EOF → auto-advancing");
                                state.playback_state = PlaybackState::Idle;
                                if state.repeating {
                                    replay_current = true;
                                } else {
                                    auto_advance = true;
                                }
                                ui_changed = true;
                            } else {
                                state.status_msg =
                                    String::from("[PLAYBACK] Ignoring replacement EOF event");
                                ui_changed = true;
                            }
                        }
                        1 | 2 => {}
                        reason_code => {
                            if state.playback_state == PlaybackState::Loading
                                || state.playback_state == PlaybackState::Playing
                            {
                                if reason_code == 4 {
                                    if state.retry_count < MAX_PLAYBACK_RETRIES {
                                        state.retry_count += 1;
                                        state.status_msg = format!(
                                            "[PLAYBACK] Stream failed. Retrying ({}/{})...",
                                            state.retry_count, MAX_PLAYBACK_RETRIES
                                        );
                                        retry_current_track(&mut state, tx.clone());
                                        ui_changed = true;
                                    } else {
                                        state.status_msg = String::from(
                                            "[PLAYBACK] Stream permanently failed. Skipping...",
                                        );
                                        state.playback_state = PlaybackState::Failed;
                                        state.retry_count = 0;
                                        state.load_start_time = None;
                                        auto_advance = true;
                                        ui_changed = true;
                                    }
                                } else if state.playback_state == PlaybackState::Playing {
                                    state.status_msg =
                                        String::from("[PLAYBACK] Playback stopped manually");
                                    state.playback_state = PlaybackState::Idle;
                                    ui_changed = true;
                                }
                            }
                        }
                    },
                    libmpv2::events::Event::FileLoaded => {
                        debug_log(&format!(
                            "FileLoaded state={:?}",
                            state.playback_state
                        ));
                        if state.playback_state == PlaybackState::Loading {
                            state.playback_state = PlaybackState::Playing;
                            state.retry_count = 0;
                            state.load_start_time = None;
                            if let Some(ref id) = state.current_track_id {
                                state.status_msg =
                                    format!("[PLAYBACK] File loaded successfully: id={}", id);
                            }
                            refresh_playback_position(&mut state);
                            ui_changed = true;
                        }
                    }
                    _ => {}
                }
                if ui_changed {
                    is_dirty = true;
                }
            }
        }

        if let Some(nav_time) = state.last_nav_time {
            let elapsed = nav_time.elapsed();

            if elapsed >= Duration::from_secs(5) {
                state.clear_preview();
                is_dirty = true;
            } else if elapsed >= Duration::from_millis(300) {
                if !state.preview_requested {
                    if let Some(id) = &state.preview_target_id {
                        state.preview_requested = true;
                        let track_match = state
                            .active_results()
                            .iter()
                            .find(|t| &t.id == id && !id.is_empty())
                            .and_then(|track| track.artwork_url.clone());

                        if let Some(url) = track_match {
                            let my_gen = state.preview_gen.load(Ordering::Relaxed);
                            state.preview_task = Some(fetch_preview_art(
                                state.http_client.clone(),
                                id.clone(),
                                url,
                                tx.clone(),
                                state.preview_gen.clone(),
                                my_gen,
                            ));
                        }
                    }
                }
            }
        }

        while let Ok(event) = rx.try_recv() {
            let mut ui_changed = false;
            match event {
                AppEvent::ShowLikedSongs => {
                    if !state.liked_loaded {
                        state.liked_songs = load_liked_songs();
                        state.liked_loaded = true;
                    }
                    state.active_list = ActiveList::Liked;
                    state.liked_last_used = Instant::now();

                    state.clamp_selection();
                    state.needs_list_rebuild = true;
                    state.update_selection_and_preview();
                    state.status_msg = String::from("SYS_STATUS: LOCAL LIKED SONGS LOADED.");
                    ui_changed = true;
                }
                AppEvent::SearchCompleted(results) => {
                    state.search_results = results;
                    state.active_list = ActiveList::Search;
                    state.clamp_selection();
                    state.needs_list_rebuild = true;
                    state.update_selection_and_preview();
                    state.status_msg = String::from("SYS_STATUS: SEARCH COMPLETE. DATA RECEIVED.");
                    ui_changed = true;
                }
                AppEvent::SearchError(err) => {
                    state.status_msg = format!("SYS_ERR: {}", err);
                    ui_changed = true;
                }
                AppEvent::CommandCompleted(msg, results) => {
                    state.search_results = results;
                    state.active_list = ActiveList::Search;
                    state.clamp_selection();
                    state.needs_list_rebuild = true;
                    state.update_selection_and_preview();
                    state.status_msg = format!("SYS_CMD: {}", msg);
                    ui_changed = true;
                }
                AppEvent::CommandError(err) => {
                    state.status_msg = format!("SYS_CMD_ERR: {}", err);
                    ui_changed = true;
                }
                AppEvent::PlayingArtLoaded(id, img) => {
                    if Some(&id) == state.current_track_id.as_ref() {
                        state.playing_art = Some(state.picker.new_resize_protocol(img));
                        ui_changed = true;
                    }
                }
                AppEvent::PreviewArtLoaded(id, img) => {
                    if Some(&id) == state.preview_target_id.as_ref() {
                        state.preview_art = Some(state.picker.new_resize_protocol(img));
                        ui_changed = true;
                    }
                }
                AppEvent::RecommendationsLoaded(source_id, recs, replace) => {
                    if state.current_track_id.as_deref() == Some(source_id.as_str()) {
                        if !recs.is_empty() {
                            // replace: deliberate new context, the queue was
                            // already cleared when this fetch was kicked off
                            // — this is simply "here's YT's fresh Up-Next
                            // list". !replace: we were just topping up an
                            // in-progress queue, so append to the tail
                            // instead of overwriting what's already queued.
                            if replace {
                                state.upcoming_queue = recs.into_iter().collect();
                            } else {
                                state.upcoming_queue.extend(recs);
                            }

                            state.search_results =
                                state.upcoming_queue.iter().cloned().collect();
                            if state.active_list == ActiveList::Search {
                                state.needs_list_rebuild = true;
                                state.clamp_selection();
                                state.update_selection_and_preview();
                            }

                            if state.pending_auto_advance {
                                state.pending_auto_advance = false;
                                trigger_pending = true;
                            } else {
                                state.status_msg =
                                    String::from("SYS_STATUS: RECOMMENDATIONS LOADED.");
                            }
                            // The queue just changed — warm whatever is now
                            // at its head.
                            prefetch_next_track(&mut state, tx.clone());
                            ui_changed = true;
                        } else if state.pending_auto_advance {
                            state.pending_auto_advance = false;
                            state.status_msg =
                                String::from("SYS_ERR: AUTOPLAY FAILED (NO RECOMMENDATIONS)");
                            ui_changed = true;
                        }

                        if startup_trim_pending {
                            startup_trim_pending = false;
                            trim_memory();
                        }
                    } else {
                        state.status_msg = format!(
                            "[PLAYBACK] Ignored stale recommendations for id={}",
                            source_id
                        );
                        ui_changed = true;
                    }
                }
                AppEvent::StreamResolved(track_id, result) => {
                    if state.current_track_id.as_deref() == Some(track_id.as_str()) {
                        match result {
                            Ok(url) => {
                                if state.prefetch_id.as_deref() == Some(track_id.as_str()) {
                                    state.prefetch_id = None;
                                }
                                // If a prefetch and the foreground resolve both
                                // land for this track, the second result must
                                // only refresh the cache — reloading the URL
                                // would restart the song from the beginning.
                                let already_active = state.stream_cache.contains_key(&track_id)
                                    && matches!(
                                        state.playback_state,
                                        PlaybackState::Loading | PlaybackState::Playing
                                    );
                                state.remember_stream(&track_id, url.clone());
                                if !already_active {
                                    load_stream_url(&mut state, &url);
                                    state.status_msg = format!(
                                        "[PLAYBACK] Stream resolved: id={}",
                                        track_id
                                    );
                                }

                                prefetch_next_track(&mut state, tx.clone());
                                ui_changed = true;
                            }
                            Err(err) => {
                                // resolve_stream_url already tried its own
                                // extraction/validation fallbacks; retry the
                                // whole resolution a few times in case the
                                // network or yt-dlp hit a transient hitch.
                                if state.retry_count < MAX_PLAYBACK_RETRIES {
                                    state.retry_count += 1;
                                    state.status_msg = format!(
                                        "[PLAYBACK] Stream fetch failed ({}) — retrying ({}/{})",
                                        err, state.retry_count, MAX_PLAYBACK_RETRIES
                                    );
                                    retry_current_track(&mut state, tx.clone());
                                } else {
                                    state.status_msg = format!(
                                        "[PLAYBACK] Stream permanently failed: {} — skipping...",
                                        err
                                    );
                                    state.playback_state = PlaybackState::Failed;
                                    state.retry_count = 0;
                                    state.load_start_time = None;
                                    auto_advance = true;
                                }
                                ui_changed = true;
                            }
                        }
                    } else {
                        // Resolved for a track we're not on (a prefetch, or
                        // the user skipped away mid-resolve). Keep a good URL
                        // warm so picking it up later is instant; a failure
                        // here is fine to swallow — the track resolves for
                        // real when it's actually played.
                        if state.prefetch_id.as_deref() == Some(track_id.as_str()) {
                            state.prefetch_id = None;
                        }
                        if let Ok(url) = result {
                            state.remember_stream(&track_id, url);
                        }
                    }
                }
            }
            if ui_changed {
                is_dirty = true;
            }
        }

        while let Ok(cmd) = mpris_cmd_rx.try_recv() {
            match cmd {
                MprisCommand::PlayPause => {
                    if let Ok(paused) = state.mpv.get_property::<bool>("pause") {
                        let _ = state.mpv.set_property("pause", !paused);
                        refresh_playback_position(&mut state);
                    }
                }
                MprisCommand::Play => {
                    let _ = state.mpv.set_property("pause", false);
                    refresh_playback_position(&mut state);
                }
                MprisCommand::Pause => {
                    let _ = state.mpv.set_property("pause", true);
                    refresh_playback_position(&mut state);
                }
                MprisCommand::Stop => {
                    let _ = state.mpv.command("stop", &[]);
                    state.playback_state = PlaybackState::Idle;
                    state.playback_position = 0.0;
                    state.mpris_seek_pending = true;
                }
                MprisCommand::Next => {
                    if let Some(next) = state.upcoming_queue.pop_front() {
                        execute_play(&mut state, next, tx.clone(), false, false, false);
                    } else {
                        state.status_msg = String::from(
                            "SYS_STATUS: STILL CALCULATING NEXT TRACK... PLEASE WAIT.",
                        );
                    }
                }
                MprisCommand::Previous => {
                    if let Some(prev) = state.previous_tracks.pop() {
                        execute_play(&mut state, prev, tx.clone(), true, false, true);
                    } else {
                        state.status_msg =
                            String::from("SYS_STATUS: NO PREVIOUS TRACK AVAILABLE");
                    }
                }
                MprisCommand::Seek(offset_us) => {
                    let secs = offset_us as f64 / 1_000_000.0;
                    let _ = state.mpv.command("seek", &[&secs.to_string(), "relative"]);
                    // mpv applies seeks asynchronously over its IPC socket -
                    // querying time-pos right here often still returns the
                    // PRE-seek value, since mpv hasn't processed the seek
                    // yet. Publishing that as the Seeked position tells
                    // clients we landed back where we started, then ~1s
                    // later the normal tick picks up mpv's real post-seek
                    // position and jumps forward - exactly the "skips
                    // ahead after a few seconds" bug. We already know
                    // what we told mpv to seek to, so use that instead of
                    // racing mpv's own readback.
                    let target = (state.playback_position + secs)
                        .clamp(0.0, state.playback_duration.max(0.0));
                    state.playback_position = target;
                    state.mpris_seek_pending = true;
                }
                MprisCommand::SetPosition(pos_us) => {
                    let secs = (pos_us as f64 / 1_000_000.0).max(0.0);
                    let _ = state.mpv.command("seek", &[&secs.to_string(), "absolute"]);
                    let target = secs.clamp(0.0, state.playback_duration.max(0.0));
                    state.playback_position = target;
                    state.mpris_seek_pending = true;
                }
                MprisCommand::SetVolume(vol_frac) => {
                    let new_vol = (vol_frac * 100.0).clamp(0.0, 100.0);
                    let _ = state.mpv.set_property("volume", new_vol);
                    state.saved_state.volume = new_vol;
                    save_state(&state.saved_state);
                }
                MprisCommand::SetRepeat(on) => {
                    state.repeating = on;
                    state.status_msg = format!(
                        "SYS_STATUS: TRACK REPEAT {} (via MPRIS)",
                        if on { "ENABLED" } else { "DISABLED" }
                    );
                }
                MprisCommand::Quit => {
                    should_quit = true;
                }
            }
            is_dirty = true;
        }

        if should_quit {
            if let Some(t) = state.search_task.take() {
                t.abort();
            }
            if let Some(t) = state.preview_task.take() {
                t.abort();
            }
            if let Some(t) = state.playing_task.take() {
                t.abort();
            }
            if let Some(t) = state.rec_task.take() {
                t.abort();
            }
            if let Some(t) = state.resolve_task.take() {
                t.abort();
            }
            state.playing_art = None;
            state.preview_art = None;
            break;
        }

        if replay_current {
            if let Some(curr) = state.saved_state.last_track.clone() {
                execute_play(&mut state, curr, tx.clone(), true, false, true);
                is_dirty = true;
            }
        } else if auto_advance {
            if let Some(next) = state.upcoming_queue.pop_front() {
                execute_play(&mut state, next, tx.clone(), false, false, false);
                is_dirty = true;
            } else {
                state.pending_auto_advance = true;
                state.status_msg = String::from("[PLAYBACK] Waiting for next track to load...");
                is_dirty = true;
            }
        } else if trigger_pending {
            if let Some(next) = state.upcoming_queue.pop_front() {
                execute_play(&mut state, next, tx.clone(), false, false, false);
                is_dirty = true;
            }
        }

        if state.playback_state == PlaybackState::Playing {
            if last_progress_tick.elapsed() >= Duration::from_secs(1) {
                refresh_playback_position(&mut state);
                
                last_progress_tick += Duration::from_secs(1);
                if last_progress_tick.elapsed() > Duration::from_secs(1) {
                    last_progress_tick = Instant::now();
                }
                is_dirty = true;
            }
        } else if state.playback_state == PlaybackState::Idle || state.playback_state == PlaybackState::Failed {
            if state.playback_position != 0.0 || state.playback_duration != 0.0 {
                state.playback_position = 0.0;
                state.playback_duration = 0.0;
                is_dirty = true;
            }
        }

        if is_dirty {
            let seek_pending = state.mpris_seek_pending;
            state.mpris_seek_pending = false;
            if let Some(conn) = &mpris_conn {
                sync_mpris(conn, &mpris_snapshot, &mut last_mpris_fields, &state, seek_pending).await;
            }
            terminal.draw(|f| ui(f, &mut state))?;
            is_dirty = false;
        }

        if event::poll(Duration::from_millis(50))? {
            match event::read()? {
                Event::Resize(_, _) => {
                    state.needs_list_rebuild = true;
                    is_dirty = true;
                }
                Event::Key(key) => {
                    is_dirty = true;

                    // Manual diagnostic memory trim triggered explicitly by Ctrl+M
                    if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('t') {
                        trim_memory();
                        state.status_msg = String::from("SYS_STATUS: HEAP TRIM REQUESTED");
                        continue;
                    }

                    if state.input_mode {
                        match key.code {
                            KeyCode::Enter => {
                                state.input_mode = false;

                                if state.input_text.starts_with(':') {
                                    let command = state.input_text.trim().to_lowercase();
                                    let tx_clone = tx.clone();
                                    let client_clone = state.client.clone();
                                    let current_track_id = state.current_track_id.clone();
                                    let rec_limit = state.config.recommendation_limit;

                                    state.status_msg =
                                        format!("SYS_STATUS: EXECUTING '{}'...", command);

                                    tokio::spawn(async move {
                                        match command.as_str() {
                                            ":help" => {
                                                let docs = vec![
                                                    SongResult { title: ":help".into(), artist: "Displays available commands".into(), id: "".into(), artwork_url: None },
                                                    SongResult { title: ":like | :l | :liked music".into(), artist: "Displays your locally liked songs".into(), id: "".into(), artwork_url: None },
                                                    SongResult { title: ":rec | :recommendation".into(), artist: "Displays raw recommendations for the current track".into(), id: "".into(), artwork_url: None },
                                                ];
                                                let _ = tx_clone
                                                    .send(AppEvent::CommandCompleted(
                                                        "HELP MENU LOADED".into(),
                                                        docs,
                                                    ))
                                                    .await;
                                            }
                                            ":l" | ":like" | ":liked" | ":liked music" => {
                                                let _ = tx_clone.send(AppEvent::ShowLikedSongs).await;
                                            }
                                            ":rec" | ":recommendation" => {
                                                if rec_limit == 0 {
                                                    let _ = tx_clone
                                                        .send(AppEvent::CommandError(
                                                            "RECOMMENDATIONS DISABLED (limit = 0)"
                                                                .into(),
                                                        ))
                                                        .await;
                                                } else if let Some(track_id) = current_track_id {
                                                    let recs = fetch_recs_for_seed(
                                                        &client_clone,
                                                        &track_id,
                                                        rec_limit,
                                                    )
                                                    .await;
                                                    if recs.is_empty() {
                                                        let _ = tx_clone
                                                            .send(AppEvent::CommandError(
                                                                "FAILED TO FETCH RECOMMENDATIONS"
                                                                    .into(),
                                                            ))
                                                            .await;
                                                    } else {
                                                        let _ = tx_clone
                                                            .send(AppEvent::CommandCompleted(
                                                                "RAW RECOMMENDATIONS LOADED".into(),
                                                                recs,
                                                            ))
                                                            .await;
                                                    }
                                                } else {
                                                    let _ = tx_clone
                                                        .send(AppEvent::CommandError(
                                                            "NO TRACK CURRENTLY PLAYING".into(),
                                                        ))
                                                        .await;
                                                }
                                            }
                                            _ => {
                                                let _ = tx_clone
                                                    .send(AppEvent::CommandError(format!(
                                                        "UNKNOWN COMMAND: {}",
                                                        command
                                                    )))
                                                    .await;
                                            }
                                        }
                                    });
                                } else {
                                    state.status_msg = format!(
                                        "SYS_STATUS: FETCHING DATA FOR '{}'...",
                                        state.input_text.to_uppercase()
                                    );

                                    let query = state.input_text.clone();
                                    let limit = state.config.search_limit;
                                    let tx_clone = tx.clone();
                                    let client_clone = state.client.clone();

                                    if let Some(task) = state.search_task.take() {
                                        task.abort();
                                    }
                                    state.clear_preview();

                                    state.search_task = Some(tokio::spawn(async move {
                                        match perform_search(client_clone, &query, limit).await {
                                            Ok(results) => {
                                                let _ = tx_clone
                                                    .send(AppEvent::SearchCompleted(results))
                                                    .await;
                                            }
                                            Err(e) => {
                                                let _ = tx_clone
                                                    .send(AppEvent::SearchError(e.to_string()))
                                                    .await;
                                            }
                                        }
                                    }));
                                }
                            }
                            KeyCode::Char(c) => {
                                state.input_text.push(c);
                            }
                            KeyCode::Backspace => {
                                state.input_text.pop();
                            }
                            KeyCode::Esc => {
                                state.input_mode = false;
                                state.status_msg = String::from("SYS_STATUS: INPUT ABORTED.");
                            }
                            KeyCode::Tab => {
                                state.input_mode = false;
                                state.status_msg = String::from(
                                    "SYS_STATUS: RESULTS Focused. Press 'Tab', 'i' or ':' to search.",
                                );
                            }
                            _ => {}
                        }
                    } else {
                        match key.code {
                            KeyCode::Char('q') | KeyCode::Esc => {
                                if let Some(t) = state.search_task.take() {
                                    t.abort();
                                }
                                if let Some(t) = state.preview_task.take() {
                                    t.abort();
                                }
                                if let Some(t) = state.playing_task.take() {
                                    t.abort();
                                }
                                if let Some(t) = state.rec_task.take() {
                                    t.abort();
                                }
                                state.playing_art = None;
                                state.preview_art = None;
                                break;
                            }
                            KeyCode::Char('i') | KeyCode::Char(':') => {
                                state.input_mode = true;
                                if let KeyCode::Char(':') = key.code {
                                    state.input_text = String::from(":");
                                } else {
                                    state.input_text.clear();
                                }
                                state.status_msg = String::from("SYS_STATUS: INPUT MODE ACTIVE.");
                            }
                            KeyCode::Tab => {
                                state.input_mode = true;
                                state.status_msg = String::from("SYS_STATUS: INPUT MODE ACTIVE.");
                            }
                            KeyCode::Down | KeyCode::Char('j') => {
                                if state.active_list == ActiveList::Liked {
                                    state.liked_last_used = Instant::now();
                                }
                                if !state.active_results().is_empty() {
                                    let i = match state.list_state.selected() {
                                        Some(i) => {
                                            if i >= state.active_results().len() - 1 {
                                                0
                                            } else {
                                                i + 1
                                            }
                                        }
                                        None => 0,
                                    };
                                    state.list_state.select(Some(i));
                                    state.update_selection_and_preview();
                                }
                            }
                            KeyCode::Up | KeyCode::Char('k') => {
                                if state.active_list == ActiveList::Liked {
                                    state.liked_last_used = Instant::now();
                                }
                                if !state.active_results().is_empty() {
                                    let i = match state.list_state.selected() {
                                        Some(i) => {
                                            if i == 0 {
                                                state.active_results().len() - 1
                                            } else {
                                                i - 1
                                            }
                                        }
                                        None => 0,
                                    };
                                    state.list_state.select(Some(i));
                                    state.update_selection_and_preview();
                                }
                            }
                            KeyCode::Enter => {
                                if state.active_list == ActiveList::Liked {
                                    state.liked_last_used = Instant::now();
                                }
                                if let Some(i) = state.list_state.selected() {
                                    if let Some(track) = state.active_results().get(i).cloned() {
                                        if !track.id.is_empty() {
                                            execute_play(&mut state, track, tx.clone(), false, false, true);
                                        }
                                    }
                                }
                            }
                            KeyCode::Char(c) if c == state.config.like_list_bind => {
                                if let Some(i) = state.list_state.selected() {
                                    let track_opt = state.active_results().get(i).cloned();
                                    if let Some(track) = track_opt {
                                        if !track.id.is_empty() {
                                            if !state.liked_loaded {
                                                state.liked_songs = load_liked_songs();
                                                state.liked_loaded = true;
                                            }
                                            state.liked_last_used = Instant::now();

                                            let mut removed_from_active = false;
                                            if let Some(idx) =
                                                state.liked_songs.iter().position(|s| s.id == track.id)
                                            {
                                                state.liked_songs.remove(idx);
                                                state.liked_ids.remove(&track.id);
                                                state.status_msg =
                                                    format!("SYS_STATUS: UNLIKED '{}'", track.title);
                                                removed_from_active = true;
                                            } else {
                                                state.liked_songs.push(track.clone());
                                                state.liked_ids.insert(track.id.clone());
                                                state.status_msg =
                                                    format!("SYS_STATUS: LIKED '{}'", track.title);
                                            }
                                            save_liked_songs(&state.liked_songs);
                                            state.needs_list_rebuild = true;

                                            if state.active_list == ActiveList::Liked
                                                && removed_from_active
                                            {
                                                state.clamp_selection();
                                                state.update_selection_and_preview();
                                            }
                                        }
                                    }
                                } else {
                                    state.status_msg =
                                        String::from("SYS_ERR: NO TRACK HIGHLIGHTED IN LIST");
                                }
                            }
                            KeyCode::Char(c) if c == state.config.like_current_bind => {
                                if let Some(track) = state.saved_state.last_track.clone() {
                                    if !track.id.is_empty() {
                                        if !state.liked_loaded {
                                            state.liked_songs = load_liked_songs();
                                            state.liked_loaded = true;
                                        }
                                        state.liked_last_used = Instant::now();

                                        let mut removed_from_active = false;
                                        if let Some(idx) =
                                            state.liked_songs.iter().position(|s| s.id == track.id)
                                        {
                                            state.liked_songs.remove(idx);
                                            state.liked_ids.remove(&track.id);
                                            state.status_msg = format!(
                                                "SYS_STATUS: UNLIKED CURRENT PLAYING '{}'",
                                                track.title
                                            );
                                            removed_from_active = true;
                                        } else {
                                            state.liked_songs.push(track.clone());
                                            state.liked_ids.insert(track.id.clone());
                                            state.status_msg = format!(
                                                "SYS_STATUS: LIKED CURRENT PLAYING '{}'",
                                                track.title
                                            );
                                        }
                                        save_liked_songs(&state.liked_songs);
                                        state.needs_list_rebuild = true;

                                        if state.active_list == ActiveList::Liked && removed_from_active
                                        {
                                            state.clamp_selection();
                                            state.update_selection_and_preview();
                                        }
                                    }
                                } else {
                                    state.status_msg =
                                        String::from("SYS_ERR: NO TRACK CURRENTLY PLAYING");
                                }
                            }
                            KeyCode::Char(c) if c == state.config.skip_track_bind => {
                                // A skip within the first few seconds is a much
                                // stronger "I don't want this" signal than a
                                // normal skip later in the track — treat it as
                                // an implicit dislike of the artist so the next
                                // rec batch doesn't just walk further down the
                                // same unwanted path (e.g. one bad hop into a
                                // language/genre repeatedly reseeding itself).
                                refresh_playback_position(&mut state);
                                if state.playback_position < SKIP_DISLIKE_THRESHOLD_SECS {
                                    if let Some(curr) = &state.saved_state.last_track {
                                        if !curr.artist.is_empty() {
                                            let artist: Arc<str> = Arc::from(curr.artist.as_str());
                                            if state.disliked_artists.back() != Some(&artist) {
                                                state.disliked_artists.push_back(artist.clone());
                                                if state.disliked_artists.len() > 20 {
                                                    state.disliked_artists.pop_front();
                                                }
                                            }
                                            // Also purge it from what's already
                                            // queued — those were fetched before
                                            // we knew about the dislike, so the
                                            // filter never got a chance to catch
                                            // them.
                                            state
                                                .upcoming_queue
                                                .retain(|t| t.artist.as_str() != artist.as_ref());
                                        }
                                    }
                                }
                                if let Some(next) = state.upcoming_queue.pop_front() {
                                    execute_play(&mut state, next, tx.clone(), false, false, false);
                                } else {
                                    state.status_msg = String::from(
                                        "SYS_STATUS: STILL CALCULATING NEXT TRACK... PLEASE WAIT.",
                                    );
                                }
                            }
                            KeyCode::Char(c) if c == state.config.set_next_bind => {
                                if let Some(i) = state.list_state.selected() {
                                    let track_opt = state.active_results().get(i).cloned();
                                    if let Some(track) = track_opt {
                                        let title = track.title.clone();
                                        state.upcoming_queue.push_front(track);
                                        state.status_msg =
                                            format!("SYS_STATUS: OVERRIDE - QUEUED '{}' NEXT.", title);
                                    }
                                }
                            }
                            KeyCode::Char(c) if c == state.config.play_previous_bind => {
                                if let Some(prev) = state.previous_tracks.pop() {
                                    execute_play(&mut state, prev, tx.clone(), true, false, true);
                                } else {
                                    state.status_msg =
                                        String::from("SYS_STATUS: NO PREVIOUS TRACK AVAILABLE");
                                }
                            }
                            KeyCode::Char(c) if c == state.config.repeat_bind => {
                                state.repeating = !state.repeating;
                                state.status_msg = format!(
                                    "SYS_STATUS: TRACK REPEAT {}",
                                    if state.repeating {
                                        "ENABLED"
                                    } else {
                                        "DISABLED"
                                    }
                                );
                            }
                            KeyCode::Char(c) if c == state.config.volume_up_bind => {
                                if let Ok(vol) = state.mpv.get_property::<f64>("volume") {
                                    let new_vol = (vol + 10.0).clamp(0.0, 100.0);
                                    let _ = state.mpv.set_property("volume", new_vol);
                                    state.saved_state.volume = new_vol;
                                    save_state(&state.saved_state);
                                    state.status_msg =
                                        format!("SYS_STATUS: VOLUME INCREASED ({}%)", new_vol as i32);
                                }
                            }
                            KeyCode::Char(c) if c == state.config.volume_down_bind => {
                                if let Ok(vol) = state.mpv.get_property::<f64>("volume") {
                                    let new_vol = (vol - 10.0).clamp(0.0, 100.0);
                                    let _ = state.mpv.set_property("volume", new_vol);
                                    state.saved_state.volume = new_vol;
                                    save_state(&state.saved_state);
                                    state.status_msg =
                                        format!("SYS_STATUS: VOLUME DECREASED ({}%)", new_vol as i32);
                                }
                            }
                            KeyCode::Char(c) if c == state.config.play_pause_bind => {
                                if let Ok(paused) = state.mpv.get_property::<bool>("pause") {
                                    let _ = state.mpv.set_property("pause", !paused);
                                    state.status_msg = if !paused {
                                        String::from("SYS_STATUS: PLAYBACK PAUSED")
                                    } else {
                                        String::from("SYS_STATUS: PLAYBACK RESUMED")
                                    };
                                    refresh_playback_position(&mut state);
                                }
                            }
                            KeyCode::Char(c) if c == state.config.seek_forward_bind => {
                                let _ = state.mpv.command("seek", &["10", "relative"]);
                                state.status_msg = String::from("SYS_STATUS: SEEK FORWARD 10s");
                                refresh_playback_position(&mut state);
                                state.mpris_seek_pending = true;
                            }
                            KeyCode::Char(c) if c == state.config.seek_backward_bind => {
                                let _ = state.mpv.command("seek", &["-10", "relative"]);
                                state.status_msg = String::from("SYS_STATUS: SEEK BACKWARD 10s");
                                refresh_playback_position(&mut state);
                                state.mpris_seek_pending = true;
                            }
                            _ => {}
                        }
                    }
                }
                _ => {}
            }
        }
    }

    disable_raw_mode()?;
    execute!(terminal.backend_mut(), LeaveAlternateScreen)?;
    terminal.show_cursor()?;

    Ok(())
}

async fn perform_search(
    client: Arc<MusicClient>,
    query: &str,
    limit: usize,
) -> Result<Vec<SongResult>, Box<dyn Error + Send + Sync>> {
    let songs = client.find_songs(query).await.map_err(|e| e.to_string())?;

    let mut parsed_results = Vec::new();

    for song in songs.into_iter().take(limit) {
        let artwork_url = song
            .thumbnails
            .into_iter()
            .max_by_key(|t| t.width)
            .map(|t| {
                let mut url = t.url;
                if url.contains("ggpht.com") || url.contains("googleusercontent.com") {
                    if let Some(idx) = url.find('=') {
                        url.truncate(idx);
                    }
                    url.push_str("=w400-h400-l90-rj");
                }
                url
            });

        parsed_results.push(SongResult {
            title: song.name,
            artist: song.artist.name,
            id: song.video_id,
            artwork_url,
        });
    }

    Ok(parsed_results)
}

fn ui(f: &mut ratatui::Frame, state: &mut AppState) {
    let size = f.area();

    let main_layout = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3),
            Constraint::Min(0),
            Constraint::Length(3),
        ])
        .split(size);

    let inner_layout = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(60), Constraint::Percentage(40)])
        .split(main_layout[1]);

    let header_text = if state.logo_glyph {
        format!("{}  Mewsic", LOGO_GLYPH)
    } else {
        format!("{}  Mewsic", LOGO_FALLBACK)
    };
    let header = Paragraph::new(header_text)
        .alignment(Alignment::Center)
        .style(
            Style::default()
                .fg(state.theme.accent)
                .add_modifier(Modifier::BOLD),
        )
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_type(BorderType::Double)
                .border_style(Style::default().fg(state.theme.primary)),
        );
    f.render_widget(header, main_layout[0]);

    let left_layout = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(3), Constraint::Min(0)])
        .split(inner_layout[0]);

    let search_display = if state.input_mode {
        format!("> {}█", state.input_text)
    } else if state.input_text.is_empty() {
        String::from("> AWAITING QUERY... (Press 'i' or ':')")
    } else {
        format!("> {}", state.input_text)
    };

    let search_border_style = if state.input_mode {
        Style::default()
            .fg(state.theme.accent)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(state.theme.primary)
    };

    let search_box = Paragraph::new(search_display)
        .style(Style::default().fg(state.theme.foreground))
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .title(" Search / Command ")
                .title_alignment(Alignment::Center)
                .border_style(search_border_style),
        );
    f.render_widget(search_box, left_layout[0]);

    let results_border_style = if !state.input_mode {
        Style::default()
            .fg(state.theme.accent)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(state.theme.primary)
    };

    let left_pane_width = (size.width * 60 / 100).saturating_sub(6) as usize;

    if state.needs_list_rebuild || state.cached_list_width != left_pane_width {
        let mut items = Vec::with_capacity(state.active_results().len());

        for track in state.active_results() {
            let mut s = format!(" {} // {}", track.title, track.artist);
            if !track.id.is_empty() && state.liked_ids.contains(&track.id) {
                s = format!("{} {}", LIKED_HEART, s.trim_start());
            }

            let mut lines = Vec::new();
            let mut current_line = String::new();

            for word in s.split_whitespace() {
                if current_line.chars().count() + word.chars().count() + 1 > left_pane_width {
                    if !current_line.is_empty() {
                        lines.push(current_line.clone());
                        current_line.clear();
                        current_line.push_str("    ");
                    }
                }
                if !current_line.is_empty() && current_line != "    " {
                    current_line.push(' ');
                }
                current_line.push_str(word);
            }
            if !current_line.is_empty() {
                lines.push(current_line);
            }
            items.push(lines.join("\n"));
        }

        state.cached_list_width = left_pane_width;
        state.cached_list_text = items;
        state.needs_list_rebuild = false;
    }

    let cached_items_ref = &state.cached_list_text;
    let list_items = cached_items_ref.iter().map(|s| ListItem::new(s.as_str()));

    let results_list = List::new(list_items)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .title(match state.active_list {
                    ActiveList::Search => " Results ",
                    ActiveList::Liked => " Liked ",
                })
                .title_alignment(Alignment::Center)
                .border_style(results_border_style),
        )
        .style(Style::default().fg(state.theme.foreground))
        .highlight_style(
            Style::default()
                .fg(state.theme.background)
                .bg(state.theme.primary)
                .add_modifier(Modifier::BOLD),
        )
        .highlight_symbol(">> ");

    f.render_stateful_widget(results_list, left_layout[1], &mut state.list_state);

    let (display_art, display_track, is_preview) = if state.last_nav_time.is_some() {
        if let Some(idx) = state.list_state.selected() {
            let track_opt = state.active_results().get(idx).cloned();
            if let Some(track) = track_opt {
                (state.preview_art.as_mut(), Some(track), true)
            } else {
                (
                    state.playing_art.as_mut(),
                    state.saved_state.last_track.clone(),
                    false,
                )
            }
        } else {
            (
                state.playing_art.as_mut(),
                state.saved_state.last_track.clone(),
                false,
            )
        }
    } else {
        (
            state.playing_art.as_mut(),
            state.saved_state.last_track.clone(),
            false,
        )
    };

    let right_pane_title = if is_preview {
        " Preview "
    } else {
        " Now Playing "
    };
    let right_pane_block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(state.theme.primary))
        .title(right_pane_title)
        .title_alignment(Alignment::Center);
    let right_inner_area = right_pane_block.inner(inner_layout[1]);
    f.render_widget(right_pane_block, inner_layout[1]);

    let right_layout = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Min(0),
            Constraint::Length(9),
            Constraint::Length(1),
            Constraint::Length(8),
            Constraint::Length(1),
            Constraint::Length(1),
        ])
        .split(right_inner_area);

    let image_h_layout = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Min(0),
            Constraint::Length(18),
            Constraint::Min(0),
        ])
        .split(right_layout[1]);

    let art_outer_area = image_h_layout[1];

    let art_block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(state.theme.primary));

    let art_inner_area = art_block.inner(art_outer_area);
    f.render_widget(art_block, art_outer_area);

    if let Some(protocol) = display_art {
        let image_widget = StatefulImage::new(None).resize(Resize::Fit(None));
        f.render_stateful_widget(image_widget, art_inner_area, protocol);
    }

    let right_text_width = (right_layout[3].width.saturating_sub(4) as usize).max(10);

    let wrap_title =
        |prefix: &str, text: &str, p_style: Style, t_style: Style| -> Vec<Line<'static>> {
            let mut lines = Vec::new();
            let mut current_line = String::new();
            let mut is_first_line = true;

            current_line.push_str(prefix);

            for word in text.split_whitespace() {
                if current_line.chars().count() + word.chars().count() + 1 > right_text_width {
                    if current_line.chars().count() > prefix.chars().count() || !is_first_line {
                        if is_first_line {
                            let text_part = &current_line[prefix.len()..];
                            lines.push(Line::from(vec![
                                Span::styled(prefix.to_string(), p_style),
                                Span::styled(text_part.to_string(), t_style),
                            ]));
                            is_first_line = false;
                        } else {
                            lines.push(Line::from(Span::styled(current_line.clone(), t_style)));
                        }
                        current_line.clear();
                    }
                }
                if !current_line.is_empty() && current_line != prefix {
                    current_line.push(' ');
                }
                current_line.push_str(word);
            }

            if !current_line.is_empty() {
                if is_first_line {
                    let text_part = &current_line[prefix.len()..];
                    lines.push(Line::from(vec![
                        Span::styled(prefix.to_string(), p_style),
                        Span::styled(text_part.to_string(), t_style),
                    ]));
                } else {
                    lines.push(Line::from(Span::styled(current_line, t_style)));
                }
            }
            lines
        };

    let track_info = match display_track {
        Some(ref track) => {
            let mut label = if is_preview {
                String::from("PREVIEW")
            } else {
                String::from("NOW PLAYING")
            };

            if !track.id.is_empty() && state.liked_ids.contains(&track.id) {
                label = if is_preview {
                    format!("{} PREVIEW", LIKED_HEART)
                } else {
                    format!("{} NOW PLAYING", LIKED_HEART)
                };
            }

            let mut lines = vec![Line::from(Span::styled(
                format!("[{}]", label),
                Style::default()
                    .fg(state.theme.accent)
                    .add_modifier(Modifier::BOLD),
            ))];

            lines.extend(wrap_title(
                "TITLE: ",
                &track.title,
                Style::default().fg(state.theme.primary),
                Style::default()
                    .fg(state.theme.foreground)
                    .add_modifier(Modifier::BOLD),
            ));
            lines.extend(wrap_title(
                "ARTIST: ",
                &track.artist,
                Style::default().fg(state.theme.primary),
                Style::default().fg(state.theme.foreground),
            ));

            if !is_preview {
                lines.push(Line::from(""));
                if state.repeating {
                    lines.push(Line::from(Span::styled(
                        "[ REPEATING CURRENT TRACK ]".to_string(),
                        Style::default().fg(state.theme.primary),
                    )));
                } else if let Some(up) = state.upcoming_queue.front() {
                    lines.push(Line::from(Span::styled(
                        "[ UP NEXT ]".to_string(),
                        Style::default().fg(state.theme.primary),
                    )));
                    lines.extend(wrap_title(
                        "",
                        &up.title,
                        Style::default(),
                        Style::default().fg(state.theme.primary),
                    ));
                } else {
                    lines.push(Line::from(Span::styled(
                        "[ CALCULATING NEXT TRACK... ]".to_string(),
                        Style::default().fg(state.theme.primary),
                    )));
                }
            }

            lines
        }
        None => vec![
            Line::from(Span::styled(
                "SYSTEM IDLE",
                Style::default().fg(state.theme.primary),
            )),
            Line::from(Span::styled(
                "Awaiting track selection.",
                Style::default().fg(state.theme.primary),
            )),
        ],
    };

    let info_widget = Paragraph::new(track_info).alignment(Alignment::Center);
    f.render_widget(info_widget, right_layout[3]);

    let volume_label = format!("VOL: {}%", state.saved_state.volume as i32);
    let volume_widget = Paragraph::new(Span::styled(
        volume_label,
        Style::default()
            .fg(state.theme.primary)
            .add_modifier(Modifier::BOLD),
    ))
    .alignment(Alignment::Center);
    f.render_widget(volume_widget, right_layout[4]);

    let pos = if is_preview {
        0.0
    } else {
        state.playback_position
    };
    let dur = if is_preview {
        0.0
    } else {
        state.playback_duration
    };

    let ratio = if dur > 0.0 {
        (pos / dur).clamp(0.0, 1.0)
    } else {
        0.0
    };

    let pos_m = (pos / 60.0).floor() as u64;
    let pos_s = (pos % 60.0).floor() as u64;
    let dur_m = (dur / 60.0).floor() as u64;
    let dur_s = (dur % 60.0).floor() as u64;

    let label = format!("{:02}:{:02} / {:02}:{:02}", pos_m, pos_s, dur_m, dur_s);

    let gauge = Gauge::default()
        .block(Block::default())
        .gauge_style(Style::default().fg(state.theme.primary).bg(Color::Reset))
        .ratio(ratio)
        .label(Span::styled(
            label,
            Style::default().fg(state.theme.foreground),
        ));

    f.render_widget(gauge, right_layout[5]);

    let status_bar = Paragraph::new(state.status_msg.as_str())
        .style(Style::default().fg(state.theme.accent))
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .border_style(Style::default().fg(state.theme.primary)),
        );
    f.render_widget(status_bar, main_layout[2]);
}

#[cfg(test)]
mod font_setup_tests {
    use super::*;

    fn fake_home(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "mewsic-font-test-{}-{}",
            std::process::id(),
            tag
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn installs_then_reports_ready() {
        let home = fake_home("install");
        // Fresh HOME: installs font + snippet, reports just-installed.
        assert_eq!(ensure_custom_font_at(&home), FontSetup::Installed);
        assert_eq!(
            fs::read(home.join(".local/share/fonts/mewsic-icomoon.ttf")).unwrap(),
            ICOMOON_TTF
        );
        assert_eq!(
            fs::read_to_string(home.join(".config/fontconfig/conf.d/99-mewsic-icomoon.conf"))
                .unwrap(),
            FONTCONFIG_SNIPPET
        );
        // Second run sees the byte-identical file: glyph safe to use.
        assert_eq!(ensure_custom_font_at(&home), FontSetup::Ready);
        // Idempotent: no rewrite, still Ready.
        assert_eq!(ensure_custom_font_at(&home), FontSetup::Ready);
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn recognizes_legacy_manual_install() {
        let home = fake_home("legacy");
        let legacy = home.join(".fonts/icomoon.ttf");
        fs::create_dir_all(legacy.parent().unwrap()).unwrap();
        fs::write(&legacy, ICOMOON_TTF).unwrap();
        assert_eq!(ensure_custom_font_at(&home), FontSetup::Ready);
        let _ = fs::remove_dir_all(&home);
    }
}
