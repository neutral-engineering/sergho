use std::ffi::CString;
use std::fs::File;
use std::io::{self, BufWriter, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};

use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use ratatui::buffer::{Buffer, CellDiffOption};
use ratatui::layout::Rect;
use ratatui::style::{Color, Style};
use servo::RgbaImage;

use super::render::PageRenderer;

const PLACEHOLDER: char = '\u{10EEEE}';

/// Full 297 entries of kitty's rowcolumn-diacritics table
/// (gen/rowcolumn-diacritics.txt).
/// Combining class 230 characters above base character.
const DIACRITICS: [u32; 297] = [
  0x0305, 0x030D, 0x030E, 0x0310, 0x0312, 0x033D, 0x033E, 0x033F, 0x0346,
  0x034A, 0x034B, 0x034C, 0x0350, 0x0351, 0x0352, 0x0357, 0x035B, 0x0363,
  0x0364, 0x0365, 0x0366, 0x0367, 0x0368, 0x0369, 0x036A, 0x036B, 0x036C,
  0x036D, 0x036E, 0x036F, 0x0483, 0x0484, 0x0485, 0x0486, 0x0487, 0x0592,
  0x0593, 0x0594, 0x0595, 0x0597, 0x0598, 0x0599, 0x059C, 0x059D, 0x059E,
  0x059F, 0x05A0, 0x05A1, 0x05A8, 0x05A9, 0x05AB, 0x05AC, 0x05AF, 0x05C4,
  0x0610, 0x0611, 0x0612, 0x0613, 0x0614, 0x0615, 0x0616, 0x0617, 0x0657,
  0x0658, 0x0659, 0x065A, 0x065B, 0x065D, 0x065E, 0x06D6, 0x06D7, 0x06D8,
  0x06D9, 0x06DA, 0x06DB, 0x06DC, 0x06DF, 0x06E0, 0x06E1, 0x06E2, 0x06E4,
  0x06E7, 0x06E8, 0x06EB, 0x06EC, 0x0730, 0x0732, 0x0733, 0x0735, 0x0736,
  0x073A, 0x073D, 0x073F, 0x0740, 0x0741, 0x0743, 0x0745, 0x0747, 0x0749,
  0x074A, 0x07EB, 0x07EC, 0x07ED, 0x07EE, 0x07EF, 0x07F0, 0x07F1, 0x07F3,
  0x0816, 0x0817, 0x0818, 0x0819, 0x081B, 0x081C, 0x081D, 0x081E, 0x081F,
  0x0820, 0x0821, 0x0822, 0x0823, 0x0825, 0x0826, 0x0827, 0x0829, 0x082A,
  0x082B, 0x082C, 0x082D, 0x0951, 0x0953, 0x0954, 0x0F82, 0x0F83, 0x0F86,
  0x0F87, 0x135D, 0x135E, 0x135F, 0x17DD, 0x193A, 0x1A17, 0x1A75, 0x1A76,
  0x1A77, 0x1A78, 0x1A79, 0x1A7A, 0x1A7B, 0x1A7C, 0x1B6B, 0x1B6D, 0x1B6E,
  0x1B6F, 0x1B70, 0x1B71, 0x1B72, 0x1B73, 0x1CD0, 0x1CD1, 0x1CD2, 0x1CDA,
  0x1CDB, 0x1CE0, 0x1DC0, 0x1DC1, 0x1DC3, 0x1DC4, 0x1DC5, 0x1DC6, 0x1DC7,
  0x1DC8, 0x1DC9, 0x1DCB, 0x1DCC, 0x1DD1, 0x1DD2, 0x1DD3, 0x1DD4, 0x1DD5,
  0x1DD6, 0x1DD7, 0x1DD8, 0x1DD9, 0x1DDA, 0x1DDB, 0x1DDC, 0x1DDD, 0x1DDE,
  0x1DDF, 0x1DE0, 0x1DE1, 0x1DE2, 0x1DE3, 0x1DE4, 0x1DE5, 0x1DE6, 0x1DFE,
  0x20D0, 0x20D1, 0x20D4, 0x20D5, 0x20D6, 0x20D7, 0x20DB, 0x20DC, 0x20E1,
  0x20E7, 0x20E9, 0x20F0, 0x2CEF, 0x2CF0, 0x2CF1, 0x2DE0, 0x2DE1, 0x2DE2,
  0x2DE3, 0x2DE4, 0x2DE5, 0x2DE6, 0x2DE7, 0x2DE8, 0x2DE9, 0x2DEA, 0x2DEB,
  0x2DEC, 0x2DED, 0x2DEE, 0x2DEF, 0x2DF0, 0x2DF1, 0x2DF2, 0x2DF3, 0x2DF4,
  0x2DF5, 0x2DF6, 0x2DF7, 0x2DF8, 0x2DF9, 0x2DFA, 0x2DFB, 0x2DFC, 0x2DFD,
  0x2DFE, 0x2DFF, 0xA66F, 0xA67C, 0xA67D, 0xA6F0, 0xA6F1, 0xA8E0, 0xA8E1,
  0xA8E2, 0xA8E3, 0xA8E4, 0xA8E5, 0xA8E6, 0xA8E7, 0xA8E8, 0xA8E9, 0xA8EA,
  0xA8EB, 0xA8EC, 0xA8ED, 0xA8EE, 0xA8EF, 0xA8F0, 0xA8F1, 0xAAB0, 0xAAB2,
  0xAAB3, 0xAAB7, 0xAAB8, 0xAABE, 0xAABF, 0xAAC1, 0xFE20, 0xFE21, 0xFE22,
  0xFE23, 0xFE24, 0xFE25, 0xFE26, 0x10A0F, 0x10A38, 0x1D185, 0x1D186, 0x1D187,
  0x1D188, 0x1D189, 0x1D1AA, 0x1D1AB, 0x1D1AC, 0x1D1AD, 0x1D242, 0x1D243,
  0x1D244,
];

/// How the image is put on screen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Placement {
  /// One virtual placement, shown through Unicode placeholder cells that
  /// ratatui owns like any other text (Ghostty, kitty).
  Placeholder,
  /// A plain placement at the page origin, made again with every frame, for
  /// terminals without placeholder support (WezTerm). ratatui is told to
  /// leave those cells alone.
  Direct,
}

pub struct KittyRenderer {
  placement: Placement,
  pub area: Rect,
  pub cell_px: (u32, u32),
  pub image_id: u32,
  out: BufWriter<File>,
  /// "/sergho-{pid}-{token}". Frames are POSIX shm objects
  /// {shm_prefix}-{0..3}; the random token keeps other users from predicting
  /// their names. macOS caps shm names at 31 bytes (PSHMNAMLEN).
  shm_prefix: String,
  shm_seq: usize,
  initialized: bool,
}

impl KittyRenderer {
  /// Create a new Kitty graphics renderer instance with the given image ID,
  /// writing to `tty`.
  pub fn new(
    image_id: u32,
    tty: File,
    placement: Placement,
  ) -> io::Result<Self> {
    let mut token = [0u8; 4];
    File::open("/dev/urandom")?.read_exact(&mut token)?;
    Ok(Self {
      placement,
      area: Rect::default(),
      cell_px: (0, 0),
      image_id,
      out: BufWriter::new(tty),
      shm_prefix: format!(
        "/sergho-{}-{:08x}",
        std::process::id(),
        u32::from_ne_bytes(token)
      ),
      shm_seq: 0,
      initialized: false,
    })
  }

  fn shm_name(&self, k: usize) -> String {
    format!("{}-{}", self.shm_prefix, k % 4)
  }

  /// Write `pixels` to the next frame's shm object, readable only by us, and
  /// return its shm name.
  ///
  /// Goes through mmap because macOS shm objects reject write(2).
  fn write_frame(&mut self, pixels: &[u8]) -> io::Result<String> {
    let name = self.shm_name(self.shm_seq);
    self.shm_seq += 1;
    let c_name = CString::new(name.as_str())?;
    // Our object from four frames ago, if the terminal has not unlinked it yet
    // SAFETY: c_name is a valid NUL-terminated string.
    unsafe { libc::shm_unlink(c_name.as_ptr()) };
    // SAFETY: as above.
    let fd = unsafe {
      libc::shm_open(
        c_name.as_ptr(),
        libc::O_CREAT | libc::O_EXCL | libc::O_RDWR,
        0o600,
      )
    };
    if fd < 0 {
      return Err(io::Error::last_os_error());
    }
    // SAFETY: shm_open just returned this fd and nothing else owns it.
    let file = unsafe { File::from_raw_fd(fd) };
    // A new object is already empty, and macOS allows only one ftruncate.
    if pixels.is_empty() {
      return Ok(name);
    }
    // tmpfs allocates lazily: reserve the pages now, so a full /dev/shm is an
    // error here rather than SIGBUS in the copy below. macOS has no
    // posix_fallocate, and its ftruncate allocates up front.
    #[cfg(target_os = "linux")]
    {
      // SAFETY: fd is open and owned by `file`.
      let rc =
        unsafe { libc::posix_fallocate(fd, 0, pixels.len() as libc::off_t) };
      if rc != 0 {
        return Err(io::Error::from_raw_os_error(rc));
      }
    }
    #[cfg(not(target_os = "linux"))]
    file.set_len(pixels.len() as u64)?;
    // SAFETY: the object was just sized to pixels.len(), and the mapping is
    // only written through within that length before munmap.
    unsafe {
      let map = libc::mmap(
        std::ptr::null_mut(),
        pixels.len(),
        libc::PROT_WRITE,
        libc::MAP_SHARED,
        file.as_raw_fd(),
        0,
      );
      if map == libc::MAP_FAILED {
        return Err(io::Error::last_os_error());
      }
      std::ptr::copy_nonoverlapping(
        pixels.as_ptr(),
        map.cast::<u8>(),
        pixels.len(),
      );
      libc::munmap(map, pixels.len());
    }
    Ok(name)
  }

  /// Transmit the frame `name` (`w` by `h` RGBA pixels) and place it,
  /// in one command, so the terminal never shows the image id without a
  /// placement. Reusing the image id and placement id replaces the previous
  /// frame.
  ///
  /// It has to be one command per frame: Ghostty 1.4 deletes an image's
  /// placements, virtual ones included, whenever its id is transmitted
  /// again (1.3 kept them), so a placement made once at startup does not
  /// survive the first frame.
  fn transmit_and_place(
    &mut self,
    name: &str,
    w: u32,
    h: u32,
  ) -> io::Result<()> {
    let b64_name = B64.encode(name.as_bytes());
    let (id, cols, rows) = (self.image_id, self.area.width, self.area.height);
    match self.placement {
      // A virtual placement (U=1): the placeholder cells show it.
      Placement::Placeholder => write!(
        self.out,
        "\x1b_Ga=T,i={id},p=1,U=1,c={cols},r={rows},f=32,s={w},v={h},t=s,q=2;{b64_name}\x1b\\"
      ),
      // Save the cursor, go to the page origin, place there scaled to the
      // page's cells without moving the cursor (C=1), restore the cursor.
      Placement::Direct => write!(
        self.out,
        "\x1b7\x1b[{};{}H\x1b_Ga=T,i={id},p=1,f=32,s={w},v={h},t=s,c={cols},r={rows},C=1,q=2;{b64_name}\x1b\\\x1b8",
        self.area.y + 1,
        self.area.x + 1,
      ),
    }
  }
}

impl PageRenderer for KittyRenderer {
  fn set_area(
    &mut self,
    area: Rect,
    cell_px: (u32, u32),
  ) -> anyhow::Result<()> {
    if self.initialized && self.area == area && self.cell_px == cell_px {
      return Ok(());
    }

    if self.initialized {
      // Delete existing image: a=d,d=I,i=ID,q=2
      write!(self.out, "\x1b_Ga=d,d=I,i={},q=2\x1b\\", self.image_id)?;
    }

    self.area = area;
    self.cell_px = cell_px;
    self.initialized = true;

    // Placeholder cells show nothing without an image behind them, so start
    // with a blank frame. A direct placement has nothing to set up.
    if self.placement == Placement::Placeholder {
      let w = area.width as u32 * cell_px.0;
      let h = area.height as u32 * cell_px.1;
      let name = self.write_frame(&vec![0u8; (w * h * 4) as usize])?;
      self.transmit_and_place(&name, w, h)?;
    }
    self.out.flush()?;
    Ok(())
  }

  fn submit(&mut self, frame: &RgbaImage) -> anyhow::Result<()> {
    let expected_w = self.area.width as u32 * self.cell_px.0;
    let expected_h = self.area.height as u32 * self.cell_px.1;
    if frame.width() != expected_w || frame.height() != expected_h {
      anyhow::bail!(
        "frame size mismatch: got {}x{}, expected {expected_w}x{expected_h}",
        frame.width(),
        frame.height()
      );
    }

    let name = self.write_frame(frame.as_raw())?;
    self.transmit_and_place(&name, expected_w, expected_h)?;
    self.out.flush()?;
    Ok(())
  }

  fn draw(&self, buf: &mut Buffer, area: Rect) {
    if self.placement == Placement::Direct {
      // The image sits on these cells; writing to them would erase it.
      for pos in area.positions() {
        if let Some(cell) = buf.cell_mut(pos) {
          cell.set_diff_option(CellDiffOption::Skip);
        }
      }
      return;
    }

    let fg = Color::Indexed(self.image_id as u8);
    let style = Style::default().fg(fg);

    let mut sym = String::with_capacity(16);
    for r in 0..area.height {
      let row_char = if (r as usize) < DIACRITICS.len() {
        char::from_u32(DIACRITICS[r as usize]).unwrap_or('\u{0305}')
      } else {
        '\u{0305}'
      };

      for c in 0..area.width {
        sym.clear();
        sym.push(PLACEHOLDER);
        sym.push(row_char);
        if (c as usize) < DIACRITICS.len() {
          sym
            .push(char::from_u32(DIACRITICS[c as usize]).unwrap_or('\u{0305}'));
        }

        if let Some(cell) = buf.cell_mut((area.x + c, area.y + r)) {
          cell.set_symbol(&sym);
          cell.set_style(style);
        }
      }
    }
  }
}

impl Drop for KittyRenderer {
  fn drop(&mut self) {
    if self.initialized {
      let _ = write!(self.out, "\x1b_Ga=d,d=I,i={},q=2\x1b\\", self.image_id);
      let _ = self.out.flush();
    }

    for k in 0..4 {
      if let Ok(c_name) = CString::new(self.shm_name(k)) {
        // SAFETY: c_name is a valid NUL-terminated string.
        unsafe { libc::shm_unlink(c_name.as_ptr()) };
      }
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use ratatui::text::Span;
  use std::fs;

  #[test]
  fn test_placeholder_cell_width_and_combining() {
    let area = Rect::new(0, 0, 10, 10);
    let mut buf = Buffer::empty(area);
    let null = File::options().write(true).open("/dev/null").unwrap();
    let renderer = KittyRenderer::new(1, null, Placement::Placeholder).unwrap();
    renderer.draw(&mut buf, area);

    let cell = &buf[(0, 0)];
    let sym = cell.symbol();
    assert!(sym.starts_with(PLACEHOLDER));
    // Check unicode width according to Ratatui
    let w = Span::raw(sym).width();
    assert_eq!(w, 1, "placeholder symbol width must be 1");
    assert!(
      sym.chars().count() >= 2,
      "must retain combining marks: char count is {}",
      sym.chars().count()
    );
    assert_eq!(cell.fg, Color::Indexed(1));
  }

  #[test]
  fn test_direct_placement_places_at_page_origin_and_skips_cells() {
    let path = std::env::temp_dir()
      .join(format!("sergho-direct-test-{}", std::process::id()));
    let out = File::create(&path).unwrap();
    let area = Rect::new(0, 1, 4, 2);
    let mut renderer = KittyRenderer::new(1, out, Placement::Direct).unwrap();
    renderer.set_area(area, (2, 3)).unwrap();
    renderer.submit(&RgbaImage::new(8, 6)).unwrap();

    let written = fs::read_to_string(&path).unwrap();
    let _ = fs::remove_file(&path);
    // Row 2, column 1, then transmit-and-place scaled to 4x2 cells
    assert!(written.contains("\x1b[2;1H\x1b_Ga=T,i=1,p=1,f=32,s=8,v=6,t=s"));
    assert!(written.contains(",c=4,r=2,C=1,q=2;"));
    assert!(!written.contains("U=1"));
  }

  #[test]
  fn test_placeholder_frames_carry_their_virtual_placement() {
    let path = std::env::temp_dir()
      .join(format!("sergho-placeholder-test-{}", std::process::id()));
    let out = File::create(&path).unwrap();
    let mut renderer =
      KittyRenderer::new(1, out, Placement::Placeholder).unwrap();
    renderer.set_area(Rect::new(0, 1, 4, 2), (2, 3)).unwrap();
    renderer.submit(&RgbaImage::new(8, 6)).unwrap();
    renderer.submit(&RgbaImage::new(8, 6)).unwrap();

    let written = fs::read_to_string(&path).unwrap();
    let _ = fs::remove_file(&path);
    // The blank frame and both real frames each transmit and place: a
    // bare a=t would leave Ghostty 1.4 with no placement.
    let placed = "\x1b_Ga=T,i=1,p=1,U=1,c=4,r=2,f=32,s=8,v=6,t=s,q=2;";
    assert_eq!(written.matches(placed).count(), 3);
    assert!(!written.contains("a=t,") && !written.contains("a=p,"));
  }

  #[test]
  fn test_frame_bytes_reach_shared_memory() {
    let null = File::options().write(true).open("/dev/null").unwrap();
    let mut renderer = KittyRenderer::new(1, null, Placement::Direct).unwrap();
    let pixels: Vec<u8> = (0..=255).collect();
    let name = renderer.write_frame(&pixels).unwrap();

    let c_name = CString::new(name).unwrap();
    let fd = unsafe { libc::shm_open(c_name.as_ptr(), libc::O_RDONLY, 0) };
    assert!(fd >= 0, "shm_open: {}", io::Error::last_os_error());
    let file = unsafe { File::from_raw_fd(fd) };
    let read = unsafe {
      let map = libc::mmap(
        std::ptr::null_mut(),
        pixels.len(),
        libc::PROT_READ,
        libc::MAP_SHARED,
        file.as_raw_fd(),
        0,
      );
      assert_ne!(map, libc::MAP_FAILED, "{}", io::Error::last_os_error());
      let read =
        std::slice::from_raw_parts(map.cast::<u8>(), pixels.len()).to_vec();
      libc::munmap(map, pixels.len());
      read
    };
    assert_eq!(read, pixels);
  }

  #[test]
  fn test_direct_placement_skips_cells() {
    let null = File::options().write(true).open("/dev/null").unwrap();
    let mut renderer = KittyRenderer::new(1, null, Placement::Direct).unwrap();
    let area = Rect::new(0, 1, 4, 2);
    renderer.set_area(area, (2, 3)).unwrap();

    let mut buf = Buffer::empty(Rect::new(0, 0, 4, 4));
    renderer.draw(&mut buf, area);
    for (pos, expected) in [
      ((0, 1), CellDiffOption::Skip),
      ((3, 2), CellDiffOption::Skip),
      ((0, 0), CellDiffOption::None),
      ((0, 3), CellDiffOption::None),
    ] {
      assert_eq!(buf[pos].diff_option, expected, "cell {pos:?}");
    }
    assert_eq!(buf[(0, 1)].symbol(), " ");
  }
}
