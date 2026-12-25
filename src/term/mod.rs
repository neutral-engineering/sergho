pub mod caps;
pub mod kitty;
pub mod render;

use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Once};
use std::thread;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use crossterm::cursor::{Hide, Show};
use crossterm::event::{
  DisableBracketedPaste, DisableFocusChange, DisableMouseCapture,
  EnableBracketedPaste, EnableFocusChange, EnableMouseCapture,
  KeyboardEnhancementFlags, PopKeyboardEnhancementFlags,
  PushKeyboardEnhancementFlags,
};
use crossterm::execute;
use crossterm::terminal::{
  EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};

static PANIC_HOOK_INIT: Once = Once::new();

/// State shared by `Session` and the panic hook: whichever restores first does
/// the work.
struct Shared {
  /// Private close-on-exec duplicate of the original stdout. All of our
  /// terminal output
  /// goes through it, while fds 1 and 2 point at /dev/null so that what Servo
  /// prints
  /// (some of it page-controlled) never reaches the terminal.
  tty: File,
  /// The original stderr, put back on restore.
  stderr: OwnedFd,
  alt_screen: AtomicBool,
  restored: AtomicBool,
  fds_restored: AtomicBool,
}

impl Shared {
  /// Undo what was entered and put fds 1 and 2 back.
  fn restore(&self) {
    self.restore_terminal();
    self.restore_fds();
  }

  /// Leave the alternate screen and raw mode. Writes through `tty`, so fds 1
  /// and 2 can
  /// stay on /dev/null. Only the first call does anything.
  fn restore_terminal(&self) {
    if self.restored.swap(true, Ordering::SeqCst) {
      return;
    }
    let mut out = &self.tty;
    if self.alt_screen.load(Ordering::SeqCst) {
      // End a synchronized update a panic may have interrupted; reset the
      // pointer shape
      let _ = out.write_all(b"\x1b[?2026l\x1b]22;default\x1b\\");
      // DisableMouseCapture also turns off 1015, which EnableMouseCapture
      // turned on
      let _ = execute!(
        out,
        DisableBracketedPaste,
        DisableFocusChange,
        DisableMouseCapture,
        PopKeyboardEnhancementFlags,
      );
      // Delete Kitty graphics placements/images
      let _ = out.write_all(b"\x1b_Ga=d,d=A,q=2\x1b\\\x1b[0m");
      let _ = execute!(out, Show, LeaveAlternateScreen);
    }
    let _ = disable_raw_mode();
  }

  /// Point fds 1 and 2 back at the terminal. Only the first call does anything.
  fn restore_fds(&self) {
    if self.fds_restored.swap(true, Ordering::SeqCst) {
      return;
    }
    // SAFETY: both descriptors stay open as long as `self`; dup2 only replaces
    // fds 1 and 2.
    unsafe {
      libc::dup2(self.tty.as_raw_fd(), libc::STDOUT_FILENO);
      libc::dup2(self.stderr.as_raw_fd(), libc::STDERR_FILENO);
    }
  }
}

pub struct Session {
  shared: Arc<Shared>,
  active_cursor: Option<&'static str>,
}

impl Session {
  /// Enter raw mode, move fds 1 and 2 to /dev/null (see `Shared::tty`) and
  /// install the
  /// cleanup panic hook. Call before Servo starts.
  pub fn enter() -> io::Result<Self> {
    let tty = File::from(io::stdout().as_fd().try_clone_to_owned()?);
    let stderr = io::stderr().as_fd().try_clone_to_owned()?;
    let null = OpenOptions::new().write(true).open("/dev/null")?;
    enable_raw_mode()?;
    // From here on, dropping the session undoes everything.
    let session = Self {
      shared: Arc::new(Shared {
        tty,
        stderr,
        alt_screen: AtomicBool::new(false),
        restored: AtomicBool::new(false),
        fds_restored: AtomicBool::new(false),
      }),
      active_cursor: None,
    };
    for fd in [libc::STDOUT_FILENO, libc::STDERR_FILENO] {
      // SAFETY: `null` is open; dup2 only replaces fd.
      if unsafe { libc::dup2(null.as_raw_fd(), fd) } < 0 {
        return Err(io::Error::last_os_error());
      }
    }
    install_panic_hook(Arc::clone(&session.shared));
    Ok(session)
  }

  /// The terminal. Write to this, never to stdout or stderr.
  pub fn tty(&self) -> &File {
    &self.shared.tty
  }

  /// Enter alternate screen, hide text cursor, push kitty keyboard flags,
  /// enable mouse reporting and focus/paste events.
  pub fn enter_alt_screen(&mut self) -> io::Result<()> {
    let mut out = &self.shared.tty;
    execute!(
      out,
      EnterAlternateScreen,
      Hide,
      PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::all()),
      EnableMouseCapture,
      EnableFocusChange,
      EnableBracketedPaste,
    )?;
    self.shared.alt_screen.store(true, Ordering::SeqCst);
    Ok(())
  }

  /// Update pointer shape via OSC 22 if it changed.
  pub fn set_cursor_shape(&mut self, cursor: servo::Cursor) {
    let name = cursor_name(cursor);
    if self.active_cursor != Some(name) {
      self.active_cursor = Some(name);
      let mut out = &self.shared.tty;
      let _ = write!(out, "\x1b]22;{name}\x1b\\");
    }
  }

  /// Put text on the system clipboard (OSC 52). Terminals may refuse without
  /// saying so.
  pub fn write_clipboard(&self, text: &str) -> io::Result<()> {
    let sequence = format!("\x1b]52;c;{}\x1b\\", B64.encode(text));
    (&self.shared.tty).write_all(sequence.as_bytes())
  }

  /// Restore the terminal and fds 1 and 2.
  pub fn restore(&mut self) {
    self.shared.restore();
  }

  /// Restore the terminal but keep fds 1 and 2 on /dev/null, so Servo stays
  /// muted while
  /// it shuts down. Dropping the session restores the fds.
  pub fn restore_terminal(&mut self) {
    self.shared.restore_terminal();
  }
}

impl Drop for Session {
  fn drop(&mut self) {
    self.restore();
  }
}

fn install_panic_hook(shared: Arc<Shared>) {
  PANIC_HOOK_INIT.call_once(|| {
    let main_thread = thread::current().id();
    let prev_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
      // Servo catches panics on some of its threads and keeps going, so only a
      // panic
      // on the main thread restores the terminal (and the real stderr for the
      // message).
      if thread::current().id() == main_thread {
        shared.restore();
      }
      prev_hook(info);
    }));
  });
}

pub fn cursor_name(c: servo::Cursor) -> &'static str {
  match c {
    servo::Cursor::None => "none",
    servo::Cursor::Default => "default",
    servo::Cursor::Pointer => "pointer",
    servo::Cursor::ContextMenu => "context-menu",
    servo::Cursor::Help => "help",
    servo::Cursor::Progress => "progress",
    servo::Cursor::Wait => "wait",
    servo::Cursor::Cell => "cell",
    servo::Cursor::Crosshair => "crosshair",
    servo::Cursor::Text => "text",
    servo::Cursor::VerticalText => "vertical-text",
    servo::Cursor::Alias => "alias",
    servo::Cursor::Copy => "copy",
    servo::Cursor::Move => "move",
    servo::Cursor::NoDrop => "no-drop",
    servo::Cursor::NotAllowed => "not-allowed",
    servo::Cursor::Grab => "grab",
    servo::Cursor::Grabbing => "grabbing",
    servo::Cursor::EResize => "e-resize",
    servo::Cursor::NResize => "n-resize",
    servo::Cursor::NeResize => "ne-resize",
    servo::Cursor::NwResize => "nw-resize",
    servo::Cursor::SResize => "s-resize",
    servo::Cursor::SeResize => "se-resize",
    servo::Cursor::SwResize => "sw-resize",
    servo::Cursor::WResize => "w-resize",
    servo::Cursor::EwResize => "ew-resize",
    servo::Cursor::NsResize => "ns-resize",
    servo::Cursor::NeswResize => "nesw-resize",
    servo::Cursor::NwseResize => "nwse-resize",
    servo::Cursor::ColResize => "col-resize",
    servo::Cursor::RowResize => "row-resize",
    servo::Cursor::AllScroll => "all-scroll",
    servo::Cursor::ZoomIn => "zoom-in",
    servo::Cursor::ZoomOut => "zoom-out",
  }
}
