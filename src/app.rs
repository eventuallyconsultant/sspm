use crate::config::{Config, ProcessDef};
use crate::process::{OutputLine, ProcessHandle, is_group_alive};
use ansi_to_tui::IntoText as _;
use ratatui::text::Line;
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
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

/// Immutable snapshot of a process log taken when freezing. Shared via Arc
/// so switching the selection while frozen is O(1) (no re-clone, no re-parse).
pub struct FrozenSnap {
  pub version: u64,
  pub lines: Arc<Vec<Line<'static>>>,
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
  /// One buffer per process, indexed like `processes` (no hashing on the hot path).
  pub output_buffers: Vec<OutputBuffer>,
  pub output_tx: mpsc::Sender<OutputLine>,
  /// Per-process counters of lines dropped because the channel was full.
  pub dropped_counts: Vec<Arc<AtomicUsize>>,
  pub should_quit: bool,
  pub log_scroll: usize,
  pub frozen: bool,
  /// Per-process frozen snapshots, indexed like `processes`.
  pub frozen_snaps: Vec<Option<FrozenSnap>>,
  pub fullscreen: bool,
  /// Set whenever state changed since the last render; the UI only redraws then.
  pub dirty: bool,
}

impl App {
  pub fn new(config: &Config, profile: &str, output_tx: mpsc::Sender<OutputLine>) -> anyhow::Result<Self> {
    let active = config.profile_processes(profile)?;
    let keys = config.ordered_keys();

    let mut processes = Vec::new();
    let mut output_buffers = Vec::new();
    let mut dropped_counts = Vec::new();
    let mut frozen_snaps = Vec::new();

    for key in &keys {
      let def = config.processes[key].clone();
      let checked = active.contains(key);
      output_buffers.push(OutputBuffer::default());
      dropped_counts.push(Arc::new(AtomicUsize::new(0)));
      frozen_snaps.push(None);
      processes.push(ProcessEntry { key: key.clone(), def, checked, status: ProcessStatus::Stopped, handle: None, stopping_pid: None, last_exit_code: None });
    }

    Ok(Self { processes, selected: 0, output_buffers, output_tx, dropped_counts, should_quit: false, log_scroll: 0, frozen: false, frozen_snaps, fullscreen: false, dirty: true })
  }

  fn push_line_at(&mut self, idx: usize, line: String) {
    if let Some(buf) = self.output_buffers.get_mut(idx) {
      push_str(buf, line);
    }
  }

  fn start_process(&mut self, idx: usize) {
    self.processes[idx].last_exit_code = None;
    let command = self.processes[idx].def.command.clone();
    match ProcessHandle::spawn(idx, &command, self.output_tx.clone(), self.dropped_counts[idx].clone()) {
      Ok(handle) => {
        self.processes[idx].handle = Some(handle);
        self.processes[idx].status = ProcessStatus::Running;
        self.push_line_at(idx, format!("--- Started: {} ---", command));
      }
      Err(e) => {
        self.processes[idx].status = ProcessStatus::Failed;
        self.push_line_at(idx, format!("--- Failed to start: {} ---", e));
      }
    }
    self.dirty = true;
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
        self.push_line_at(idx, "--- Stopping... ---".to_string());
      }
      ProcessStatus::Stopping => {
        // Stopping → force kill (handle or orphaned group)
        if let Some(ref handle) = self.processes[idx].handle {
          handle.force_kill();
        } else if let Some(pid) = self.processes[idx].stopping_pid {
          unsafe { libc::kill(-(pid as i32), libc::SIGKILL); }
        }
        self.push_line_at(idx, "--- Force killing... ---".to_string());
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
      self.ensure_frozen_snap();
      self.dirty = true;
    }
  }

  pub fn move_down(&mut self) {
    if self.selected + 1 < self.processes.len() {
      self.selected += 1;
      self.log_scroll = 0;
      self.ensure_frozen_snap();
      self.dirty = true;
    }
  }

  /// Make sure the selected process has an up-to-date frozen snapshot.
  /// Re-snapshots only when the underlying buffer version changed.
  fn ensure_frozen_snap(&mut self) {
    if !self.frozen {
      return;
    }
    let idx = self.selected;
    if let Some(buf) = self.output_buffers.get(idx) {
      let stale = match &self.frozen_snaps[idx] {
        Some(snap) => snap.version != buf.version,
        None => true,
      };
      if stale {
        self.frozen_snaps[idx] = Some(FrozenSnap { version: buf.version, lines: Arc::new(buf.lines.iter().cloned().collect()) });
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
      // Unfreeze: discard snapshots
      self.frozen = false;
      for snap in &mut self.frozen_snaps {
        *snap = None;
      }
    } else {
      // Freeze: snapshot current log (already parsed — no re-parse at render)
      self.frozen = true;
      self.ensure_frozen_snap();
    }
  }

  pub fn clear_selected_output(&mut self) {
    if let Some(buf) = self.output_buffers.get_mut(self.selected) {
      buf.lines.clear();
    }
    self.log_scroll = 0;
    self.dirty = true;
  }

  /// Push one output line received from a process reader into its buffer.
  pub fn push_output_line(&mut self, msg: OutputLine) {
    self.push_line_at(msg.process_index, msg.line);
    self.dirty = true;
  }

  /// Drain up to `max` pending output lines from the channel.
  /// Bounded so a flooding process can never starve the UI loop.
  /// Returns the number of lines drained.
  pub fn drain_from(&mut self, rx: &mut mpsc::Receiver<OutputLine>, max: usize) -> usize {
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

  /// Fold per-process drop counters into "… N lines dropped …" log lines.
  pub fn collect_drops(&mut self) {
    for idx in 0..self.dropped_counts.len() {
      let d = self.dropped_counts[idx].swap(0, Ordering::Relaxed);
      if d > 0 {
        self.push_line_at(idx, format!("--- {} output lines dropped (channel full) ---", d));
        self.dirty = true;
      }
    }
  }

  /// Poll child exit status and process-group liveness (cheap syscalls,
  /// called on a slow tick rather than every frame).
  pub fn poll_exits(&mut self) {
    for (idx, entry) in self.processes.iter_mut().enumerate() {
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
              push_str(&mut self.output_buffers[idx], "--- Exited (0) ---".to_string());
              self.dirty = true;
            } else {
              entry.status = ProcessStatus::Failed;
              entry.last_exit_code = code;
              push_str(&mut self.output_buffers[idx], format!("--- Failed (exit {}) ---", code.map(|c| c.to_string()).unwrap_or_else(|| "signal".to_string())));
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
          push_str(&mut self.output_buffers[idx], "--- Stopped ---".to_string());
          self.dirty = true;
        }
      }
    }
  }

  /// Send SIGTERM to all running processes and mark them as Stopping.
  pub fn request_quit(&mut self) {
    self.should_quit = true;
    self.dirty = true;
    self.frozen = false;
    for snap in &mut self.frozen_snaps {
      *snap = None;
    }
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
  use std::time::Duration;

  fn test_config(command: &str) -> Config {
    let mut processes = IndexMap::new();
    processes.insert("p".to_string(), ProcessDef { name: None, command: command.to_string() });
    Config { profiles: Default::default(), processes }
  }

  #[test]
  fn drain_parses_ansi_once_and_truncates() {
    let total = MAX_OUTPUT_LINES + 50;
    let (tx, mut rx) = mpsc::channel(total + 10);
    let mut app = App::new(&test_config("true"), "default", tx.clone()).unwrap();
    for i in 0..total {
      tx.try_send(OutputLine { process_index: 0, line: format!("\x1b[31mline {}\x1b[0m", i) }).unwrap();
    }
    app.drain_from(&mut rx, usize::MAX);

    let buf = &app.output_buffers[0];
    assert_eq!(buf.lines.len(), MAX_OUTPUT_LINES);
    assert_eq!(buf.version, total as u64);
    // Oldest lines were truncated: first remaining line is "line 50"
    let first = &buf.lines[0];
    assert!(first.spans.iter().any(|s| s.content.contains("line 50")));
    // ANSI was parsed at ingestion: red foreground span present
    assert!(first.spans.iter().any(|s| s.style.fg == Some(Color::Red)));
  }

  /// A flooding process must not starve the loop nor grow memory unbounded:
  /// the bounded channel drops lines (counted) and the buffer stays capped.
  #[tokio::test]
  async fn flood_is_bounded_and_counted() {
    let (tx, mut rx) = mpsc::channel(1024);
    let mut app = App::new(&test_config("while true; do echo flood-line; done"), "default", tx).unwrap();
    app.start_process(0);

    tokio::time::sleep(Duration::from_millis(300)).await;

    let mut drained = 0;
    for _ in 0..100 {
      drained += app.drain_from(&mut rx, 256);
      app.collect_drops();
    }
    assert!(drained > 0);
    assert!(app.output_buffers[0].lines.len() <= MAX_OUTPUT_LINES);
    // The flooder produced far more than the channel capacity: drops were counted
    let drop_line = app.output_buffers[0].lines.iter().any(|l| l.spans.iter().any(|s| s.content.contains("lines dropped")));
    assert!(drop_line, "expected a 'lines dropped' marker in the buffer");

    // Cleanup: kill the process group
    app.force_quit();
    app.poll_exits();
    tokio::time::sleep(Duration::from_millis(100)).await;
    app.poll_exits();
    assert!(app.all_stopped());
  }
}
