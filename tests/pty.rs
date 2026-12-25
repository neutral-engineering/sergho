//! Runs the real sergho binary on a pseudo-terminal. The master side is a small
//! fake
//! terminal that answers the capability probe (src/term/caps.rs) the way a
//! Ghostty window
//! does, so sergho gets past the Ghostty gate and runs its interactive loop.

use std::collections::BTreeSet;
use std::ffi::CString;
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;

/// Part of the validation message the fixture page sets; it must never reach
/// the terminal.
const MARKER: &[u8] = b"SERGHO-INJECT-MARK";
/// Title the fixture sets after printing the message, shown in sergho's URL
/// bar.
const READY_TITLE: &[u8] = b"SERGHO-FIXTURE-READY";
/// Servo starts on software GL, so every wait is generous.
const TIMEOUT: Duration = Duration::from_secs(60);

// Window the fake terminal reports. Wide enough for the fixture's file:// URL
// plus title.
const COLS: u16 = 200;
const ROWS: u16 = 30;
const CELL_W: u16 = 8;
const CELL_H: u16 = 16;

/// Everything the fake terminal has seen.
#[derive(Default)]
struct Screen {
  bytes: Vec<u8>,
  /// Shared-memory names of the Kitty frames sergho transmitted (a=T, t=s).
  frames: Vec<String>,
  /// Permission bits of the frame files that still existed when the frame
  /// arrived.
  frame_modes: Vec<(String, u32)>,
  /// The master hit EOF: no process has the pty open any more.
  closed: bool,
}

type SharedScreen = Arc<(Mutex<Screen>, Condvar)>;

struct Sergho {
  child: Child,
  master: File,
  screen: SharedScreen,
}

struct Finished {
  status: ExitStatus,
  pid: u32,
  screen: Screen,
}

impl Sergho {
  fn spawn(fixture: &str, panic_test: bool) -> Self {
    let mut size = libc::winsize {
      ws_row: ROWS,
      ws_col: COLS,
      ws_xpixel: COLS * CELL_W,
      ws_ypixel: ROWS * CELL_H,
    };
    let (mut master, mut slave) = (-1, -1);
    let rc = unsafe {
      libc::openpty(
        &mut master,
        &mut slave,
        std::ptr::null_mut(),
        std::ptr::null_mut(),
        &raw mut size,
      )
    };
    assert_eq!(rc, 0, "openpty: {}", io::Error::last_os_error());
    // SAFETY: openpty just returned these descriptors and nothing else owns
    // them.
    let (master, slave) =
      unsafe { (File::from_raw_fd(master), OwnedFd::from_raw_fd(slave)) };
    for fd in [master.as_raw_fd(), slave.as_raw_fd()] {
      // SAFETY: fd is open and owned above.
      unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
    }

    let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
      .join("tests/fixtures")
      .join(fixture);
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_sergho"));
    cmd
      .arg(format!("file://{}", fixture.display()))
      .env("TERM", "xterm-ghostty")
      .env_remove("TMUX")
      .env_remove("SERGHO_PANIC_TEST")
      .stdin(Stdio::from(slave.try_clone().unwrap()))
      .stdout(Stdio::from(slave.try_clone().unwrap()))
      .stderr(Stdio::from(slave));
    if panic_test {
      cmd.env("SERGHO_PANIC_TEST", "1");
    }
    // SAFETY: setsid and ioctl are async-signal-safe.
    unsafe {
      cmd.pre_exec(|| {
        // Make the pty the controlling terminal, as in a terminal window:
        // crossterm
        // opens /dev/tty to read the window size.
        if libc::setsid() < 0 || libc::ioctl(0, libc::TIOCSCTTY as _, 0) < 0 {
          return Err(io::Error::last_os_error());
        }
        Ok(())
      });
    }
    let child = cmd.spawn().expect("spawn sergho");
    // Close our copies of the slave so the master reads EOF once sergho exits.
    drop(cmd);

    let screen = SharedScreen::default();
    let reader = master.try_clone().unwrap();
    let shared = Arc::clone(&screen);
    thread::spawn(move || fake_terminal(reader, shared));
    Self {
      child,
      master,
      screen,
    }
  }

  fn wait_until(&mut self, what: &str, done: impl Fn(&Screen) -> bool) {
    let deadline = Instant::now() + TIMEOUT;
    let reached = {
      let (lock, cv) = &*self.screen;
      let mut screen = lock.lock().unwrap();
      loop {
        if done(&screen) {
          break true;
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if screen.closed || left.is_zero() {
          break false;
        }
        screen = cv.wait_timeout(screen, left).unwrap().0;
      }
    };
    if !reached {
      self.fail(&format!("never saw {what}"));
    }
  }

  fn send(&mut self, keys: &[u8]) {
    self.master.write_all(keys).unwrap();
  }

  fn finish(mut self) -> Finished {
    let deadline = Instant::now() + TIMEOUT;
    let status = loop {
      match self.child.try_wait() {
        Ok(Some(status)) => break status,
        Ok(None) if Instant::now() < deadline => {
          thread::sleep(Duration::from_millis(20))
        }
        _ => self.fail("sergho did not exit"),
      }
    };
    self.wait_until("the end of sergho's output", |s| s.closed);
    Finished {
      status,
      pid: self.child.id(),
      screen: std::mem::take(&mut *self.screen.0.lock().unwrap()),
    }
  }

  fn fail(&mut self, why: &str) -> ! {
    let _ = self.child.kill();
    let _ = self.child.wait();
    let screen = self.screen.0.lock().unwrap();
    panic!(
      "{why} ({} frames sent)\n--- end of what sergho wrote ---\n{}",
      screen.frames.len(),
      tail(&screen.bytes)
    );
  }
}

impl Drop for Sergho {
  fn drop(&mut self) {
    let _ = self.child.kill();
    let _ = self.child.wait();
  }
}

/// Collects everything sergho writes and answers the queries a Ghostty window
/// answers.
fn fake_terminal(mut master: File, shared: SharedScreen) {
  let (lock, cv) = &*shared;
  let mut scanned = 0;
  let mut buf = vec![0u8; 1 << 16];
  loop {
    let n = match master.read(&mut buf) {
      Ok(0) => break,
      Ok(n) => n,
      Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
      // EIO once every slave descriptor is closed.
      Err(_) => break,
    };
    let replies = {
      let mut screen = lock.lock().unwrap();
      screen.bytes.extend_from_slice(&buf[..n]);
      answer(&mut screen, &mut scanned)
    };
    if !replies.is_empty() {
      let _ = master.write_all(&replies);
    }
    cv.notify_all();
  }
  lock.lock().unwrap().closed = true;
  cv.notify_all();
}

/// Handles the complete escape sequences in screen.bytes[*pos..] and returns
/// the replies.
/// Leaves *pos at an incomplete sequence, to be handled once the rest arrives.
fn answer(screen: &mut Screen, pos: &mut usize) -> Vec<u8> {
  let mut replies = Vec::new();
  loop {
    let Some(esc) = find(&screen.bytes[*pos..], b"\x1b").map(|i| *pos + i)
    else {
      *pos = screen.bytes.len();
      return replies;
    };
    let Some((kind, body, len)) = sequence(&screen.bytes[esc..]) else {
      *pos = esc;
      return replies;
    };
    let body = body.to_vec();
    *pos = esc + len;
    match kind {
      b'[' => csi_reply(&body, &mut replies),
      b'_' => kitty_reply(&body, screen, &mut replies),
      _ => {}
    }
  }
}

/// Splits the escape sequence at the start of s into its introducer byte, its
/// body and its
/// total length. None while it is incomplete.
fn sequence(s: &[u8]) -> Option<(u8, &[u8], usize)> {
  let kind = *s.get(1)?;
  let rest = &s[2..];
  match kind {
    // CSI: parameter and intermediate bytes, then a final byte in 0x40..=0x7e.
    b'[' => {
      let end = rest.iter().position(|b| (0x40..=0x7e).contains(b))?;
      Some((kind, &rest[..=end], end + 3))
    }
    // APC, DCS and OSC run to ST (ESC \); OSC may also end with BEL.
    b'_' | b'P' | b']' => {
      let st = find(rest, b"\x1b\\").map(|i| (i, 2));
      let bel = if kind == b']' {
        find(rest, b"\x07").map(|i| (i, 1))
      } else {
        None
      };
      let (end, term) = [st, bel].into_iter().flatten().min()?;
      Some((kind, &rest[..end], end + term + 2))
    }
    _ => Some((kind, &[], 2)),
  }
}

fn csi_reply(body: &[u8], out: &mut Vec<u8>) {
  match body {
    b">0q" => out.extend_from_slice(b"\x1bP>|ghostty 1.2.3\x1b\\"),
    b"16t" => write!(out, "\x1b[6;{CELL_H};{CELL_W}t").unwrap(),
    b"14t" => {
      write!(out, "\x1b[4;{};{}t", ROWS * CELL_H, COLS * CELL_W).unwrap()
    }
    b"18t" => write!(out, "\x1b[8;{ROWS};{COLS}t").unwrap(),
    b"c" => out.extend_from_slice(b"\x1b[?62;22c"),
    b"6n" => out.extend_from_slice(b"\x1b[1;1R"),
    _ => {
      // DECRQM: report every mode as known and reset.
      if let Some(mode) =
        body.strip_prefix(b"?").and_then(|b| b.strip_suffix(b"$p"))
      {
        out.extend_from_slice(b"\x1b[?");
        out.extend_from_slice(mode);
        out.extend_from_slice(b";2$y");
      }
    }
  }
}

fn kitty_reply(body: &[u8], screen: &mut Screen, out: &mut Vec<u8>) {
  let Some(body) = body.strip_prefix(b"G") else {
    return;
  };
  let (control, payload) = match find(body, b";") {
    Some(i) => (&body[..i], &body[i + 1..]),
    None => (body, &[][..]),
  };
  let control = String::from_utf8_lossy(control);
  let has = |key: &str| control.split(',').any(|kv| kv == key);
  if has("a=q") {
    let id = control
      .split(',')
      .find(|kv| kv.starts_with("i="))
      .unwrap_or("i=0");
    write!(out, "\x1b_G{id};OK\x1b\\").unwrap();
  } else if (has("a=T") || has("a=t")) && has("t=s") {
    let name =
      String::from_utf8_lossy(&B64.decode(payload).unwrap()).into_owned();
    if let Ok(meta) = open_shm(&name).and_then(|f| f.metadata()) {
      let mode = meta.permissions().mode() & 0o777;
      screen.frame_modes.push((name.clone(), mode));
    }
    screen.frames.push(name);
  }
}

/// Open the shm object `name` read-only. macOS has no /dev/shm to look in.
fn open_shm(name: &str) -> io::Result<File> {
  let c_name = CString::new(name)?;
  // SAFETY: c_name is a valid NUL-terminated string.
  let fd = unsafe { libc::shm_open(c_name.as_ptr(), libc::O_RDONLY, 0) };
  if fd < 0 {
    return Err(io::Error::last_os_error());
  }
  // SAFETY: shm_open just returned this fd and nothing else owns it.
  Ok(unsafe { File::from_raw_fd(fd) })
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
  haystack.windows(needle.len()).position(|w| w == needle)
}

fn rfind(haystack: &[u8], needle: &[u8]) -> Option<usize> {
  haystack.windows(needle.len()).rposition(|w| w == needle)
}

fn count(haystack: &[u8], needle: &[u8]) -> usize {
  haystack
    .windows(needle.len())
    .filter(|w| *w == needle)
    .count()
}

/// The end of what sergho wrote, without the Kitty placeholder cells (all
/// non-ASCII).
fn tail(bytes: &[u8]) -> String {
  let ascii: Vec<u8> = bytes.iter().copied().filter(u8::is_ascii).collect();
  ascii[ascii.len().saturating_sub(3000)..]
    .escape_ascii()
    .to_string()
}

/// Servo is heavy: one sergho at a time.
static SERIAL: Mutex<()> = Mutex::new(());

fn run(panic_test: bool) -> Finished {
  let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
  let mut sergho = Sergho::spawn("inject.html", panic_test);
  if !panic_test {
    sergho.wait_until("the fixture's title and a page frame", |s| {
      find(&s.bytes, READY_TITLE).is_some() && s.frames.len() >= 2
    });
    sergho.send(b"q");
  }
  sergho.finish()
}

/// The run that quits with "q", shared by the tests that inspect it.
fn quit_run() -> &'static Finished {
  static RUN: OnceLock<Finished> = OnceLock::new();
  RUN.get_or_init(|| run(false))
}

fn assert_restored_once(bytes: &[u8]) {
  let t = tail(bytes);
  assert_eq!(
    count(bytes, b"\x1b[?1049h"),
    1,
    "alt screen entered once\n{t}"
  );
  assert_eq!(count(bytes, b"\x1b[?1049l"), 1, "alt screen left once\n{t}");
  let pops = count(bytes, b"\x1b[<u") + count(bytes, b"\x1b[<1u");
  assert_eq!(pops, 1, "keyboard flags popped once\n{t}");
  assert!(
    find(bytes, b"\x1b[?1016h").is_none(),
    "SGR pixel mouse mode enabled\n{t}"
  );
  for mode in [1000, 1002, 1003, 1006, 1015, 1004, 2004, 2026] {
    let on = rfind(bytes, format!("\x1b[?{mode}h").as_bytes());
    let off = rfind(bytes, format!("\x1b[?{mode}l").as_bytes());
    assert!(on.is_none() || off > on, "mode {mode} left on\n{t}");
  }
}

/// macOS cannot list shm objects, so for every renderer that transmitted a
/// frame this probes the four names it rotates through, "{prefix}-0" to
/// "{prefix}-3", which also covers names created but never transmitted. Linux
/// can list them.
fn assert_no_frame_files(run: &Finished) {
  assert!(!run.screen.frames.is_empty(), "no Kitty frame was sent");
  let mut prefixes = BTreeSet::new();
  for name in &run.screen.frames {
    let prefix = name.rsplit_once('-').unwrap().0;
    assert!(
      prefix.starts_with(&format!("/sergho-{}-", run.pid)),
      "unexpected frame name {name}"
    );
    prefixes.insert(prefix);
  }
  for name in prefixes
    .into_iter()
    .flat_map(|prefix| (0..4).map(move |k| format!("{prefix}-{k}")))
  {
    match open_shm(&name) {
      Err(e) if e.raw_os_error() == Some(libc::ENOENT) => {}
      other => panic!("{name} left behind: {other:?}"),
    }
  }
  #[cfg(target_os = "linux")]
  {
    let prefix = format!("sergho-{}-", run.pid);
    let left: Vec<String> = std::fs::read_dir("/dev/shm")
      .unwrap()
      .filter_map(|e| e.ok())
      .map(|e| e.file_name().to_string_lossy().into_owned())
      .filter(|name| name.starts_with(&prefix))
      .collect();
    assert!(left.is_empty(), "frame files left in /dev/shm: {left:?}");
  }
}

#[test]
fn page_output_never_reaches_the_terminal() {
  let run = quit_run();
  let bytes = &run.screen.bytes;
  assert!(
    run.status.success(),
    "sergho exited with {}\n{}",
    run.status,
    tail(bytes)
  );
  if let Some(i) = find(bytes, MARKER) {
    let around = &bytes[i.saturating_sub(200)..(i + 200).min(bytes.len())];
    panic!(
      "page-controlled output reached the terminal:\n{}",
      around.escape_ascii()
    );
  }
}

#[test]
fn quit_restores_the_terminal_and_removes_frame_files() {
  let run = quit_run();
  assert!(run.status.success(), "sergho exited with {}", run.status);
  assert_restored_once(&run.screen.bytes);
  assert!(!run.screen.frames.is_empty(), "no Kitty frame was sent");
  assert!(
    !run.screen.frame_modes.is_empty(),
    "no frame file was still there to inspect"
  );
  for (name, mode) in &run.screen.frame_modes {
    assert_eq!(*mode, 0o600, "{name} has mode {mode:o}");
  }
  assert_no_frame_files(run);
}

/// Every burst of keys is sent in one write, so the later ones arrive before
/// the page has reacted to the first. None of them may run as a binding: "query"
/// starts with the one for quitting.
#[test]
fn keys_typed_ahead_reach_what_they_were_meant_for() {
  let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
  let mut sergho = Sergho::spawn("input.html", false);
  sergho.wait_until("the fixture's title and a page frame", |s| {
    find(&s.bytes, b"SERGHO-INPUT-READY").is_some() && s.frames.len() >= 2
  });
  sergho.send(b"iquery\r");
  sergho.wait_until("the typed text", |s| find(&s.bytes, b"<query>").is_some());
  sergho.send(b"\x1b[200~PASTED TEXT\x1b[201~\r");
  // Only changed cells are drawn again, so the "<" is not repeated.
  sergho.wait_until("the pasted text", |s| {
    find(&s.bytes, b"PASTED TEXT>").is_some()
  });
  sergho.send(b"\x1b");
  sergho.wait_until("normal mode", |s| {
    rfind(&s.bytes, b"NORMAL") > rfind(&s.bytes, b"INSERT")
  });
  // The third hint is the target=_blank link.
  sergho.send(b"fd");
  sergho
    .wait_until("the linked page", |s| find(&s.bytes, READY_TITLE).is_some());
  sergho.send(b"q");
  let run = sergho.finish();
  assert!(run.status.success(), "sergho exited with {}", run.status);
}

/// The text of every OSC 52 write to the system clipboard.
fn copied(screen: &Screen) -> Vec<String> {
  let start = b"\x1b]52;c;";
  let mut rest = &screen.bytes[..];
  let mut texts = Vec::new();
  while let Some(at) = find(rest, start) {
    rest = &rest[at + start.len()..];
    let Some(end) = find(rest, b"\x1b\\") else {
      break;
    };
    texts.push(String::from_utf8(B64.decode(&rest[..end]).unwrap()).unwrap());
  }
  texts
}

#[test]
fn select_menu_and_clipboard() {
  let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
  let mut sergho = Sergho::spawn("select.html", false);
  sergho.wait_until("the fixture's title and a page frame", |s| {
    find(&s.bytes, b"SERGHO-SELECT-READY").is_some() && s.frames.len() >= 2
  });
  let select_open = |s: &Screen| {
    rfind(&s.bytes, b" SELECT ").is_some_and(|at| {
      rfind(&s.bytes, b"NORMAL").is_some_and(|normal| normal < at)
    })
  };

  // A hint opens the first select. "Pear" is disabled, so `j` skips it.
  sergho.send(b"fa");
  sergho.wait_until("the menu", select_open);
  sergho.send(b"j\r");
  sergho.wait_until("the choice", |s| find(&s.bytes, b"[plum]").is_some());

  // Escape leaves the selection alone; a second change event would show.
  sergho.wait_until("normal mode", |s| !select_open(s));
  sergho.send(b"fa");
  sergho.wait_until("the menu again", select_open);
  sergho.send(b"k\x1b");
  sergho.wait_until("normal mode again", |s| !select_open(s));

  // The page tried to copy without being asked to; the button may.
  sergho.send(b"fs");
  sergho.wait_until("the button's copy", |s| !copied(s).is_empty());
  sergho.send(b"y");
  sergho.wait_until("the copied address", |s| copied(s).len() >= 2);
  sergho.send(b"q");
  let run = sergho.finish();
  assert!(run.status.success(), "sergho exited with {}", run.status);
  let copied = copied(&run.screen);
  assert_eq!(copied[0], "from the button");
  assert!(copied[1].ends_with("/select.html"), "{copied:?}");
  assert_eq!(copied.len(), 2, "{copied:?}");
  assert!(find(&run.screen.bytes, b"[apple]").is_none());
}

/// The keys are sent in one write: none may run as another mode's binding or
/// reach the page.
#[test]
fn visual_mode_yanks_text() {
  let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
  let mut sergho = Sergho::spawn("visual.html", false);
  sergho.wait_until("the fixture's title and a page frame", |s| {
    find(&s.bytes, b"SERGHO-VISUAL-READY").is_some() && s.frames.len() >= 2
  });
  sergho.send(b"Vjj");
  // Only changed cells are drawn again; "Heading one" had the "e" here.
  sergho.wait_until("the third block's text", |s| {
    find(&s.bytes, b"cond paragraph.").is_some()
  });
  sergho.send(b"y");
  sergho.wait_until("the yanked text", |s| copied(s).len() == 1);
  // From the first block to the last, and back out without copying
  // (a bare ESC before the V would read as Alt+V).
  sergho.send(b"VGogg\x1b[27u");
  sergho.send(b"VGy");
  sergho.wait_until("the second yank", |s| copied(s).len() == 2);
  sergho.send(b"q");
  let run = sergho.finish();
  assert!(run.status.success(), "sergho exited with {}", run.status);
  let copied = copied(&run.screen);
  assert_eq!(
    copied[0],
    "Heading one\nFirst paragraph with bold text.\nSecond paragraph."
  );
  assert!(copied[1].starts_with("Heading one\n"), "{copied:?}");
  assert!(copied[1].ends_with("A2\tB2"), "{copied:?}");
}

#[test]
fn hangup_removes_frame_files() {
  let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
  let mut sergho = Sergho::spawn("inject.html", false);
  sergho.wait_until("a page frame", |s| s.frames.len() >= 2);
  // SAFETY: the child has not been waited for, so the pid is still its own.
  unsafe { libc::kill(sergho.child.id() as i32, libc::SIGHUP) };
  let run = sergho.finish();
  assert!(run.status.success(), "sergho exited with {}", run.status);
  assert_no_frame_files(&run);
}

#[test]
fn panic_restores_the_terminal_once() {
  let run = run(true);
  let bytes = &run.screen.bytes;
  assert_eq!(
    run.status.code(),
    Some(101),
    "{}\n{}",
    run.status,
    tail(bytes)
  );
  assert_restored_once(bytes);
  let left_alt_screen = rfind(bytes, b"\x1b[?1049l");
  let message = rfind(bytes, b"SERGHO_PANIC_TEST triggered");
  assert!(
    message.is_some() && message > left_alt_screen,
    "panic message missing or not after the restore\n{}",
    tail(bytes)
  );
  assert_no_frame_files(&run);
}
