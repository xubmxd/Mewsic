use crossterm::{
    event::{self, Event, KeyCode},
    execute,
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
};
use directories::ProjectDirs;
use ratatui::{
    backend::{Backend, CrosstermBackend},
    layout::{Constraint, Direction, Layout},
    widgets::{Block, Borders, List, ListItem, Paragraph},
    Terminal,
};
use rs_ytmusic_api::MusicClient;
use serde::{Deserialize, Serialize};
use std::{error::Error, fs, io, path::PathBuf, time::Duration};
use tokio::sync::mpsc;

enum AppEvent {
    SearchCompleted(Vec<SongResult>),
    SearchError(String),
}

#[derive(Clone)]
struct SongResult {
    title: String,
    artist: String,
    id: String,
}

#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct AppConfig {
    pub search_limit: usize,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self { search_limit: 12 }
    }
}

struct AppState {
    input_mode: bool,
    input_text: String,
    search_results: Vec<SongResult>,
    status_msg: String,
    config: AppConfig,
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

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen)?;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;

    let config = load_config();

    let mut state = AppState {
        input_mode: false,
        input_text: String::new(),
        search_results: Vec::new(),
        status_msg: format!("SYS_STATUS: READY. [CONFIG LIMIT: {}] Press 'i' to search, 'q' to quit.", config.search_limit),
        config,
    };

    let (tx, mut rx) = mpsc::channel::<AppEvent>(32);

    loop {
        while let Ok(event) = rx.try_recv() {
            match event {
                AppEvent::SearchCompleted(results) => {
                    state.search_results = results;
                    state.status_msg = "SYS_STATUS: SEARCH COMPLETE. DATA RECEIVED.".to_string();
                }
                AppEvent::SearchError(err) => {
                    state.status_msg = format!("SYS_ERR: {}", err);
                }
            }
        }

        terminal.draw(|f| ui(f, &state))?;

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
                            
                            tokio::spawn(async move {
                                match perform_search(&query, limit).await {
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
                        _ => {}
                    }
                } else {
                    match key.code {
                        KeyCode::Char('q') | KeyCode::Esc => break,
                        KeyCode::Char('i') => {
                            state.input_mode = true;
                            state.input_text.clear();
                            state.status_msg = "SYS_STATUS: INPUT MODE ACTIVE. TYPE QUERY...".to_string();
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

async fn perform_search(query: &str, limit: usize) -> Result<Vec<SongResult>, Box<dyn Error + Send + Sync>> {
    let client = MusicClient::new().init().await.map_err(|e| e.to_string())?;
    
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

fn ui(f: &mut ratatui::Frame, state: &AppState) {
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
            Constraint::Percentage(40),
            Constraint::Percentage(60),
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
            "> AWAITING QUERY... (Press 'i')".to_string()
        } else {
            format!("> {}", state.input_text)
        }
    };

    let search_box = Paragraph::new(search_display)
        .block(Block::default().borders(Borders::ALL).title(" Search "));
    f.render_widget(search_box, left_layout[0]);

    let list_items: Vec<ListItem> = state
        .search_results
        .iter()
        .map(|res| ListItem::new(format!(" > {} // {}", res.title, res.artist)))
        .collect();

    let results_list = List::new(list_items)
        .block(Block::default().borders(Borders::ALL).title(" Results "));
    f.render_widget(results_list, left_layout[1]);

    let right_pane = Paragraph::new("SYSTEM IDLE\n\nAwaiting track selection.")
        .block(Block::default().borders(Borders::ALL).title(" Dashboard "));
    f.render_widget(right_pane, inner_layout[1]);

    let status_bar = Paragraph::new(state.status_msg.clone())
        .block(Block::default().borders(Borders::ALL));
    f.render_widget(status_bar, main_layout[2]);
}
