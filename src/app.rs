use std::fs::File;
use std::io::{self, BufWriter, IsTerminal, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crossterm::event::{self, Event, MouseEvent, MouseEventKind};
use crossterm::execute;
use dpi::PhysicalSize;
use ratatui::Terminal;
use ratatui::backend::{Backend, CrosstermBackend};
use ratatui::layout::Rect;

use crate::GraphicsMode;
use crate::input::{
  AppAction, InputState, cancel_menu, handle_key_event, handle_mouse_event,
  handle_paste, hints_arrived, leave_visual, replay_held, resolve_pending,
  select_changed, visual_replied,
};
use crate::servo_host::{ServoHost, Wake};
use crate::term::Session;
use crate::term::caps::{Caps, query_cell_px};
use crate::term::kitty::{KittyRenderer, Placement};
use crate::term::render::PageRenderer;
use crate::ui::{AppMode, UiState, draw_ui};

static TERMINATE_REQUESTED: AtomicBool = AtomicBool::new(false);

extern "C" fn handle_signal(signal: libc::c_int) {
  TERMINATE_REQUESTED.store(true, Ordering::Relaxed);
  if signal == libc::SIGHUP {
    // The terminal is gone, and crossterm loops forever reading one that is.
    // If the clean exit gets stuck there, SIGALRM ends the process.
    // SAFETY: alarm is async-signal-safe.
    unsafe { libc::alarm(10) };
  }
}

/// Longest sleep of the main loop. Servo and the terminal wake it when there
/// is something to do; this bounds what neither announces, such as a signal
/// that lands just before the sleep.
const IDLE_WAIT: Duration = Duration::from_millis(100);

/// Sleep between reads when watching stdin is no use: it is not the terminal,
/// or it reports input that crossterm does not turn into events.
const UNWATCHED_INPUT_WAIT: Duration = Duration::from_millis(8);

/// Most terminal events handled before Servo gets a turn.
const MAX_EVENTS_PER_TURN: usize = 256;

/// Largest text to send to the system clipboard.
const MAX_COPY_BYTES: usize = 1 << 20;

/// How long a new window size has to hold before the page is laid out again.
const RESIZE_DEBOUNCE: Duration = Duration::from_millis(100);

pub fn run(url: &str, fps: u32, graphics: GraphicsMode) -> anyhow::Result<()> {
  // 1. Enter raw mode and set up cleanup session
  let mut session = Session::enter()?;

  // Install signal handler for clean exit. SIGHUP is the terminal window
  // closing: dying there would leave frames behind in shared memory.
  for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
    // SAFETY: handle_signal only does async-signal-safe things.
    let prev = unsafe {
      libc::signal(signal, handle_signal as *const () as libc::sighandler_t)
    };
    if prev == libc::SIG_ERR {
      return Err(io::Error::last_os_error().into());
    }
  }

  // 2. Probe terminal capabilities while in raw mode before any crossterm reads
  let caps = Caps::probe(session.tty())?;

  // 3. Verify terminal support. `auto` accepts the terminals we expect to
  //    work and that answered the Kitty graphics query; `kitty` and
  //    `direct` skip both checks so any terminal can be tried.
  let lower_term = caps.terminal.to_lowercase();
  let is_tmux = lower_term.contains("tmux");
  let is_wezterm = lower_term.contains("wezterm");
  let is_known = lower_term.contains("ghostty") || is_wezterm;

  let allowed = match graphics {
    GraphicsMode::Auto => is_known && caps.kitty_graphics,
    GraphicsMode::Kitty | GraphicsMode::Direct => true,
  };
  // WezTerm has Kitty graphics but not Unicode placeholders.
  let placement = match graphics {
    GraphicsMode::Auto if is_wezterm => Placement::Direct,
    GraphicsMode::Auto | GraphicsMode::Kitty => Placement::Placeholder,
    GraphicsMode::Direct => Placement::Direct,
  };

  if is_tmux || !allowed {
    session.restore();
    drop(session);
    let graphics_reply = if caps.kitty_graphics { "ok" } else { "none" };
    eprintln!(
      "sergho needs a terminal with Kitty graphics, outside tmux \
       (detected '{}', graphics query: {graphics_reply}).",
      caps.terminal
    );
    if !is_tmux {
      eprintln!(
        "To try this terminal anyway: sergho --graphics direct (or kitty, \
         if it supports Unicode placeholders)"
      );
    }
    std::process::exit(3);
  }

  // 4. Enter alternate screen, hide cursor, push keyboard flags, enable mouse
  session.enter_alt_screen()?;

  // 5. Initialize Ratatui terminal. Clear through the backend:
  //    Terminal::clear queries the cursor position via crossterm, which
  //    writes that query to stdout (now /dev/null).
  let backend =
    CrosstermBackend::new(BufWriter::new(session.tty().try_clone()?));
  let mut terminal = Terminal::new(backend)?;
  terminal.backend_mut().clear()?;

  // 6. Layout geometry: Row 1 = URL bar, Rows 2..N-1 = page area, Row N =
  //    status
  let (mut cols, mut total_rows) = caps.cells;
  let (mut cell_w, mut cell_h) = caps.cell_px;
  let mut page_rows = total_rows.saturating_sub(2).max(1);
  let mut page_area = Rect::new(0, 1, cols, page_rows);

  // 7. Sizing rule: viewport px = cols * cell_w by rows * cell_h
  let mut px_w = page_area.width as u32 * cell_w;
  let mut px_h = page_area.height as u32 * cell_h;
  let mut host = ServoHost::new(url, PhysicalSize::new(px_w, px_h))?;

  // 8. Initialize Kitty graphics renderer
  let mut renderer =
    KittyRenderer::new(1, session.tty().try_clone()?, placement)?;
  renderer.set_area(page_area, (cell_w, cell_h))?;

  // 9. Initialize UI state
  let mut ui = UiState::new(url);

  // 10. Event loop state
  let frame_interval = Duration::from_secs_f64(1.0 / (fps as f64).max(1.0));
  let mut last_paint = Instant::now();
  let mut input = InputState::new(cell_h);
  let mut pending_resize: Option<(u16, u16, Instant)> = None;
  // crossterm reads /dev/tty when stdin is not a terminal.
  let stdin_is_tty = io::stdin().is_terminal();
  let mut input_stalled = false;
  // An image placed directly would cover the menu, so frames wait for it to
  // close.
  let mut frames_held = false;

  // Initial draw of the chrome
  draw_chrome(&mut terminal, &mut ui, &renderer)?;

  // Main loop
  let mut crashed = false;
  let mut first_frame_submitted = false;

  'main: while !TERMINATE_REQUESTED.load(Ordering::Relaxed) {
    // Sleep until the terminal, Servo or a deadline of ours needs attention
    let now = Instant::now();
    let deadline = [
      (host.frame_ready() && !frames_held).then(|| last_paint + frame_interval),
      input.next_deadline(),
      pending_resize.map(|(_, _, deadline)| deadline),
    ]
    .into_iter()
    .flatten()
    .min();
    let watch_input = stdin_is_tty && !input_stalled;
    let longest = if watch_input {
      IDLE_WAIT
    } else {
      UNWATCHED_INPUT_WAIT
    };
    let timeout = deadline
      .map_or(longest, |d| d.saturating_duration_since(now))
      .min(longest);
    let wake = host.wait(timeout, watch_input);
    if wake == Wake::Hangup || TERMINATE_REQUESTED.load(Ordering::Relaxed) {
      break;
    }

    // Handle all input that is waiting, so that a burst costs one layout and
    // paint. Of a run of pointer moves only the last matters.
    let mut events = 0;
    let mut pointer: Option<MouseEvent> = None;
    while events < MAX_EVENTS_PER_TURN && event::poll(Duration::ZERO)? {
      events += 1;
      let event = event::read()?;
      if let Event::Mouse(mouse) = event
        && matches!(mouse.kind, MouseEventKind::Moved | MouseEventKind::Drag(_))
      {
        pointer = Some(mouse);
        continue;
      }
      if let Some(mouse) = pointer.take() {
        handle_mouse_event(
          mouse,
          &host,
          &mut ui,
          &mut input,
          page_area,
          (cell_w, cell_h),
        );
      }
      match event {
        Event::Key(key) => {
          let action = handle_key_event(key, &mut host, &mut ui, &mut input)?;
          if apply_action(action, &mut host, &mut ui) {
            break 'main;
          }
        }
        Event::Mouse(mouse) => {
          handle_mouse_event(
            mouse,
            &host,
            &mut ui,
            &mut input,
            page_area,
            (cell_w, cell_h),
          );
        }
        Event::FocusGained => {
          host.focus();
        }
        Event::FocusLost => {
          host.blur();
        }
        Event::Paste(text) => {
          handle_paste(&text, &host, &mut ui);
        }
        Event::Resize(new_cols, new_rows) => {
          pending_resize =
            Some((new_cols, new_rows, Instant::now() + RESIZE_DEBOUNCE));
        }
      }
    }
    if let Some(mouse) = pointer {
      handle_mouse_event(
        mouse,
        &host,
        &mut ui,
        &mut input,
        page_area,
        (cell_w, cell_h),
      );
    }
    input_stalled = wake == Wake::Input && events == 0;

    // Handle debounced resize
    if let Some((new_cols, new_rows, deadline)) = pending_resize
      && Instant::now() >= deadline
    {
      pending_resize = None;
      cancel_menu(&host, &mut ui);
      cols = new_cols;
      total_rows = new_rows;
      page_rows = total_rows.saturating_sub(2).max(1);
      page_area = Rect::new(0, 1, cols, page_rows);
      (cell_w, cell_h) =
        current_cell_px((cols, total_rows), (cell_w, cell_h), session.tty());
      input.cell_h = cell_h;
      px_w = page_area.width as u32 * cell_w;
      px_h = page_area.height as u32 * cell_h;

      host.resize(PhysicalSize::new(px_w, px_h));
      renderer.set_area(page_area, (cell_w, cell_h))?;
      terminal.autoresize()?;
      ui.dirty = true;
    }

    // Spin Servo once
    host.spin();

    if host.take_select_changed() {
      select_changed(&host, &mut ui, page_area, (cell_w, cell_h));
    }

    // Process any link hints arrived from Servo
    if let Some(hints) = host.take_link_hints() {
      hints_arrived(hints, &host, &mut ui, &mut input);
    }

    // Bindings parked behind the page's handled-status report (two-tier
    // dispatch), then the keys that were waiting for them
    for action in resolve_pending(&mut input, &mut host, &mut ui) {
      if apply_action(action, &mut host, &mut ui) {
        break 'main;
      }
    }
    for action in replay_held(&mut host, &mut ui, &mut input)? {
      if apply_action(action, &mut host, &mut ui) {
        break 'main;
      }
    }

    if host.crashed() {
      crashed = true;
      break;
    }

    if let Some(text) = host.take_copied() {
      if text.len() > MAX_COPY_BYTES {
        ui.set_status("Too much text to copy");
      } else {
        session.write_clipboard(&text)?;
        ui.set_status(copied_message(&text));
      }
    }

    if let Some(text) = visual_replied(host.take_visual_replies(), &mut ui) {
      let (start, message) = yank(&text);
      if !start.is_empty() {
        session.write_clipboard(start)?;
      }
      ui.set_status(message);
    }

    // Update pointer shape via OSC 22
    session.set_cursor_shape(host.cursor());

    // Sync UI chrome state from host
    let load_completed = host.take_load_completed();
    if let Some(url) = host.url()
      && ui.url != url.as_str()
    {
      cancel_menu(&host, &mut ui);
      leave_visual(&host, &mut ui);
      ui.url = url.into();
      ui.loading_url = None;
      ui.dirty = true;
    }
    if load_completed && ui.mode == AppMode::Visual {
      // Ends the mode if this is another page under the same address
      host.visual_move(0);
    }
    if load_completed && ui.loading_url.take().is_some() {
      ui.dirty = true;
    }
    let title = host.title().unwrap_or_default();
    if ui.title != title {
      ui.title = title;
      ui.dirty = true;
    }
    let ls = host.load_status();
    if ui.load_status != Some(ls) {
      ui.load_status = Some(ls);
      ui.dirty = true;
    }
    let in_focus = host.has_input_focus();
    if ui.has_input_focus != in_focus {
      ui.has_input_focus = in_focus;
      ui.dirty = true;
    }

    let held = placement == Placement::Direct && ui.menu.is_some();
    if frames_held
      && !held
      && let Some(frame) = host.frame()
      && (frame.width(), frame.height()) == (px_w, px_h)
    {
      // Put the page back where the menu was
      renderer.submit(frame)?;
    }
    frames_held = held;

    // Paint and submit at most at the requested FPS
    let now = Instant::now();
    if !frames_held
      && host.frame_ready()
      && now.duration_since(last_paint) >= frame_interval
    {
      last_paint = now;
      if host.render()
        && let Some(frame) = host.frame()
        && frame.width() == px_w
        && frame.height() == px_h
      {
        renderer.submit(frame)?;

        if !first_frame_submitted {
          first_frame_submitted = true;
          if std::env::var_os("SERGHO_PANIC_TEST").is_some() {
            panic!("SERGHO_PANIC_TEST triggered after first frame submission");
          }
        }
      }
    }

    // Expire status message after 3 seconds
    if let Some((_, created)) = ui.status_msg
      && created.elapsed() >= Duration::from_secs(3)
    {
      ui.status_msg = None;
      ui.dirty = true;
    }

    // Only redraw Ratatui UI when something in chrome changed
    if ui.dirty {
      draw_chrome(&mut terminal, &mut ui, &renderer)?;
    }
  }

  // Clean exit ordering: delete the image while still on the alternate screen,
  // then
  // restore the terminal. Servo's threads can still print until the host is
  // gone, so
  // stdout and stderr only come back after it is dropped.
  drop(renderer);
  // If the terminal is gone this complains on stderr, and would panic were
  // stderr not still muted.
  drop(terminal);
  session.restore_terminal();
  drop(host);
  drop(session);

  if crashed {
    eprintln!("Servo pipeline crashed during session.");
    std::process::exit(1);
  }

  Ok(())
}

/// Shows what was copied: pages can copy too, and not always what they say.
fn copied_message(text: &str) -> String {
  const SHOWN: usize = 60;
  let mut words = text.split_whitespace().collect::<Vec<_>>().join(" ");
  if let Some((end, _)) = words.char_indices().nth(SHOWN) {
    words.truncate(end);
    words.push('…');
  }
  format!("Copied: {words}")
}

/// What to copy of text yanked in visual mode, and what to say about it.
fn yank(text: &str) -> (&str, String) {
  if text.len() > MAX_COPY_BYTES {
    let mut end = MAX_COPY_BYTES;
    while !text.is_char_boundary(end) {
      end -= 1;
    }
    return (&text[..end], "Yanked only the first 1 MiB".to_string());
  }
  let message = match text.lines().count() {
    0 | 1 => format!("Yanked {} characters", text.chars().count()),
    lines => format!("Yanked {lines} lines"),
  };
  (text, message)
}

/// Draw the URL bar and the status line in one synchronized update.
fn draw_chrome<B: Backend<Error = io::Error> + Write>(
  terminal: &mut Terminal<B>,
  ui: &mut UiState,
  renderer: &KittyRenderer,
) -> io::Result<()> {
  execute!(
    terminal.backend_mut(),
    crossterm::terminal::BeginSynchronizedUpdate
  )?;
  terminal.draw(|f| {
    draw_ui(f, ui, renderer);
  })?;
  execute!(
    terminal.backend_mut(),
    crossterm::terminal::EndSynchronizedUpdate
  )?;
  ui.dirty = false;
  Ok(())
}

/// The cell size after a resize. Changing the font size also arrives as a
/// resize, and drawing with the old cell size would scale the page.
fn current_cell_px(
  cells: (u16, u16),
  old: (u32, u32),
  tty: &File,
) -> (u32, u32) {
  let Ok(window) = crossterm::terminal::window_size() else {
    return old;
  };
  let window = (u32::from(window.width), u32::from(window.height));
  if cell_size_fits(window, cells, old) {
    return old;
  }
  query_cell_px(tty).unwrap_or((
    (window.0 / u32::from(cells.0)).max(1),
    (window.1 / u32::from(cells.1)).max(1),
  ))
}

/// Whether `window` pixels hold exactly `cells` cells of `cell` pixels. True
/// as well if there is nothing to go by: some terminals report no pixel size.
fn cell_size_fits(
  window: (u32, u32),
  cells: (u16, u16),
  cell: (u32, u32),
) -> bool {
  let fits =
    |window: u32, cells: u16, cell: u32| window / cell == u32::from(cells);
  window.0 == 0
    || window.1 == 0
    || cells.0 == 0
    || cells.1 == 0
    || (fits(window.0, cells.0, cell.0) && fits(window.1, cells.1, cell.1))
}

/// Apply a key-handler action. Returns true when the loop should exit.
fn apply_action(
  action: AppAction,
  host: &mut ServoHost,
  ui: &mut UiState,
) -> bool {
  match action {
    AppAction::Quit => true,
    AppAction::LoadUrl(new_url) => {
      ui.loading_url = Some(new_url.to_string());
      ui.dirty = true;
      host.load(new_url);
      false
    }
    AppAction::Continue => false,
  }
}

#[cfg(test)]
mod tests {
  use super::{MAX_COPY_BYTES, cell_size_fits, copied_message, yank};

  #[test]
  fn test_yank_message_and_limit() {
    assert_eq!(yank("añb"), ("añb", "Yanked 3 characters".to_string()));
    assert_eq!(yank("a\nb\n\nc").1, "Yanked 4 lines");
    let long = format!("a{}", "é".repeat(MAX_COPY_BYTES / 2));
    let (start, message) = yank(&long);
    assert_eq!(start.len(), MAX_COPY_BYTES - 1);
    assert!(message.contains("first 1 MiB"));
  }

  #[test]
  fn test_copied_message_is_short_and_on_one_line() {
    assert_eq!(copied_message(" a\n b "), "Copied: a b");
    let long = copied_message(&"é".repeat(5000));
    assert_eq!(long.chars().count(), "Copied: ".len() + 61);
  }

  #[test]
  fn test_font_size_change_is_noticed() {
    // 1420x860 is 142x43 cells of 10x20; a few spare pixels are padding.
    assert!(cell_size_fits((1420, 860), (142, 43), (10, 20)));
    assert!(cell_size_fits((1427, 875), (142, 43), (10, 20)));
    // The same window after zooming in to 12x24 cells
    assert!(!cell_size_fits((1427, 875), (118, 36), (10, 20)));
    // No pixel size reported
    assert!(cell_size_fits((0, 0), (118, 36), (10, 20)));
  }
}
