use crate::app::{App, ProcessStatus};
use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, List, ListItem, ListState, Paragraph, Scrollbar, ScrollbarOrientation, ScrollbarState};

pub fn draw(f: &mut Frame, app: &App) {
  let output_area = if app.fullscreen {
    // Fullscreen: output takes the whole screen
    f.area()
  } else {
    let chunks = Layout::default()
      .direction(Direction::Horizontal)
      .constraints([Constraint::Percentage(30), Constraint::Percentage(70)])
      .split(f.area());

    // Left pane: process list (multi-line items)
    let items: Vec<ListItem> = app
      .processes
      .iter()
      .map(|entry| {
        let (checkbox, style) = match entry.status {
          ProcessStatus::Running => ("[x]", Style::default().fg(Color::Green)),
          ProcessStatus::Stopping => ("[.]", Style::default().fg(Color::Yellow)),
          ProcessStatus::Failed => ("[-]", Style::default().fg(Color::Red)),
          ProcessStatus::Stopped => ("[ ]", Style::default().fg(Color::DarkGray)),
        };

        let mut lines = vec![
          // Line 1: checkbox + name
          Line::from(vec![Span::styled(format!(" {} ", checkbox), style), Span::raw(entry.def.display_name(&entry.key))]),
          // Line 2: command (dimmed)
          Line::from(Span::styled(format!("     {}", &entry.def.command), Style::default().fg(Color::DarkGray))),
        ];

        // Line 3: last exit code (red, only when non-zero)
        if let Some(code) = entry.last_exit_code {
          lines.push(Line::from(Span::styled(format!("     last exit code: {}", code), Style::default().fg(Color::Red))));
        }

        ListItem::new(lines)
      })
      .collect();

    let proc_title = if app.should_quit { " Processes — Quitting... " } else { " Processes " };
    let list = List::new(items)
      .block(Block::default().borders(Borders::ALL).title(proc_title))
      .highlight_style(Style::default().bg(Color::DarkGray).add_modifier(Modifier::BOLD));

    let mut list_state = ListState::default();
    list_state.select(Some(app.selected));
    f.render_stateful_widget(list, chunks[0], &mut list_state);

    // Scrollbar for process list
    if app.processes.len() > 1 {
      let mut scrollbar_state = ScrollbarState::new(app.processes.len().saturating_sub(1)).position(app.selected);
      let scrollbar = Scrollbar::new(ScrollbarOrientation::VerticalRight);
      f.render_stateful_widget(scrollbar, chunks[0], &mut scrollbar_state);
    }

    chunks[1]
  };

  // Output pane (right side or fullscreen).
  // Lines are already parsed (see App::drain_output); we only clone the
  // visible window instead of re-parsing the whole buffer every frame.
  let output_height = output_area.height.saturating_sub(2) as usize; // minus borders
  let mut total = 0usize;
  let mut scroll_y = 0usize;

  let (title, visible): (String, Vec<Line<'static>>) = if let Some(entry) = app.processes.get(app.selected) {
    let name = entry.def.display_name(&entry.key);
    let freeze_hint = if app.frozen { " [FROZEN] " } else { " (f to freeze — c to clear — z to zoom) " };
    let title = format!(" Output ({}) —{}", name, freeze_hint);

    // log_scroll=0 means tail (auto-follow)
    let source_len = if app.frozen {
      app.frozen_snaps.get(app.selected).and_then(|s| s.as_ref()).map(|s| s.lines.len()).unwrap_or(0)
    } else {
      app.output_buffers.get(app.selected).map(|b| b.lines.len()).unwrap_or(0)
    };
    total = source_len;
    let max_scroll = total.saturating_sub(output_height);
    let clamped_scroll = app.log_scroll.min(max_scroll);
    scroll_y = max_scroll.saturating_sub(clamped_scroll);

    let visible = if app.frozen {
      app
        .frozen_snaps
        .get(app.selected)
        .and_then(|s| s.as_ref())
        .map(|s| s.lines.iter().skip(scroll_y).take(output_height).cloned().collect())
        .unwrap_or_default()
    } else {
      app
        .output_buffers
        .get(app.selected)
        .map(|b| b.lines.iter().skip(scroll_y).take(output_height).cloned().collect())
        .unwrap_or_default()
    };

    (title, visible)
  } else {
    (" Output ".to_string(), vec![])
  };

  let output = Paragraph::new(visible).block(Block::default().borders(Borders::ALL).title(title));
  f.render_widget(output, output_area);

  // Scrollbar for log pane
  if total > output_height {
    let max_scroll = total.saturating_sub(output_height);
    let mut scrollbar_state = ScrollbarState::new(max_scroll).position(scroll_y);
    let scrollbar = Scrollbar::new(ScrollbarOrientation::VerticalRight);
    f.render_stateful_widget(scrollbar, output_area, &mut scrollbar_state);
  }
}
