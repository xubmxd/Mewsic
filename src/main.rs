use crossterm::{
    event::{self, Event, KeyCode},
    execute,
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
};
use ratatui::{
    backend::{Backend, CrosstermBackend},
    layout::{Constraint, Direction, Layout},
    widgets::{Block, Borders, Paragraph},
    Terminal,
};
use std::{error::Error, io};

fn main() -> Result<(), Box<dyn Error>> {
    // 1. Setup the terminal
    // Raw mode prevents the terminal from intercepting inputs (like Ctrl+C) and hides the cursor
    enable_raw_mode()?;
    let mut stdout = io::stdout();
    // AlternateScreen gives us a clean slate and restores the terminal when we exit
    execute!(stdout, EnterAlternateScreen)?;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;

    // 2. Run the main event loop
    let res = run_app(&mut terminal);

    // 3. Restore the terminal on exit (even if it crashes)
    disable_raw_mode()?;
    execute!(
        terminal.backend_mut(),
        LeaveAlternateScreen
    )?;
    terminal.show_cursor()?;

    if let Err(err) = res {
        println!("{:?}", err);
    }

    Ok(())
}

fn run_app<B: Backend>(terminal: &mut Terminal<B>) -> io::Result<()> {
    loop {
        // Draw the UI frame
        terminal.draw(|f| ui(f))?;

        // Listen for keyboard events
        if event::poll(std::time::Duration::from_millis(50))? {
            if let Event::Key(key) = event::read()? {
                match key.code {
                    // Quit the app on 'q' or Esc
                    KeyCode::Char('q') | KeyCode::Esc => return Ok(()),
                    _ => {}
                }
            }
        }
    }
}

fn ui(f: &mut ratatui::Frame) {
    let size = f.size();

    // Split the screen vertically into: Header (3 lines), Main Content (rest), Status Bar (3 lines)
    let main_layout = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3),
            Constraint::Min(0),
            Constraint::Length(3),
        ])
        .split(size);

    // Split the Main Content horizontally into Left Pane (40%) and Right Pane (60%)
    let inner_layout = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage(40),
            Constraint::Percentage(60),
        ])
        .split(main_layout[1]);

    // Header
    let header = Paragraph::new("  Mewsic (Rust Edition)")
        .block(Block::default().borders(Borders::ALL));
    f.render_widget(header, main_layout[0]);

    // Left Pane (Search Box & Results)
    let left_pane = Paragraph::new("> AWAITING QUERY...")
        .block(Block::default().borders(Borders::ALL).title(" Search & Results "));
    f.render_widget(left_pane, inner_layout[0]);

    // Right Pane (Volume, Art, Progress)
    let right_pane = Paragraph::new("SYSTEM IDLE\n\nAwaiting track selection.")
        .block(Block::default().borders(Borders::ALL).title(" Dashboard "));
    f.render_widget(right_pane, inner_layout[1]);

    // Status Bar
    let status_bar = Paragraph::new("SYS_STATUS: TUI SKELETON READY")
        .block(Block::default().borders(Borders::ALL));
    f.render_widget(status_bar, main_layout[2]);
}
