mod pty;
mod renderer;
mod terminal;

use std::sync::Arc;
use std::thread;

use arboard::Clipboard;
use winit::application::ApplicationHandler;
use winit::dpi::LogicalSize;
use winit::event::{ElementState, KeyEvent, MouseButton, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::keyboard::{Key, ModifiersState, NamedKey};
use winit::window::{Window, WindowAttributes, WindowId};

use pty::{ConPty, default_shell};
use renderer::Renderer;
use terminal::{Selection, Terminal};

#[derive(Debug)]
enum UserEvent {
    PtyOutput(Vec<u8>),
    PtyExited,
}

struct AppState {
    window: Arc<Window>,
    renderer: Renderer,
    term: Terminal,
    pty: ConPty,
    clipboard: Option<Clipboard>,
    modifiers: ModifiersState,
    cursor_pos: (f32, f32),
    selecting: bool,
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

        let attrs = WindowAttributes::default()
            .with_title("Eithne")
            .with_inner_size(LogicalSize::new(1024.0, 640.0));

        let window = Arc::new(
            event_loop
                .create_window(attrs)
                .expect("Failed to create window"),
        );

        let renderer = Renderer::new(window.clone()).expect("Failed to initialize wgpu renderer");
        let size = window.inner_size();
        let (cols, rows) = renderer.grid_dimensions(size.width, size.height);
        let term = Terminal::new(cols as usize, rows as usize);

        let (pty, mut reader) =
            ConPty::spawn(default_shell(), cols, rows).expect("Failed to spawn ConPTY shell");

        let proxy = self.proxy.clone();
        thread::spawn(move || {
            let mut buf = [0u8; 16384];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) | Err(_) => {
                        let _ = proxy.send_event(UserEvent::PtyExited);
                        break;
                    }
                    Ok(n) => {
                        if proxy.send_event(UserEvent::PtyOutput(buf[..n].to_vec())).is_err() {
                            break;
                        }
                    }
                }
            }
        });

        self.state = Some(AppState {
            window,
            renderer,
            term,
            pty,
            clipboard: Clipboard::new().ok(),
            modifiers: ModifiersState::empty(),
            cursor_pos: (0.0, 0.0),
            selecting: false,
        });
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: UserEvent) {
        let Some(state) = self.state.as_mut() else {
            return;
        };

        match event {
            UserEvent::PtyOutput(bytes) => {
                state.term.process_bytes(&bytes);
                for resp in state.term.pending_responses.drain(..) {
                    state.pty.write_all(&resp);
                }
                if state.term.title_dirty {
                    if !state.term.title.is_empty() {
                        state.window.set_title(&state.term.title);
                    }
                    state.term.title_dirty = false;
                }
                state.window.request_redraw();
            }
            UserEvent::PtyExited => {
                event_loop.exit();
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
            WindowEvent::Resized(new_size) => {
                if new_size.width > 0 && new_size.height > 0 {
                    state.renderer.resize(new_size.width, new_size.height);
                    let (cols, rows) = state
                        .renderer
                        .grid_dimensions(new_size.width, new_size.height);
                    if cols as usize != state.term.cols || rows as usize != state.term.rows {
                        state.term.resize(cols as usize, rows as usize);
                        state.pty.resize(cols, rows);
                    }
                    state.window.request_redraw();
                }
            }
            WindowEvent::RedrawRequested => {
                state.renderer.render(&state.term);
            }
            WindowEvent::ModifiersChanged(new_mods) => {
                state.modifiers = new_mods.state();
            }
            WindowEvent::KeyboardInput { event, .. } => {
                if event.state == ElementState::Pressed {
                    handle_key_input(state, &event);
                }
            }
            WindowEvent::CursorMoved { position, .. } => {
                state.cursor_pos = (position.x as f32, position.y as f32);
                if state.selecting {
                    let cell = state.renderer.pixel_to_cell(
                        state.cursor_pos.0,
                        state.cursor_pos.1,
                        state.term.cols,
                        state.term.rows,
                    );
                    if let Some(sel) = state.term.selection.as_mut() {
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
                        let cell = state.renderer.pixel_to_cell(
                            state.cursor_pos.0,
                            state.cursor_pos.1,
                            state.term.cols,
                            state.term.rows,
                        );
                        state.term.selection = Some(Selection {
                            start: cell,
                            end: cell,
                        });
                        state.selecting = true;
                        state.window.request_redraw();
                    }
                    ElementState::Released => {
                        state.selecting = false;
                        if let Some(sel) = state.term.selection {
                            if sel.start == sel.end {
                                state.term.selection = None;
                                state.window.request_redraw();
                            }
                        }
                    }
                },
                MouseButton::Right if btn_state == ElementState::Pressed => {
                    if state.term.selection.is_some() {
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
                    state.term.scroll_view(lines);
                    state.window.request_redraw();
                }
            }
            _ => {}
        }
    }
}

fn copy_selection(state: &mut AppState) {
    if let Some(text) = state.term.selected_text() {
        if let Some(cb) = state.clipboard.as_mut() {
            let _ = cb.set_text(text);
        }
    }
    state.term.selection = None;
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
    if state.term.bracketed_paste {
        state.pty.write_all(b"\x1b[200~");
        state.pty.write_all(normalized.as_bytes());
        state.pty.write_all(b"\x1b[201~");
    } else {
        state.pty.write_all(normalized.as_bytes());
    }
}

fn handle_key_input(state: &mut AppState, event: &KeyEvent) {
    let ctrl = state.modifiers.control_key();
    let shift = state.modifiers.shift_key();
    let alt = state.modifiers.alt_key();

    // Clipboard shortcuts
    if ctrl {
        if let Key::Character(c) = &event.logical_key {
            let ch = c.as_str();
            if shift && ch.eq_ignore_ascii_case("c") {
                copy_selection(state);
                return;
            }
            if shift && ch.eq_ignore_ascii_case("v") {
                paste_clipboard(state);
                return;
            }
            if !shift && ch.eq_ignore_ascii_case("c") && state.term.selection.is_some() {
                copy_selection(state);
                return;
            }
            if !shift && ch.eq_ignore_ascii_case("v") {
                paste_clipboard(state);
                return;
            }
        }
    }

    let bytes = encode_key(event, ctrl, shift, alt, state.term.app_cursor_keys);
    if !bytes.is_empty() {
        if state.term.scroll_offset > 0 {
            state.term.scroll_offset = 0;
            state.window.request_redraw();
        }
        if state.term.selection.is_some() {
            state.term.selection = None;
            state.window.request_redraw();
        }
        state.pty.write_all(&bytes);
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
        Key::Character(s) => {
            if ctrl && s.len() == 1 {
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

fn main() {
    let event_loop = EventLoop::<UserEvent>::with_user_event()
        .build()
        .expect("Failed to create event loop");
    event_loop.set_control_flow(ControlFlow::Wait);

    let proxy = event_loop.create_proxy();
    let mut app = App::new(proxy);
    event_loop.run_app(&mut app).expect("Event loop error");
}
