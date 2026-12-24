use std::fs::File;
use std::io::{self, Write};
use std::time::{Duration, Instant};

#[allow(dead_code)]
#[derive(Clone, Debug)]
pub struct Caps {
  pub terminal: String,
  pub kitty_graphics: bool,
  pub cell_px: (u32, u32),      // (width, height)
  pub text_area_px: (u32, u32), // (width, height)
  pub cells: (u16, u16),        // (cols, rows)
  pub mode_1016: bool,
  pub mode_2048: bool,
  pub mode_2026: bool,
  pub mode_2031: bool,
}

impl Caps {
  /// Probe terminal capabilities.
  ///
  /// Must be called after entering raw mode and before event loops (like
  /// crossterm)
  /// start reading stdin. Queries are written to `tty`.
  pub fn probe(tty: &File) -> io::Result<Self> {
    let mut t = ProbeTerm::new(tty);

    // Every batch ends with DA1, which all terminals answer, so an
    // unsupported query costs a round trip rather than a timeout.

    // 1. XTVERSION: CSI > 0 q. On its own, because tmux would take the Kitty
    //    query below for a window title.
    let buf = t.ask(b"\x1b[>0q", |b| contains(b, b"\x1bP>|"));
    let version = parse_version(&buf).unwrap_or("(unknown)".to_string());

    // If inside tmux, report tmux and stop further probing.
    if version.to_lowercase().contains("tmux") {
      let cells = get_winsize_cells().unwrap_or((80, 24));
      return Ok(Self {
        terminal: version,
        kitty_graphics: false,
        cell_px: (10, 20),
        text_area_px: (cells.0 as u32 * 10, cells.1 as u32 * 20),
        cells,
        mode_1016: false,
        mode_2048: false,
        mode_2026: false,
        mode_2031: false,
      });
    }

    // 2. Everything else in one go:
    //    CSI 16 t -> cell size: CSI 6 ; height ; width t
    //    CSI 14 t -> text area px: CSI 4 ; height ; width t
    //    CSI 18 t -> cells: CSI 8 ; rows ; cols t
    //    a Kitty graphics query, and DECRQM for the modes below
    let buf = t.ask(
      b"\x1b[16t\x1b[14t\x1b[18t\
        \x1b_Gi=31,s=1,v=1,a=q,t=d,f=24;AAAA\x1b\\\
        \x1b[?1016$p\x1b[?2048$p\x1b[?2026$p\x1b[?2031$p",
      |b| {
        [6, 4, 8].iter().all(|&code| parse_csi_t(b, code).is_some())
          && contains(b, b"\x1b_Gi=31;")
      },
    );
    let cell_hw = parse_csi_t(&buf, 6);
    let area_hw = parse_csi_t(&buf, 4);
    let cells_rc = parse_csi_t(&buf, 8);
    let kitty_graphics = contains(&buf, b"\x1b_Gi=31;OK");

    let cell_px = match cell_hw {
      Some((h, w)) if w > 0 && h > 0 => (w as u32, h as u32),
      _ => (10, 20),
    };

    let cells = match cells_rc {
      Some((r, c)) if c > 0 && r > 0 => (c as u16, r as u16),
      _ => get_winsize_cells().unwrap_or((80, 24)),
    };

    let text_area_px = match area_hw {
      Some((h, w)) if w > 0 && h > 0 => (w as u32, h as u32),
      _ => (cells.0 as u32 * cell_px.0, cells.1 as u32 * cell_px.1),
    };

    Ok(Self {
      terminal: version,
      kitty_graphics,
      cell_px,
      text_area_px,
      cells,
      mode_1016: parse_decrqm(&buf, 1016),
      mode_2048: parse_decrqm(&buf, 2048),
      mode_2026: parse_decrqm(&buf, 2026),
      mode_2031: parse_decrqm(&buf, 2031),
    })
  }
}

/// Ask the terminal for its cell size again, after a font size change.
///
/// Reads stdin directly: call only between crossterm reads. Input that arrives
/// in the few milliseconds before the answer is lost.
pub fn query_cell_px(tty: &File) -> Option<(u32, u32)> {
  let mut t = ProbeTerm::new(tty);
  t.write(b"\x1b[16t");
  t.read_until(Duration::from_millis(200), |b| parse_csi_t(b, 6).is_some());
  match parse_csi_t(&t.inbuf, 6)? {
    (h, w) if w > 0 && h > 0 => Some((w as u32, h as u32)),
    _ => None,
  }
}

struct ProbeTerm<'a> {
  tty: &'a File,
  inbuf: Vec<u8>,
}

impl<'a> ProbeTerm<'a> {
  fn new(tty: &'a File) -> Self {
    Self {
      tty,
      inbuf: Vec::new(),
    }
  }

  fn write(&mut self, bytes: &[u8]) {
    let _ = self.tty.write_all(bytes);
  }

  /// Send `queries` followed by DA1 and return all replies.
  fn ask(&mut self, queries: &[u8], complete: fn(&[u8]) -> bool) -> Vec<u8> {
    self.write(&[queries, b"\x1b[c"].concat());
    if self.read_until(Duration::from_millis(1000), has_da1) {
      // Replies come in order, so whatever is missing now is most likely
      // unsupported. Allow a moment in case the terminal reorders them.
      self.read_until(Duration::from_millis(100), complete);
    }
    std::mem::take(&mut self.inbuf)
  }

  fn read_until(
    &mut self,
    timeout: Duration,
    pred: impl Fn(&[u8]) -> bool,
  ) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
      if pred(&self.inbuf) {
        return true;
      }
      let now = Instant::now();
      if now >= deadline {
        return false;
      }
      let remaining = (deadline - now).as_millis().min(i32::MAX as u128) as i32;
      let mut pfd = libc::pollfd {
        fd: 0,
        events: libc::POLLIN,
        revents: 0,
      };
      let r = unsafe { libc::poll(&mut pfd, 1, remaining) };
      if r < 0 {
        if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
          continue;
        }
        return pred(&self.inbuf);
      }
      if r == 0 {
        return pred(&self.inbuf);
      }
      let mut tmp = [0u8; 4096];
      let n = unsafe {
        libc::read(0, tmp.as_mut_ptr() as *mut libc::c_void, tmp.len())
      };
      if n <= 0 {
        return pred(&self.inbuf);
      }
      self.inbuf.extend_from_slice(&tmp[..n as usize]);
    }
  }
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
  haystack.windows(needle.len()).any(|w| w == needle)
}

/// Whether `buf` holds a complete DA1 reply: CSI ? Ps ; ... c
fn has_da1(buf: &[u8]) -> bool {
  let prefix = b"\x1b[?";
  buf.windows(prefix.len()).enumerate().any(|(i, w)| {
    w == prefix
      && buf[i + prefix.len()..]
        .iter()
        .find(|c| !c.is_ascii_digit() && **c != b';')
        == Some(&b'c')
  })
}

/// The name in an XTVERSION reply: DCS > | name ST
fn parse_version(buf: &[u8]) -> Option<String> {
  let prefix = b"\x1bP>|";
  let start =
    buf.windows(prefix.len()).position(|w| w == prefix)? + prefix.len();
  let len = buf[start..].windows(2).position(|w| w == b"\x1b\\")?;
  Some(String::from_utf8_lossy(&buf[start..start + len]).into_owned())
}

fn parse_csi_t(buf: &[u8], code: u32) -> Option<(usize, usize)> {
  let prefix = format!("\x1b[{code};");
  let start = buf
    .windows(prefix.len())
    .position(|w| w == prefix.as_bytes())?
    + prefix.len();
  let rest = &buf[start..];
  let end = rest.iter().position(|&c| c == b't')?;
  let body = std::str::from_utf8(&rest[..end]).ok()?;
  let mut it = body.split(';');
  let a = it.next()?.parse().ok()?;
  let b = it.next()?.parse().ok()?;
  Some((a, b))
}

/// Whether a DECRPM reply (CSI ? mode ; status $ y) reports the mode as known.
fn parse_decrqm(buf: &[u8], mode: u32) -> bool {
  let prefix = format!("\x1b[?{mode};");
  let start = match buf
    .windows(prefix.len())
    .position(|w| w == prefix.as_bytes())
  {
    Some(pos) => pos + prefix.len(),
    None => return false,
  };
  let rest = &buf[start..];
  let end = match rest.windows(2).position(|w| w == b"$y") {
    Some(pos) => pos,
    None => return false,
  };
  let status_str = match std::str::from_utf8(&rest[..end]) {
    Ok(s) => s,
    Err(_) => return false,
  };
  match status_str.parse::<u32>() {
    Ok(status) => status == 1 || status == 2 || status == 3 || status == 4,
    Err(_) => false,
  }
}

fn get_winsize_cells() -> Option<(u16, u16)> {
  unsafe {
    let mut ws: libc::winsize = std::mem::zeroed();
    if libc::ioctl(0, libc::TIOCGWINSZ, &mut ws) == 0
      && ws.ws_col > 0
      && ws.ws_row > 0
    {
      Some((ws.ws_col, ws.ws_row))
    } else {
      None
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn test_replies_are_found_in_one_batch() {
    let buf = b"\x1b[6;20;10t\x1b[4;860;1420t\x1b[8;43;142t\
      \x1b_Gi=31;OK\x1b\\\x1b[?1016;2$y\x1b[?2048;0$y\x1b[?62;22;52c";
    assert_eq!(parse_csi_t(buf, 6), Some((20, 10)));
    assert_eq!(parse_csi_t(buf, 4), Some((860, 1420)));
    assert_eq!(parse_csi_t(buf, 8), Some((43, 142)));
    assert!(parse_decrqm(buf, 1016));
    assert!(!parse_decrqm(buf, 2048), "status 0 is an unknown mode");
    assert!(!parse_decrqm(buf, 2026), "no reply");
    assert!(has_da1(buf));
    // DECRPM replies are not DA1, nor is one still on its way.
    assert!(!has_da1(b"\x1b[?1016;2$y\x1b[?62;22"));
  }

  #[test]
  fn test_version_reply() {
    let buf = b"\x1bP>|ghostty 1.4.0\x1b\\\x1b[?62;22c";
    assert_eq!(parse_version(buf).as_deref(), Some("ghostty 1.4.0"));
    assert_eq!(parse_version(b"\x1b[?62;22c"), None);
  }
}
