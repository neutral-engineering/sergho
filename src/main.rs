use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::os::fd::{AsFd, AsRawFd};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use clap::{Parser, ValueEnum};
use dpi::PhysicalSize;

mod app;
mod input;
mod menu;
mod servo_host;
mod term;
mod ui;

use servo_host::ServoHost;

#[derive(ValueEnum, Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum GraphicsMode {
  /// Ghostty (placeholders) or WezTerm (direct), if the terminal answers
  /// the Kitty graphics query
  #[default]
  Auto,
  /// Any terminal, drawing through Kitty Unicode placeholders
  Kitty,
  /// Any terminal, placing the image directly (no placeholder support
  /// needed)
  Direct,
}

#[derive(Parser, Debug)]
#[command(
  name = "sergho",
  version,
  about = "Terminal web browser powered by Servo"
)]
struct Cli {
  /// URL to load (defaults to https://neutral.engineering)
  #[arg(default_value = "https://neutral.engineering")]
  url: String,

  /// How the page image is drawn; kitty and direct skip the terminal check
  #[arg(long, value_enum, default_value_t = GraphicsMode::Auto)]
  graphics: GraphicsMode,

  /// Path to save headless screenshot PNG
  #[arg(long)]
  screenshot: Option<PathBuf>,

  /// Viewport width in pixels (for screenshot mode)
  #[arg(long, default_value_t = 1280)]
  width: u32,

  /// Viewport height in pixels (for screenshot mode)
  #[arg(long, default_value_t = 800)]
  height: u32,

  /// Timeout in seconds to wait for page load and rendering (for screenshot
  /// mode)
  #[arg(long, default_value_t = 30)]
  timeout_secs: u64,

  /// Maximum frames submitted per second in interactive mode
  #[arg(long, default_value_t = 30)]
  fps: u32,

  /// Optional path to log debug output to a file (never stderr in interactive
  /// mode)
  #[arg(long)]
  log: Option<PathBuf>,
}

fn main() {
  let cli = Cli::parse();

  let url = match url::Url::parse(&input::normalize_url(&cli.url)) {
    Ok(url) => url,
    Err(err) => {
      eprintln!("Error: invalid URL {:?}: {err}", cli.url);
      std::process::exit(2);
    }
  };

  if let Some(screenshot_path) = cli.screenshot {
    // Servo prints to stdout and stderr itself, and some of that text is
    // page-controlled.
    // Our own output goes through private copies while fds 1 and 2 point at
    // /dev/null.
    let (mut out, mut err) = match mute_std_fds() {
      Ok(fds) => fds,
      Err(e) => {
        eprintln!("Error: {e}");
        std::process::exit(1);
      }
    };
    init_logger(cli.log.as_deref(), err.try_clone().ok());
    if let Ok(panic_err) = err.try_clone() {
      std::panic::set_hook(Box::new(move |info| {
        let _ = writeln!(&panic_err, "{}", sanitize(&info.to_string()));
      }));
    }
    if let Err(e) = run_screenshot(
      url.to_string(),
      screenshot_path,
      cli.width,
      cli.height,
      cli.timeout_secs,
      &mut out,
    ) {
      let _ = writeln!(err, "Error: {}", sanitize(&format!("{e:#}")));
      std::process::exit(1);
    }
  } else {
    // Interactive mode logs only to a file: stderr is the terminal.
    init_logger(cli.log.as_deref(), None);
    if let Err(err) = app::run(url.as_str(), cli.fps, cli.graphics) {
      // Not eprintln, which panics if the terminal is what went away.
      let _ = writeln!(io::stderr(), "Error: {err:#}");
      std::process::exit(1);
    }
  }
}

/// Log to the `--log` file if one was given, otherwise to `fallback`, otherwise
/// nowhere.
fn init_logger(log_path: Option<&Path>, fallback: Option<File>) {
  let target = match log_path {
    Some(path) => OpenOptions::new().create(true).append(true).open(path).ok(),
    None => fallback,
  };
  if let Some(file) = target {
    let _ = log_builder()
      .target(env_logger::Target::Pipe(Box::new(file)))
      .try_init();
  }
}

/// Point fds 1 and 2 at /dev/null and return private copies of the original
/// stdout and stderr.
fn mute_std_fds() -> io::Result<(File, File)> {
  let out = File::from(io::stdout().as_fd().try_clone_to_owned()?);
  let err = File::from(io::stderr().as_fd().try_clone_to_owned()?);
  let null = OpenOptions::new().write(true).open("/dev/null")?;
  for fd in [libc::STDOUT_FILENO, libc::STDERR_FILENO] {
    // SAFETY: `null` is open; dup2 only replaces fd.
    if unsafe { libc::dup2(null.as_raw_fd(), fd) } < 0 {
      return Err(io::Error::last_os_error());
    }
  }
  Ok((out, err))
}

fn run_screenshot(
  url_str: String,
  screenshot_path: PathBuf,
  width: u32,
  height: u32,
  timeout_secs: u64,
  out: &mut File,
) -> anyhow::Result<()> {
  let size = PhysicalSize::new(width, height);
  let mut host = ServoHost::new(&url_str, size)?;

  let start = Instant::now();
  let timeout = Duration::from_secs(timeout_secs);
  let mut load_complete_time: Option<Instant> = None;
  let mut frame_after_complete = false;
  let mut nudged = false;

  loop {
    if start.elapsed() > timeout {
      anyhow::bail!(
        "Timed out after {timeout_secs}s waiting for page load and render"
      );
    }

    if host.crashed() {
      anyhow::bail!("Servo pipeline crashed during page load");
    }

    let new_frame = host.pump();

    let status = host.load_status();
    if status == servo::LoadStatus::Complete {
      if load_complete_time.is_none() {
        load_complete_time = Some(Instant::now());
        log::debug!("Load status is Complete; waiting for post-load frame");
      }
      if new_frame {
        frame_after_complete = true;
      }
    }

    if let Some(complete_at) = load_complete_time {
      if frame_after_complete && host.frame().is_some() {
        break;
      }
      let elapsed_since_complete = complete_at.elapsed();
      if elapsed_since_complete >= Duration::from_millis(200) && !nudged {
        host.nudge_frame();
        nudged = true;
      }
      if elapsed_since_complete >= Duration::from_millis(500)
        && host.frame().is_some()
      {
        log::debug!(
          "Falling back to latest frame after 500ms post-complete wait"
        );
        break;
      }
    }

    std::thread::sleep(Duration::from_millis(3));
  }

  let frame = host
    .frame()
    .ok_or_else(|| anyhow::anyhow!("No frame was rendered"))?;
  frame.save(&screenshot_path)?;

  let final_url = host.url().map(|u| u.to_string()).unwrap_or(url_str);
  let title = host.title().unwrap_or_default();
  writeln!(out, "URL: {}", sanitize(&final_url))?;
  writeln!(out, "Title: {}", sanitize(&title))?;

  Ok(())
}

/// Replace control characters, so that page-controlled text cannot carry escape
/// sequences.
fn sanitize(text: &str) -> String {
  text
    .chars()
    .map(|c| {
      if c.is_control() {
        char::REPLACEMENT_CHARACTER
      } else {
        c
      }
    })
    .collect()
}

/// env_logger configured from RUST_LOG, with messages (which may quote page
/// content) sanitized.
fn log_builder() -> env_logger::Builder {
  let mut builder = env_logger::Builder::from_default_env();
  builder.format(|buf, record| {
    let message = sanitize(&record.args().to_string());
    writeln!(buf, "[{} {}] {message}", record.level(), record.target())
  });
  builder
}
