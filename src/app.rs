use crate::config::{Config, ProcessDef};
use crate::process::{OutputLine, ProcessHandle, is_group_alive};
use ansi_to_tui::IntoText as _;
use ratatui::text::Line;
use std::collections::{HashMap, VecDeque};
use tokio::sync::mpsc;

const MAX_OUTPUT_LINES: usize = 1000;

#[derive(Clone, Copy, PartialEq)]
pub enum ProcessStatus {
  Stopped,
  Running,
  Stopping,
  Failed,
}

/// Per-process output buffer. Lines are parsed from ANSI **once at ingestion
/// time**, so rendering never has to re-parse the whole buffer every frame.
#[derive(Default)]
pub struct OutputBuffer {
  pub lines: VecDeque<Line<'static>>,
  pub version: u64,
}

/// Parse a raw output line into styled ratatui lines and append it to the
/// buffer, truncating to MAX_OUTPUT_LINES.
fn push_str(buf: &mut OutputBuffer, line: String) {
  match line.as_str().into_text() {
    Ok(text) => buf.lines.extend(text.lines),
    Err(_) => buf.lines.push_back(Line::from(line)),
  }
  buf.version = buf.version.wrapping_add(1);
  while buf.lines.len() > MAX_OUTPUT_LINES {
    buf.lines.pop_front();
  }
}

pub struct ProcessEntry {
  pub key: String,
  pub def: ProcessDef,
  pub checked: bool,
  pub status: ProcessStatus,
  pub handle: Option<ProcessHandle>,
  pub stopping_pid: Option<u32>,
  pub last_exit_code: Option<i32>,
}

pub struct App {
  pub processes: Vec<ProcessEntry>,
  pub selected: usize,
  pub output_buffers: HashMap<String, OutputBuffer>,
  pub output_tx: mpsc::UnboundedSender<OutputLine>,
  pub should_quit: bool,
  pub log_scroll: usize,
  pub frozen: bool,
  pub frozen_log: Option<Vec<Line<'static>>>,
  pub fullscreen: bool,
  /// Set whenever state changed since the last render; the UI only redraws then.
  pub dirty: bool,
}

impl App {
  pub fn new(config: &Config, profile: &str, output_tx: mpsc::UnboundedSender<OutputLine>) -> anyhow::Result<Self> {
    let active = config.profile_processes(profile)?;
    let keys = config.ordered_keys();

    let mut processes = Vec::new();
    let mut output_buffers = HashMap::new();

    for key in &keys {
      let def = config.processes[key].clone();
      let checked = active.contains(key);
      output_buffers.insert(key.clone(), OutputBuffer::default());
      processes.push(ProcessEntry { key: key.clone(), def, checked, status: ProcessStatus::Stopped, handle: None, stopping_pid: None, last_exit_code: None });
    }

    Ok(Self { processes, selected: 0, output_buffers, output_tx, should_quit: false, log_scroll: 0, frozen: false, frozen_log: None, fullscreen: false, dirty: true })
  }

  fn push_line(&mut self, key: &str, line: String) {
    push_str(self.output_buffers.entry(key.to_string()).or_default(), line);
  }

  fn start_process(&mut self, idx: usize) {
    self.processes[idx].last_exit_code = None;
    let key = self.processes[idx].key.clone();
    let command = self.processes[idx].def.command.clone();
    match ProcessHandle::spawn(&key, &command, self.output_tx.clone()) {
      Ok(handle) => {
        self.processes[idx].handle = Some(handle);
        self.processes[idx].status = ProcessStatus::Running;
        self.push_line(&key, format!("--- Started: {} ---", command));
      }
      Err(e) => {
        self.processes[idx].status = ProcessStatus::Failed;
        self.push_line(&key, format!("--- Failed to start: {} ---", e));
      }
    }
  }

  /// Start all processes that are checked but not running.
  pub fn start_checked(&mut self) {
    let indices: Vec<usize> = self
      .processes
      .iter()
      .enumerate()
      .filter(|(_, e)| e.checked && e.handle.is_none())
      .map(|(i, _)| i)
      .collect();
    for idx in indices {
      self.start_process(idx);
    }
  }

  /// Toggle the currently selected process.
  pub fn toggle_selected(&mut self) {
    if self.processes.is_empty() {
      return;
    }
    self.dirty = true;

    let idx = self.selected;
    match self.processes[idx].status {
      ProcessStatus::Running => {
        // Running → send SIGTERM, mark as Stopping (checkbox stays until exit)
        if let Some(ref handle) = self.processes[idx].handle {
          handle.signal_term();
        }
        self.processes[idx].status = ProcessStatus::Stopping;
        let key = self.processes[idx].key.clone();
        self.push_line(&key, "--- Stopping... ---".to_string());
      }
      ProcessStatus::Stopping => {
        // Stopping → force kill (handle or orphaned group)
        if let Some(ref handle) = self.processes[idx].handle {
          handle.force_kill();
        } else if let Some(pid) = self.processes[idx].stopping_pid {
          unsafe { libc::kill(-(pid as i32), libc::SIGKILL); }
        }
        let key = self.processes[idx].key.clone();
        self.push_line(&key, "--- Force killing... ---".to_string());
      }
      ProcessStatus::Stopped | ProcessStatus::Failed => {
        if !self.processes[idx].checked {
          self.processes[idx].checked = true;
        }
        self.start_process(idx);
      }
    }
  }

  pub fn move_up(&mut self) {
    if self.selected > 0 {
      self.selected -= 1;
      self.log_scroll = 0;
      self.refresh_frozen_log();
      self.dirty = true;
    }
  }

  pub fn move_down(&mut self) {
    if self.selected + 1 < self.processes.len() {
      self.selected += 1;
      self.log_scroll = 0;
      self.refresh_frozen_log();
      self.dirty = true;
    }
  }

  fn refresh_frozen_log(&mut self) {
    if self.frozen {
      if let Some(key) = self.selected_key() {
        self.frozen_log = self.output_buffers.get(key).map(|buf| buf.lines.iter().cloned().collect());
      }
    }
  }

  pub fn scroll_logs_up(&mut self) {
    self.log_scroll = self.log_scroll.saturating_add(3);
    self.dirty = true;
  }

  pub fn scroll_logs_down(&mut self) {
    self.log_scroll = self.log_scroll.saturating_sub(3);
    self.dirty = true;
  }

  pub fn toggle_freeze(&mut self) {
    self.dirty = true;
    if self.frozen {
      // Unfreeze: discard snapshot
      self.frozen = false;
      self.frozen_log = None;
    } else {
      // Freeze: snapshot current log (already parsed — no re-parse at render)
      self.frozen = true;
      if let Some(key) = self.selected_key() {
        if let Some(buf) = self.output_buffers.get(key) {
          self.frozen_log = Some(buf.lines.iter().cloned().collect());
        }
      }
    }
  }

  pub fn clear_selected_output(&mut self) {
    if let Some(key) = self.selected_key().map(str::to_owned) {
      if let Some(buf) = self.output_buffers.get_mut(&key) {
        buf.lines.clear();
      }
      self.log_scroll = 0;
      self.dirty = true;
    }
  }

  /// Push one output line received from a process reader into its buffer.
  pub fn push_output_line(&mut self, msg: OutputLine) {
    push_str(self.output_buffers.entry(msg.process_key).or_default(), msg.line);
    self.dirty = true;
  }

  /// Drain up to `max` pending output lines from the channel.
  /// Bounded so a flooding process can never starve the UI loop.
  /// Returns the number of lines drained.
  pub fn drain_from(&mut self, rx: &mut mpsc::UnboundedReceiver<OutputLine>, max: usize) -> usize {
    let mut n = 0;
    while n < max {
      match rx.try_recv() {
        Ok(msg) => {
          self.push_output_line(msg);
          n += 1;
        }
        Err(_) => break,
      }
    }
    n
  }

  /// Poll child exit status and process-group liveness (cheap syscalls,
  /// called on a slow tick rather than every frame).
  pub fn poll_exits(&mut self) {
    for entry in &mut self.processes {
      if let Some(ref mut handle) = entry.handle {
        match handle.try_wait() {
          Ok(Some(status)) => {
            let was_stopping = entry.status == ProcessStatus::Stopping;
            let pid = handle.pid();
            let code = status.code();
            let success = status.success();
            entry.handle = None;
            if was_stopping {
              // Shell exited, but children in the group may still be alive
              entry.stopping_pid = Some(pid);
              // Don't transition yet — the group-alive check below will handle it
            } else if success {
              entry.status = ProcessStatus::Stopped;
              entry.last_exit_code = None;
              push_str(self.output_buffers.entry(entry.key.clone()).or_default(), "--- Exited (0) ---".to_string());
              self.dirty = true;
            } else {
              entry.status = ProcessStatus::Failed;
              entry.last_exit_code = code;
              push_str(self.output_buffers.entry(entry.key.clone()).or_default(), format!("--- Failed (exit {}) ---", code.map(|c| c.to_string()).unwrap_or_else(|| "signal".to_string())));
              self.dirty = true;
            }
          }
          Ok(None) => {} // still running
          Err(_) => {}
        }
      }

      // Check if the process group is fully dead for Stopping processes
      if let Some(pid) = entry.stopping_pid {
        if !is_group_alive(pid) {
          entry.stopping_pid = None;
          entry.status = ProcessStatus::Stopped;
          entry.checked = false;
          entry.last_exit_code = None;
          push_str(self.output_buffers.entry(entry.key.clone()).or_default(), "--- Stopped ---".to_string());
          self.dirty = true;
        }
      }
    }
  }

  /// Get the key of the currently selected process.
  pub fn selected_key(&self) -> Option<&str> {
    self.processes.get(self.selected).map(|e| e.key.as_str())
  }

  /// Send SIGTERM to all running processes and mark them as Stopping.
  pub fn request_quit(&mut self) {
    self.should_quit = true;
    self.dirty = true;
    self.frozen = false;
    self.frozen_log = None;
    for entry in &mut self.processes {
      if entry.status == ProcessStatus::Running {
        if let Some(ref handle) = entry.handle {
          handle.signal_term();
        }
        entry.status = ProcessStatus::Stopping;
      }
    }
  }

  /// Force-kill all remaining processes.
  pub fn force_quit(&mut self) {
    for entry in &mut self.processes {
      if let Some(ref handle) = entry.handle {
        handle.force_kill();
      } else if let Some(pid) = entry.stopping_pid {
        unsafe { libc::kill(-(pid as i32), libc::SIGKILL); }
      }
    }
  }

  /// True when no process has a handle and no group is still alive.
  pub fn all_stopped(&self) -> bool {
    self.processes.iter().all(|e| e.handle.is_none() && e.stopping_pid.is_none())
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::config::{Config, ProcessDef};
  use indexmap::IndexMap;
  use ratatui::style::Color;

  fn test_app() -> (App, mpsc::UnboundedReceiver<OutputLine>) {
    let mut processes = IndexMap::new();
    processes.insert("p".to_string(), ProcessDef { name: None, command: "true".to_string() });
    let config = Config { profiles: HashMap::new(), processes };
    let (tx, mut rx) = mpsc::unbounded_channel();
    let app = App::new(&config, "default", tx).unwrap();
    (app, rx)
  }

  #[test]
  fn drain_parses_ansi_once_and_truncates() {
    let (mut app, mut rx) = test_app();
    let total = MAX_OUTPUT_LINES + 50;
    for i in 0..total {
      app.output_tx.send(OutputLine { process_key: "p".to_string(), line: format!("\x1b[31mline {}\x1b[0m", i) }).unwrap();
    }
    app.drain_from(&mut rx, usize::MAX);

    let buf = app.output_buffers.get("p").unwrap();
    assert_eq!(buf.lines.len(), MAX_OUTPUT_LINES);
    assert_eq!(buf.version, total as u64);
    // Oldest lines were truncated: first remaining line is "line 50"
    let first = &buf.lines[0];
    assert!(first.spans.iter().any(|s| s.content.contains("line 50")));
    // ANSI was parsed at ingestion: red foreground span present
    assert!(first.spans.iter().any(|s| s.style.fg == Some(Color::Red)));
  }
}
