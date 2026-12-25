//! Headless Servo host for sergho. Single-threaded; all methods must be called
//! from the thread that constructed `ServoHost`.

use std::cell::{Cell, RefCell};
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use dpi::PhysicalSize;
use euclid::Scale;
use servo::{
  ClipboardDelegate, Code, Cursor, DevicePoint, DeviceVector2D,
  EditingActionEvent, EmbedderControl, EmbedderControlId, EventLoopWaker,
  InputEvent, InputEventId, InputEventResult, InputMethodType, JSValue,
  JavaScriptEvaluationError, Key, KeyState, KeyboardEvent, LoadStatus,
  Location, Modifiers, MouseButton, MouseButtonAction, MouseButtonEvent,
  MouseMoveEvent, Opts, Preferences, RenderingContext, RgbaImage, Scroll,
  SelectElement, Servo, ServoBuilder, SoftwareRenderingContext, StringRequest,
  UserContentManager, UserScript, WebView, WebViewBuilder, WebViewDelegate,
  WebViewPoint, WheelDelta, WheelEvent, WheelMode,
};
use url::Url;

use crate::menu::SelectRequest;

// GL enums for `ServoHost::render`; gleam is not a direct dependency.
const GL_RGBA: u32 = 0x1908;
const GL_UNSIGNED_BYTE: u32 = 0x1401;

/// Opens `target=_blank` links in the current view. There are no tabs, so
/// Servo would otherwise ignore the click. Only touches links as they are
/// clicked: `window.open()` popups stay blocked.
const BLANK_TARGET_JS: &str = r#"
  document.addEventListener('click', e => {
    for (const el of e.composedPath()) {
      if (!el.matches || !el.matches('a[href], area[href]')) continue;
      const base = document.querySelector('base[target]');
      const target = el.getAttribute('target') || (base ? base.target : '');
      if (target.toLowerCase() === '_blank') el.target = '_top';
      return;
    }
  }, true);
"#;

/// The page side of visual mode, a function; see the file.
const VISUAL_JS: &str = include_str!("js/visual.js");

/// Called from Servo's worker threads; `Send + Sync` as required by
/// `EventLoopWaker` (embedder-traits/lib.rs:239). Ends `ServoHost::wait`
/// through a socket pair, so the main loop sleeps until there is work.
#[derive(Clone)]
struct Waker(Arc<WakerInner>);

struct WakerInner {
  /// Set from the first wake until the next spin, which keeps at most one
  /// byte in flight.
  pending: AtomicBool,
  tx: UnixStream,
  rx: UnixStream,
}

impl Waker {
  fn new() -> io::Result<Self> {
    let (tx, rx) = UnixStream::pair()?;
    tx.set_nonblocking(true)?;
    rx.set_nonblocking(true)?;
    let waker = Self(Arc::new(WakerInner {
      pending: AtomicBool::new(false),
      tx,
      rx,
    }));
    waker.wake();
    Ok(waker)
  }

  /// Forget earlier wakes. Call right before spinning: work queued before a
  /// wake that lands in here is picked up by that spin.
  fn reset(&self) {
    let mut buf = [0u8; 16];
    while matches!((&self.0.rx).read(&mut buf), Ok(n) if n > 0) {}
    self.0.pending.store(false, Ordering::SeqCst);
  }
}

impl EventLoopWaker for Waker {
  fn clone_box(&self) -> Box<dyn EventLoopWaker> {
    Box::new(self.clone())
  }

  fn wake(&self) {
    if !self.0.pending.swap(true, Ordering::SeqCst) {
      let _ = (&self.0.tx).write(&[1]);
    }
  }
}

/// What ended `ServoHost::wait`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Wake {
  /// Terminal input is ready to read.
  Input,
  /// Servo work, a signal or the timeout.
  Other,
  /// The terminal is gone.
  Hangup,
}

/// How long after a key press or click a page may write to the system
/// clipboard, and after a paste may read it. Browsers use a similar limit for
/// "transient activation".
const CLIPBOARD_WINDOW: Duration = Duration::from_secs(5);

/// The blocks of text selected in visual mode.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VisualState {
  /// Indices of the blocks at the two ends of the selection; the cursor is
  /// the end that moves.
  pub anchor: usize,
  pub cursor: usize,
  /// How many blocks the page has.
  pub count: usize,
  /// The start of the cursor block's text.
  pub preview: String,
}

/// What the page answered to a visual mode call.
#[derive(Debug, PartialEq, Eq)]
pub enum VisualReply {
  State(VisualState),
  Yanked(String),
  /// There is no text, or the page that was being selected from is gone.
  Nothing,
}

impl VisualReply {
  fn parse(value: Result<JSValue, JavaScriptEvaluationError>) -> Self {
    match value.as_ref() {
      Ok(JSValue::Array(items)) => match &items[..] {
        // Without control characters: they could act on the shell or editor
        // this is pasted into.
        [JSValue::String(text)] => Self::Yanked(
          text
            .chars()
            .filter(|c| !c.is_control() || matches!(c, '\n' | '\t'))
            .collect(),
        ),
        [
          JSValue::Number(anchor),
          JSValue::Number(cursor),
          JSValue::Number(count),
          JSValue::String(preview),
        ] => Self::State(VisualState {
          anchor: *anchor as usize,
          cursor: *cursor as usize,
          count: *count as usize,
          preview: preview.clone(),
        }),
        _ => Self::Nothing,
      },
      Ok(_) => Self::Nothing,
      Err(error) => {
        log::warn!("visual mode script failed: {error:?}");
        Self::Nothing
      }
    }
  }
}

/// Clipboard for page content.
///
/// Servo asks no permission for `navigator.clipboard`, so the limits are here:
/// pages reach the system clipboard only in response to the user, and read
/// only what the user pastes.
#[derive(Default)]
struct Clipboard {
  /// The last text copied by a page, for Ctrl+V within sergho.
  text: RefCell<String>,
  /// Text on its way to the system clipboard.
  copied: RefCell<Option<String>>,
  /// The last key press or click the page got.
  user_input: Cell<Option<Instant>>,
  /// Text pasted into the terminal, for the one paste event it causes.
  terminal_paste: RefCell<Option<(String, Instant)>>,
  /// When Ctrl+V or Cmd+V last went to the page.
  paste_key: Cell<Option<Instant>>,
  /// A password field has focus. Servo lets Ctrl+X copy from it.
  in_password: Cell<bool>,
}

impl Clipboard {
  /// The text the user just pasted, if any. Good for one read.
  fn take_paste(&self) -> Option<String> {
    let recent = |at: Instant| at.elapsed() < CLIPBOARD_WINDOW;
    if let Some((text, at)) = self.terminal_paste.borrow_mut().take()
      && recent(at)
    {
      return Some(text);
    }
    let pressed = self.paste_key.take().is_some_and(recent);
    pressed.then(|| self.text.borrow().clone())
  }

  fn copy(&self, text: String) {
    if self.in_password.get() {
      return;
    }
    if self
      .user_input
      .get()
      .is_some_and(|at| at.elapsed() < CLIPBOARD_WINDOW)
    {
      *self.copied.borrow_mut() = Some(text.clone());
    }
    *self.text.borrow_mut() = text;
  }
}

impl ClipboardDelegate for Clipboard {
  fn clear(&self, _webview: WebView) {
    self.text.borrow_mut().clear();
  }

  fn get_text(&self, _webview: WebView, request: StringRequest) {
    match self.take_paste() {
      Some(text) => request.success(text),
      None => request.failure("The user did not paste".to_string()),
    }
  }

  fn set_text(&self, _webview: WebView, new_contents: String) {
    self.copy(new_contents);
  }
}

/// The `WebViewDelegate`. Deliberately owns NO `Servo`/`WebView` strong handle,
/// avoiding any `Rc` cycle (see `docs/research/servo-embedding.md` §2.4).
#[derive(Default)]
struct Shared {
  dirty: Cell<bool>,
  load_completed: Cell<bool>,
  crashed: Cell<bool>,
  cursor: Cell<Cursor>,
  handled: RefCell<Vec<(InputEventId, InputEventResult)>>,
  input_focused: Cell<bool>,
  /// Id of the input-method control Servo asked us to show, so that hiding some
  /// other
  /// control (a select popup, a dialog) does not clear focus tracking.
  input_control_id: Cell<Option<EmbedderControlId>>,
  /// The open `<select>`. Dropping it answers with the selection unchanged.
  select: RefCell<Option<SelectElement>>,
  select_changed: Cell<bool>,
  clipboard: Rc<Clipboard>,
}

impl Shared {
  fn set_select(&self, select: Option<SelectElement>) {
    // Not dropped while borrowed
    let _old = self.select.replace(select);
    self.select_changed.set(true);
  }
}

impl WebViewDelegate for Shared {
  // servo/webview_delegate.rs:952 — called when a new frame is ready to paint.
  // Painting waits for `ServoHost::render`, so frames that would never be shown
  // cost nothing.
  fn notify_new_frame_ready(&self, _webview: WebView) {
    self.dirty.set(true);
  }

  fn notify_load_status_changed(&self, _webview: WebView, status: LoadStatus) {
    if status == LoadStatus::Complete {
      self.load_completed.set(true);
    }
  }

  // servo/webview_delegate.rs:975 — called when a pipeline crashes.
  fn notify_crashed(
    &self,
    _webview: WebView,
    reason: String,
    _backtrace: Option<String>,
  ) {
    log::error!("servo pipeline crashed: {reason}");
    self.crashed.set(true);
  }

  // servo/webview_delegate.rs:947 — called when CSS pointer shape changes.
  fn notify_cursor_changed(&self, _webview: WebView, cursor: Cursor) {
    self.cursor.set(cursor);
  }

  // servo/webview_delegate.rs:967 — called when an input event has been
  // handled.
  fn notify_input_event_handled(
    &self,
    _webview: WebView,
    event_id: InputEventId,
    result: InputEventResult,
  ) {
    self.handled.borrow_mut().push((event_id, result));
  }

  // servo/webview_delegate.rs:1054 — called when an editable element is
  // focused.
  fn show_embedder_control(
    &self,
    _webview: WebView,
    embedder_control: EmbedderControl,
  ) {
    match embedder_control {
      EmbedderControl::InputMethod(input) => {
        self.input_control_id.set(Some(input.id()));
        self.input_focused.set(true);
        let kind = input.input_method_type();
        let password = matches!(kind, InputMethodType::Password);
        self.clipboard.in_password.set(password);
      }
      EmbedderControl::SelectElement(select) => self.set_select(Some(select)),
      // Every other control (dialogs, pickers) drops here and auto-answers.
      _ => {}
    }
  }

  // servo/webview_delegate.rs:1059 — called when a control goes away. Of the
  // input-method controls, only the one we recorded means the editable element
  // lost focus.
  fn hide_embedder_control(
    &self,
    _webview: WebView,
    control_id: EmbedderControlId,
  ) {
    if self.input_control_id.get() == Some(control_id) {
      self.input_control_id.set(None);
      self.input_focused.set(false);
      self.clipboard.in_password.set(false);
    }
    let open = self.select.borrow().as_ref().map(SelectElement::id);
    if open == Some(control_id) {
      self.set_select(None);
    }
  }
}

/// Headless Servo host.
///
/// Struct field order determines drop order: webview -> servo -> context.
/// Rust drops struct fields in declaration order (see `docs/PLAN.md` §2 and
/// §8.1).
#[allow(dead_code)]
pub struct ServoHost {
  webview: WebView,
  servo: Servo,
  context: Rc<SoftwareRenderingContext>,
  shared: Rc<Shared>,
  clipboard: Rc<Clipboard>,
  waker: Waker,
  frame: Option<RgbaImage>,
  /// The buffer the next frame is read into; swapped with `frame`.
  back: Vec<u8>,
  mouse_pos: Cell<DevicePoint>,
  zoom: Cell<f32>,
  /// The page's last button or key event was a button.
  clicked: Cell<bool>,
  /// Where a script asks for a real click; see `activate_link_hint`.
  pending_click: Rc<Cell<Option<DevicePoint>>>,
  pending_link_hints: Rc<RefCell<Option<Vec<String>>>>,
  visual_replies: Rc<RefCell<Vec<VisualReply>>>,
}

#[allow(dead_code)]
impl ServoHost {
  /// Create a new headless Servo instance loading `url` at `size`.
  ///
  /// Single-threaded: must be called from the main thread.
  pub fn new(url: &str, size: PhysicalSize<u32>) -> anyhow::Result<Self> {
    // paint-api/rendering_context.rs:296. Creating this sets
    // LIBGL_ALWAYS_SOFTWARE=1
    // in the process environment; must happen first thing before threads start.
    let context =
      Rc::new(SoftwareRenderingContext::new(size).map_err(|e| {
        anyhow::anyhow!("Failed to create SoftwareRenderingContext: {e:?}")
      })?);
    context.make_current().map_err(|e| {
      anyhow::anyhow!("Failed to make rendering context current: {e:?}")
    })?;

    // Must be installed before ServoBuilder::build(): Servo::new calls
    // prewarm_tls
    // (servo/servo.rs:999).
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();

    // Preferences: use default() to pick up proxy from env and populate
    // user_agent.
    // Apply overrides required by the plan (docs/PLAN.md §2).
    let prefs = Preferences {
      layout_grid_enabled: true,
      // layout_writing_mode_enabled stays off (Servo's default). In Servo
      // 0.5 it mis-sizes vertical inline-blocks and can hang layout, so
      // `writing-mode: vertical-*` text is drawn horizontally instead.
      dom_webxr_enabled: false,
      dom_gamepad_enabled: false,
      dom_sharedworker_enabled: false,
      dom_webgpu_enabled: false,
      dom_webgl2_enabled: false,
      media_glvideo_enabled: false,
      accessibility_enabled: true,
      // For "copy" buttons; `Clipboard` decides what pages get.
      dom_async_clipboard_enabled: true,
      ..Default::default()
    };

    // hard_fail = false: display failure page on content failure instead of
    // aborting.
    let opts = Opts {
      hard_fail: false,
      ..Default::default()
    };

    let waker = Waker::new()?;
    let servo = ServoBuilder::default()
      .opts(opts)
      .preferences(prefs)
      .event_loop_waker(Box::new(waker.clone()))
      .build();
    // NOTE: do NOT call servo.setup_logging(); env_logger handles logging.

    let clipboard = Rc::new(Clipboard::default());
    let shared = Rc::new(Shared {
      clipboard: clipboard.clone(),
      ..Shared::default()
    });
    let parsed_url = Url::parse(url)?;
    let user_content = Rc::new(UserContentManager::new(&servo));
    user_content
      .add_script(Rc::new(UserScript::new(BLANK_TARGET_JS.to_string(), None)));
    let webview = WebViewBuilder::new(&servo, context.clone())
      .url(parsed_url)
      .hidpi_scale_factor(Scale::new(1.0)) // Terminal: 1.0
      .delegate(shared.clone())
      .clipboard_delegate(clipboard.clone())
      .user_content_manager(user_content)
      .build();

    Ok(Self {
      webview,
      servo,
      context,
      shared,
      clipboard,
      waker,
      frame: None,
      back: Vec::new(),
      mouse_pos: Cell::new(DevicePoint::zero()),
      zoom: Cell::new(1.0),
      clicked: Cell::new(false),
      pending_click: Rc::new(Cell::new(None)),
      pending_link_hints: Rc::new(RefCell::new(None)),
      visual_replies: Rc::default(),
    })
  }

  /// Sleep until Servo has work, `timeout` passes, a signal arrives or, with
  /// `watch_input`, stdin is readable.
  pub fn wait(&self, timeout: Duration, watch_input: bool) -> Wake {
    let mut fds = [self.waker.0.rx.as_raw_fd(), libc::STDIN_FILENO].map(|fd| {
      libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
      }
    });
    // Round up, or a wait below 1 ms would spin.
    let ms = timeout.as_micros().div_ceil(1000).min(i32::MAX as u128) as i32;
    let count = if watch_input { 2 } else { 1 };
    // SAFETY: fds outlives the call and holds at least `count` entries.
    let ready = unsafe { libc::poll(fds.as_mut_ptr(), count, ms) };
    // On error (EINTR) revents is not meaningful.
    let input = if ready > 0 { fds[1].revents } else { 0 };
    if input & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0 {
      Wake::Hangup
    } else if input & libc::POLLIN != 0 {
      Wake::Input
    } else {
      Wake::Other
    }
  }

  /// Spin the Servo event loop once (non-blocking), without painting.
  pub fn spin(&self) {
    self.waker.reset();
    self.servo.spin_event_loop();
    if let Some(point) = self.pending_click.take() {
      self.send_mouse(point.x, point.y, Some(MouseButton::Left), true);
      self.send_mouse(point.x, point.y, Some(MouseButton::Left), false);
    }
  }

  /// True if Servo has a frame for `render()` to paint.
  pub fn frame_ready(&self) -> bool {
    self.shared.dirty.get()
  }

  /// Paint the waiting frame, if any, and read it back.
  ///
  /// Returns true when the pixels differ from the previous frame.
  pub fn render(&mut self) -> bool {
    if !self.shared.dirty.replace(false) {
      return false;
    }
    self.webview.paint(); // servo/webview.rs:755 (does make_current itself)

    // Same as RenderingContext::read_to_image, minus its two extra full-frame
    // buffers per call. This reads the back buffer, so no present() is needed.
    let size = self.context.size();
    let stride = size.width as usize * 4;
    let mut pixels = std::mem::take(&mut self.back);
    pixels.resize(stride * size.height as usize, 0);
    self.context.prepare_for_rendering(); // binds the framebuffer
    let gl = self.context.gleam_gl_api();
    gl.bind_vertex_array(0);
    gl.read_pixels_into_buffer(
      0,
      0,
      size.width as i32,
      size.height as i32,
      GL_RGBA,
      GL_UNSIGNED_BYTE,
      &mut pixels,
    );
    let error = gl.get_error();
    if error != 0 {
      log::warn!("GL error {error:#x} after reading the frame");
    }
    flip_rows(&mut pixels, stride);

    let image = RgbaImage::from_raw(size.width, size.height, pixels)
      .expect("buffer sized to the frame");
    if self.frame.as_ref() == Some(&image) {
      self.back = image.into_raw();
      return false;
    }
    if let Some(old) = self.frame.replace(image) {
      self.back = old.into_raw();
    }
    true
  }

  /// `spin()` then `render()`, for callers that want every frame.
  pub fn pump(&mut self) -> bool {
    self.spin();
    self.render()
  }

  /// True if a webview pipeline crashed.
  pub fn crashed(&self) -> bool {
    self.shared.crashed.get()
  }

  /// The latest rendered RGBA frame buffer, if available.
  pub fn frame(&self) -> Option<&RgbaImage> {
    self.frame.as_ref()
  }

  /// Viewport size from the rendering context.
  pub fn size(&self) -> PhysicalSize<u32> {
    self.context.size()
  }

  /// Current URL of the webview.
  pub fn url(&self) -> Option<Url> {
    self.webview.url()
  }

  /// Current page title of the webview.
  pub fn title(&self) -> Option<String> {
    self.webview.page_title()
  }

  /// Current load status of the webview.
  pub fn load_status(&self) -> LoadStatus {
    self.webview.load_status()
  }

  /// True if a page finished loading since the last call.
  pub fn take_load_completed(&self) -> bool {
    self.shared.load_completed.take()
  }

  /// Load a new URL.
  pub fn load(&self, url: Url) {
    self.webview.load(url);
  }

  /// Reload the current page.
  pub fn reload(&self) {
    self.webview.reload();
  }

  /// Go back one entry in history. False if there is none.
  pub fn go_back(&self) -> bool {
    let possible = self.webview.can_go_back();
    if possible {
      self.webview.go_back(1);
    }
    possible
  }

  /// Go forward one entry in history. False if there is none.
  pub fn go_forward(&self) -> bool {
    let possible = self.webview.can_go_forward();
    if possible {
      self.webview.go_forward(1);
    }
    possible
  }

  /// Resize the webview. WebView::resize also resizes the rendering context.
  pub fn resize(&mut self, size: PhysicalSize<u32>) {
    self.webview.resize(size);
    self.frame = None;
    // Servo sends no new frame if the pixel size came out the same.
    self.shared.dirty.set(true);
  }

  /// Current page zoom factor.
  pub fn zoom(&self) -> f32 {
    self.zoom.get()
  }

  /// Set page zoom factor (clamped to [0.1, 10.0]).
  pub fn set_page_zoom(&self, zoom: f32) {
    let clamped = zoom.clamp(0.1, 10.0);
    self.zoom.set(clamped);
    self.webview.set_page_zoom(clamped);
    self.waker.wake(); // as in `scroll`
  }

  /// Focus the webview.
  pub fn focus(&self) {
    self.webview.focus();
  }

  /// Blur the webview.
  pub fn blur(&self) {
    self.webview.blur();
  }

  /// Whether an editable form element (<input>, <textarea>) currently has input
  /// focus.
  pub fn has_input_focus(&self) -> bool {
    self.shared.input_focused.get()
  }

  /// Blur any active editable element in DOM.
  pub fn blur_active_element(&self) {
    self.shared.input_focused.set(false);
    self.evaluate_javascript(
      "if (document.activeElement) document.activeElement.blur()",
      |_| {},
    );
  }

  /// Send a single key event (Down, Up, or Repeat) returning the event ID.
  pub fn send_key_event(
    &self,
    state: KeyState,
    key: Key,
    code: Code,
    modifiers: Modifiers,
    repeat: bool,
  ) -> InputEventId {
    if state == KeyState::Down {
      let now = Some(Instant::now());
      self.clicked.set(false);
      self.clipboard.user_input.set(now);
      let command = Modifiers::CONTROL | Modifiers::META;
      if code == Code::KeyV && modifiers.intersects(command) {
        self.clipboard.paste_key.set(now);
      }
    }
    let event = KeyboardEvent::new_without_event(
      state,
      key,
      code,
      Location::Standard,
      modifiers,
      repeat,
      /* is_composing */ false,
    );
    self.webview.notify_input_event(InputEvent::Keyboard(event))
  }

  /// Drain all input event results reported by Servo since the last call.
  pub fn take_handled(&self) -> Vec<(InputEventId, InputEventResult)> {
    std::mem::take(&mut *self.shared.handled.borrow_mut())
  }

  /// Current CSS pointer shape reported by Servo.
  pub fn cursor(&self) -> Cursor {
    self.shared.cursor.get()
  }

  /// Send a key press (down then up).
  pub fn send_key(&self, key: Key, code: Code, modifiers: Modifiers) {
    self.send_key_event(KeyState::Down, key.clone(), code, modifiers, false);
    self.send_key_event(KeyState::Up, key, code, modifiers, false);
  }

  /// Paste `text` into the focused element, as one paste event.
  pub fn paste(&self, text: &str) {
    *self.clipboard.terminal_paste.borrow_mut() =
      Some((text.to_string(), Instant::now()));
    self
      .webview
      .notify_input_event(InputEvent::EditingAction(EditingActionEvent::Paste));
  }

  /// Copy the text selected on the page or, without a selection, the page's
  /// address. It arrives through `take_copied`.
  pub fn copy_selection_or_url(&self) {
    let clipboard = self.clipboard.clone();
    let url = self.url();
    self.evaluate_javascript("String(getSelection() || '')", move |value| {
      let text = match value {
        Ok(JSValue::String(text)) if !text.trim().is_empty() => Some(text),
        _ => url.map(String::from),
      };
      if let Some(text) = text {
        clipboard.user_input.set(Some(Instant::now()));
        clipboard.copy(text);
      }
    });
  }

  /// Text to put on the system clipboard, once.
  pub fn take_copied(&self) -> Option<String> {
    self.clipboard.copied.borrow_mut().take()
  }

  /// True if a `<select>` opened or closed since the last call.
  pub fn take_select_changed(&self) -> bool {
    self.shared.select_changed.take()
  }

  /// The `<select>` that is open, if any.
  pub fn open_select(&self) -> Option<SelectRequest> {
    let select = self.shared.select.borrow();
    let select = select.as_ref()?;
    // Servo gives the element's box in CSS pixels of its own frame, which is
    // the wrong place inside an iframe. The click that opened it is not.
    let zoom = self.zoom.get();
    let b = select.position().to_f32();
    let mut anchor =
      [b.min.x, b.min.y, b.max.x, b.max.y].map(|side| side * zoom);
    let p = self.mouse_pos.get();
    let hit = (anchor[0]..=anchor[2]).contains(&p.x)
      && (anchor[1]..=anchor[3]).contains(&p.y);
    if self.clicked.get() && !hit {
      anchor = [p.x, p.y, p.x, p.y];
    }
    Some(SelectRequest {
      options: select.options().to_vec(),
      selected: select.selected_options(),
      multiple: select.allow_select_multiple(),
      anchor,
    })
  }

  /// Close the open `<select>` with these options selected, or None to leave
  /// it as it was.
  pub fn finish_select(&self, selected: Option<Vec<usize>>) {
    if let Some(mut select) = self.shared.select.take()
      && let Some(selected) = selected
    {
      select.select(selected);
      select.submit();
    }
  }

  /// Focus the first visible text field. The result becomes Some(whether there
  /// was one) once the page has run the script.
  pub fn focus_first_text_field(&self) -> Rc<Cell<Option<bool>>> {
    self.evaluate_flag(
      r#"(() => {
        const skip = ['hidden', 'button', 'submit', 'reset', 'checkbox',
          'radio', 'file', 'image', 'color', 'range'];
        for (const el of document.querySelectorAll('input, textarea')) {
          if (el.disabled || skip.includes(el.type)) continue;
          const r = el.getBoundingClientRect();
          if (r.width <= 0 || r.height <= 0) continue;
          if (getComputedStyle(el).visibility === 'hidden') continue;
          el.focus();
          return true;
        }
        return false;
      })()"#,
    )
  }

  /// Run a script that returns a boolean. Errors count as false.
  fn evaluate_flag(&self, script: &str) -> Rc<Cell<Option<bool>>> {
    let flag = Rc::new(Cell::new(None));
    let result = flag.clone();
    self.evaluate_javascript(script, move |value| {
      result.set(Some(matches!(value, Ok(JSValue::Boolean(true)))));
    });
    flag
  }

  /// Send mouse motion and/or button click.
  /// Coordinates are in device pixels relative to the webview top-left.
  pub fn send_mouse(
    &self,
    x: f32,
    y: f32,
    button: Option<MouseButton>,
    down: bool,
  ) {
    let point: WebViewPoint = DevicePoint::new(x, y).into();
    let current_cursor = self.mouse_pos.get();
    let new_cursor = DevicePoint::new(x, y);
    if current_cursor != new_cursor {
      self.mouse_pos.set(new_cursor);
      self
        .webview
        .notify_input_event(InputEvent::MouseMove(MouseMoveEvent::new(point)));
    }
    if let Some(button) = button {
      self.clicked.set(true);
      self.clipboard.user_input.set(Some(Instant::now()));
      let action = if down {
        MouseButtonAction::Down
      } else {
        MouseButtonAction::Up
      };
      self.webview.notify_input_event(InputEvent::MouseButton(
        MouseButtonEvent::new(action, button, point),
      ));
    }
  }

  /// Scroll the page by pixels using a wheel event.
  ///
  /// Sends ONLY the wheel event: Servo synthesizes the scroll event itself.
  /// Negative dy scrolls down (reveals content below).
  pub fn scroll_by_px(&self, dx: f32, dy: f32) {
    self
      .webview
      .notify_input_event(InputEvent::Wheel(WheelEvent::new(
        WheelDelta {
          x: dx as f64,
          y: dy as f64,
          z: 0.0,
          mode: WheelMode::DeltaPixel,
        },
        WebViewPoint::Device(self.mouse_pos.get()),
      )));
  }

  /// Programmatic scroll of the scrollable area under cursor, for keyboard
  /// scrolling: no wheel event, and no wait for the page to decline one.
  /// Positive dy scrolls down (reveals content below).
  pub fn scroll_page_by(&self, dy: f32) {
    self.scroll(Scroll::Delta(DeviceVector2D::new(0.0, dy).into()));
  }

  fn scroll(&self, scroll: Scroll) {
    self
      .webview
      .notify_scroll_event(scroll, WebViewPoint::Device(self.mouse_pos.get()));
    // Takes effect in the next spin, which nothing else asks for.
    self.waker.wake();
  }

  /// Programmatic scroll to the top of the scrollable area under cursor.
  pub fn scroll_to_top(&self) {
    self.scroll(Scroll::Start);
  }

  /// Programmatic scroll to the bottom of the scrollable area under cursor.
  pub fn scroll_to_bottom(&self) {
    self.scroll(Scroll::End);
  }

  /// Evaluate JavaScript string with a completion callback.
  pub fn evaluate_javascript<T: ToString>(
    &self,
    script: T,
    callback: impl FnOnce(Result<JSValue, JavaScriptEvaluationError>) + 'static,
  ) {
    self.webview.evaluate_javascript(script, callback);
  }

  /// Trigger a requestAnimationFrame callback to nudge frame generation.
  pub fn nudge_frame(&self) {
    self.evaluate_javascript("window.requestAnimationFrame(() => {})", |_| {});
  }

  /// Start visual mode at the block under the mouse or, if there is none, at
  /// the first one in view. This and the other `visual_*` calls are answered
  /// through `take_visual_replies`, in order.
  pub fn visual_enter(&self) {
    let p = self.mouse_pos.get();
    // The origin means that the mouse was never over the page.
    if p == DevicePoint::zero() {
      self.visual("'enter'");
    } else {
      self.visual(&format!("'enter', {}, {}", p.x, p.y));
    }
  }

  /// Move the cursor by `delta` blocks.
  pub fn visual_move(&self, delta: i32) {
    self.visual(&format!("'move', {delta}"));
  }

  /// Move the cursor to the first or the last block.
  pub fn visual_jump(&self, last: bool) {
    self.visual(&format!("'jump', {last}"));
  }

  /// Swap the anchor and the cursor.
  pub fn visual_swap(&self) {
    self.visual("'swap'");
  }

  /// Leave visual mode, answering with the selected text.
  pub fn visual_yank(&self) {
    self.visual("'yank'");
  }

  /// Leave visual mode and clear the selection. No answer.
  pub fn visual_exit(&self) {
    self.evaluate_javascript(format!("({VISUAL_JS})('exit')"), |_| {});
  }

  pub fn take_visual_replies(&self) -> Vec<VisualReply> {
    self.visual_replies.take()
  }

  fn visual(&self, args: &str) {
    let replies = self.visual_replies.clone();
    let clipboard = self.clipboard.clone();
    self.evaluate_javascript(format!("({VISUAL_JS})({args})"), move |value| {
      let reply = VisualReply::parse(value);
      if let VisualReply::Yanked(text) = &reply {
        clipboard.text.replace(text.clone());
      }
      replies.borrow_mut().push(reply);
    });
  }

  /// Request asynchronous generation and display of link hints.
  pub fn request_link_hints(&self) {
    *self.pending_link_hints.borrow_mut() = None;
    let pending = self.pending_link_hints.clone();
    self.show_link_hints(move |hints| {
      *pending.borrow_mut() = Some(hints);
    });
  }

  /// Take any newly arrived link hints from an asynchronous request.
  pub fn take_link_hints(&self) -> Option<Vec<String>> {
    self.pending_link_hints.borrow_mut().take()
  }

  /// Inject link hint badges into DOM and return the list of hint codes.
  pub fn show_link_hints(&self, callback: impl FnOnce(Vec<String>) + 'static) {
    const INJECT_HINTS_JS: &str = r#"
        (() => {
          document.querySelectorAll('.__sergho_hint_badge').forEach(e => e.remove());
          window.__sergho_hints = {};
          const chars = 'asdfjklghweruionmcv';
          const candidates = Array.from(document.querySelectorAll('a[href], button, input:not([type=hidden]), textarea, select, [role="button"], [onclick]'));
          // Measure everything first: reading a rect after inserting a badge
          // would lay the page out again for every link.
          const deduplicated = [];
          for (const el of candidates) {
            const r = el.getBoundingClientRect();
            if (r.width <= 0 || r.height <= 0) continue;
            if (r.bottom < 0 || r.top > window.innerHeight) continue;
            if (r.right < 0 || r.left > window.innerWidth) continue;
            const style = window.getComputedStyle(el);
            if (style.visibility === 'hidden' || style.display === 'none') continue;
            // Skip elements that have nearly identical top-left coordinates
            const { left, top } = r;
            const dup = deduplicated.some(o =>
              Math.abs(left - o.left) < 4 && Math.abs(top - o.top) < 4);
            if (!dup) deduplicated.push({ el, left, top });
          }

          // Two letters cover this many; links past that get no hint.
          deduplicated.splice(chars.length * chars.length);
          const count = deduplicated.length;
          if (count === 0) return "";

          // Prefix-free hint generation:
          // Top elements get 1-letter home-row hints, remaining get 2-letter
          // hints.
          const n = chars.length;
          let hints = [];
          if (count <= n) {
            for (let i = 0; i < count; i++) hints.push(chars[i]);
          } else {
            const p = Math.min(n, Math.floor((count - n + (n - 2)) / (n - 1)));
            const singleChars = chars.slice(0, n - p);
            const prefixChars = chars.slice(n - p);
            for (let i = 0; i < singleChars.length; i++) hints.push(singleChars[i]);
            for (let i = 0; i < prefixChars.length; i++) {
              for (let j = 0; j < n; j++) {
                hints.push(prefixChars[i] + chars[j]);
                if (hints.length === count) break;
              }
              if (hints.length === count) break;
            }
          }

          const result = [];
          const badges = document.createDocumentFragment();
          deduplicated.forEach(({ el, left, top }, idx) => {
            const hint = hints[idx];
            window.__sergho_hints[hint] = el;
            result.push(hint);
            const badge = document.createElement('span');
            badge.className = '__sergho_hint_badge';
            badge.dataset.hint = hint;
            badge.textContent = hint.toUpperCase();
            badge.style.cssText = 'position:fixed;z-index:2147483647;background:#fcc21b;color:#111;font-family:monospace;font-size:11px;font-weight:bold;line-height:12px;border:1px solid #111;padding:1px 3px;border-radius:2px;box-shadow:0 1px 3px rgba(0,0,0,0.5);pointer-events:none;';
            badge.style.left = Math.max(0, Math.round(left)) + 'px';
            badge.style.top = Math.max(0, Math.round(top)) + 'px';
            badges.appendChild(badge);
          });
          document.documentElement.appendChild(badges);
          window.requestAnimationFrame(() => {});
          return result.join(",");
        })()
        "#;
    self.evaluate_javascript(INJECT_HINTS_JS, |res| {
      let hints = match res {
        Ok(JSValue::String(s)) => s
          .split(',')
          .filter(|x| !x.is_empty())
          .map(String::from)
          .collect(),
        _ => Vec::new(),
      };
      callback(hints);
    });
    self.nudge_frame();
  }

  /// Filter visible hint badges by prefix and highlight matched character.
  pub fn filter_link_hints(&self, prefix: &str) {
    let clean_prefix = prefix.replace('\\', "\\\\").replace('"', "\\\"");
    let script = format!(
      r#"
            (() => {{
              const prefix = "{clean_prefix}".toUpperCase();
              document.querySelectorAll('.__sergho_hint_badge').forEach(b => {{
                const hint = (b.dataset.hint || '').toUpperCase();
                if (hint.startsWith(prefix)) {{
                  b.style.display = 'inline-block';
                  if (prefix.length > 0) {{
                    b.innerHTML = '<span style="color:#666;text-decoration:underline">' + hint.substring(0, prefix.length) + '</span>' + hint.substring(prefix.length);
                  }} else {{
                    b.textContent = hint;
                  }}
                }} else {{
                  b.style.display = 'none';
                }}
              }});
              window.requestAnimationFrame(() => {{}});
            }})()
            "#
    );
    self.evaluate_javascript(script, |_| {});
    self.nudge_frame();
  }

  /// Activate a link hint by key, triggering a click or focus on the matching
  /// element. The result becomes Some(whether that focused a text field) once
  /// the page has run the script, and stays None for a `<select>`, which opens
  /// only on a real click.
  pub fn activate_link_hint(&self, key: &str) -> Rc<Cell<Option<bool>>> {
    *self.pending_link_hints.borrow_mut() = None;
    let clean_key = key.replace('\\', "\\\\").replace('"', "\\\"");
    let script = format!(
      r#"
            (() => {{
              const el = window.__sergho_hints ? window.__sergho_hints['{clean_key}'] : null;
              let click = null;
              if (el && el.localName === 'select') {{
                const r = el.getBoundingClientRect();
                const x = Math.max(r.left, 0) + Math.min(r.right, innerWidth);
                const y = Math.max(r.top, 0) + Math.min(r.bottom, innerHeight);
                click = [x, y].map(v => v / 2 * devicePixelRatio).join();
              }} else if (el) {{
                el.click();
                if (el.focus) el.focus();
              }}
              document.querySelectorAll('.__sergho_hint_badge').forEach(e => e.remove());
              delete window.__sergho_hints;
              window.requestAnimationFrame(() => {{}});
              if (click) return click;
              return !!el && el === document.activeElement
                && el.matches('input, textarea');
            }})()
            "#
    );
    // Follow-ups such as a "copy" button count as the user's doing.
    self.clipboard.user_input.set(Some(Instant::now()));
    let focused = Rc::new(Cell::new(None));
    let result = focused.clone();
    let click = self.pending_click.clone();
    self.evaluate_javascript(script, move |value| match value {
      Ok(JSValue::String(at)) => {
        let mut at = at.split(',').filter_map(|v| v.parse().ok());
        if let (Some(x), Some(y)) = (at.next(), at.next()) {
          click.set(Some(DevicePoint::new(x, y)));
        }
      }
      value => result.set(Some(matches!(value, Ok(JSValue::Boolean(true))))),
    });
    self.nudge_frame();
    focused
  }

  /// Clear all link hint badges from DOM.
  pub fn clear_link_hints(&self) {
    *self.pending_link_hints.borrow_mut() = None;
    self.evaluate_javascript(
            r#"
            (() => {
              document.querySelectorAll('.__sergho_hint_badge').forEach(e => e.remove());
              delete window.__sergho_hints;
              window.requestAnimationFrame(() => {});
            })()
            "#,
            |_| {},
        );
    self.nudge_frame();
  }
}

/// Reverse the order of the rows in place: GL returns the bottom row first.
fn flip_rows(pixels: &mut [u8], stride: usize) {
  if stride == 0 {
    return;
  }
  let half = pixels.len() / stride / 2 * stride;
  let (top, rest) = pixels.split_at_mut(half);
  for (a, b) in top
    .chunks_exact_mut(stride)
    .zip(rest.chunks_exact_mut(stride).rev())
  {
    a.swap_with_slice(b);
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use std::time::Duration;

  #[test]
  fn test_flip_rows() {
    let mut odd = [1, 1, 2, 2, 3, 3];
    flip_rows(&mut odd, 2);
    assert_eq!(odd, [3, 3, 2, 2, 1, 1]);
    let mut even = [1, 1, 2, 2];
    flip_rows(&mut even, 2);
    assert_eq!(even, [2, 2, 1, 1]);
    flip_rows(&mut [], 0);
  }

  #[test]
  fn test_clipboard_needs_the_user() {
    let c = Clipboard::default();
    c.copy("sneaky".to_string());
    assert_eq!(c.copied.take(), None, "no key or click came first");
    assert_eq!(c.take_paste(), None, "nor a paste");

    c.user_input.set(Some(Instant::now()));
    c.copy("wanted".to_string());
    assert_eq!(c.copied.take().as_deref(), Some("wanted"));

    c.paste_key.set(Some(Instant::now()));
    assert_eq!(c.take_paste().as_deref(), Some("wanted"));
    assert_eq!(c.take_paste(), None, "one read for each paste");
    let paste = ("from the terminal".to_string(), Instant::now());
    c.terminal_paste.replace(Some(paste));
    assert_eq!(c.take_paste().as_deref(), Some("from the terminal"));

    c.in_password.set(true);
    c.copy("hunter2".to_string());
    assert_eq!(c.copied.take(), None);
    assert_eq!(*c.text.borrow(), "wanted");
    c.in_password.set(false);

    if let Some(old) = Instant::now().checked_sub(CLIPBOARD_WINDOW) {
      c.user_input.set(Some(old));
      c.paste_key.set(Some(old));
      c.copy("late".to_string());
      assert_eq!((c.copied.take(), c.take_paste()), (None, None));
    }
  }

  #[test]
  fn test_wake_ends_the_next_wait_only() {
    let waker = Waker::new().unwrap();
    let readable = |w: &Waker| {
      let mut fd = libc::pollfd {
        fd: w.0.rx.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
      };
      // SAFETY: fd is one valid pollfd.
      unsafe { libc::poll(&mut fd, 1, 0) == 1 }
    };
    assert!(readable(&waker), "the first wait must not sleep");
    waker.reset();
    assert!(!readable(&waker));
    let other = waker.clone();
    std::thread::spawn(move || (0..1000).for_each(|_| other.wake()))
      .join()
      .unwrap();
    assert!(readable(&waker));
    waker.reset();
    assert!(!readable(&waker), "one reset clears any number of wakes");
  }

  /// Pump until the page has given `n` answers; returns the last one.
  fn visual_reply(host: &mut ServoHost, n: usize) -> VisualReply {
    let start = Instant::now();
    let mut replies = Vec::new();
    while replies.len() < n {
      host.pump();
      replies.append(&mut host.take_visual_replies());
      assert!(start.elapsed() < Duration::from_secs(10), "no answer");
      std::thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(replies.len(), n);
    replies.pop().unwrap()
  }

  fn check_visual_mode(host: &mut ServoHost) {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
      .join("tests/fixtures/visual.html");
    host.load(Url::from_file_path(path).unwrap());
    let start = Instant::now();
    while host.title().as_deref() != Some("SERGHO-VISUAL-READY")
      || host.load_status() != LoadStatus::Complete
    {
      host.pump();
      std::thread::sleep(Duration::from_millis(5));
      assert!(start.elapsed() < Duration::from_secs(10), "loading");
    }
    let state = |host: &mut ServoHost, n| match visual_reply(host, n) {
      VisualReply::State(s) => (s.anchor, s.cursor, s.count, s.preview),
      other => panic!("{other:?}"),
    };
    let text = |host: &mut ServoHost| match visual_reply(host, 1) {
      VisualReply::Yanked(text) => text,
      other => panic!("{other:?}"),
    };

    host.visual_enter();
    let entered = state(host, 1);
    let count = entered.2;
    assert_eq!(entered, (0, 0, 14, "Heading one".to_string()));
    host.visual_move(1);
    host.visual_move(1);
    let second = state(host, 2);
    assert_eq!((second.0, second.1), (0, 2));
    assert_eq!(second.3, "Second paragraph.");
    host.visual_yank();
    assert_eq!(
      text(host),
      "Heading one\nFirst paragraph with bold text.\nSecond paragraph."
    );

    // Backwards from the end, over every kind of block
    host.visual_enter();
    state(host, 1);
    host.visual_jump(true);
    assert_eq!(state(host, 1).1, count - 1);
    host.visual_swap();
    let swapped = state(host, 1);
    assert_eq!((swapped.0, swapped.1), (count - 1, 0));
    host.visual_move(3);
    assert_eq!(state(host, 1).3, "loose text");
    host.visual_yank();
    assert_eq!(
      text(host),
      "loose text\ninside\ntail\nItem\nline one\nline two\nafter a gap\n\
       fn main() {\n  code();\n}\nA1\tB1\nA2\tB2"
    );

    // Nothing is left behind, and the page has to be entered again.
    host.visual_move(1);
    assert_eq!(visual_reply(host, 1), VisualReply::Nothing);
    host.visual_enter();
    state(host, 1);
    host.visual_exit();
    host.visual_yank();
    assert_eq!(visual_reply(host, 1), VisualReply::Nothing);
  }

  #[test]
  fn test_servo_handled_status_on_input_vs_body() {
    let size = PhysicalSize::new(800, 600);
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
      .join("tests/fixtures/test_input.html");
    let url = format!("file://{}", path.display());
    let mut host = ServoHost::new(&url, size).expect("ServoHost::new");

    // Pump until page completes loading
    let start = Instant::now();
    while host.load_status() != LoadStatus::Complete {
      host.pump();
      std::thread::sleep(Duration::from_millis(5));
      if start.elapsed() > Duration::from_secs(10) {
        panic!("Timeout loading test page");
      }
    }
    for _ in 0..10 {
      host.pump();
      std::thread::sleep(Duration::from_millis(10));
    }

    let _ = host.take_handled();

    // 1. Send 'j' key press with focus on body
    let event_id1 = host.send_key_event(
      KeyState::Down,
      Key::Character("j".into()),
      Code::KeyJ,
      Modifiers::empty(),
      false,
    );
    for _ in 0..10 {
      host.pump();
      std::thread::sleep(Duration::from_millis(5));
    }
    let handled1 = host.take_handled();
    let handled1: Vec<_> =
      handled1.into_iter().map(|(id, r)| (id, r.bits())).collect();
    eprintln!("BODY 'j' handled: {handled1:?}, event_id={event_id1:?}");

    // 2. Focus the input field via javascript
    eprintln!("BEFORE FOCUS: has_input_focus={}", host.has_input_focus());
    host.evaluate_javascript(
      "document.getElementById('text-input').focus()",
      |_| {},
    );
    for _ in 0..10 {
      host.pump();
      std::thread::sleep(Duration::from_millis(10));
    }
    eprintln!("AFTER FOCUS: has_input_focus={}", host.has_input_focus());
    let _ = host.take_handled();

    // 3. Send 'j' key press into focused input
    let event_id2 = host.send_key_event(
      KeyState::Down,
      Key::Character("j".into()),
      Code::KeyJ,
      Modifiers::empty(),
      false,
    );
    for _ in 0..10 {
      host.pump();
      std::thread::sleep(Duration::from_millis(5));
    }
    let handled2 = host.take_handled();
    let handled2: Vec<_> =
      handled2.into_iter().map(|(id, r)| (id, r.bits())).collect();
    eprintln!("INPUT 'j' handled: {handled2:?}, event_id={event_id2:?}");

    // 4. Send Backspace into focused input
    let event_id3 = host.send_key_event(
      KeyState::Down,
      Key::Named(servo::NamedKey::Backspace),
      Code::Backspace,
      Modifiers::empty(),
      false,
    );
    for _ in 0..10 {
      host.pump();
      std::thread::sleep(Duration::from_millis(5));
    }
    let handled3 = host.take_handled();
    let handled3: Vec<_> =
      handled3.into_iter().map(|(id, r)| (id, r.bits())).collect();
    eprintln!("INPUT Backspace handled: {handled3:?}, event_id={event_id3:?}");

    // 5. Navigate to test_events.html and verify keydown and keyup for various
    //    keys
    let events_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
      .join("tests/fixtures/test_events.html");
    let events_url =
      url::Url::parse(&format!("file://{}", events_path.display())).unwrap();
    host.load(events_url);

    let start = Instant::now();
    while host.load_status() != LoadStatus::Complete {
      host.pump();
      std::thread::sleep(Duration::from_millis(5));
      if start.elapsed() > Duration::from_secs(10) {
        panic!("Timeout loading test_events page");
      }
    }
    for _ in 0..10 {
      host.pump();
      std::thread::sleep(Duration::from_millis(10));
    }

    let keys_to_test = [
      (Key::Character("a".into()), Code::KeyA, Modifiers::empty()),
      (
        Key::Named(servo::NamedKey::Enter),
        Code::Enter,
        Modifiers::empty(),
      ),
      (
        Key::Named(servo::NamedKey::Tab),
        Code::Tab,
        Modifiers::empty(),
      ),
      (
        Key::Named(servo::NamedKey::Backspace),
        Code::Backspace,
        Modifiers::empty(),
      ),
      (
        Key::Named(servo::NamedKey::Shift),
        Code::ShiftLeft,
        Modifiers::SHIFT,
      ),
    ];

    for (key, code, mods) in keys_to_test {
      // Key Down
      host.send_key_event(KeyState::Down, key.clone(), code, mods, false);
      for _ in 0..5 {
        host.pump();
        std::thread::sleep(Duration::from_millis(5));
      }
      // Key Up
      host.send_key_event(KeyState::Up, key, code, mods, false);
      for _ in 0..5 {
        host.pump();
        std::thread::sleep(Duration::from_millis(5));
      }
    }

    let log_content = std::rc::Rc::new(std::cell::RefCell::new(String::new()));
    let log_clone = log_content.clone();
    host.evaluate_javascript(
      "document.getElementById('log').innerText",
      move |val| {
        if let Ok(JSValue::String(s)) = val {
          *log_clone.borrow_mut() = s;
        }
      },
    );
    for _ in 0..10 {
      host.pump();
      std::thread::sleep(Duration::from_millis(10));
    }

    let logged = log_content.borrow().clone();
    eprintln!("Recorded events:\n{logged}");

    assert!(logged.contains("DOWN: key='a'"), "Missing DOWN for 'a'");
    assert!(logged.contains("UP: key='a'"), "Missing UP for 'a'");
    assert!(
      logged.contains("DOWN: key='Enter'"),
      "Missing DOWN for Enter"
    );
    assert!(logged.contains("UP: key='Enter'"), "Missing UP for Enter");
    assert!(logged.contains("DOWN: key='Tab'"), "Missing DOWN for Tab");
    assert!(logged.contains("UP: key='Tab'"), "Missing UP for Tab");
    assert!(
      logged.contains("DOWN: key='Backspace'"),
      "Missing DOWN for Backspace"
    );
    assert!(
      logged.contains("UP: key='Backspace'"),
      "Missing UP for Backspace"
    );
    assert!(
      logged.contains("DOWN: key='Shift'"),
      "Missing DOWN for Shift"
    );
    assert!(logged.contains("UP: key='Shift'"), "Missing UP for Shift");

    // 6. Test Vimium link hints on test_input.html
    let input_url =
      url::Url::parse(&format!("file://{}", path.display())).unwrap();
    host.load(input_url);
    let start = Instant::now();
    while host.load_status() != LoadStatus::Complete {
      host.pump();
      std::thread::sleep(Duration::from_millis(5));
      if start.elapsed() > Duration::from_secs(10) {
        panic!("Timeout reloading test_input page");
      }
    }
    for _ in 0..10 {
      host.pump();
      std::thread::sleep(Duration::from_millis(10));
    }

    host.request_link_hints();
    let mut hints = Vec::new();
    let hint_start = Instant::now();
    while hint_start.elapsed() < Duration::from_secs(3) {
      host.pump();
      if let Some(h) = host.take_link_hints() {
        hints = h;
        break;
      }
      std::thread::sleep(Duration::from_millis(5));
    }
    eprintln!("Generated link hints: {hints:?}");
    assert!(!hints.is_empty(), "Link hints should not be empty");

    // Activate the first hint (which targets the text input)
    let first_hint = hints[0].clone();
    host.activate_link_hint(&first_hint);
    for _ in 0..10 {
      host.pump();
      std::thread::sleep(Duration::from_millis(10));
    }
    eprintln!(
      "AFTER ACTIVATE HINT: has_input_focus={}",
      host.has_input_focus()
    );
    assert!(
      host.has_input_focus(),
      "Activating input hint should focus the input"
    );

    // One Servo per process, so this shares ours.
    check_visual_mode(&mut host);
  }
}
