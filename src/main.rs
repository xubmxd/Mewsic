use crossterm::{
    event::{self, Event, KeyCode},
    execute,
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
};
use directories::ProjectDirs;
use image::DynamicImage;
use libmpv2::Mpv;
use ratatui::{
    backend::CrosstermBackend,
    layout::{Constraint, Direction, Layout},
    style::{Color, Modifier, Style},
    widgets::{Block, Borders, List, ListItem, ListState, Paragraph},
    Terminal,
};
use ratatui_image::{picker::Picker, protocol::StatefulProtocol, StatefulImage};
use rs_ytmusic_api::MusicClient;
use serde::{Deserialize, Serialize};
use std::{
    error::Error,
    fs, io,
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

enum AppEvent {
    SearchCompleted(Vec<SongResult>),
    SearchError(String),
    PlayingArtLoaded(String, DynamicImage),
    PreviewArtLoaded(String, DynamicImage),
}

#[derive(Clone, Serialize, Deserialize, Debug)]
struct SongResult {
    title: String,
    artist: String,
    id: String,
}

#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct AppConfig {
    pub search_limit: usize,
    pub volume_up_bind: char,
    pub volume_down_bind: char,
    pub play_pause_bind: char,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            search_limit: 12,
            volume_up_bind: '=',
            volume_down_bind: '-',
            play_pause_bind: ' ',
        }
    }
}

#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct SavedState {
    pub volume: f64,
    pub last_track: Option<SongResult>,
}

impl Default for SavedState {
    fn default() -> Self {
        Self {
            volume: 100.0,
            last_track: None,
        }
    }
}

struct AppState {
    input_mode: bool,
    input_text: String,
    search_results: Vec<SongResult>,
    cached_list_strings: Vec<String>,
    status_msg: String,
    config: AppConfig,
    list_state: ListState,
    mpv: Mpv,
    saved_state: SavedState,
    picker: Picker,
    client: Arc<MusicClient>,
    playing_art: Option<StatefulProtocol>,
    preview_art: Option<StatefulProtocol>,
    playing_task: Option<JoinHandle<()>>,
    preview_task: Option<JoinHandle<()>>,
    last_nav_time: Option<Instant>,
    preview_target_id: Option<String>,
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

fn fetch_playing_art(track_id: String, tx: mpsc::Sender<AppEvent>) -> JoinHandle<()> {
    tokio::spawn(async move {
        let url = format!("https://i.ytimg.com/vi/{}/hqdefault.jpg", track_id);
        if let Ok(resp) = reqwest::get(&url).await {
            if let Ok(bytes) = resp.bytes().await {
                if let Ok(img) = image::load_from_memory(&bytes) {
                    let _ = tx.send(AppEvent::PlayingArtLoaded(track_id, img)).await;
                }
            }
        }
    })
}

fn fetch_preview_art(track_id: String, tx: mpsc::Sender<AppEvent>) -> JoinHandle<()> {
    tokio::spawn(async move {
        let url = format!("https://i.ytimg.com/vi/{}/hqdefault.jpg", track_id);
        if let Ok(resp) = reqwest::get(&url).await {
            if let Ok(bytes) = resp.bytes().await {
                if let Ok(img) = image::load_from_memory(&bytes) {
                    let _ = tx.send(AppEvent::PreviewArtLoaded(track_id, img)).await;
                }
            }
        }
    })
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen)?;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;

    let config = load_config();
    let saved_state = load_saved_state();
    
    // Initialize MusicClient exactly once
    let music_client = Arc::new(MusicClient::new().init().await.map_err(|e| e.to_string())?);

    let mpv = Mpv::new()?;
    mpv.set_property("ytdl", true)?;
    mpv.set_property("ytdl-format", "bestaudio/best")?;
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

    let (tx, mut rx) = mpsc::channel::<AppEvent>(32);
    let picker = Picker::from_query_stdio().unwrap_or_else(|_| Picker::from_fontsize((8, 16)));

    let mut initial_msg = format!("SYS_STATUS: READY. [CONFIG LIMIT: {}] Press 'i' or 'Tab' to search, 'q' to quit.", config.search_limit);
    let mut init_playing_task = None;

    if let Some(track) = &saved_state.last_track {
        let url = format!("https://www.youtube.com/watch?v={}", track.id);
        if mpv.command("loadfile", &[&url, "replace"]).is_ok() {
            let _ = mpv.set_property("pause", true);
            initial_msg = format!("SYS_STATUS: RESTORED -> {} // {} (PAUSED)", track.title, track.artist);
            init_playing_task = Some(fetch_playing_art(track.id.clone(), tx.clone()));
        }
    }

    let mut state = AppState {
        input_mode: false,
        input_text: String::new(),
        search_results: Vec::new(),
        cached_list_strings: Vec::new(),
        status_msg: initial_msg,
        config,
        list_state: ListState::default(),
        mpv,
        saved_state,
        picker,
        client: music_client,
        playing_art: None,
        preview_art: None,
        playing_task: init_playing_task,
        preview_task: None,
        last_nav_time: None,
        preview_target_id: None,
    };

    loop {
        if let Some(nav_time) = state.last_nav_time {
            let elapsed = nav_time.elapsed();
            if elapsed >= Duration::from_secs(5) {
                if let Some(task) = state.preview_task.take() {
                    task.abort();
                }
                state.preview_art = None;
                state.last_nav_time = None;
                state.preview_target_id = None;
            } else if elapsed >= Duration::from_millis(300) {
                if let Some(id) = state.preview_target_id.take() {
                    if let Some(task) = state.preview_task.take() {
                        task.abort();
                    }
                    state.preview_task = Some(fetch_preview_art(id, tx.clone()));
                }
            }
        }

        while let Ok(event) = rx.try_recv() {
            match event {
                AppEvent::SearchCompleted(results) => {
                    state.search_results = results;
                    
                    // Cache the formatting to avoid per-frame allocations
                    state.cached_list_strings = state.search_results.iter()
                        .map(|res| format!(" {} // {}", res.title, res.artist))
                        .collect();

                    if !state.search_results.is_empty() {
                        state.list_state.select(Some(0));
                        state.last_nav_time = Some(Instant::now());
                        
                        if let Some(task) = state.preview_task.take() {
                            task.abort();
                        }
                        state.preview_art = None;
                        state.preview_target_id = Some(state.search_results[0].id.clone());
                    } else {
                        state.list_state.select(None);
                        state.last_nav_time = None;
                        if let Some(task) = state.preview_task.take() {
                            task.abort();
                        }
                        state.preview_art = None;
                        state.preview_target_id = None;
                    }
                    state.status_msg = "SYS_STATUS: SEARCH COMPLETE. DATA RECEIVED.".to_string();
                }
                AppEvent::SearchError(err) => {
                    state.status_msg = format!("SYS_ERR: {}", err);
                }
                AppEvent::PlayingArtLoaded(id, img) => {
                    if let Some(track) = &state.saved_state.last_track {
                        if track.id == id {
                            state.playing_art = Some(state.picker.new_resize_protocol(img));
                        }
                    }
                }
                AppEvent::PreviewArtLoaded(id, img) => {
                    if let Some(idx) = state.list_state.selected() {
                        if let Some(track) = state.search_results.get(idx) {
                            if track.id == id {
                                state.preview_art = Some(state.picker.new_resize_protocol(img));
                            }
                        }
                    }
                }
            }
        }

        terminal.draw(|f| ui(f, &mut state))?;

        if event::poll(Duration::from_millis(50))? {
            if let Event::Key(key) = event::read()? {
                if state.input_mode {
                    match key.code {
                        KeyCode::Enter => {
                            state.input_mode = false;
                            state.status_msg = format!("SYS_STATUS: FETCHING DATA FOR '{}'...", state.input_text.to_uppercase());
                            
                            let query = state.input_text.clone();
                            let limit = state.config.search_limit;
                            let tx_clone = tx.clone();
                            let client_clone = state.client.clone();
                            
                            // Abort preview processing during a new search
                            if let Some(task) = state.preview_task.take() {
                                task.abort();
                            }
                            state.preview_art = None;
                            state.preview_target_id = None;
                            state.last_nav_time = None;
                            
                            tokio::spawn(async move {
                                match perform_search(client_clone, &query, limit).await {
                                    Ok(results) => {
                                        let _ = tx_clone.send(AppEvent::SearchCompleted(results)).await;
                                    }
                                    Err(e) => {
                                        let _ = tx_clone.send(AppEvent::SearchError(e.to_string())).await;
                                    }
                                }
                            });
                        }
                        KeyCode::Char(c) => {
                            state.input_text.push(c);
                        }
                        KeyCode::Backspace => {
                            state.input_text.pop();
                        }
                        KeyCode::Esc => {
                            state.input_mode = false;
                            state.status_msg = "SYS_STATUS: SEARCH ABORTED.".to_string();
                        }
                        KeyCode::Tab => {
                            state.input_mode = false;
                            state.status_msg = "SYS_STATUS: RESULTS FOCUSED. Press 'Tab' or 'i' to search.".to_string();
                        }
                        _ => {}
                    }
                } else {
                    match key.code {
                        KeyCode::Char('q') | KeyCode::Esc => break,
                        KeyCode::Char('i') => {
                            state.input_mode = true;
                            state.status_msg = "SYS_STATUS: INPUT MODE ACTIVE. TYPE QUERY...".to_string();
                        }
                        KeyCode::Tab => {
                            state.input_mode = true;
                            state.status_msg = "SYS_STATUS: INPUT MODE ACTIVE. TYPE QUERY...".to_string();
                        }
                        KeyCode::Down | KeyCode::Char('j') => {
                            if !state.search_results.is_empty() {
                                let i = match state.list_state.selected() {
                                    Some(i) => {
                                        if i >= state.search_results.len() - 1 {
                                            0
                                        } else {
                                            i + 1
                                        }
                                    }
                                    None => 0,
                                };
                                state.list_state.select(Some(i));
                                
                                // Cancel active preview fetch
                                if let Some(task) = state.preview_task.take() {
                                    task.abort();
                                }
                                state.preview_art = None;
                                state.last_nav_time = Some(Instant::now());
                                
                                if let Some(track) = state.search_results.get(i) {
                                    state.preview_target_id = Some(track.id.clone());
                                }
                            }
                        }
                        KeyCode::Up | KeyCode::Char('k') => {
                            if !state.search_results.is_empty() {
                                let i = match state.list_state.selected() {
                                    Some(i) => {
                                        if i == 0 {
                                            state.search_results.len() - 1
                                        } else {
                                            i - 1
                                        }
                                    }
                                    None => 0,
                                };
                                state.list_state.select(Some(i));
                                
                                // Cancel active preview fetch
                                if let Some(task) = state.preview_task.take() {
                                    task.abort();
                                }
                                state.preview_art = None;
                                state.last_nav_time = Some(Instant::now());
                                
                                if let Some(track) = state.search_results.get(i) {
                                    state.preview_target_id = Some(track.id.clone());
                                }
                            }
                        }
                        KeyCode::Enter => {
                            if let Some(i) = state.list_state.selected() {
                                if let Some(track) = state.search_results.get(i) {
                                    state.status_msg = format!("SYS_STATUS: BUFFERING -> {} // {}", track.title, track.artist);
                                    let url = format!("https://www.youtube.com/watch?v={}", track.id);
                                    if let Err(e) = state.mpv.command("loadfile", &[&url, "replace"]) {
                                        state.status_msg = format!("SYS_ERR: PLAYBACK FAILED - {}", e);
                                    } else {
                                        let _ = state.mpv.set_property("pause", false);
                                        state.saved_state.last_track = Some(track.clone());
                                        save_state(&state.saved_state);
                                        
                                        // Hard reset of preview flow
                                        if let Some(task) = state.preview_task.take() {
                                            task.abort();
                                        }
                                        if let Some(task) = state.playing_task.take() {
                                            task.abort();
                                        }
                                        state.preview_art = None;
                                        state.last_nav_time = None;
                                        state.preview_target_id = None;
                                        
                                        // Spawn single authoritative playing art fetch
                                        state.playing_task = Some(fetch_playing_art(track.id.clone(), tx.clone()));
                                    }
                                }
                            }
                        }
                        KeyCode::Char(c) if c == state.config.volume_up_bind => {
                            if let Ok(vol) = state.mpv.get_property::<f64>("volume") {
                                let new_vol = (vol + 10.0).clamp(0.0, 100.0);
                                let _ = state.mpv.set_property("volume", new_vol);
                                state.saved_state.volume = new_vol;
                                save_state(&state.saved_state);
                                state.status_msg = format!("SYS_STATUS: VOLUME INCREASED ({}%)", new_vol as i32);
                            }
                        }
                        KeyCode::Char(c) if c == state.config.volume_down_bind => {
                            if let Ok(vol) = state.mpv.get_property::<f64>("volume") {
                                let new_vol = (vol - 10.0).clamp(0.0, 100.0);
                                let _ = state.mpv.set_property("volume", new_vol);
                                state.saved_state.volume = new_vol;
                                save_state(&state.saved_state);
                                state.status_msg = format!("SYS_STATUS: VOLUME DECREASED ({}%)", new_vol as i32);
                            }
                        }
                        KeyCode::Char(c) if c == state.config.play_pause_bind => {
                            if let Ok(paused) = state.mpv.get_property::<bool>("pause") {
                                let _ = state.mpv.set_property("pause", !paused);
                                state.status_msg = if !paused {
                                    "SYS_STATUS: PLAYBACK PAUSED".to_string()
                                } else {
                                    "SYS_STATUS: PLAYBACK RESUMED".to_string()
                                };
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
    }

    disable_raw_mode()?;
    execute!(terminal.backend_mut(), LeaveAlternateScreen)?;
    terminal.show_cursor()?;

    Ok(())
}

async fn perform_search(client: Arc<MusicClient>, query: &str, limit: usize) -> Result<Vec<SongResult>, Box<dyn Error + Send + Sync>> {
    let songs = client.find_songs(query).await.map_err(|e| e.to_string())?;
    
    let mut parsed_results = Vec::new();
    
    for song in songs.into_iter().take(limit) {
        parsed_results.push(SongResult {
            title: song.name,
            artist: song.artist.name,
            id: song.video_id,
        });
    }
    
    Ok(parsed_results)
}

fn ui(f: &mut ratatui::Frame, state: &mut AppState) {
    let size = f.size();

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
        .constraints([
            Constraint::Percentage(50),
            Constraint::Percentage(50),
        ])
        .split(main_layout[1]);

    let header = Paragraph::new(" Mewsic (Rust Edition)")
        .block(Block::default().borders(Borders::ALL));
    f.render_widget(header, main_layout[0]);

    let left_layout = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3),
            Constraint::Min(0),
        ])
        .split(inner_layout[0]);

    let search_display = if state.input_mode {
        format!("> {}█", state.input_text)
    } else {
        if state.input_text.is_empty() {
            "> AWAITING QUERY... (Press 'i' or 'Tab')".to_string()
        } else {
            format!("> {}", state.input_text)
        }
    };

    let search_border_style = if state.input_mode {
        Style::default().fg(Color::Green)
    } else {
        Style::default()
    };

    let search_box = Paragraph::new(search_display)
        .block(Block::default().borders(Borders::ALL).title(" Search ").border_style(search_border_style));
    f.render_widget(search_box, left_layout[0]);

    // Construct ListItems directly from the cached format strings
    let list_items: Vec<ListItem> = state
        .cached_list_strings
        .iter()
        .map(|s| ListItem::new(s.as_str()))
        .collect();

    let results_border_style = if !state.input_mode {
        Style::default().fg(Color::Green)
    } else {
        Style::default()
    };

    let results_list = List::new(list_items)
        .block(Block::default().borders(Borders::ALL).title(" Results ").border_style(results_border_style))
        .highlight_style(Style::default().add_modifier(Modifier::REVERSED))
        .highlight_symbol(">> ");

    f.render_stateful_widget(results_list, left_layout[1], &mut state.list_state);

    let (display_art, display_track, is_preview) = if state.last_nav_time.is_some() {
        if let Some(idx) = state.list_state.selected() {
            if let Some(track) = state.search_results.get(idx) {
                (state.preview_art.as_mut(), Some(track), true)
            } else {
                (state.playing_art.as_mut(), state.saved_state.last_track.as_ref(), false)
            }
        } else {
            (state.playing_art.as_mut(), state.saved_state.last_track.as_ref(), false)
        }
    } else {
        (state.playing_art.as_mut(), state.saved_state.last_track.as_ref(), false)
    };

    let right_pane_title = if is_preview { " Preview " } else { " Now Playing " };
    let right_pane_block = Block::default().borders(Borders::ALL).title(right_pane_title);
    let right_inner_area = right_pane_block.inner(inner_layout[1]);
    f.render_widget(right_pane_block, inner_layout[1]);

    let right_layout = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Min(0),
            Constraint::Length(4),
        ])
        .split(right_inner_area);

    if let Some(protocol) = display_art {
        let image_widget = StatefulImage::new(None);
        f.render_stateful_widget(image_widget, right_layout[0], protocol);
    }

    let track_info = match display_track {
        Some(track) => {
            let label = if is_preview { "PREVIEW" } else { "NOW PLAYING" };
            format!(" \n [{}]\n TITLE: {}\n ARTIST: {}", label, track.title, track.artist)
        }
        None => " \n SYSTEM IDLE\n Awaiting track selection.".to_string(),
    };

    let info_widget = Paragraph::new(track_info);
    f.render_widget(info_widget, right_layout[1]);

    let status_bar = Paragraph::new(state.status_msg.clone())
        .block(Block::default().borders(Borders::ALL));
    f.render_widget(status_bar, main_layout[2]);
}
