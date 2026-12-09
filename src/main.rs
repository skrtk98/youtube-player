use youtube_player::cli::{self, parse_args};
use youtube_player::{player, proc, youtube};

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::Result;
use ratatui::DefaultTerminal;
use ratatui::Frame;
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::layout::{Constraint, Layout, Position};
use ratatui::style::{Color, Modifier, Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, List, ListItem, ListState, Paragraph};

use player::{Backend, Outcome, Playback};
use youtube::{SearchJob, Source, Video, YtOptions};

const SEARCH_LIMIT: usize = 20;

#[derive(PartialEq, Eq)]
enum Mode {
    Input,
    Browse,
}

struct App {
    mode: Mode,
    input: String,
    /// Cursor position in `input`, counted in chars.
    cursor: usize,
    videos: Vec<Video>,
    list: ListState,
    status: String,
    /// The in-flight search. Replacing or dropping it kills the old search.
    search: Option<SearchJob>,
    /// Set when the query is edited after the current search started; then a
    /// finishing search must not move focus away from the input box.
    edited_since_search: bool,
    backend: Backend,
    source: Source,
    opts: YtOptions,
    playback: Option<Playback>,
    quit: bool,
}

impl App {
    fn new(backend: Backend, source: Source, opts: YtOptions, initial_query: String) -> Self {
        let cursor = initial_query.chars().count();
        let mut app = App {
            mode: Mode::Input,
            input: initial_query,
            cursor,
            videos: Vec::new(),
            list: ListState::default(),
            status: format!("player: {} — type a query and press Enter", backend.name()),
            search: None,
            edited_since_search: false,
            backend,
            source,
            opts,
            playback: None,
            quit: false,
        };
        if !app.input.trim().is_empty() {
            app.start_search();
        }
        app
    }

    fn start_search(&mut self) {
        let query = self.input.trim().to_string();
        if query.is_empty() {
            return;
        }
        // Drop (kill) any previous search before starting a new one.
        self.search = None;
        self.edited_since_search = false;
        match SearchJob::start(&query, SEARCH_LIMIT, self.source, &self.opts) {
            Ok(job) => {
                self.status = format!("searching {} for \"{query}\"...", self.source.label());
                self.search = Some(job);
            }
            Err(e) => self.status = format!("search failed: {e:#}"),
        }
    }

    fn poll(&mut self) {
        if let Some(result) = self.search.as_mut().and_then(|j| j.poll()) {
            self.search = None;
            match result {
                Ok(videos) => {
                    self.status = format!("{} results", videos.len());
                    self.videos = videos;
                    self.list.select(if self.videos.is_empty() {
                        None
                    } else {
                        Some(0)
                    });
                    // Only move focus if the user hasn't started editing a new
                    // query meanwhile; otherwise their keystrokes would turn
                    // into browse commands (q = quit, Enter = play, ...).
                    if !self.videos.is_empty() && !self.edited_since_search {
                        self.mode = Mode::Browse;
                    }
                }
                Err(e) => self.status = format!("search failed: {e:#}"),
            }
        }
        if let Some(outcome) = self.playback.as_mut().and_then(|p| p.poll()) {
            let pb = self.playback.take().expect("polled above");
            match outcome {
                // Music plays through the result list like an album.
                Outcome::Finished if pb.video.source == Source::Music => {
                    if !self.play_after(&pb.video.id, pb.audio_only) {
                        self.status = format!("finished: {}", pb.video.title);
                    }
                }
                Outcome::Finished => self.status = format!("finished: {}", pb.video.title),
                Outcome::Stopped => self.status = format!("stopped: {}", pb.video.title),
                Outcome::Failed(why) => {
                    self.status = format!("playback failed ({why}): {}", pb.video.title)
                }
            }
        }
    }

    /// Play the entry after `id` in the current results. Returns false if
    /// `id` is not in the list or is the last entry.
    fn play_after(&mut self, id: &str, audio_only: bool) -> bool {
        let Some(i) = self.videos.iter().position(|v| v.id == id) else {
            return false;
        };
        if i + 1 >= self.videos.len() {
            return false;
        }
        self.list.select(Some(i + 1));
        self.play_selected(audio_only);
        true
    }

    fn play_next(&mut self) {
        if let Some(pb) = &self.playback {
            let (id, audio) = (pb.video.id.clone(), pb.audio_only);
            if !self.play_after(&id, audio) {
                self.status = "no next entry".to_string();
            }
        }
    }

    fn toggle_source(&mut self) {
        self.source = self.source.toggled();
        self.status = format!("source: {}", self.source.label());
        if !self.input.trim().is_empty() {
            self.start_search();
        }
    }

    fn play_selected(&mut self, audio_only: bool) {
        let Some(video) = self
            .list
            .selected()
            .and_then(|i| self.videos.get(i))
            .cloned()
        else {
            return;
        };
        // Stop the current playback first (Drop kills the processes).
        self.playback = None;
        match player::play(self.backend, &video, audio_only, &self.opts, None) {
            Ok(pb) => {
                self.status = format!(
                    "{} {}",
                    if audio_only {
                        "♪ playing audio:"
                    } else {
                        "▶ playing:"
                    },
                    video.title
                );
                self.playback = Some(pb);
            }
            Err(e) => self.status = format!("playback failed: {e:#}"),
        }
    }

    fn stop(&mut self) {
        if let Some(pb) = self.playback.take() {
            self.status = format!("stopped: {}", pb.video.title);
        }
    }

    fn on_key(&mut self, key: KeyEvent) {
        if key.kind != KeyEventKind::Press {
            return;
        }
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            self.quit = true;
            return;
        }
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('t') {
            self.toggle_source();
            return;
        }
        match self.mode {
            Mode::Input => self.on_input_key(key),
            Mode::Browse => self.on_browse_key(key),
        }
    }

    fn byte_index(&self) -> usize {
        self.input
            .char_indices()
            .nth(self.cursor)
            .map_or(self.input.len(), |(i, _)| i)
    }

    fn on_input_key(&mut self, key: KeyEvent) {
        if matches!(
            key.code,
            KeyCode::Char(_) | KeyCode::Backspace | KeyCode::Delete
        ) {
            self.edited_since_search = true;
        }
        match key.code {
            KeyCode::Enter => self.start_search(),
            KeyCode::Esc | KeyCode::Tab => {
                if !self.videos.is_empty() {
                    self.mode = Mode::Browse;
                }
            }
            KeyCode::Char(c) => {
                let i = self.byte_index();
                self.input.insert(i, c);
                self.cursor += 1;
            }
            KeyCode::Backspace if self.cursor > 0 => {
                self.cursor -= 1;
                let i = self.byte_index();
                self.input.remove(i);
            }
            KeyCode::Delete if self.cursor < self.input.chars().count() => {
                let i = self.byte_index();
                self.input.remove(i);
            }
            KeyCode::Left => self.cursor = self.cursor.saturating_sub(1),
            KeyCode::Right => self.cursor = (self.cursor + 1).min(self.input.chars().count()),
            KeyCode::Home => self.cursor = 0,
            KeyCode::End => self.cursor = self.input.chars().count(),
            _ => {}
        }
    }

    fn on_browse_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Char('q') => self.quit = true,
            KeyCode::Char('/') | KeyCode::Char('i') | KeyCode::Tab => self.mode = Mode::Input,
            KeyCode::Down | KeyCode::Char('j') => self.list.select_next(),
            KeyCode::Up | KeyCode::Char('k') => self.list.select_previous(),
            KeyCode::Home | KeyCode::Char('g') => self.list.select_first(),
            KeyCode::End | KeyCode::Char('G') => self.list.select_last(),
            // Music defaults to audio only; YouTube defaults to video.
            KeyCode::Enter | KeyCode::Char('p') => self.play_selected(self.source == Source::Music),
            KeyCode::Char('a') => self.play_selected(true),
            KeyCode::Char('v') => self.play_selected(false),
            KeyCode::Char('n') => self.play_next(),
            KeyCode::Char('m') => self.toggle_source(),
            KeyCode::Char('s') | KeyCode::Esc => self.stop(),
            _ => {}
        }
    }

    fn draw(&mut self, frame: &mut Frame) {
        let [search_area, list_area, status_area, help_area] = Layout::vertical([
            Constraint::Length(3),
            Constraint::Min(3),
            Constraint::Length(1),
            Constraint::Length(1),
        ])
        .areas(frame.area());

        let focused = Style::default().fg(Color::Yellow);
        let search_block = Block::bordered().title(format!(" Search {} ", self.source.label()));
        let search_block = if self.mode == Mode::Input {
            search_block.border_style(focused)
        } else {
            search_block
        };
        // Scroll the input horizontally so the cursor stays visible.
        let inner_width = usize::from(search_area.width.saturating_sub(2));
        // Drop whole chars from the left (never half of a wide char) until the
        // text before the cursor fits with one cell left for the cursor.
        let mut skip = 0;
        let mut prefix_width =
            Line::from(self.input.chars().take(self.cursor).collect::<String>()).width();
        let chars: Vec<char> = self.input.chars().collect();
        while prefix_width > inner_width.saturating_sub(1) && skip < self.cursor {
            prefix_width -= Line::from(chars[skip].to_string()).width();
            skip += 1;
        }
        let visible: String = chars[skip..].iter().collect();
        frame.render_widget(Paragraph::new(visible).block(search_block), search_area);
        if self.mode == Mode::Input {
            let offset = prefix_width.min(inner_width.saturating_sub(1));
            let x = usize::from(search_area.x) + 1 + offset;
            frame.set_cursor_position(Position::new(
                u16::try_from(x).unwrap_or(u16::MAX),
                search_area.y + 1,
            ));
        }

        let playing = self
            .playback
            .as_ref()
            .map(|p| (p.video.id.as_str(), p.audio_only));
        let items: Vec<ListItem> = self
            .videos
            .iter()
            .map(|v| {
                let marker = match playing {
                    Some((id, audio)) if id == v.id => {
                        if audio {
                            "♪ "
                        } else {
                            "▶ "
                        }
                    }
                    _ => "  ",
                };
                ListItem::new(Line::from(vec![
                    Span::raw(marker),
                    Span::styled(
                        format!("{:>8} ", v.duration_label()),
                        Style::default().fg(Color::Cyan),
                    ),
                    Span::raw(v.title.clone()),
                    Span::styled(
                        format!("  {}", v.channel),
                        Style::default().fg(Color::DarkGray),
                    ),
                ]))
            })
            .collect();
        let list_block = Block::bordered().title(" Results ");
        let list_block = if self.mode == Mode::Browse {
            list_block.border_style(focused)
        } else {
            list_block
        };
        let list = List::new(items)
            .block(list_block)
            .highlight_style(Style::default().add_modifier(Modifier::REVERSED));
        frame.render_stateful_widget(list, list_area, &mut self.list);

        let spinner = if self.search.is_some() { "⏳ " } else { "" };
        frame.render_widget(
            Paragraph::new(format!("{spinner}{}", self.status)).green(),
            status_area,
        );

        let help = match self.mode {
            Mode::Input => "Enter: search  Esc/Tab: results  Ctrl-T: YouTube/Music  Ctrl-C: quit",
            Mode::Browse => {
                "j/k: move  Enter: play  a: audio  v: video  n: next  s: stop  m: YouTube/Music  /: search  q: quit"
            }
        };
        frame.render_widget(Paragraph::new(help).dark_gray(), help_area);
    }
}

/// Watch stdin (the terminal) for hangup on a dedicated thread. When the
/// terminal disappears, crossterm's reader spins forever on EOF inside
/// `event::poll`, so the main loop can never notice; this thread kills all
/// player/search process groups and exits the process instead.
fn spawn_tty_watchdog() {
    // Watch the controlling terminal itself (crossterm reads /dev/tty when
    // stdin is not a tty), not fd 0: a piped stdin reaching EOF is not a hangup.
    let Ok(tty) = std::fs::File::open("/dev/tty") else {
        return;
    };
    std::thread::spawn(move || {
        use std::os::fd::AsRawFd;
        loop {
            let mut pfd = libc::pollfd {
                fd: tty.as_raw_fd(),
                events: 0, // only POLLHUP/POLLERR/POLLNVAL are reported
                revents: 0,
            };
            // SAFETY: one valid pollfd; blocks until hangup.
            let rc = unsafe { libc::poll(&mut pfd, 1, -1) };
            if rc > 0 && pfd.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0 {
                // The terminal is gone, so there is nothing to restore.
                proc::kill_all_and_exit(129);
            }
        }
    });
}

fn run(terminal: &mut DefaultTerminal, app: &mut App, term_signal: &AtomicBool) -> Result<()> {
    while !app.quit && !term_signal.load(Ordering::Relaxed) {
        app.poll();
        terminal.draw(|f| app.draw(f))?;
        if event::poll(Duration::from_millis(100))?
            && let Event::Key(key) = event::read()?
        {
            app.on_key(key);
        }
    }
    Ok(())
}

fn main() -> Result<()> {
    let Some(args) = parse_args(std::env::args().skip(1))? else {
        println!("{}", cli::usage("youtube-player", "TUI"));
        return Ok(());
    };
    let backend = Backend::detect()?;
    proc::reset_sigchld();
    // Turn SIGTERM/SIGHUP/SIGINT into a normal shutdown so the terminal is
    // restored and the player processes (in their own groups) are killed.
    let term_signal = Arc::new(AtomicBool::new(false));
    for sig in [
        signal_hook::consts::SIGTERM,
        signal_hook::consts::SIGHUP,
        signal_hook::consts::SIGINT,
    ] {
        signal_hook::flag::register(sig, Arc::clone(&term_signal))?;
    }
    spawn_tty_watchdog();
    let mut app = App::new(backend, args.source, args.opts, args.query);
    let mut terminal = ratatui::init();
    let result = run(&mut terminal, &mut app, &term_signal);
    ratatui::restore();
    drop(app); // kills any playback and in-flight search
    result
}
