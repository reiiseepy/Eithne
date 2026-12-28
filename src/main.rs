// GUI subsystem: without this, Windows allocates a separate console
// window (hosted by Windows Terminal) for eithne.exe on every launch,
#![windows_subsystem = "windows"]
mod layered;
mod pty;
mod renderer;
mod shell;
mod terminal;

use std::sync::Arc;
use std::thread;
use std::time::Instant;

use arboard::Clipboard;
use winit::application::ApplicationHandler;
use winit::dpi::LogicalSize;
use winit::event::{ElementState, KeyEvent, MouseButton, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::keyboard::{Key, ModifiersState, NamedKey};
use winit::platform::windows::{BackdropType, CornerPreference, WindowAttributesExtWindows};
use winit::window::{CursorIcon, ResizeDirection, Window, WindowAttributes, WindowId};

use pty::{ConPty, default_shell};
use renderer::{
    ChromeButton, Renderer, TabHit, chrome_button_at, header_height, is_title_drag_zone, tab_hit,
};
use terminal::{Selection, Terminal};

#[derive(Debug)]
enum UserEvent {
    PtyOutput(u64, Vec<u8>),
    PtyExited(u64),
}

/// One terminal tab: its own shell process + terminal state.
struct Tab {
    id: u64,
    label: String,
    term: Terminal,
    pty: ConPty,
}

struct AppState {
    window: Arc<Window>,
    renderer: Renderer,
    tabs: Vec<Tab>,
    active: usize,
    next_tab_id: u64,
    clipboard: Option<Clipboard>,
    modifiers: ModifiersState,
    cursor_pos: (f32, f32),
    in_header: bool,
    selecting: bool,
    last_title_click: Option<Instant>,
}

impl AppState {
    fn active_tab(&self) -> &Tab {
        &self.tabs[self.active]
    }
    fn active_tab_mut(&mut self) -> &mut Tab {
        &mut self.tabs[self.active]
    }
}

struct App {
    proxy: EventLoopProxy<UserEvent>,
    state: Option<AppState>,
}

impl App {
    fn new(proxy: EventLoopProxy<UserEvent>) -> Self {
        Self { proxy, state: None }
    }
}

impl ApplicationHandler<UserEvent> for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.state.is_some() {
            return;
        }

        // Borderless rounded Winter window (DWM handles 8px corner rounding
        // and native drop shadow on Win11; renderer draws the seamless
        // Winter mesh edge-to-edge with frosted tabs and caption icons).
        let attrs = WindowAttributes::default()
            .with_title("Eithne")
            .with_inner_size(LogicalSize::new(1120.0, 740.0))
            .with_decorations(false)
            .with_transparent(false)
            .with_system_backdrop(BackdropType::None)
            .with_corner_preference(CornerPreference::Round)
            .with_window_icon(load_window_icon());

        let window = Arc::new(
            event_loop
                .create_window(attrs)
                .expect("Failed to create window"),
        );

        let renderer = Renderer::new(window.clone()).expect("Failed to initialize wgpu renderer");
        let size = window.inner_size();
        let (cols, rows) = renderer.grid_dimensions(size.width, size.height);

        let first = spawn_tab(&self.proxy, 1, cols, rows, "eithne".to_string());

        self.state = Some(AppState {
            window,
            renderer,
            tabs: vec![first],
            active: 0,
            next_tab_id: 2,
            clipboard: Clipboard::new().ok(),
            modifiers: ModifiersState::empty(),
            cursor_pos: (0.0, 0.0),
            in_header: false,
            selecting: false,
            last_title_click: None,
        });
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: UserEvent) {
        let Some(state) = self.state.as_mut() else {
            return;
        };

        match event {
            UserEvent::PtyOutput(id, bytes) => {
                let Some(idx) = state.tabs.iter().position(|t| t.id == id) else {
                    return;
                };
                let (responses, title, title_dirty) = {
                    let tab = &mut state.tabs[idx];
                    tab.term.process_bytes(&bytes);
                    (
                        std::mem::take(&mut tab.term.pending_responses),
                        tab.term.title.clone(),
                        tab.term.title_dirty,
                    )
                };
                for resp in &responses {
                    state.tabs[idx].pty.write_all(resp);
                }
                if title_dirty {
                    state.tabs[idx].term.title_dirty = false;
                    if !title.is_empty() {
                        state.tabs[idx].label = title.clone();
                        if idx == state.active {
                            state.window.set_title(&title);
                        }
                    }
                }
                state.window.request_redraw();
            }
            UserEvent::PtyExited(id) => {
                // If the tab is already gone, we closed it ourselves from the
                // UI and this is just its termination notice — ignore it.
                if let Some(idx) = state.tabs.iter().position(|t| t.id == id) {
                    if state.tabs.len() <= 1 {
                        event_loop.exit();
                    } else {
                        close_tab(state, idx);
                    }
                }
            }
        }
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        _window_id: WindowId,
        event: WindowEvent,
    ) {
        let Some(state) = self.state.as_mut() else {
            return;
        };

        match event {
            WindowEvent::CloseRequested => {
                event_loop.exit();
            }
            WindowEvent::ScaleFactorChanged { scale_factor, .. } => {
                state.renderer.set_scale(scale_factor as f32);
                let size = state.window.inner_size();
                if size.width > 0 && size.height > 0 {
                    let (cols, rows) = state.renderer.grid_dimensions(size.width, size.height);
                    for tab in state.tabs.iter_mut() {
                        if cols as usize != tab.term.cols || rows as usize != tab.term.rows {
                            tab.term.resize(cols as usize, rows as usize);
                            tab.pty.resize(cols, rows);
                        }
                    }
                }
                state.window.request_redraw();
            }
            WindowEvent::Resized(new_size) => {
                if new_size.width > 0 && new_size.height > 0 {
                    state.renderer.resize(new_size.width, new_size.height);
                    let (cols, rows) = state
                        .renderer
                        .grid_dimensions(new_size.width, new_size.height);
                    for tab in state.tabs.iter_mut() {
                        if cols as usize != tab.term.cols || rows as usize != tab.term.rows {
                            tab.term.resize(cols as usize, rows as usize);
                            tab.pty.resize(cols, rows);
                        }
                    }
                    state.window.request_redraw();
                }
            }
            WindowEvent::RedrawRequested => {
                let labels: Vec<String> = state.tabs.iter().map(|t| t.label.clone()).collect();
                let active = state.active;
                state.renderer.render(
                    &state.tabs[active].term,
                    state.cursor_pos.into(),
                    state.window.is_maximized(),
                    &labels,
                    active,
                );
            }
            WindowEvent::ModifiersChanged(new_mods) => {
                state.modifiers = new_mods.state();
            }
            WindowEvent::KeyboardInput { event, .. } => {
                if event.state == ElementState::Pressed {
                    match tab_shortcut(&self.proxy, state, &event) {
                        TabAction::Exit => event_loop.exit(),
                        TabAction::Handled => {}
                        TabAction::None => handle_key_input(state, &event),
                    }
                }
            }
            WindowEvent::CursorMoved { position, .. } => {
                state.cursor_pos = (position.x as f32, position.y as f32);
                state
                    .window
                    .set_cursor(chrome_cursor(state, position.x as f32, position.y as f32));
                // Redraw while hovering in the header (tabs, +, caption buttons)
                // or once when leaving so hover highlights clear cleanly.
                let now_in_header = position.y as f32 <= header_height(state.renderer.scale);
                if now_in_header || state.in_header {
                    state.window.request_redraw();
                }
                state.in_header = now_in_header;
                if state.selecting {
                    let (cols, rows) = (
                        state.active_tab().term.cols,
                        state.active_tab().term.rows,
                    );
                    let cell = state.renderer.pixel_to_cell(
                        state.cursor_pos.0,
                        state.cursor_pos.1,
                        cols,
                        rows,
                    );
                    if let Some(sel) = state.active_tab_mut().term.selection.as_mut() {
                        sel.end = cell;
                    }
                    state.window.request_redraw();
                }
            }
            WindowEvent::MouseInput {
                state: btn_state,
                button,
                ..
            } => match button {
                MouseButton::Left => match btn_state {
                    ElementState::Pressed => {
                        // Borderless chrome first: caption buttons, then
                        // resize edges, then header drag / double-click.
                        let (x, y) = state.cursor_pos;
                        let size = state.window.inner_size();
                        let (w, h) = (size.width as f32, size.height as f32);
                        let maximized = state.window.is_maximized();
                        let scale = state.renderer.scale;
                        if let Some(button) = chrome_button_at(w, maximized, scale, x, y) {
                            match button {
                                ChromeButton::Close => event_loop.exit(),
                                ChromeButton::Minimize => state.window.set_minimized(true),
                                ChromeButton::ToggleMaximize => {
                                    state.window.set_maximized(!maximized);
                                }
                            }
                            return;
                        }
                        if let Some(dir) = resize_direction_at(w, h, x, y) {
                            let _ = state.window.drag_resize_window(dir);
                            return;
                        }
                        if let Some(hit) = tab_hit(w, maximized, scale, state.tabs.len(), x, y) {
                            match hit {
                                TabHit::Tab(i) => {
                                    state.active = i;
                                    state.selecting = false;
                                }
                                TabHit::Close(i) => {
                                    if close_tab(state, i) {
                                        event_loop.exit();
                                    }
                                }
                                TabHit::New => open_tab(&self.proxy, state),
                            }
                            state.window.request_redraw();
                            return;
                        }
                        if is_title_drag_zone(w, maximized, scale, x, y) {
                            let now = Instant::now();
                            let double_click = state
                                .last_title_click
                                .is_some_and(|t| now.duration_since(t).as_millis() < 450);
                            if double_click {
                                state.last_title_click = None;
                                state.window.set_maximized(!maximized);
                            } else {
                                state.last_title_click = Some(now);
                                let _ = state.window.drag_window();
                            }
                            return;
                        }

                        let (cols, rows) = (
                            state.active_tab().term.cols,
                            state.active_tab().term.rows,
                        );
                        let cell = state.renderer.pixel_to_cell(
                            state.cursor_pos.0,
                            state.cursor_pos.1,
                            cols,
                            rows,
                        );
                        state.active_tab_mut().term.selection = Some(Selection {
                            start: cell,
                            end: cell,
                        });
                        state.selecting = true;
                        state.window.request_redraw();
                    }
                    ElementState::Released => {
                        state.selecting = false;
                        let single_click = state
                            .active_tab()
                            .term
                            .selection
                            .is_some_and(|sel| sel.start == sel.end);
                        if single_click {
                            state.active_tab_mut().term.selection = None;
                            state.window.request_redraw();
                        }
                    }
                },
                MouseButton::Right if btn_state == ElementState::Pressed => {
                    if state.active_tab().term.selection.is_some() {
                        copy_selection(state);
                    } else {
                        paste_clipboard(state);
                    }
                }
                _ => {}
            },
            WindowEvent::MouseWheel { delta, .. } => {
                let lines = match delta {
                    MouseScrollDelta::LineDelta(_, y) => (y * 3.0).round() as isize,
                    MouseScrollDelta::PixelDelta(pos) => {
                        (pos.y as f32 / state.renderer.cell_h).round() as isize
                    }
                };
                if lines != 0 {
                    state.active_tab_mut().term.scroll_view(lines);
                    state.window.request_redraw();
                }
            }
            _ => {}
        }
    }
}

fn spawn_tab(
    proxy: &EventLoopProxy<UserEvent>,
    id: u64,
    cols: u16,
    rows: u16,
    label: String,
) -> Tab {
    let (pty, mut reader) =
        ConPty::spawn(&default_shell(), cols, rows).expect("Failed to spawn ConPTY shell");
    let proxy = proxy.clone();
    thread::spawn(move || {
        let mut buf = [0u8; 16384];
        loop {
            match reader.read(&mut buf) {
                Ok(0) | Err(_) => {
                    let _ = proxy.send_event(UserEvent::PtyExited(id));
                    break;
                }
                Ok(n) => {
                    if proxy
                        .send_event(UserEvent::PtyOutput(id, buf[..n].to_vec()))
                        .is_err()
                    {
                        break;
                    }
                }
            }
        }
    });
    Tab {
        id,
        label,
        term: Terminal::new(cols as usize, rows as usize),
        pty,
    }
}

fn open_tab(proxy: &EventLoopProxy<UserEvent>, state: &mut AppState) {
    let size = state.window.inner_size();
    let (cols, rows) = state.renderer.grid_dimensions(size.width, size.height);
    let id = state.next_tab_id;
    state.next_tab_id += 1;
    let tab = spawn_tab(proxy, id, cols, rows, "eithne".to_string());
    state.tabs.push(tab);
    state.active = state.tabs.len() - 1;
    state.selecting = false;
    state.window.request_redraw();
}

/// Remove a tab. Returns true when that was the last tab (app should exit).
fn close_tab(state: &mut AppState, idx: usize) -> bool {
    if idx >= state.tabs.len() {
        return false;
    }
    state.tabs.remove(idx);
    if state.tabs.is_empty() {
        return true;
    }
    if state.active >= state.tabs.len() {
        state.active = state.tabs.len() - 1;
    } else if idx < state.active {
        state.active -= 1;
    }
    state.selecting = false;
    state.window.request_redraw();
    false
}

enum TabAction {
    None,
    Handled,
    Exit,
}

fn tab_shortcut(
    proxy: &EventLoopProxy<UserEvent>,
    state: &mut AppState,
    event: &KeyEvent,
) -> TabAction {
    if !state.modifiers.control_key() {
        return TabAction::None;
    }
    match &event.logical_key {
        Key::Character(c) if c.eq_ignore_ascii_case("t") => {
            open_tab(proxy, state);
            TabAction::Handled
        }
        Key::Character(c) if c.eq_ignore_ascii_case("w") => {
            if close_tab(state, state.active) {
                TabAction::Exit
            } else {
                TabAction::Handled
            }
        }
        Key::Named(NamedKey::Tab) => {
            let n = state.tabs.len();
            if n > 1 {
                state.active = if state.modifiers.shift_key() {
                    (state.active + n - 1) % n
                } else {
                    (state.active + 1) % n
                };
                state.selecting = false;
                state.window.request_redraw();
            }
            TabAction::Handled
        }
        _ => TabAction::None,
    }
}

fn copy_selection(state: &mut AppState) {
    if let Some(text) = state.active_tab().term.selected_text()
        && let Some(cb) = state.clipboard.as_mut() {
            let _ = cb.set_text(text);
        }
    state.active_tab_mut().term.selection = None;
    state.window.request_redraw();
}

fn paste_clipboard(state: &mut AppState) {
    let Some(cb) = state.clipboard.as_mut() else {
        return;
    };
    let Ok(text) = cb.get_text() else {
        return;
    };
    if text.is_empty() {
        return;
    }

    // Normalize CRLF -> CR for ConPTY input
    let normalized = text.replace("\r\n", "\r").replace('\n', "\r");
    if state.active_tab().term.bracketed_paste {
        state.active_tab().pty.write_all(b"\x1b[200~");
        state.active_tab().pty.write_all(normalized.as_bytes());
        state.active_tab().pty.write_all(b"\x1b[201~");
    } else {
        state.active_tab().pty.write_all(normalized.as_bytes());
    }
}

fn handle_key_input(state: &mut AppState, event: &KeyEvent) {
    let ctrl = state.modifiers.control_key();
    let shift = state.modifiers.shift_key();
    let alt = state.modifiers.alt_key();

    // Clipboard shortcuts
    if ctrl
        && let Key::Character(c) = &event.logical_key {
            let ch = c.as_str();
            if shift && ch.eq_ignore_ascii_case("c") {
                copy_selection(state);
                return;
            }
            if shift && ch.eq_ignore_ascii_case("v") {
                paste_clipboard(state);
                return;
            }
            if !shift && ch.eq_ignore_ascii_case("c") && state.active_tab().term.selection.is_some() {
                copy_selection(state);
                return;
            }
            if !shift && ch.eq_ignore_ascii_case("v") {
                paste_clipboard(state);
                return;
            }
        }

    let bytes = encode_key(event, ctrl, shift, alt, state.active_tab().term.app_cursor_keys);
    if !bytes.is_empty() {
        if state.active_tab().term.scroll_offset > 0 {
            state.active_tab_mut().term.scroll_offset = 0;
            state.window.request_redraw();
        }
        if state.active_tab().term.selection.is_some() {
            state.active_tab_mut().term.selection = None;
            state.window.request_redraw();
        }
        state.active_tab().pty.write_all(&bytes);
    }
}

fn encode_key(
    event: &KeyEvent,
    ctrl: bool,
    shift: bool,
    alt: bool,
    app_cursor: bool,
) -> Vec<u8> {
    let mut out = Vec::new();

    match &event.logical_key {
        Key::Named(named) => {
            let seq: Option<&[u8]> = match named {
                NamedKey::Enter => Some(b"\r"),
                NamedKey::Backspace => Some(if ctrl { b"\x08" } else { b"\x7f" }),
                NamedKey::Tab => Some(if shift { b"\x1b[Z" } else { b"\t" }),
                NamedKey::Escape => Some(b"\x1b"),
                NamedKey::Space => Some(if ctrl { b"\x00" } else { b" " }),
                NamedKey::ArrowUp => Some(if app_cursor { b"\x1bOA" } else { b"\x1b[A" }),
                NamedKey::ArrowDown => Some(if app_cursor { b"\x1bOB" } else { b"\x1b[B" }),
                NamedKey::ArrowRight => Some(if app_cursor { b"\x1bOC" } else { b"\x1b[C" }),
                NamedKey::ArrowLeft => Some(if app_cursor { b"\x1bOD" } else { b"\x1b[D" }),
                NamedKey::Home => Some(if app_cursor { b"\x1bOH" } else { b"\x1b[H" }),
                NamedKey::End => Some(if app_cursor { b"\x1bOF" } else { b"\x1b[F" }),
                NamedKey::Insert => Some(b"\x1b[2~"),
                NamedKey::Delete => Some(b"\x1b[3~"),
                NamedKey::PageUp => Some(b"\x1b[5~"),
                NamedKey::PageDown => Some(b"\x1b[6~"),
                NamedKey::F1 => Some(b"\x1bOP"),
                NamedKey::F2 => Some(b"\x1bOQ"),
                NamedKey::F3 => Some(b"\x1bOR"),
                NamedKey::F4 => Some(b"\x1bOS"),
                NamedKey::F5 => Some(b"\x1b[15~"),
                NamedKey::F6 => Some(b"\x1b[17~"),
                NamedKey::F7 => Some(b"\x1b[18~"),
                NamedKey::F8 => Some(b"\x1b[19~"),
                NamedKey::F9 => Some(b"\x1b[20~"),
                NamedKey::F10 => Some(b"\x1b[21~"),
                NamedKey::F11 => Some(b"\x1b[23~"),
                NamedKey::F12 => Some(b"\x1b[24~"),
                _ => None,
            };
            if let Some(s) = seq {
                if alt {
                    out.push(0x1b);
                }
                out.extend_from_slice(s);
                return out;
            }
        }
        Key::Character(s)
            if ctrl && s.len() == 1 => {
                let b = s.as_bytes()[0];
                let ctrl_byte = match b {
                    b'a'..=b'z' => Some(b - b'a' + 1),
                    b'A'..=b'Z' => Some(b - b'A' + 1),
                    b'[' | b'3' => Some(0x1b),
                    b'\\' | b'4' => Some(0x1c),
                    b']' | b'5' => Some(0x1d),
                    b'^' | b'6' => Some(0x1e),
                    b'_' | b'7' => Some(0x1f),
                    b'@' | b'2' => Some(0x00),
                    _ => None,
                };
                if let Some(cb) = ctrl_byte {
                    if alt {
                        out.push(0x1b);
                    }
                    out.push(cb);
                    return out;
                }
            }
        _ => {}
    }

    if let Some(text) = &event.text {
        let s = text.as_str();
        if !s.is_empty() && !ctrl {
            if alt {
                out.push(0x1b);
            }
            out.extend_from_slice(s.as_bytes());
        }
    }

    out
}

/// Which window edge/corner is under the cursor (frameless resize grips).
fn resize_direction_at(width: f32, height: f32, x: f32, y: f32) -> Option<ResizeDirection> {
    const EDGE: f32 = 10.0;
    const CORNER: f32 = 18.0;
    let north = y <= CORNER;
    let south = y >= height - CORNER;
    let west = x <= CORNER;
    let east = x >= width - CORNER;
    if north && west {
        Some(ResizeDirection::NorthWest)
    } else if north && east {
        Some(ResizeDirection::NorthEast)
    } else if south && west {
        Some(ResizeDirection::SouthWest)
    } else if south && east {
        Some(ResizeDirection::SouthEast)
    } else if y <= EDGE {
        Some(ResizeDirection::North)
    } else if y >= height - EDGE {
        Some(ResizeDirection::South)
    } else if x <= EDGE {
        Some(ResizeDirection::West)
    } else if x >= width - EDGE {
        Some(ResizeDirection::East)
    } else {
        None
    }
}

fn chrome_cursor(state: &AppState, x: f32, y: f32) -> CursorIcon {
    let size = state.window.inner_size();
    let (w, h) = (size.width as f32, size.height as f32);
    let maximized = state.window.is_maximized();
    let scale = state.renderer.scale;
    if chrome_button_at(w, maximized, scale, x, y).is_some() {
        CursorIcon::Pointer
    } else if tab_hit(w, maximized, scale, state.tabs.len(), x, y).is_some() {
        CursorIcon::Pointer
    } else if let Some(dir) = resize_direction_at(w, h, x, y) {
        CursorIcon::from(dir)
    } else if is_title_drag_zone(w, maximized, scale, x, y) {
        CursorIcon::Move
    } else {
        CursorIcon::Text
    }
}

fn load_window_icon() -> Option<winit::window::Icon> {
    let img = image::load_from_memory_with_format(
        include_bytes!("../assets/icon.png"),
        image::ImageFormat::Png,
    )
    .ok()?
    .to_rgba8();
    let (w, h) = img.dimensions();
    winit::window::Icon::from_rgba(img.into_raw(), w, h).ok()
}

fn main() {
    // Portable single-exe mode: Eithne launches itself with
    // `--eithne-shell` as the ConPTY child, so the personalized shell is
    // built into eithne.exe — no Python or script file needed on the
    // target machine. See shell.rs / pty::default_shell.
    if std::env::args().nth(1).as_deref() == Some("--eithne-shell") {
        std::process::exit(shell::run());
    }

    let event_loop = EventLoop::<UserEvent>::with_user_event()
        .build()
        .expect("Failed to create event loop");
    event_loop.set_control_flow(ControlFlow::Wait);

    let proxy = event_loop.create_proxy();
    let mut app = App::new(proxy);
    event_loop.run_app(&mut app).expect("Event loop error");
}
