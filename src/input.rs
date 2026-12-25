use std::cell::Cell;
use std::collections::{HashMap, VecDeque};
use std::rc::Rc;
use std::time::{Duration, Instant};

use crossterm::event::{
  KeyCode, KeyEvent, KeyEventKind, KeyModifiers, ModifierKeyCode, MouseButton,
  MouseEvent, MouseEventKind,
};
use ratatui::layout::Rect;
use servo::{
  Code, InputEventId, InputEventResult, Key, KeyState, Modifiers, NamedKey,
};
use url::Url;

use crate::menu::SelectMenu;
use crate::servo_host::{ServoHost, VisualReply};
use crate::ui::{AppMode, UiState};

pub enum AppAction {
  Continue,
  Quit,
  LoadUrl(Url),
}

/// How long to wait for Servo's handled-status report before running our own
/// binding
/// anyway. The report round-trips through the script thread and normally lands
/// within a
/// few pumps; the timeout only matters for a wedged page.
const HANDLED_TIMEOUT: Duration = Duration::from_millis(50);

/// How long to hold keys back while the page moves focus to a text field.
const FOCUS_TIMEOUT: Duration = Duration::from_millis(250);

/// A key we have a binding for, already sent to the page and parked until Servo
/// says
/// whether the page consumed it (two-tier dispatch, PLAN.md section 2).
struct PendingBinding {
  event_id: InputEventId,
  code: KeyCode,
  deadline: Instant,
}

/// We asked the page to focus a text field and have not heard back yet.
struct FocusWait {
  /// Whether a text field took focus, once the page has answered.
  focused: Rc<Cell<Option<bool>>>,
  /// The user asked for a text field (`i`), rather than for a link that may be
  /// one (`f`).
  requested: bool,
  deadline: Instant,
}

/// Per-session input state owned by the app loop.
pub struct InputState {
  pub cell_h: u32,
  last_g_time: Option<Instant>,
  pending: Vec<PendingBinding>,
  focus_wait: Option<FocusWait>,
  /// Keys typed before the one ahead of them took effect; see `must_hold`.
  held: VecDeque<KeyEvent>,
  /// The button pressed inside the page and not yet released.
  page_button: Option<MouseButton>,
}

impl InputState {
  pub fn new(cell_h: u32) -> Self {
    Self {
      cell_h,
      last_g_time: None,
      pending: Vec::new(),
      focus_wait: None,
      held: VecDeque::new(),
      page_button: None,
    }
  }

  /// When `resolve_pending` has to run again even if nothing else happens.
  pub fn next_deadline(&self) -> Option<Instant> {
    let pending = self.pending.iter().map(|p| p.deadline);
    pending
      .chain(self.focus_wait.iter().map(|w| w.deadline))
      .min()
  }

  /// Note a press of `g`. True if it completes `gg`.
  fn second_g(&mut self) -> bool {
    let now = Instant::now();
    let second = self
      .last_g_time
      .take()
      .is_some_and(|at| now.duration_since(at) < Duration::from_millis(500));
    if !second {
      self.last_g_time = Some(now);
    }
    second
  }

  /// True while an earlier key is still on its way to changing what the next
  /// one means: `o` before the prompt opens, `V` before the mode starts, `f` before the hints arrive, `i`
  /// before the field has focus. Acting on the next key now would run it as a
  /// binding, so typing "oquit" fast would quit.
  fn must_hold(&self, ui: &UiState) -> bool {
    match ui.mode {
      AppMode::Command | AppMode::Select | AppMode::Visual => false,
      AppMode::Hints => ui.active_hints.is_empty(),
      AppMode::Normal => {
        self.focus_wait.is_some()
          || self
            .pending
            .iter()
            .any(|p| matches!(p.code, KeyCode::Char('o' | 'O' | 'V')))
      }
    }
  }
}

/// Back to normal mode, with the badges removed from the page.
fn leave_hints(host: &ServoHost, ui: &mut UiState, input: &mut InputState) {
  host.clear_link_hints();
  ui.reset_hints();
  input.held.clear();
}

/// Close the menu, answering the page with the choice or leaving it unchanged.
fn finish_menu(host: &ServoHost, ui: &mut UiState, choose: bool) {
  let result = ui.menu.as_ref().filter(|_| choose).map(|m| m.result());
  host.finish_select(result);
  ui.close_menu();
}

/// Close the menu, if open, because the page under it is changing.
pub fn cancel_menu(host: &ServoHost, ui: &mut UiState) {
  if ui.menu.is_some() {
    finish_menu(host, ui, false);
  }
}

/// Leave visual mode, if in it, and clear the selection.
pub fn leave_visual(host: &ServoHost, ui: &mut UiState) {
  if ui.mode == AppMode::Visual {
    host.visual_exit();
    ui.close_visual();
  }
}

/// Apply what the page answered in visual mode. Returns the text to copy.
pub fn visual_replied(
  replies: Vec<VisualReply>,
  ui: &mut UiState,
) -> Option<String> {
  let mut yanked = None;
  for reply in replies {
    match reply {
      VisualReply::Yanked(text) => yanked = Some(text),
      // A late answer after leaving the mode
      _ if ui.mode != AppMode::Visual => {}
      VisualReply::State(state) => {
        ui.visual = Some(state);
        ui.dirty = true;
      }
      VisualReply::Nothing => {
        let started = ui.visual.is_some();
        ui.close_visual();
        ui.set_status(if started {
          "The page changed"
        } else {
          "No text to select"
        });
      }
    }
  }
  yanked
}

/// Show or remove the menu after a `<select>` opened or closed.
pub fn select_changed(
  host: &ServoHost,
  ui: &mut UiState,
  page_area: Rect,
  cell_px: (u32, u32),
) {
  ui.close_menu();
  let Some(request) = host.open_select() else {
    return;
  };
  leave_visual(host, ui);
  // Do not pull the prompt away from someone typing in it.
  let menu = (ui.mode != AppMode::Command)
    .then(|| SelectMenu::new(request, page_area, cell_px))
    .flatten();
  match menu {
    Some(menu) => ui.open_menu(menu),
    None => host.finish_select(None),
  }
}

/// Show the link hints the page answered with.
pub fn hints_arrived(
  hints: Vec<String>,
  host: &ServoHost,
  ui: &mut UiState,
  input: &mut InputState,
) {
  if ui.mode != AppMode::Hints {
    host.clear_link_hints();
  } else if hints.is_empty() {
    ui.reset_hints();
    ui.set_status("No visible clickable links");
    // What was typed since was meant as a hint.
    input.held.clear();
  } else {
    ui.active_hints = hints;
    ui.clear_status();
  }
}

/// Convert a crossterm KeyEvent to Servo parameters: (KeyState, Key, Code,
/// Modifiers, repeat).
pub fn crossterm_key_to_servo(
  event: &KeyEvent,
) -> (KeyState, Key, Code, Modifiers, bool) {
  let (state, repeat) = match event.kind {
    KeyEventKind::Press => (KeyState::Down, false),
    KeyEventKind::Repeat => (KeyState::Down, true),
    KeyEventKind::Release => (KeyState::Up, false),
  };

  let mut mods = Modifiers::empty();
  if event.modifiers.contains(KeyModifiers::SHIFT) {
    mods |= Modifiers::SHIFT;
  }
  if event.modifiers.contains(KeyModifiers::CONTROL) {
    mods |= Modifiers::CONTROL;
  }
  if event.modifiers.contains(KeyModifiers::ALT) {
    mods |= Modifiers::ALT;
  }
  if event.modifiers.contains(KeyModifiers::SUPER) {
    mods |= Modifiers::META;
  }

  let (key, code) = match event.code {
    KeyCode::Char(c) => (Key::Character(c.to_string()), code_for_char(c)),
    KeyCode::Backspace => (Key::Named(NamedKey::Backspace), Code::Backspace),
    KeyCode::Enter => (Key::Named(NamedKey::Enter), Code::Enter),
    KeyCode::Left => (Key::Named(NamedKey::ArrowLeft), Code::ArrowLeft),
    KeyCode::Right => (Key::Named(NamedKey::ArrowRight), Code::ArrowRight),
    KeyCode::Up => (Key::Named(NamedKey::ArrowUp), Code::ArrowUp),
    KeyCode::Down => (Key::Named(NamedKey::ArrowDown), Code::ArrowDown),
    KeyCode::Home => (Key::Named(NamedKey::Home), Code::Home),
    KeyCode::End => (Key::Named(NamedKey::End), Code::End),
    KeyCode::PageUp => (Key::Named(NamedKey::PageUp), Code::PageUp),
    KeyCode::PageDown => (Key::Named(NamedKey::PageDown), Code::PageDown),
    KeyCode::Tab => (Key::Named(NamedKey::Tab), Code::Tab),
    KeyCode::BackTab => {
      mods |= Modifiers::SHIFT;
      (Key::Named(NamedKey::Tab), Code::Tab)
    }
    KeyCode::Delete => (Key::Named(NamedKey::Delete), Code::Delete),
    KeyCode::Insert => (Key::Named(NamedKey::Insert), Code::Insert),
    KeyCode::Esc => (Key::Named(NamedKey::Escape), Code::Escape),
    KeyCode::F(n) => match n {
      1 => (Key::Named(NamedKey::F1), Code::F1),
      2 => (Key::Named(NamedKey::F2), Code::F2),
      3 => (Key::Named(NamedKey::F3), Code::F3),
      4 => (Key::Named(NamedKey::F4), Code::F4),
      5 => (Key::Named(NamedKey::F5), Code::F5),
      6 => (Key::Named(NamedKey::F6), Code::F6),
      7 => (Key::Named(NamedKey::F7), Code::F7),
      8 => (Key::Named(NamedKey::F8), Code::F8),
      9 => (Key::Named(NamedKey::F9), Code::F9),
      10 => (Key::Named(NamedKey::F10), Code::F10),
      11 => (Key::Named(NamedKey::F11), Code::F11),
      12 => (Key::Named(NamedKey::F12), Code::F12),
      _ => (Key::Named(NamedKey::Unidentified), Code::Unidentified),
    },
    KeyCode::Modifier(m) => match m {
      ModifierKeyCode::LeftShift => {
        (Key::Named(NamedKey::Shift), Code::ShiftLeft)
      }
      ModifierKeyCode::RightShift => {
        (Key::Named(NamedKey::Shift), Code::ShiftRight)
      }
      ModifierKeyCode::LeftControl => {
        (Key::Named(NamedKey::Control), Code::ControlLeft)
      }
      ModifierKeyCode::RightControl => {
        (Key::Named(NamedKey::Control), Code::ControlRight)
      }
      ModifierKeyCode::LeftAlt => (Key::Named(NamedKey::Alt), Code::AltLeft),
      ModifierKeyCode::RightAlt => (Key::Named(NamedKey::Alt), Code::AltRight),
      ModifierKeyCode::LeftSuper => {
        (Key::Named(NamedKey::Meta), Code::MetaLeft)
      }
      ModifierKeyCode::RightSuper => {
        (Key::Named(NamedKey::Meta), Code::MetaRight)
      }
      _ => (Key::Named(NamedKey::Unidentified), Code::Unidentified),
    },
    _ => (Key::Named(NamedKey::Unidentified), Code::Unidentified),
  };

  (state, key, code, mods, repeat)
}

/// Handle a keyboard event according to current AppMode.
pub fn handle_key_event(
  event: KeyEvent,
  host: &mut ServoHost,
  ui: &mut UiState,
  input: &mut InputState,
) -> anyhow::Result<AppAction> {
  // Non-overridable global shortcuts
  if event.modifiers.contains(KeyModifiers::CONTROL)
    && event.code == KeyCode::Char('c')
  {
    // Act on the press only
    if event.kind == KeyEventKind::Release {
      return Ok(AppAction::Continue);
    }
    if ui.mode == AppMode::Hints {
      leave_hints(host, ui, input);
      return Ok(AppAction::Continue);
    }
    if ui.mode == AppMode::Select {
      cancel_menu(host, ui);
      return Ok(AppAction::Continue);
    }
    if ui.mode == AppMode::Visual {
      leave_visual(host, ui);
      return Ok(AppAction::Continue);
    }
    return Ok(AppAction::Quit);
  }

  // Esc must work even if the hints never arrive.
  let cancels_hints = ui.mode == AppMode::Hints && event.code == KeyCode::Esc;
  if !cancels_hints && (!input.held.is_empty() || input.must_hold(ui)) {
    input.held.push_back(event);
    return Ok(AppAction::Continue);
  }
  dispatch_key(event, host, ui, input)
}

fn dispatch_key(
  event: KeyEvent,
  host: &mut ServoHost,
  ui: &mut UiState,
  input: &mut InputState,
) -> anyhow::Result<AppAction> {
  match ui.mode {
    AppMode::Command => handle_command_key(event, host, ui),
    AppMode::Hints => handle_hints_key(event, host, ui, input),
    AppMode::Select => {
      handle_select_key(event, host, ui);
      Ok(AppAction::Continue)
    }
    AppMode::Visual => {
      handle_visual_key(event, host, ui, input);
      Ok(AppAction::Continue)
    }
    AppMode::Normal => handle_normal_key(event, host, ui, input),
  }
}

/// None of these reach the page.
fn handle_visual_key(
  event: KeyEvent,
  host: &ServoHost,
  ui: &mut UiState,
  input: &mut InputState,
) {
  if event.kind == KeyEventKind::Release
    || event.modifiers.intersects(
      KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER,
    )
  {
    return;
  }
  // The release and modifier keys around a `g` do not come between two.
  if !matches!(event.code, KeyCode::Char('g') | KeyCode::Modifier(_)) {
    input.last_g_time = None;
  }
  match event.code {
    KeyCode::Char('j') | KeyCode::Down => host.visual_move(1),
    KeyCode::Char('k') | KeyCode::Up => host.visual_move(-1),
    KeyCode::Char('J') => host.visual_move(5),
    KeyCode::Char('K') => host.visual_move(-5),
    KeyCode::Char('g') if input.second_g() => host.visual_jump(false),
    KeyCode::Char('G') => host.visual_jump(true),
    KeyCode::Char('o') => host.visual_swap(),
    KeyCode::Char('y') => {
      host.visual_yank();
      ui.close_visual();
    }
    // A held V must not leave the mode it started.
    KeyCode::Char('V') if event.kind == KeyEventKind::Repeat => {}
    KeyCode::Char('V') | KeyCode::Esc => leave_visual(host, ui),
    _ => {}
  }
}

fn handle_select_key(event: KeyEvent, host: &ServoHost, ui: &mut UiState) {
  let Some(menu) = &mut ui.menu else {
    return;
  };
  if event.kind == KeyEventKind::Release
    || event
      .modifiers
      .intersects(KeyModifiers::CONTROL | KeyModifiers::SUPER)
  {
    return;
  }
  ui.dirty = true;
  let page = menu.area.height as isize;
  match event.code {
    KeyCode::Down | KeyCode::Char('j') => menu.move_by(1),
    KeyCode::Up | KeyCode::Char('k') => menu.move_by(-1),
    KeyCode::PageDown => menu.move_by(page),
    KeyCode::PageUp => menu.move_by(-page),
    KeyCode::Home => menu.move_by(isize::MIN),
    KeyCode::End => menu.move_by(isize::MAX),
    KeyCode::Char(' ') if menu.multiple => menu.toggle(),
    // A held key must not choose from the menu it opened.
    KeyCode::Enter | KeyCode::Char(' ')
      if event.kind == KeyEventKind::Press =>
    {
      finish_menu(host, ui, true)
    }
    KeyCode::Esc => finish_menu(host, ui, false),
    KeyCode::Char(c) => menu.jump_to(c),
    _ => {}
  }
}

fn handle_menu_mouse(event: MouseEvent, host: &ServoHost, ui: &mut UiState) {
  let Some(menu) = &mut ui.menu else {
    return;
  };
  let before = (menu.cursor, menu.top);
  match event.kind {
    MouseEventKind::Moved => {
      menu.point_at(event.column, event.row);
    }
    MouseEventKind::ScrollDown => menu.move_by(1),
    MouseEventKind::ScrollUp => menu.move_by(-1),
    MouseEventKind::Down(_) => {
      if !menu.area.contains((event.column, event.row).into()) {
        finish_menu(host, ui, false);
      } else if menu.point_at(event.column, event.row) {
        if menu.multiple {
          menu.toggle();
          ui.dirty = true;
        } else {
          finish_menu(host, ui, true);
        }
      }
      return;
    }
    _ => {}
  }
  if (menu.cursor, menu.top) != before {
    ui.dirty = true;
  }
}

/// Handle the held keys that no longer have to wait. Call after
/// `resolve_pending`. Returns their actions in key order.
pub fn replay_held(
  host: &mut ServoHost,
  ui: &mut UiState,
  input: &mut InputState,
) -> anyhow::Result<Vec<AppAction>> {
  let mut actions = Vec::new();
  while !input.must_hold(ui)
    && let Some(event) = input.held.pop_front()
  {
    actions.push(dispatch_key(event, host, ui, input)?);
  }
  Ok(actions)
}

fn handle_hints_key(
  event: KeyEvent,
  host: &mut ServoHost,
  ui: &mut UiState,
  input: &mut InputState,
) -> anyhow::Result<AppAction> {
  if event.kind == KeyEventKind::Release {
    return Ok(AppAction::Continue);
  }

  match event.code {
    KeyCode::Esc => leave_hints(host, ui, input),
    KeyCode::Backspace => {
      ui.hint_input.pop();
      host.filter_link_hints(&ui.hint_input);
      ui.dirty = true;
    }
    KeyCode::Char(c) => {
      let lower = c.to_ascii_lowercase();
      let mut candidate = ui.hint_input.clone();
      candidate.push(lower);

      // Check if matches an active hint exactly
      if ui.active_hints.iter().any(|h| h == &candidate) {
        input.focus_wait = Some(FocusWait {
          focused: host.activate_link_hint(&candidate),
          requested: false,
          deadline: Instant::now() + FOCUS_TIMEOUT,
        });
        ui.reset_hints();
      } else if ui.active_hints.iter().any(|h| h.starts_with(&candidate)) {
        // Prefix matches: keep waiting for next character and update badge
        // displays
        ui.hint_input = candidate;
        host.filter_link_hints(&ui.hint_input);
        ui.dirty = true;
      }
    }
    _ => {}
  }

  Ok(AppAction::Continue)
}

fn handle_command_key(
  event: KeyEvent,
  _host: &mut ServoHost,
  ui: &mut UiState,
) -> anyhow::Result<AppAction> {
  if event.kind == KeyEventKind::Release {
    return Ok(AppAction::Continue);
  }

  match event.code {
    KeyCode::Esc => {
      ui.mode = AppMode::Normal;
      ui.dirty = true;
    }
    KeyCode::Enter => {
      let input = ui.prompt.buffer.trim().to_string();
      ui.mode = AppMode::Normal;
      ui.dirty = true;
      if !input.is_empty() {
        let normalized = normalize_url(&input);
        if let Ok(parsed) = Url::parse(&normalized) {
          return Ok(AppAction::LoadUrl(parsed));
        } else {
          ui.set_status(format!("Invalid URL: {input}"));
        }
      }
    }
    // The usual line-editing keys; any other shortcut must not type its
    // letter. Alt is left alone: it composes characters on macOS.
    KeyCode::Char(c)
      if event
        .modifiers
        .intersects(KeyModifiers::CONTROL | KeyModifiers::SUPER) =>
    {
      if event.modifiers.contains(KeyModifiers::CONTROL) {
        match c.to_ascii_lowercase() {
          'a' => ui.prompt.cursor_home(),
          'e' => ui.prompt.cursor_end(),
          'k' => ui.prompt.clear_to_end(),
          'u' => ui.prompt.clear_to_start(),
          'w' => ui.prompt.delete_word(),
          _ => {}
        }
        ui.dirty = true;
      }
    }
    KeyCode::Char(c) => {
      ui.prompt.insert_char(c);
      ui.dirty = true;
    }
    KeyCode::Backspace => {
      ui.prompt.backspace();
      ui.dirty = true;
    }
    KeyCode::Delete => {
      ui.prompt.delete();
      ui.dirty = true;
    }
    KeyCode::Left => {
      ui.prompt.cursor_left();
      ui.dirty = true;
    }
    KeyCode::Right => {
      ui.prompt.cursor_right();
      ui.dirty = true;
    }
    KeyCode::Home => {
      ui.prompt.cursor_home();
      ui.dirty = true;
    }
    KeyCode::End => {
      ui.prompt.cursor_end();
      ui.dirty = true;
    }
    _ => {}
  }

  Ok(AppAction::Continue)
}

fn handle_normal_key(
  event: KeyEvent,
  host: &mut ServoHost,
  ui: &mut UiState,
  input: &mut InputState,
) -> anyhow::Result<AppAction> {
  // An editable element has focus: every key belongs to the page. Servo's
  // handled
  // status cannot tell us this for printable keys
  // (docs/research/step4-results.md
  // section 2), so focus is tracked through the input-method embedder control.
  if host.has_input_focus() {
    if event.code == KeyCode::Esc {
      host.blur_active_element();
      ui.dirty = true;
      return Ok(AppAction::Continue);
    }
    let (state, key, code, modifiers, repeat) = crossterm_key_to_servo(&event);
    host.send_key_event(state, key, code, modifiers, repeat);
    return Ok(AppAction::Continue);
  }

  // Ctrl+F and the like are the page's, not `f` with something held down.
  let pressed = event.kind != KeyEventKind::Release
    && !event.modifiers.intersects(
      KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER,
    );

  // Mode switches act immediately and never reach the page.
  if pressed && event.code == KeyCode::Char('i') {
    input.focus_wait = Some(FocusWait {
      focused: host.focus_first_text_field(),
      requested: true,
      deadline: Instant::now() + FOCUS_TIMEOUT,
    });
    return Ok(AppAction::Continue);
  }
  if pressed && event.code == KeyCode::Char('f') {
    ui.reset_hints();
    ui.mode = AppMode::Hints;
    host.request_link_hints();
    return Ok(AppAction::Continue);
  }

  // Two-tier dispatch: the page sees every key first. Servo reports the outcome
  // asynchronously through `notify_input_event_handled` (several pumps later),
  // so a
  // key we have a binding for is parked and resolved in `resolve_pending`.
  // Arrow,
  // Home, End, Page and Space keys are scrolled by Servo itself
  // (servo-script document_event_handler.rs, keyboard scroll), so they
  // deliberately
  // have no binding here; adding one would double-scroll.
  let (state, key, code, modifiers, repeat) = crossterm_key_to_servo(&event);
  let event_id = host.send_key_event(state, key, code, modifiers, repeat);
  if pressed && is_bound(event.code) {
    input.pending.push(PendingBinding {
      event_id,
      code: event.code,
      deadline: Instant::now() + HANDLED_TIMEOUT,
    });
  }
  Ok(AppAction::Continue)
}

/// Keys with a sergho binding in normal mode.
fn is_bound(code: KeyCode) -> bool {
  matches!(
    code,
    KeyCode::Char('q')
      | KeyCode::Char('o')
      | KeyCode::Char('O')
      | KeyCode::Char('r')
      | KeyCode::Char('V')
      | KeyCode::Char('y')
      | KeyCode::Char('H')
      | KeyCode::Char('L')
      | KeyCode::Char('+')
      | KeyCode::Char('=')
      | KeyCode::Char('-')
      | KeyCode::Char('_')
      | KeyCode::Char('j')
      | KeyCode::Char('k')
      | KeyCode::Char('g')
      | KeyCode::Char('G')
  )
}

/// Resolve parked bindings against the handled-status reports Servo delivered
/// since the
/// last call. Call once per loop iteration after `host.pump()`. Returns the
/// actions of
/// the bindings that ran, in key order.
pub fn resolve_pending(
  input: &mut InputState,
  host: &mut ServoHost,
  ui: &mut UiState,
) -> Vec<AppAction> {
  let now = Instant::now();
  if let Some(wait) = &input.focus_wait {
    let no_field = wait.focused.get() == Some(false);
    if no_field && wait.requested {
      ui.set_status("No text field on this page");
      // What was typed since was meant for the field.
      input.held.clear();
    }
    if no_field
      || host.has_input_focus()
      || ui.mode == AppMode::Select
      || now >= wait.deadline
    {
      input.focus_wait = None;
    }
  }

  let mut actions = Vec::new();
  let results: HashMap<InputEventId, InputEventResult> =
    host.take_handled().into_iter().collect();
  if input.pending.is_empty() {
    return actions;
  }
  for binding in std::mem::take(&mut input.pending) {
    match results.get(&binding.event_id) {
      Some(result) => {
        log::debug!(
          "key {:?}: page reported bits {:#x}",
          binding.code,
          result.bits()
        );
        if result.intersects(
          InputEventResult::DefaultPrevented | InputEventResult::Consumed,
        ) {
          continue;
        }
      }
      None if now < binding.deadline => {
        input.pending.push(binding);
        continue;
      }
      None => {
        log::debug!("key {:?}: no handled report within timeout", binding.code)
      }
    }
    actions.push(run_binding(binding.code, host, ui, input));
  }
  actions
}

/// Our normal-mode bindings, run once the page has declined the key.
fn run_binding(
  code: KeyCode,
  host: &mut ServoHost,
  ui: &mut UiState,
  input: &mut InputState,
) -> AppAction {
  let row_px = input.cell_h as f32;
  if code != KeyCode::Char('g') {
    input.last_g_time = None;
  }
  match code {
    KeyCode::Char('q') => return AppAction::Quit,
    KeyCode::Char('o') => {
      ui.mode = AppMode::Command;
      ui.prompt.clear();
      ui.dirty = true;
    }
    KeyCode::Char('O') => ui.edit_url(),
    KeyCode::Char('r') => {
      host.reload();
      ui.set_status("Reloading");
    }
    KeyCode::Char('V') => {
      ui.enter_visual();
      host.visual_enter();
    }
    KeyCode::Char('y') => host.copy_selection_or_url(),
    KeyCode::Char('H') => {
      let went = host.go_back();
      ui.set_status(if went {
        "Back"
      } else {
        "No page to go back to"
      });
    }
    KeyCode::Char('L') => {
      let went = host.go_forward();
      ui.set_status(if went {
        "Forward"
      } else {
        "No page to go forward to"
      });
    }
    KeyCode::Char('+') | KeyCode::Char('=') => {
      let new_zoom = (host.zoom() * 1.1).min(10.0);
      host.set_page_zoom(new_zoom);
      ui.zoom = host.zoom();
      ui.set_status(format!("Zoom {:.0}%", ui.zoom * 100.0));
    }
    KeyCode::Char('-') | KeyCode::Char('_') => {
      let new_zoom = (host.zoom() / 1.1).max(0.1);
      host.set_page_zoom(new_zoom);
      ui.zoom = host.zoom();
      ui.set_status(format!("Zoom {:.0}%", ui.zoom * 100.0));
    }
    // Three terminal rows per step
    KeyCode::Char('j') => host.scroll_page_by(3.0 * row_px),
    KeyCode::Char('k') => host.scroll_page_by(-3.0 * row_px),
    KeyCode::Char('G') => host.scroll_to_bottom(),
    KeyCode::Char('g') if input.second_g() => host.scroll_to_top(),
    _ => {}
  }
  AppAction::Continue
}

/// Handle a mouse event by mapping coordinates to the page area.
pub fn handle_mouse_event(
  event: MouseEvent,
  host: &ServoHost,
  ui: &mut UiState,
  input: &mut InputState,
  page_area: Rect,
  cell_px: (u32, u32),
) {
  let (px_x, px_y) = page_px(event.column, event.row, page_area, cell_px);
  let (step_x, step_y) = (3.0 * cell_px.0 as f32, 3.0 * cell_px.1 as f32);

  // A button pressed in the page belongs to the page until it is released,
  // wherever the pointer goes; otherwise the page never sees it come up.
  if let Some(held) = input.page_button {
    match event.kind {
      MouseEventKind::Drag(_) => {
        host.send_mouse(px_x, px_y, None, false);
        return;
      }
      MouseEventKind::Up(btn) if btn == held => {
        host.send_mouse(px_x, px_y, Some(map_button(btn)), false);
        input.page_button = None;
        return;
      }
      _ => {}
    }
  }

  if ui.mode == AppMode::Select {
    handle_menu_mouse(event, host, ui);
    return;
  }

  if page_area.contains((event.column, event.row).into()) {
    match event.kind {
      MouseEventKind::Moved | MouseEventKind::Drag(_) => {
        host.send_mouse(px_x, px_y, None, false);
      }
      MouseEventKind::Down(btn) => {
        if ui.mode == AppMode::Hints {
          leave_hints(host, ui, input);
        }
        leave_visual(host, ui);
        host.send_mouse(px_x, px_y, Some(map_button(btn)), true);
        input.page_button = Some(btn);
      }
      // Pressed somewhere else, such as in the menu
      MouseEventKind::Up(_) => {}
      // Scrolling acts on whatever is under the pointer, so move it first.
      MouseEventKind::ScrollDown => {
        host.send_mouse(px_x, px_y, None, false);
        host.scroll_by_px(0.0, -step_y);
      }
      MouseEventKind::ScrollUp => {
        host.send_mouse(px_x, px_y, None, false);
        host.scroll_by_px(0.0, step_y);
      }
      MouseEventKind::ScrollLeft => {
        host.send_mouse(px_x, px_y, None, false);
        host.scroll_by_px(step_x, 0.0);
      }
      MouseEventKind::ScrollRight => {
        host.send_mouse(px_x, px_y, None, false);
        host.scroll_by_px(-step_x, 0.0);
      }
    }
  } else if event.row == 0
    && matches!(event.kind, MouseEventKind::Down(MouseButton::Left))
  {
    // Clicking URL bar opens command mode prefilled with current URL
    if ui.mode == AppMode::Hints {
      leave_hints(host, ui, input);
    }
    leave_visual(host, ui);
    ui.edit_url();
  }
}

/// Page pixel at the center of a terminal cell, or of the page cell nearest to
/// it.
fn page_px(
  col: u16,
  row: u16,
  page_area: Rect,
  cell_px: (u32, u32),
) -> (f32, f32) {
  let center = |pos: u16, start: u16, len: u16, px: u32| {
    let cell = pos.saturating_sub(start).min(len.saturating_sub(1));
    (cell as f32 + 0.5) * px as f32
  };
  (
    center(col, page_area.x, page_area.width, cell_px.0),
    center(row, page_area.y, page_area.height, cell_px.1),
  )
}

fn map_button(btn: MouseButton) -> servo::MouseButton {
  match btn {
    MouseButton::Left => servo::MouseButton::Left,
    MouseButton::Middle => servo::MouseButton::Middle,
    MouseButton::Right => servo::MouseButton::Right,
  }
}

pub fn handle_paste(text: &str, host: &ServoHost, ui: &mut UiState) {
  match ui.mode {
    AppMode::Command => {
      // A copied URL often drags a line break along.
      let line: String = text.chars().filter(|c| !c.is_control()).collect();
      ui.prompt.insert_str(&line);
      ui.dirty = true;
    }
    AppMode::Normal | AppMode::Hints => host.paste(text),
    AppMode::Select | AppMode::Visual => {}
  }
}

pub fn normalize_url(input: &str) -> String {
  let trimmed = input.trim();
  if trimmed.is_empty() {
    return "about:blank".to_string();
  }
  if trimmed.starts_with("http://")
    || trimmed.starts_with("https://")
    || trimmed.starts_with("file://")
    || trimmed.starts_with("about:")
    || trimmed.starts_with("data:")
  {
    trimmed.to_string()
  } else if trimmed.starts_with('/') {
    format!("file://{trimmed}")
  } else {
    format!("https://{trimmed}")
  }
}

fn code_for_char(c: char) -> Code {
  match c {
    'a'..='z' | 'A'..='Z' => match c.to_ascii_uppercase() {
      'A' => Code::KeyA,
      'B' => Code::KeyB,
      'C' => Code::KeyC,
      'D' => Code::KeyD,
      'E' => Code::KeyE,
      'F' => Code::KeyF,
      'G' => Code::KeyG,
      'H' => Code::KeyH,
      'I' => Code::KeyI,
      'J' => Code::KeyJ,
      'K' => Code::KeyK,
      'L' => Code::KeyL,
      'M' => Code::KeyM,
      'N' => Code::KeyN,
      'O' => Code::KeyO,
      'P' => Code::KeyP,
      'Q' => Code::KeyQ,
      'R' => Code::KeyR,
      'S' => Code::KeyS,
      'T' => Code::KeyT,
      'U' => Code::KeyU,
      'V' => Code::KeyV,
      'W' => Code::KeyW,
      'X' => Code::KeyX,
      'Y' => Code::KeyY,
      'Z' => Code::KeyZ,
      _ => Code::Unidentified,
    },
    '0' => Code::Digit0,
    '1' => Code::Digit1,
    '2' => Code::Digit2,
    '3' => Code::Digit3,
    '4' => Code::Digit4,
    '5' => Code::Digit5,
    '6' => Code::Digit6,
    '7' => Code::Digit7,
    '8' => Code::Digit8,
    '9' => Code::Digit9,
    ' ' => Code::Space,
    '\n' | '\r' => Code::Enter,
    '\t' => Code::Tab,
    '-' | '_' => Code::Minus,
    '=' | '+' => Code::Equal,
    '[' | '{' => Code::BracketLeft,
    ']' | '}' => Code::BracketRight,
    ';' | ':' => Code::Semicolon,
    '\'' | '"' => Code::Quote,
    '`' | '~' => Code::Backquote,
    '\\' | '|' => Code::Backslash,
    ',' | '<' => Code::Comma,
    '.' | '>' => Code::Period,
    '/' | '?' => Code::Slash,
    _ => Code::Unidentified,
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn test_page_px_clamps_to_the_page() {
    let area = Rect::new(0, 1, 10, 5);
    assert_eq!(page_px(0, 1, area, (8, 16)), (4.0, 8.0));
    assert_eq!(page_px(9, 5, area, (8, 16)), (76.0, 72.0));
    // The URL bar above and the status line below
    assert_eq!(page_px(3, 0, area, (8, 16)), (28.0, 8.0));
    assert_eq!(page_px(12, 6, area, (8, 16)), (76.0, 72.0));
  }

  #[test]
  fn test_keys_wait_for_the_mode_they_were_typed_for() {
    let mut ui = UiState::new("about:blank");
    let mut input = InputState::new(16);
    assert!(!input.must_hold(&ui));

    let focused = Rc::new(Cell::new(None));
    input.focus_wait = Some(FocusWait {
      focused,
      requested: true,
      deadline: Instant::now(),
    });
    assert!(input.must_hold(&ui), "waiting for a field to take focus");
    input.focus_wait = None;

    ui.mode = AppMode::Hints;
    assert!(input.must_hold(&ui), "waiting for the hints");
    ui.active_hints = vec!["a".to_string()];
    assert!(!input.must_hold(&ui));
    ui.mode = AppMode::Command;
    assert!(!input.must_hold(&ui));
  }

  #[test]
  fn test_visual_replies() {
    use crate::servo_host::VisualState;
    let state = || {
      VisualReply::State(VisualState {
        anchor: 0,
        cursor: 1,
        count: 2,
        preview: String::new(),
      })
    };
    let mut ui = UiState::new("about:blank");
    ui.enter_visual();
    assert_eq!(visual_replied(vec![state()], &mut ui), None);
    assert_eq!(ui.visual.as_ref().map(|v| v.cursor), Some(1));
    visual_replied(vec![VisualReply::Nothing], &mut ui);
    assert!(ui.mode == AppMode::Normal && ui.visual.is_none());

    // `y` leaves the mode before the text arrives, and `V` may follow.
    let late = vec![state(), VisualReply::Yanked("text".to_string())];
    assert_eq!(visual_replied(late, &mut ui).as_deref(), Some("text"));
    assert!(ui.visual.is_none());
    ui.enter_visual();
    let both = vec![VisualReply::Yanked("text".to_string()), state()];
    assert_eq!(visual_replied(both, &mut ui).as_deref(), Some("text"));
    assert!(ui.visual.is_some());
  }

  #[test]
  fn test_gg_takes_two() {
    let mut input = InputState::new(16);
    let pressed: Vec<bool> = (0..4).map(|_| input.second_g()).collect();
    assert_eq!(pressed, [false, true, false, true]);
  }
}
