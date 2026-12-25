use std::time::Instant;

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Clear, Paragraph};
use servo::LoadStatus;

use crate::menu::SelectMenu;
use crate::servo_host::VisualState;
use crate::term::render::PageRenderer;

// The n.e. palette: the dark variant of https://neutral.engineering.
/// Bar background, and the text on a badge.
const INK: Color = Color::Rgb(0x11, 0x11, 0x11);
/// Text, and the NORMAL badge.
const PAPER: Color = Color::Rgb(0xe5, 0xe5, 0xe5);
/// Secondary text: the page title and the key hints.
const MUTED: Color = Color::Rgb(0x99, 0x99, 0x99);
/// The accent: active badges, the prompt, anything in progress.
const GOLD: Color = Color::Rgb(0xfc, 0xc2, 0x1b);

/// Base style of the URL bar and the status line.
fn bar() -> Style {
  Style::default().fg(PAPER).bg(INK)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppMode {
  Normal,
  Command,
  Hints,
  /// The menu of a `<select>` is open.
  Select,
  /// Selecting blocks of the page's text.
  Visual,
}

#[derive(Debug, Default, Clone)]
pub struct CommandPrompt {
  pub buffer: String,
  pub cursor: usize,
}

impl CommandPrompt {
  pub fn new() -> Self {
    Self::default()
  }

  pub fn set(&mut self, text: &str) {
    self.buffer = text.to_string();
    self.cursor = self.buffer.chars().count();
  }

  pub fn clear(&mut self) {
    self.buffer.clear();
    self.cursor = 0;
  }

  pub fn insert_char(&mut self, c: char) {
    let byte_idx = self.char_to_byte(self.cursor);
    self.buffer.insert(byte_idx, c);
    self.cursor += 1;
  }

  pub fn insert_str(&mut self, s: &str) {
    let byte_idx = self.char_to_byte(self.cursor);
    self.buffer.insert_str(byte_idx, s);
    self.cursor += s.chars().count();
  }

  pub fn backspace(&mut self) {
    if self.cursor > 0 {
      self.cursor -= 1;
      let byte_idx = self.char_to_byte(self.cursor);
      self.buffer.remove(byte_idx);
    }
  }

  pub fn delete(&mut self) {
    if self.cursor < self.buffer.chars().count() {
      let byte_idx = self.char_to_byte(self.cursor);
      self.buffer.remove(byte_idx);
    }
  }

  pub fn clear_to_start(&mut self) {
    let byte_idx = self.char_to_byte(self.cursor);
    self.buffer.drain(..byte_idx);
    self.cursor = 0;
  }

  pub fn clear_to_end(&mut self) {
    let byte_idx = self.char_to_byte(self.cursor);
    self.buffer.truncate(byte_idx);
  }

  /// Delete back to the start of the word before the cursor. URL punctuation
  /// separates words.
  pub fn delete_word(&mut self) {
    let end = self.char_to_byte(self.cursor);
    let before = &self.buffer[..end];
    let start = before
      .trim_end_matches(|c: char| !c.is_alphanumeric())
      .trim_end_matches(char::is_alphanumeric)
      .len();
    self.cursor -= before[start..].chars().count();
    self.buffer.drain(start..end);
  }

  /// The part of the text to show in `width` columns so that the cursor stays
  /// visible, and the cursor's column in it.
  fn visible(&self, width: u16) -> (&str, u16) {
    let end = self.char_to_byte(self.cursor);
    // The cursor takes a column of its own at the end of the text.
    let room = usize::from(width.saturating_sub(1));
    let (mut start, mut column) = (end, 0);
    for (idx, c) in self.buffer[..end].char_indices().rev() {
      let w = Span::raw(c.encode_utf8(&mut [0; 4]) as &str).width();
      if column + w > room {
        break;
      }
      column += w;
      start = idx;
    }
    (&self.buffer[start..], column as u16)
  }

  pub fn cursor_left(&mut self) {
    self.cursor = self.cursor.saturating_sub(1);
  }

  pub fn cursor_right(&mut self) {
    if self.cursor < self.buffer.chars().count() {
      self.cursor += 1;
    }
  }

  pub fn cursor_home(&mut self) {
    self.cursor = 0;
  }

  pub fn cursor_end(&mut self) {
    self.cursor = self.buffer.chars().count();
  }

  fn char_to_byte(&self, char_idx: usize) -> usize {
    self
      .buffer
      .char_indices()
      .nth(char_idx)
      .map(|(idx, _)| idx)
      .unwrap_or(self.buffer.len())
  }
}

pub struct UiState {
  pub mode: AppMode,
  pub prompt: CommandPrompt,
  pub hint_input: String,
  pub active_hints: Vec<String>,
  /// Set exactly while `mode` is `Select`.
  pub menu: Option<SelectMenu>,
  /// The selection in visual mode, once the page has answered.
  pub visual: Option<VisualState>,
  pub status_msg: Option<(String, Instant)>,
  pub url: String,
  /// The address the user asked for, until Servo gets there.
  pub loading_url: Option<String>,
  pub title: String,
  pub load_status: Option<LoadStatus>,
  pub zoom: f32,
  pub has_input_focus: bool,
  pub dirty: bool,
}

impl UiState {
  pub fn new(url: &str) -> Self {
    Self {
      mode: AppMode::Normal,
      prompt: CommandPrompt::new(),
      hint_input: String::new(),
      active_hints: Vec::new(),
      menu: None,
      visual: None,
      status_msg: None,
      url: url.to_string(),
      loading_url: None,
      title: String::new(),
      load_status: None,
      zoom: 1.0,
      has_input_focus: false,
      dirty: true,
    }
  }

  pub fn set_status(&mut self, msg: impl Into<String>) {
    self.status_msg = Some((msg.into(), Instant::now()));
    self.dirty = true;
  }

  /// The address in the URL bar.
  pub fn shown_url(&self) -> &str {
    self.loading_url.as_deref().unwrap_or(&self.url)
  }

  /// Open the prompt to edit the current address.
  pub fn edit_url(&mut self) {
    let url = self.shown_url().to_string();
    self.prompt.set(&url);
    self.mode = AppMode::Command;
    self.dirty = true;
  }

  pub fn open_menu(&mut self, menu: SelectMenu) {
    self.reset_hints();
    self.mode = AppMode::Select;
    self.menu = Some(menu);
  }

  pub fn close_menu(&mut self) {
    if self.menu.take().is_some() {
      self.mode = AppMode::Normal;
      self.dirty = true;
    }
  }

  pub fn enter_visual(&mut self) {
    self.mode = AppMode::Visual;
    self.clear_status();
  }

  pub fn close_visual(&mut self) {
    if self.mode == AppMode::Visual {
      self.mode = AppMode::Normal;
      self.visual = None;
      self.dirty = true;
    }
  }

  /// Leave hints mode, if in it, and forget the hints.
  pub fn reset_hints(&mut self) {
    if self.mode == AppMode::Hints {
      self.mode = AppMode::Normal;
    }
    self.hint_input.clear();
    self.active_hints.clear();
    self.clear_status();
  }

  pub fn clear_status(&mut self) {
    self.status_msg = None;
    self.dirty = true;
  }
}

pub fn draw_ui<R: PageRenderer>(
  f: &mut Frame,
  state: &UiState,
  renderer: &R,
) -> Rect {
  let vertical = Layout::vertical([
    Constraint::Length(1), // URL bar
    Constraint::Min(0),    // Page area
    Constraint::Length(1), // Status / Command prompt
  ]);
  let [url_area, page_area, status_area] = vertical.areas(f.area());

  // 1. URL Bar (Row 1)
  let status_badge = match state.load_status {
    Some(LoadStatus::Complete) => {
      Span::styled(" [done] ", Style::default().fg(MUTED))
    }
    Some(LoadStatus::Started) => {
      Span::styled(" [load] ", Style::default().fg(GOLD))
    }
    Some(LoadStatus::HeadParsed) => {
      Span::styled(" [head] ", Style::default().fg(GOLD))
    }
    None => Span::styled(" [----] ", Style::default().fg(MUTED)),
  };
  let url_span = Span::styled(
    state.shown_url(),
    Style::default().fg(PAPER).add_modifier(Modifier::BOLD),
  );
  let title_span = if state.loading_url.is_none() && !state.title.is_empty() {
    Span::styled(format!(" - {}", state.title), Style::default().fg(MUTED))
  } else {
    Span::raw("")
  };

  let url_bar_line = Line::from(vec![status_badge, url_span, title_span]);
  f.render_widget(Paragraph::new(url_bar_line).style(bar()), url_area);

  // 2. Page Area (Rows 2..N-1)
  renderer.draw(f.buffer_mut(), page_area);
  if let Some(menu) = &state.menu {
    draw_menu(f, menu);
  }

  // 3. Status Bar / Command Prompt (Row N)
  match state.mode {
    AppMode::Command => {
      let prompt_prefix = Span::styled(
        ":open ",
        Style::default().fg(GOLD).add_modifier(Modifier::BOLD),
      );
      let (text, column) =
        state.prompt.visible(status_area.width.saturating_sub(6));
      let prompt_text = Span::styled(text, Style::default().fg(PAPER));
      let line = Line::from(vec![prompt_prefix, prompt_text]);
      f.render_widget(Paragraph::new(line).style(bar()), status_area);

      // Position cursor inside prompt
      let cursor_x = status_area.x.saturating_add(6).saturating_add(column);
      f.set_cursor_position(Position::new(
        cursor_x.min(status_area.right().saturating_sub(1)),
        status_area.y,
      ));
    }
    AppMode::Hints => {
      let mode_badge = Span::styled(
        " HINTS ",
        Style::default()
          .fg(INK)
          .bg(GOLD)
          .add_modifier(Modifier::BOLD),
      );
      let prompt_text = if state.active_hints.is_empty() {
        " Finding links...  ([Esc] cancel)".to_string()
      } else {
        format!(" Follow hint: {}_  ([Esc] cancel)", state.hint_input)
      };
      let hints_span = Span::styled(
        prompt_text,
        Style::default().fg(PAPER).add_modifier(Modifier::BOLD),
      );
      let line = Line::from(vec![mode_badge, Span::raw(" "), hints_span]);
      f.render_widget(Paragraph::new(line).style(bar()), status_area);
    }
    AppMode::Select => {
      let mode_badge = Span::styled(
        " SELECT ",
        Style::default()
          .fg(INK)
          .bg(GOLD)
          .add_modifier(Modifier::BOLD),
      );
      let mut line = vec![mode_badge];
      if let Some(menu) = &state.menu {
        let (at, count) = menu.position();
        line.push(Span::raw(format!("  {at}/{count} ")));
        // Also here, for terminals that keep the page image above the menu
        line.push(Span::raw(menu.rows[menu.cursor].label.trim_start()));
        line.push(Span::styled(
          if menu.multiple {
            "  [j/k] move [Space] toggle [Enter] done [Esc] cancel"
          } else {
            "  [j/k] move [Enter] choose [Esc] cancel"
          },
          Style::default().fg(MUTED),
        ));
      }
      f.render_widget(
        Paragraph::new(Line::from(line)).style(bar()),
        status_area,
      );
    }
    AppMode::Visual => {
      let badge = Style::default().fg(GOLD).add_modifier(Modifier::BOLD);
      let mut line = vec![Span::styled("-- VISUAL -- ", badge)];
      if let Some(v) = &state.visual {
        let selected = v.anchor.abs_diff(v.cursor) + 1;
        line.push(Span::raw(format!(
          "block {} of {} ({selected} selected)  ",
          v.cursor + 1,
          v.count
        )));
        let used: usize = line.iter().map(Span::width).sum();
        let room = usize::from(status_area.width).saturating_sub(used);
        line.push(Span::styled(
          shorten(&v.preview, room),
          Style::default().fg(MUTED),
        ));
      }
      f.render_widget(
        Paragraph::new(Line::from(line)).style(bar()),
        status_area,
      );
    }
    AppMode::Normal => {
      let (mode_badge, default_hints) = if state.has_input_focus {
        (
          Span::styled(
            " INSERT ",
            Style::default()
              .fg(INK)
              .bg(GOLD)
              .add_modifier(Modifier::BOLD),
          ),
          Span::styled(
            " [Esc] unfocus [Tab] next field",
            Style::default().fg(MUTED),
          ),
        )
      } else {
        (
          Span::styled(
            " NORMAL ",
            Style::default()
              .fg(INK)
              .bg(PAPER)
              .add_modifier(Modifier::BOLD),
          ),
          Span::styled(
            " [o] open [O] edit [f] hints [r] reload [H/L] back/fwd [j/k] scroll [i] input [V] select [y] copy [+/-] zoom [q] quit",
            Style::default().fg(MUTED),
          ),
        )
      };

      let zoom_text = if (state.zoom - 1.0).abs() > 0.01 {
        format!(" [{:.0}%]", state.zoom * 100.0)
      } else {
        String::new()
      };
      let zoom_span = Span::styled(zoom_text, Style::default().fg(GOLD));

      let status_text = if let Some((msg, created)) = &state.status_msg {
        if created.elapsed().as_secs() < 3 {
          Span::styled(format!("  {msg}"), Style::default().fg(PAPER))
        } else {
          default_hints
        }
      } else {
        default_hints
      };

      let line =
        Line::from(vec![mode_badge, Span::raw(" "), status_text, zoom_span]);
      f.render_widget(Paragraph::new(line).style(bar()), status_area);
    }
  }

  page_area
}

/// The start of `text` that fits in `width` columns, with an ellipsis if some
/// of it does not.
fn shorten(text: &str, width: usize) -> String {
  if Span::raw(text).width() <= width {
    return text.to_string();
  }
  let mut short = String::new();
  let mut used = 1; // the ellipsis
  for c in text.chars() {
    used += Span::raw(c.to_string()).width();
    if used > width {
      break;
    }
    short.push(c);
  }
  if width > 0 {
    short.push('…');
  }
  short
}

/// Draw the menu over the page's cells.
fn draw_menu(f: &mut Frame, menu: &SelectMenu) {
  let area = menu.area.intersection(f.area());
  // Also takes back cells that the renderer told ratatui to skip.
  f.render_widget(Clear, area);
  let rows = menu.rows.iter().enumerate().skip(menu.top);
  let lines: Vec<Line> = rows
    .take(usize::from(area.height))
    .map(|(index, row)| {
      let style = if index == menu.cursor {
        Style::default().fg(INK).bg(GOLD)
      } else if row.id.is_none() {
        bar().fg(GOLD)
      } else if row.enabled {
        bar()
      } else {
        bar().fg(MUTED)
      };
      let mark = if menu.is_chosen(row) { '*' } else { ' ' };
      Line::from(format!("{mark} {}", row.label)).style(style)
    })
    .collect();
  f.render_widget(Paragraph::new(lines).style(bar()), area);
}

#[cfg(test)]
mod tests {
  use ratatui::Terminal;
  use ratatui::backend::TestBackend;
  use ratatui::buffer::Buffer;

  use super::*;

  struct NoPage;

  impl PageRenderer for NoPage {
    fn set_area(&mut self, _: Rect, _: (u32, u32)) -> anyhow::Result<()> {
      Ok(())
    }

    fn submit(&mut self, _: &servo::RgbaImage) -> anyhow::Result<()> {
      Ok(())
    }

    fn draw(&self, _: &mut Buffer, _: Rect) {}
  }

  fn draw(state: &UiState) -> Buffer {
    let mut terminal = Terminal::new(TestBackend::new(120, 6)).unwrap();
    terminal
      .draw(|f| {
        draw_ui(f, state, &NoPage);
      })
      .unwrap();
    terminal.backend().buffer().clone()
  }

  #[test]
  fn test_bars_use_only_the_palette() {
    let mut states = Vec::new();
    for status in [
      None,
      Some(LoadStatus::Started),
      Some(LoadStatus::HeadParsed),
      Some(LoadStatus::Complete),
    ] {
      let mut s = UiState::new("https://neutral.engineering/");
      s.title = "Neutral Engineering".to_string();
      s.load_status = status;
      states.push(s);
    }
    for (mode, focus) in [
      (AppMode::Normal, true),
      (AppMode::Command, false),
      (AppMode::Hints, false),
      (AppMode::Visual, false),
    ] {
      let mut s = UiState::new("https://neutral.engineering/");
      s.mode = mode;
      s.has_input_focus = focus;
      s.visual = Some(VisualState {
        anchor: 13,
        cursor: 11,
        count: 87,
        preview: "text ".repeat(60),
      });
      s.zoom = 1.5;
      s.prompt.set("example.com");
      states.push(s);
    }
    let mut s = UiState::new("https://neutral.engineering/");
    s.set_status("copied");
    states.push(s);

    for state in &states {
      let buf = draw(state);
      for y in [0, buf.area.height - 1] {
        for x in 0..buf.area.width {
          let cell = &buf[(x, y)];
          assert!(
            [INK, PAPER, GOLD].contains(&cell.bg),
            "bg {:?} at {x},{y} in {:?}",
            cell.bg,
            state.mode
          );
          assert!(
            [INK, PAPER, MUTED, GOLD].contains(&cell.fg),
            "fg {:?} at {x},{y} in {:?}",
            cell.fg,
            state.mode
          );
          assert_ne!(cell.fg, cell.bg, "invisible text at {x},{y}");
        }
      }
    }
  }

  #[test]
  fn test_prompt_scrolls_to_keep_the_cursor_visible() {
    let mut p = CommandPrompt::new();
    p.set("abcdefgh");
    assert_eq!(p.visible(20), ("abcdefgh", 8));
    assert_eq!(p.visible(5), ("efgh", 4));
    p.cursor_home();
    assert_eq!(p.visible(5), ("abcdefgh", 0));
    // Wide characters take two columns.
    p.set("日本語");
    assert_eq!(p.visible(20), ("日本語", 6));
    assert_eq!(p.visible(4), ("語", 2));
    assert_eq!(p.visible(0), ("", 0));
  }

  #[test]
  fn test_prompt_word_and_line_deletion() {
    let mut p = CommandPrompt::new();
    p.set("https://example.com/añb/");
    p.delete_word();
    assert_eq!(p.buffer, "https://example.com/");
    p.delete_word();
    assert_eq!((p.buffer.as_str(), p.cursor), ("https://example.", 16));
    for _ in 0..3 {
      p.delete_word();
    }
    assert_eq!((p.buffer.as_str(), p.cursor), ("", 0));

    p.set("abcd");
    p.cursor_left();
    p.clear_to_end();
    assert_eq!((p.buffer.as_str(), p.cursor), ("abc", 3));
  }

  #[test]
  fn test_mode_badges() {
    let mut s = UiState::new("https://neutral.engineering/");
    let last = 5;
    // NORMAL is ink on paper; the active modes are ink on gold.
    let buf = draw(&s);
    assert_eq!((buf[(1, last)].fg, buf[(1, last)].bg), (INK, PAPER));
    s.has_input_focus = true;
    let buf = draw(&s);
    assert_eq!((buf[(1, last)].fg, buf[(1, last)].bg), (INK, GOLD));
    s.mode = AppMode::Hints;
    let buf = draw(&s);
    assert_eq!((buf[(1, last)].fg, buf[(1, last)].bg), (INK, GOLD));
  }

  #[test]
  fn test_visual_status() {
    let mut s = UiState::new("https://neutral.engineering/");
    s.enter_visual();
    s.visual = Some(VisualState {
      anchor: 13,
      cursor: 11,
      count: 87,
      preview: "日本語 ".repeat(30),
    });
    let buf = draw(&s);
    let row: String = (0..120).map(|x| buf[(x, 5)].symbol()).collect();
    assert!(
      row.starts_with("-- VISUAL -- block 12 of 87 (3 selected)  日"),
      "{row}"
    );
    assert!(row.trim_end().ends_with('…'), "{row}");
    s.close_visual();
    assert!(s.mode == AppMode::Normal && s.visual.is_none());

    assert_eq!(shorten("abc", 3), "abc");
    assert_eq!(shorten("abcd", 3), "ab…");
    assert_eq!(shorten("日本", 3), "日…");
    assert_eq!(shorten("ab", 0), "");
  }

  #[test]
  fn test_menu_covers_the_page() {
    let option = |id, label: &str| {
      servo::SelectElementOptionOrOptgroup::Option(servo::SelectElementOption {
        id,
        label: label.to_string(),
        is_disabled: false,
      })
    };
    let request = crate::menu::SelectRequest {
      options: vec![option(0, "Red"), option(1, "Green")],
      selected: vec![1],
      multiple: false,
      anchor: [20.0, 0.0, 30.0, 20.0],
    };
    let page = Rect::new(0, 1, 120, 4);
    let mut s = UiState::new("https://neutral.engineering/");
    s.open_menu(SelectMenu::new(request, page, (10, 20)).unwrap());
    let buf = draw(&s);
    let text = |y| (2..11).map(|x| buf[(x, y)].symbol()).collect::<String>();
    assert_eq!(
      (text(2).as_str(), text(3).as_str()),
      ("  Red    ", "* Green  ")
    );
    assert_eq!((buf[(4, 2)].bg, buf[(4, 3)].bg), (INK, GOLD));
    assert_eq!(
      buf[(1, 2)].bg,
      Color::Reset,
      "the page beside it is untouched"
    );
    s.close_menu();
    assert_eq!(s.mode, AppMode::Normal);
  }
}
