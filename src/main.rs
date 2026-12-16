use app::App;
use clap::Parser;
use crossterm::{ExecutableCommand, event::{DisableMouseCapture, EnableMouseCapture, Event, EventStream, KeyCode, KeyModifiers, MouseEventKind}, terminal::{EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode}};
use futures::StreamExt;
use process::OutputLine;
use ratatui::{Terminal, backend::CrosstermBackend};
use std::{io::stdout, time::Duration};
use tokio::sync::mpsc;

mod app;
mod config;
mod process;
mod ui;

/// Max output lines drained from the channel per loop iteration, so a
/// flooding process can never starve the UI loop.
const MAX_DRAIN_PER_FRAME: usize = 256;
/// Tick for polling child exit status (try_wait / group liveness).
/// These are syscalls (waitpid WNOHANG, kill(2)); 100ms is plenty for a
/// process manager UI and keeps the idle loop cheap.
const POLL_TICK: Duration = Duration::from_millis(100);
/// Capacity of the output channel. If a process floods faster than the UI
/// drains, reader tasks count dropped lines instead of growing memory.
const CHANNEL_CAPACITY: usize = 8192;

#[derive(Parser)]
#[command(name = "sspm", about = "Stupid Simple Process Manager")]
struct Cli {
  /// Profile to use (defaults to "default")
  profile: Option<String>,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
  let cli = Cli::parse();
  let profile = cli.profile.as_deref().unwrap_or("default");

  let config = config::Config::load("sspm.toml")?;
  let (output_tx, output_rx) = mpsc::channel(CHANNEL_CAPACITY);
  let mut app = App::new(&config, profile, output_tx)?;

  // Start processes that are checked by the profile
  app.start_checked();

  // Setup terminal
  enable_raw_mode()?;
  stdout().execute(EnterAlternateScreen)?;
  stdout().execute(EnableMouseCapture)?;
  let backend = CrosstermBackend::new(stdout());
  let mut terminal = Terminal::new(backend)?;

  let result = run_loop(&mut terminal, &mut app, output_rx).await;

  // Restore terminal
  stdout().execute(DisableMouseCapture)?;
  disable_raw_mode()?;
  stdout().execute(LeaveAlternateScreen)?;

  result
}

async fn run_loop(terminal: &mut Terminal<CrosstermBackend<std::io::Stdout>>, app: &mut App, mut output_rx: mpsc::Receiver<OutputLine>) -> anyhow::Result<()> {
  let mut events = EventStream::new();
  loop {
    // Drain pending process output (bounded per iteration)
    app.drain_from(&mut output_rx, MAX_DRAIN_PER_FRAME);
    app.collect_drops();

    // Redraw only when something changed since the last frame
    if app.dirty {
      terminal.draw(|f| ui::draw(f, app))?;
      app.dirty = false;
    }

    // Exit once quit requested and all processes have exited
    if app.should_quit && app.all_stopped() {
      return Ok(());
    }

    // Wait for the next event: process output, terminal input, or the slow
    // exit-poll tick. No busy loop, no fixed 16ms input latency.
    tokio::select! {
      msg = output_rx.recv() => {
        if let Some(msg) = msg {
          app.push_output_line(msg);
        }
      }
      ev = events.next() => {
        if let Some(Ok(ev)) = ev {
          handle_event(app, ev);
        }
      }
      _ = tokio::time::sleep(POLL_TICK) => {
        app.poll_exits();
      }
    }
  }
}

fn handle_event(app: &mut App, ev: Event) {
  match ev {
    Event::Key(key) => match (key.code, key.modifiers) {
      (KeyCode::Char('q'), _) | (KeyCode::Char('c'), KeyModifiers::CONTROL) => {
        if app.should_quit {
          app.force_quit();
        } else {
          app.request_quit();
        }
      }
      (KeyCode::Up | KeyCode::Char('k'), _) => {
        app.move_up();
      }
      (KeyCode::Down | KeyCode::Char('j'), _) => {
        app.move_down();
      }
      (KeyCode::Char(' ') | KeyCode::Enter, _) if !app.should_quit => {
        app.toggle_selected();
      }
      (KeyCode::Char('f'), _) if !app.should_quit => {
        app.toggle_freeze();
      }
      (KeyCode::Char('z'), _) => {
        app.fullscreen = !app.fullscreen;
        app.dirty = true;
      }
      (KeyCode::Char('c'), _) if !app.should_quit => {
        app.clear_selected_output();
      }
      _ => {}
    },
    Event::Mouse(mouse) => match mouse.kind {
      MouseEventKind::ScrollUp => app.scroll_logs_up(),
      MouseEventKind::ScrollDown => app.scroll_logs_down(),
      _ => {}
    },
    _ => {}
  }
  app.dirty = true;
}
