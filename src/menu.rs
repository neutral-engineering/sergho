//! The menu of an open `<select>`, drawn in terminal cells over the page.

use std::collections::BTreeSet;

use ratatui::layout::Rect;
use ratatui::text::Span;
use servo::{SelectElementOption, SelectElementOptionOrOptgroup};

/// What Servo asks for when a `<select>` opens.
pub struct SelectRequest {
  pub options: Vec<SelectElementOptionOrOptgroup>,
  pub selected: Vec<usize>,
  pub multiple: bool,
  /// The element on the page, in device pixels: left, top, right, bottom.
  pub anchor: [f32; 4],
}

pub struct MenuRow {
  pub label: String,
  /// The option's id; None for the heading of a group.
  pub id: Option<usize>,
  pub enabled: bool,
}

pub struct SelectMenu {
  pub rows: Vec<MenuRow>,
  /// Index of the highlighted row, always an enabled option.
  pub cursor: usize,
  /// Index of the first row on screen.
  pub top: usize,
  /// Where the menu is on screen; fixed while it is open.
  pub area: Rect,
  pub multiple: bool,
  chosen: BTreeSet<usize>,
}

impl SelectMenu {
  /// None if there is no option to choose or no room for the menu.
  pub fn new(
    request: SelectRequest,
    page_area: Rect,
    cell_px: (u32, u32),
  ) -> Option<Self> {
    let mut rows = Vec::new();
    let option = |option: SelectElementOption, indent: &str| MenuRow {
      label: format!("{indent}{}", one_line(&option.label)),
      id: Some(option.id),
      enabled: !option.is_disabled,
    };
    for entry in request.options {
      match entry {
        SelectElementOptionOrOptgroup::Option(o) => rows.push(option(o, "")),
        SelectElementOptionOrOptgroup::Optgroup { label, options } => {
          rows.push(MenuRow {
            label: one_line(&label),
            id: None,
            enabled: false,
          });
          rows.extend(options.into_iter().map(|o| option(o, "  ")));
        }
      }
    }
    let chosen: BTreeSet<usize> = request.selected.into_iter().collect();
    let is_chosen = |row: &MenuRow| {
      row.enabled && row.id.is_some_and(|id| chosen.contains(&id))
    };
    let cursor = rows
      .iter()
      .position(is_chosen)
      .or_else(|| rows.iter().position(|row| row.enabled))?;

    // A space on either side, and the mark of a chosen option
    let width = rows
      .iter()
      .map(|row| Span::raw(row.label.as_str()).width() + 4)
      .max()?;
    let area = place(request.anchor, width, rows.len(), page_area, cell_px);
    if area.is_empty() {
      return None;
    }
    let mut menu = Self {
      rows,
      cursor,
      top: 0,
      area,
      multiple: request.multiple,
      chosen,
    };
    menu.scroll_to_cursor();
    Some(menu)
  }

  pub fn is_chosen(&self, row: &MenuRow) -> bool {
    row.id.is_some_and(|id| self.chosen.contains(&id))
  }

  /// Position of the cursor among the options, and how many there are.
  pub fn position(&self) -> (usize, usize) {
    let options =
      |rows: &[MenuRow]| rows.iter().filter(|row| row.id.is_some()).count();
    (options(&self.rows[..=self.cursor]), options(&self.rows))
  }

  /// Move by `delta` options, stopping at the first and last one.
  pub fn move_by(&mut self, delta: isize) {
    let mut left = delta.unsigned_abs();
    let mut at = self.cursor;
    while left > 0 {
      let next = if delta > 0 {
        Some(at + 1)
      } else {
        at.checked_sub(1)
      };
      let Some(next) = next.filter(|&next| next < self.rows.len()) else {
        break;
      };
      at = next;
      if self.rows[at].enabled {
        self.cursor = at;
        left -= 1;
      }
    }
    self.scroll_to_cursor();
  }

  /// Move to the next option that starts with `c`, wrapping around.
  pub fn jump_to(&mut self, c: char) {
    let len = self.rows.len();
    let found = (1..=len).map(|i| (self.cursor + i) % len).find(|&i| {
      let row = &self.rows[i];
      let first = row.label.trim_start().chars().next();
      row.enabled
        && first.is_some_and(|first| first.to_lowercase().eq(c.to_lowercase()))
    });
    if let Some(found) = found {
      self.cursor = found;
      self.scroll_to_cursor();
    }
  }

  /// Move the cursor to the option at a screen cell. False if there is none.
  pub fn point_at(&mut self, col: u16, row: u16) -> bool {
    if !self.area.contains((col, row).into()) {
      return false;
    }
    let index = self.top + usize::from(row - self.area.y);
    let hit = self.rows.get(index).is_some_and(|row| row.enabled);
    if hit {
      self.cursor = index;
    }
    hit
  }

  /// Choose or unchoose the option under the cursor (`multiple` only).
  pub fn toggle(&mut self) {
    if let Some(id) = self.rows[self.cursor].id
      && !self.chosen.remove(&id)
    {
      self.chosen.insert(id);
    }
  }

  /// The ids to answer Servo with.
  pub fn result(&self) -> Vec<usize> {
    if self.multiple {
      self.chosen.iter().copied().collect()
    } else {
      self.rows[self.cursor].id.into_iter().collect()
    }
  }

  fn scroll_to_cursor(&mut self) {
    let height = usize::from(self.area.height);
    // Bring the heading of the first group into view with its first option.
    let from = if self.rows[..self.cursor].iter().any(|row| row.enabled) {
      self.cursor
    } else {
      0
    };
    self.top = self
      .top
      .min(from)
      .max((self.cursor + 1).saturating_sub(height));
  }
}

/// The label on one line. It is page-controlled; ratatui drops control
/// characters when drawing.
fn one_line(label: &str) -> String {
  label.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Below the element if the menu fits there, else on the side with more room.
fn place(
  [left, top, right, bottom]: [f32; 4],
  width: usize,
  height: usize,
  page: Rect,
  cell_px: (u32, u32),
) -> Rect {
  // Float to integer casts saturate, so off-screen anchors are fine.
  let (cell_w, cell_h) = (cell_px.0 as f32, cell_px.1 as f32);
  let above = ((top / cell_h).floor() as u16).min(page.height);
  let start = ((bottom / cell_h).ceil() as u16).min(page.height);
  let below = page.height - start;
  let height = u16::try_from(height).unwrap_or(u16::MAX);

  let (y, height) = if height <= below || below >= above {
    (start, height.min(below))
  } else {
    let height = height.min(above);
    (above - height, height)
  };
  // The element fills the page: cover it.
  let (y, height) = if height == 0 {
    (0, page.height)
  } else {
    (y, height)
  };

  let element = ((right - left) / cell_w).round() as u16;
  let width = u16::try_from(width)
    .unwrap_or(u16::MAX)
    .max(element)
    .min(page.width);
  let x = ((left / cell_w).floor() as u16).min(page.width - width);
  Rect::new(page.x + x, page.y + y, width, height)
}

#[cfg(test)]
mod tests {
  use super::*;

  const PAGE: Rect = Rect {
    x: 0,
    y: 1,
    width: 40,
    height: 10,
  };

  fn option(id: usize, label: &str, is_disabled: bool) -> SelectElementOption {
    SelectElementOption {
      id,
      label: label.to_string(),
      is_disabled,
    }
  }

  /// Any, [Fruit: Apple, (Pear), Plum], Kale
  fn menu(multiple: bool, selected: Vec<usize>, top: f32) -> SelectMenu {
    let request = SelectRequest {
      options: vec![
        SelectElementOptionOrOptgroup::Option(option(0, " Any\n thing", false)),
        SelectElementOptionOrOptgroup::Optgroup {
          label: "Fruit".to_string(),
          options: vec![
            option(1, "Apple", false),
            option(2, "Pear", true),
            option(3, "Plum", false),
          ],
        },
        SelectElementOptionOrOptgroup::Option(option(4, "Kale", false)),
      ],
      selected,
      multiple,
      anchor: [30.0, top, 90.0, top + 20.0],
    };
    SelectMenu::new(request, PAGE, (10, 20)).unwrap()
  }

  #[test]
  fn test_menu_opens_next_to_the_element() {
    // Rows 0 and 1 of the page are free above; it fits below.
    assert_eq!(menu(false, vec![], 40.0).area, Rect::new(3, 4, 13, 6));
    // Element on row 8: one row below, eight above.
    assert_eq!(menu(false, vec![], 160.0).area, Rect::new(3, 3, 13, 6));
    // More rows than fit on either side
    let area = place([350.0, 80.0, 390.0, 100.0], 13, 90, PAGE, (10, 20));
    assert_eq!(area, Rect::new(27, 6, 13, 5));
    // An element as large as the page, and one scrolled out of view
    let area = place([0.0, 0.0, 400.0, 200.0], 5, 3, PAGE, (10, 20));
    assert_eq!(area, PAGE);
    let area = place([-90.0, -50.0, -10.0, -30.0], 5, 3, PAGE, (10, 20));
    assert_eq!(area, Rect::new(0, 1, 8, 3));
  }

  #[test]
  fn test_moving_skips_headings_and_disabled_options() {
    let mut m = menu(false, vec![1], 40.0);
    assert_eq!(m.rows[0].label, "Any thing");
    assert_eq!((m.result(), m.position()), (vec![1], (2, 5)));
    m.move_by(1);
    assert_eq!(m.result(), [3]);
    m.move_by(-2);
    assert_eq!(m.result(), [0]);
    m.move_by(-1);
    assert_eq!(m.result(), [0]);
    m.move_by(isize::MAX);
    assert_eq!(m.result(), [4]);
    m.jump_to('P');
    assert_eq!(m.result(), [3], "Pear is disabled");
    m.jump_to('a');
    assert_eq!(m.result(), [0]);
    m.jump_to('a');
    assert_eq!(m.result(), [1]);
    m.jump_to('z');
    assert_eq!(m.result(), [1]);
  }

  #[test]
  fn test_long_menu_scrolls_with_the_cursor() {
    let mut m = menu(false, vec![], 40.0);
    m.area.height = 2;
    m.move_by(isize::MAX);
    assert_eq!((m.cursor, m.top), (5, 4));
    m.move_by(-1);
    assert_eq!((m.cursor, m.top), (4, 4));
    // Pointing maps through the scroll offset.
    assert!(m.point_at(5, m.area.y + 1));
    assert_eq!(m.result(), [4]);
    assert!(!m.point_at(0, m.area.y));
    m.move_by(isize::MIN);
    assert_eq!((m.cursor, m.top), (0, 0));
  }

  #[test]
  fn test_multiple_keeps_the_other_choices() {
    let mut m = menu(true, vec![3, 1], 40.0);
    assert_eq!(m.result(), [1, 3]);
    m.toggle();
    assert_eq!(m.result(), [3]);
    m.move_by(isize::MAX);
    m.toggle();
    assert_eq!(m.result(), [3, 4]);
  }

  #[test]
  fn test_nothing_to_choose() {
    let request = SelectRequest {
      options: vec![SelectElementOptionOrOptgroup::Option(option(
        0, "Off", true,
      ))],
      selected: vec![0],
      multiple: false,
      anchor: [0.0; 4],
    };
    assert!(SelectMenu::new(request, PAGE, (10, 20)).is_none());
  }
}
