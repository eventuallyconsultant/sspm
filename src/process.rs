use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::mpsc;

pub struct ProcessHandle {
  child: Child,
  pid: u32,
}

/// Message sent from a process reader task to the main app.
/// `process_index` is the position in `App::processes` — an index, not a
/// cloned String, so routing a line costs no allocation.
pub struct OutputLine {
  pub process_index: usize,
  pub line: String,
}

/// Read lines from `reader` and forward them to `tx`. If the bounded channel
/// is full (flooding process), count the dropped line instead of blocking.
async fn forward_lines<R: tokio::io::AsyncRead + Unpin>(reader: R, index: usize, tx: mpsc::Sender<OutputLine>, drops: Arc<AtomicUsize>) {
  let mut lines = BufReader::new(reader).lines();
  while let Ok(Some(line)) = lines.next_line().await {
    match tx.try_send(OutputLine { process_index: index, line }) {
      Ok(()) => {}
      Err(mpsc::error::TrySendError::Full(_)) => {
        drops.fetch_add(1, Ordering::Relaxed);
      }
      Err(mpsc::error::TrySendError::Closed(_)) => break,
    }
  }
}

impl ProcessHandle {
  /// Spawn a process and start reading its stdout+stderr, sending lines to `tx`.
  pub fn spawn(index: usize, command: &str, tx: mpsc::Sender<OutputLine>, drops: Arc<AtomicUsize>) -> std::io::Result<Self> {
    let mut child = Command::new("sh")
      .arg("-c")
      .arg(command)
      .stdout(Stdio::piped())
      .stderr(Stdio::piped())
      .process_group(0) // own process group so we can signal the whole tree
      .spawn()?;

    // Read stdout
    if let Some(stdout) = child.stdout.take() {
      tokio::spawn(forward_lines(stdout, index, tx.clone(), drops.clone()));
    }

    // Read stderr
    if let Some(stderr) = child.stderr.take() {
      tokio::spawn(forward_lines(stderr, index, tx, drops));
    }

    let pid = child.id().expect("child should have a pid");
    Ok(Self { child, pid })
  }

  pub fn try_wait(&mut self) -> std::io::Result<Option<std::process::ExitStatus>> {
    self.child.try_wait()
  }

  pub fn pid(&self) -> u32 {
    self.pid
  }

  /// Send SIGTERM to the process group (graceful shutdown).
  pub fn signal_term(&self) {
    unsafe {
      libc::kill(-(self.pid as i32), libc::SIGTERM);
    }
  }

  /// Send SIGKILL to the process group (force kill).
  pub fn force_kill(&self) {
    unsafe {
      libc::kill(-(self.pid as i32), libc::SIGKILL);
    }
  }
}

/// Check if a process group is still alive (any member running).
pub fn is_group_alive(pid: u32) -> bool {
  unsafe { libc::kill(-(pid as i32), 0) == 0 }
}
