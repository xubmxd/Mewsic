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
    last_theme_check: Instant,
    preview_gen: Arc<AtomicU64>,
    playing_gen: Arc<AtomicU64>,
    pending_auto_advance: bool,
    retry_count: u8,
    load_start_time: Option<Instant>,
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
    let url = format!("https://www.youtube.com/watch?v={}", track.id);

    state.playback_state = PlaybackState::Loading;
    state.retry_count = 0;
    state.load_start_time = Some(Instant::now());

    if let Err(e) = state.mpv.command("loadfile", &[&url, "replace"]) {
        state.status_msg = format!("[PLAYBACK] Playback failed: {}", e);
        state.playback_state = PlaybackState::Failed;
    } else {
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

    let mpv = Mpv::new()?;
    mpv.set_property("ytdl", true)?;
    mpv.set_property("ytdl-format", "bestaudio/best")?;
    mpv.set_property(
        "ytdl-raw-options",
        "extractor-args=youtube:player_client=android",
    )?;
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

    let (tx, mut rx) = mpsc::channel::<AppEvent>(8);
    let picker = Picker::from_query_stdio().unwrap_or_else(|_| Picker::from_fontsize((8, 16)));

    let mut initial_theme = AppTheme::default();
    let mut initial_mtime = None;
    if let Some((theme, mtime)) = load_pywal_theme() {
        initial_theme = theme;
        initial_mtime = Some(mtime);
    }

    let mut state = AppState {
        input_mode: false,
        input_text: String::new(),
        search_results: Vec::new(),
        active_list: ActiveList::Search,

        needs_list_rebuild: true,
        cached_list_width: 0,
        cached_list_text: Vec::new(),

        status_msg: format!(
            "SYS_STATUS: READY. [LIMIT: {}] Press 'i' to search, ':' for commands.",
            config.search_limit
        ),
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
        last_theme_check: Instant::now(),
        preview_gen: Arc::new(AtomicU64::new(0)),
        playing_gen: Arc::new(AtomicU64::new(0)),
        pending_auto_advance: false,
        retry_count: 0,
        load_start_time: None,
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
                if start.elapsed() >= Duration::from_secs(10) {
                    if state.retry_count < 3 {
                        state.retry_count += 1;
                        state.status_msg = format!(
                            "[PLAYBACK] Fetch timed out. Retrying ({}/3)...",
                            state.retry_count
                        );
                        if let Some(track) = &state.saved_state.last_track {
                            let url = format!("https://www.youtube.com/watch?v={}", track.id);
                            let _ = state.mpv.command("loadfile", &[&url, "replace"]);
                            state.load_start_time = Some(Instant::now());
                        }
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
                    libmpv2::events::Event::EndFile(reason) => match reason {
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
                                    if state.retry_count < 3 {
                                        state.retry_count += 1;
                                        state.status_msg = format!(
                                            "[PLAYBACK] Stream failed. Retrying ({}/3)...",
                                            state.retry_count
                                        );

                                        if let Some(track) = &state.saved_state.last_track {
                                            let url = format!(
                                                "https://www.youtube.com/watch?v={}",
                                                track.id
                                            );
                                            let _ =
                                                state.mpv.command("loadfile", &[&url, "replace"]);
                                            state.playback_state = PlaybackState::Loading;
                                            state.load_start_time = Some(Instant::now());
                                        }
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

    let header = Paragraph::new("  Mewsic")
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
                s = format!("  {}", s.trim_start());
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
            let mut label = if is_preview { "PREVIEW" } else { "NOW PLAYING" };

            if !track.id.is_empty() && state.liked_ids.contains(&track.id) {
                label = if is_preview {
                    "  PREVIEW"
                } else {
                    "  NOW PLAYING"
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
