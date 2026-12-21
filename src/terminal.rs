use std::collections::VecDeque;
use vte::{Params, Perform};

const MAX_SCROLLBACK: usize = 5000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Color {
    DefaultFg,
    DefaultBg,
    Indexed(u8),
    Rgb(u8, u8, u8),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CellAttrs {
    pub fg: Color,
    pub bg: Color,
    pub bold: bool,
    pub dim: bool,
    pub inverse: bool,
    pub underline: bool,
}

impl Default for CellAttrs {
    fn default() -> Self {
        Self {
            fg: Color::DefaultFg,
            bg: Color::DefaultBg,
            bold: false,
            dim: false,
            inverse: false,
            underline: false,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Cell {
    pub ch: char,
    pub attrs: CellAttrs,
}

impl Default for Cell {
    fn default() -> Self {
        Self {
            ch: ' ',
            attrs: CellAttrs::default(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Selection {
    pub start: (usize, usize), // (col, visible_row)
    pub end: (usize, usize),   // (col, visible_row)
}

impl Selection {
    pub fn normalized(&self) -> ((usize, usize), (usize, usize)) {
        let (sc, sr) = self.start;
        let (ec, er) = self.end;
        if sr < er || (sr == er && sc <= ec) {
            ((sc, sr), (ec, er))
        } else {
            ((ec, er), (sc, sr))
        }
    }

    pub fn contains(&self, col: usize, row: usize) -> bool {
        let ((sc, sr), (ec, er)) = self.normalized();
        if row < sr || row > er {
            return false;
        }
        if sr == er {
            col >= sc && col <= ec
        } else if row == sr {
            col >= sc
        } else if row == er {
            col <= ec
        } else {
            true
        }
    }
}

struct AltScreenBackup {
    grid: Vec<Vec<Cell>>,
    cursor_x: usize,
    cursor_y: usize,
    wrap_pending: bool,
    attrs: CellAttrs,
    scroll_top: usize,
    scroll_bottom: usize,
}

pub struct Terminal {
    pub cols: usize,
    pub rows: usize,
    pub grid: Vec<Vec<Cell>>,
    pub scrollback: VecDeque<Vec<Cell>>,
    pub scroll_offset: usize,
    pub cursor_x: usize,
    pub cursor_y: usize,
    pub wrap_pending: bool,
    pub attrs: CellAttrs,
    saved_cursor: (usize, usize, CellAttrs),
    scroll_top: usize,
    scroll_bottom: usize,
    pub cursor_visible: bool,
    pub app_cursor_keys: bool,
    pub bracketed_paste: bool,
    alt_backup: Option<AltScreenBackup>,
    pub title: String,
    pub title_dirty: bool,
    pub pending_responses: Vec<Vec<u8>>,
    pub selection: Option<Selection>,
    parser: vte::Parser,
}

impl Terminal {
    pub fn new(cols: usize, rows: usize) -> Self {
        let cols = cols.max(2);
        let rows = rows.max(2);
        let grid = vec![vec![Cell::default(); cols]; rows];
        Self {
            cols,
            rows,
            grid,
            scrollback: VecDeque::with_capacity(MAX_SCROLLBACK),
            scroll_offset: 0,
            cursor_x: 0,
            cursor_y: 0,
            wrap_pending: false,
            attrs: CellAttrs::default(),
            saved_cursor: (0, 0, CellAttrs::default()),
            scroll_top: 0,
            scroll_bottom: rows - 1,
            cursor_visible: true,
            app_cursor_keys: false,
            bracketed_paste: false,
            alt_backup: None,
            title: String::from("Eithne"),
            title_dirty: false,
            pending_responses: Vec::new(),
            selection: None,
            parser: vte::Parser::new(),
        }
    }

    pub fn process_bytes(&mut self, bytes: &[u8]) {
        // Take parser out temporarily to satisfy &mut self for Perform.
        let mut parser = std::mem::replace(&mut self.parser, vte::Parser::new());
        parser.advance(self, bytes);
        self.parser = parser;
    }

    pub fn resize(&mut self, new_cols: usize, new_rows: usize) {
        let new_cols = new_cols.max(2);
        let new_rows = new_rows.max(2);
        if new_cols == self.cols && new_rows == self.rows {
            return;
        }

        // Adjust row count.
        if new_rows > self.rows {
            let add = new_rows - self.rows;
            if self.alt_backup.is_none() {
                // Pull lines back from scrollback if available.
                for _ in 0..add {
                    if let Some(mut line) = self.scrollback.pop_back() {
                        line.resize(new_cols, Cell::default());
                        self.grid.insert(0, line);
                        self.cursor_y += 1;
                    } else {
                        self.grid.push(vec![Cell::default(); new_cols]);
                    }
                }
            } else {
                for _ in 0..add {
                    self.grid.push(vec![Cell::default(); new_cols]);
                }
            }
        } else if new_rows < self.rows {
            let remove = self.rows - new_rows;
            for _ in 0..remove {
                if self.cursor_y + 1 >= self.grid.len() {
                    let top = self.grid.remove(0);
                    if self.alt_backup.is_none() {
                        self.push_scrollback(top);
                    }
                    self.cursor_y = self.cursor_y.saturating_sub(1);
                } else {
                    self.grid.pop();
                }
            }
        }

        for row in &mut self.grid {
            row.resize(new_cols, Cell::default());
        }

        self.cols = new_cols;
        self.rows = new_rows;
        self.cursor_x = self.cursor_x.min(new_cols - 1);
        self.cursor_y = self.cursor_y.min(new_rows - 1);
        self.wrap_pending = false;
        self.scroll_top = 0;
        self.scroll_bottom = new_rows - 1;
        self.scroll_offset = self.scroll_offset.min(self.scrollback.len());
        self.selection = None;
    }

    pub fn scroll_view(&mut self, delta_lines: isize) {
        if self.alt_backup.is_some() {
            return;
        }
        let max_off = self.scrollback.len();
        let next = if delta_lines > 0 {
            self.scroll_offset.saturating_add(delta_lines as usize).min(max_off)
        } else {
            self.scroll_offset.saturating_sub((-delta_lines) as usize)
        };
        self.scroll_offset = next;
    }

    /// Returns a visible row slice (0 = top of viewport, rows-1 = bottom).
    pub fn visible_row(&self, vis_y: usize) -> &[Cell] {
        if self.scroll_offset == 0 || self.alt_backup.is_some() {
            &self.grid[vis_y]
        } else {
            let sb_len = self.scrollback.len();
            let start = sb_len.saturating_sub(self.scroll_offset);
            let idx = start + vis_y;
            if idx < sb_len {
                &self.scrollback[idx]
            } else {
                &self.grid[idx - sb_len]
            }
        }
    }

    pub fn selected_text(&self) -> Option<String> {
        let sel = self.selection?;
        let ((sc, sr), (ec, er)) = sel.normalized();
        let mut out = String::new();
        for r in sr..=er.min(self.rows.saturating_sub(1)) {
            let row = self.visible_row(r);
            let c_start = if r == sr { sc } else { 0 };
            let c_end = if r == er { ec } else { self.cols.saturating_sub(1) };
            let mut line = String::new();
            for c in c_start..=c_end.min(row.len().saturating_sub(1)) {
                line.push(row[c].ch);
            }
            out.push_str(line.trim_end());
            if r < er {
                out.push('\n');
            }
        }
        if out.is_empty() { None } else { Some(out) }
    }

    fn push_scrollback(&mut self, line: Vec<Cell>) {
        if self.scrollback.len() >= MAX_SCROLLBACK {
            self.scrollback.pop_front();
        }
        self.scrollback.push_back(line);
        if self.scroll_offset > 0 {
            self.scroll_offset = (self.scroll_offset + 1).min(self.scrollback.len());
        }
    }

    fn blank_cell(&self) -> Cell {
        Cell {
            ch: ' ',
            attrs: CellAttrs {
                fg: Color::DefaultFg,
                bg: self.attrs.bg,
                ..CellAttrs::default()
            },
        }
    }

    fn scroll_up_in_region(&mut self, count: usize) {
        let top = self.scroll_top;
        let bottom = self.scroll_bottom.min(self.rows - 1);
        if top > bottom {
            return;
        }
        let count = count.min(bottom - top + 1);
        for _ in 0..count {
            let removed = self.grid.remove(top);
            if top == 0 && self.alt_backup.is_none() {
                self.push_scrollback(removed);
            }
            self.grid.insert(bottom, vec![self.blank_cell(); self.cols]);
        }
    }

    fn scroll_down_in_region(&mut self, count: usize) {
        let top = self.scroll_top;
        let bottom = self.scroll_bottom.min(self.rows - 1);
        if top > bottom {
            return;
        }
        let count = count.min(bottom - top + 1);
        for _ in 0..count {
            self.grid.remove(bottom);
            self.grid.insert(top, vec![self.blank_cell(); self.cols]);
        }
    }

    fn line_feed(&mut self) {
        self.wrap_pending = false;
        if self.cursor_y == self.scroll_bottom {
            self.scroll_up_in_region(1);
        } else if self.cursor_y + 1 < self.rows {
            self.cursor_y += 1;
        }
    }

    fn reverse_index(&mut self) {
        self.wrap_pending = false;
        if self.cursor_y == self.scroll_top {
            self.scroll_down_in_region(1);
        } else if self.cursor_y > 0 {
            self.cursor_y -= 1;
        }
    }

    fn enter_alt_screen(&mut self) {
        if self.alt_backup.is_some() {
            return;
        }
        let backup = AltScreenBackup {
            grid: std::mem::replace(&mut self.grid, vec![vec![Cell::default(); self.cols]; self.rows]),
            cursor_x: self.cursor_x,
            cursor_y: self.cursor_y,
            wrap_pending: self.wrap_pending,
            attrs: self.attrs,
            scroll_top: self.scroll_top,
            scroll_bottom: self.scroll_bottom,
        };
        self.alt_backup = Some(backup);
        self.cursor_x = 0;
        self.cursor_y = 0;
        self.wrap_pending = false;
        self.scroll_top = 0;
        self.scroll_bottom = self.rows - 1;
        self.scroll_offset = 0;
        self.selection = None;
    }

    fn exit_alt_screen(&mut self) {
        let Some(mut backup) = self.alt_backup.take() else {
            return;
        };
        for row in &mut backup.grid {
            row.resize(self.cols, Cell::default());
        }
        backup.grid.resize(self.rows, vec![Cell::default(); self.cols]);
        self.grid = backup.grid;
        self.cursor_x = backup.cursor_x.min(self.cols - 1);
        self.cursor_y = backup.cursor_y.min(self.rows - 1);
        self.wrap_pending = backup.wrap_pending;
        self.attrs = backup.attrs;
        self.scroll_top = 0;
        self.scroll_bottom = self.rows - 1;
        self.selection = None;
    }

    fn apply_sgr(&mut self, params: &Params) {
        if params.is_empty() {
            self.attrs = CellAttrs::default();
            return;
        }
        let mut iter = params.iter();
        while let Some(slice) = iter.next() {
            let p = slice[0];
            match p {
                0 => self.attrs = CellAttrs::default(),
                1 => self.attrs.bold = true,
                2 => self.attrs.dim = true,
                4 => self.attrs.underline = true,
                7 => self.attrs.inverse = true,
                22 => {
                    self.attrs.bold = false;
                    self.attrs.dim = false;
                }
                24 => self.attrs.underline = false,
                27 => self.attrs.inverse = false,
                30..=37 => self.attrs.fg = Color::Indexed((p - 30) as u8),
                38 => {
                    if let Some(c) = parse_extended_color(&mut iter, slice) {
                        self.attrs.fg = c;
                    }
                }
                39 => self.attrs.fg = Color::DefaultFg,
                40..=47 => self.attrs.bg = Color::Indexed((p - 40) as u8),
                48 => {
                    if let Some(c) = parse_extended_color(&mut iter, slice) {
                        self.attrs.bg = c;
                    }
                }
                49 => self.attrs.bg = Color::DefaultBg,
                90..=97 => self.attrs.fg = Color::Indexed((p - 90 + 8) as u8),
                100..=107 => self.attrs.bg = Color::Indexed((p - 100 + 8) as u8),
                _ => {}
            }
        }
    }
}

fn parse_extended_color<'a>(
    iter: &mut impl Iterator<Item = &'a [u16]>,
    current: &[u16],
) -> Option<Color> {
    // Support both semicolon-separated (38;5;N / 38;2;R;G;B) and colon-separated (38:5:N / 38:2::R:G:B)
    if current.len() >= 3 && current[1] == 5 {
        return Some(Color::Indexed(current[2] as u8));
    }
    if current.len() >= 5 && current[1] == 2 {
        let offset = if current.len() >= 6 { 3 } else { 2 };
        if current.len() >= offset + 3 {
            return Some(Color::Rgb(
                current[offset] as u8,
                current[offset + 1] as u8,
                current[offset + 2] as u8,
            ));
        }
    }
    let kind = iter.next()?[0];
    match kind {
        5 => {
            let idx = iter.next()?[0];
            Some(Color::Indexed(idx as u8))
        }
        2 => {
            let r = iter.next()?[0] as u8;
            let g = iter.next()?[0] as u8;
            let b = iter.next()?[0] as u8;
            Some(Color::Rgb(r, g, b))
        }
        _ => None,
    }
}

fn param_or(params: &Params, idx: usize, default: usize) -> usize {
    params
        .iter()
        .nth(idx)
        .and_then(|s| s.first().copied())
        .map(|v| if v == 0 { default } else { v as usize })
        .unwrap_or(default)
}

fn param_raw(params: &Params, idx: usize, default: usize) -> usize {
    params
        .iter()
        .nth(idx)
        .and_then(|s| s.first().copied())
        .map(|v| v as usize)
        .unwrap_or(default)
}

impl Perform for Terminal {
    fn print(&mut self, c: char) {
        if self.wrap_pending {
            self.cursor_x = 0;
            self.line_feed();
        }
        if self.cursor_y < self.rows && self.cursor_x < self.cols {
            self.grid[self.cursor_y][self.cursor_x] = Cell {
                ch: c,
                attrs: self.attrs,
            };
        }
        if self.cursor_x + 1 >= self.cols {
            self.wrap_pending = true;
        } else {
            self.cursor_x += 1;
        }
    }

    fn execute(&mut self, byte: u8) {
        match byte {
            b'\r' => {
                self.cursor_x = 0;
                self.wrap_pending = false;
            }
            b'\n' | 0x0B | 0x0C => {
                self.line_feed();
            }
            0x08 => {
                // Backspace
                self.wrap_pending = false;
                self.cursor_x = self.cursor_x.saturating_sub(1);
            }
            b'\t' => {
                self.wrap_pending = false;
                let next_tab = ((self.cursor_x / 8) + 1) * 8;
                self.cursor_x = next_tab.min(self.cols - 1);
            }
            _ => {}
        }
    }

    fn csi_dispatch(&mut self, params: &Params, intermediates: &[u8], _ignore: bool, action: char) {
        let is_private = intermediates.contains(&b'?');

        if is_private {
            for p in params.iter() {
                let code = p[0];
                let enable = action == 'h';
                match (action, code) {
                    ('h' | 'l', 1) => self.app_cursor_keys = enable,
                    ('h' | 'l', 25) => self.cursor_visible = enable,
                    ('h' | 'l', 47 | 1047 | 1049) => {
                        if enable {
                            self.enter_alt_screen();
                        } else {
                            self.exit_alt_screen();
                        }
                    }
                    ('h' | 'l', 2004) => self.bracketed_paste = enable,
                    _ => {}
                }
            }
            return;
        }

        match action {
            'A' => {
                // CUU: Cursor Up
                let n = param_or(params, 0, 1);
                self.wrap_pending = false;
                self.cursor_y = self.cursor_y.saturating_sub(n).max(self.scroll_top);
            }
            'B' | 'e' => {
                // CUD: Cursor Down
                let n = param_or(params, 0, 1);
                self.wrap_pending = false;
                self.cursor_y = (self.cursor_y + n).min(self.scroll_bottom);
            }
            'C' | 'a' => {
                // CUF: Cursor Forward
                let n = param_or(params, 0, 1);
                self.wrap_pending = false;
                self.cursor_x = (self.cursor_x + n).min(self.cols - 1);
            }
            'D' => {
                // CUB: Cursor Back
                let n = param_or(params, 0, 1);
                self.wrap_pending = false;
                self.cursor_x = self.cursor_x.saturating_sub(n);
            }
            'E' => {
                // CNL: Cursor Next Line
                let n = param_or(params, 0, 1);
                self.wrap_pending = false;
                self.cursor_x = 0;
                self.cursor_y = (self.cursor_y + n).min(self.rows - 1);
            }
            'F' => {
                // CPL: Cursor Previous Line
                let n = param_or(params, 0, 1);
                self.wrap_pending = false;
                self.cursor_x = 0;
                self.cursor_y = self.cursor_y.saturating_sub(n);
            }
            'G' | '`' => {
                // CHA: Cursor Horizontal Absolute
                let col = param_or(params, 0, 1).saturating_sub(1);
                self.wrap_pending = false;
                self.cursor_x = col.min(self.cols - 1);
            }
            'd' => {
                // VPA: Vertical Position Absolute
                let row = param_or(params, 0, 1).saturating_sub(1);
                self.wrap_pending = false;
                self.cursor_y = row.min(self.rows - 1);
            }
            'H' | 'f' => {
                // CUP / HVP: Cursor Position
                let row = param_or(params, 0, 1).saturating_sub(1);
                let col = param_or(params, 1, 1).saturating_sub(1);
                self.wrap_pending = false;
                self.cursor_y = row.min(self.rows - 1);
                self.cursor_x = col.min(self.cols - 1);
            }
            'J' => {
                // ED: Erase in Display
                let mode = param_raw(params, 0, 0);
                let blank = self.blank_cell();
                match mode {
                    0 => {
                        for c in self.cursor_x..self.cols {
                            self.grid[self.cursor_y][c] = blank;
                        }
                        for r in (self.cursor_y + 1)..self.rows {
                            self.grid[r].fill(blank);
                        }
                    }
                    1 => {
                        for r in 0..self.cursor_y {
                            self.grid[r].fill(blank);
                        }
                        for c in 0..=self.cursor_x.min(self.cols - 1) {
                            self.grid[self.cursor_y][c] = blank;
                        }
                    }
                    2 | 3 => {
                        for r in 0..self.rows {
                            self.grid[r].fill(blank);
                        }
                        if mode == 3 {
                            self.scrollback.clear();
                            self.scroll_offset = 0;
                        }
                    }
                    _ => {}
                }
            }
            'K' => {
                // EL: Erase in Line
                let mode = param_raw(params, 0, 0);
                let blank = self.blank_cell();
                match mode {
                    0 => {
                        for c in self.cursor_x..self.cols {
                            self.grid[self.cursor_y][c] = blank;
                        }
                    }
                    1 => {
                        for c in 0..=self.cursor_x.min(self.cols - 1) {
                            self.grid[self.cursor_y][c] = blank;
                        }
                    }
                    2 => {
                        self.grid[self.cursor_y].fill(blank);
                    }
                    _ => {}
                }
            }
            'L' => {
                // IL: Insert Lines
                let n = param_or(params, 0, 1);
                if self.cursor_y >= self.scroll_top && self.cursor_y <= self.scroll_bottom {
                    let saved_top = self.scroll_top;
                    self.scroll_top = self.cursor_y;
                    self.scroll_down_in_region(n);
                    self.scroll_top = saved_top;
                }
            }
            'M' => {
                // DL: Delete Lines
                let n = param_or(params, 0, 1);
                if self.cursor_y >= self.scroll_top && self.cursor_y <= self.scroll_bottom {
                    let saved_top = self.scroll_top;
                    self.scroll_top = self.cursor_y;
                    self.scroll_up_in_region(n);
                    self.scroll_top = saved_top;
                }
            }
            'P' => {
                // DCH: Delete Characters
                let n = param_or(params, 0, 1);
                let blank = self.blank_cell();
                let row = &mut self.grid[self.cursor_y];
                let start = self.cursor_x;
                let end = (start + n).min(self.cols);
                row.drain(start..end);
                row.resize(self.cols, blank);
            }
            '@' => {
                // ICH: Insert Characters
                let n = param_or(params, 0, 1).min(self.cols - self.cursor_x);
                let blank = self.blank_cell();
                let row = &mut self.grid[self.cursor_y];
                for _ in 0..n {
                    row.pop();
                    row.insert(self.cursor_x, blank);
                }
            }
            'X' => {
                // ECH: Erase Characters
                let n = param_or(params, 0, 1);
                let blank = self.blank_cell();
                for c in self.cursor_x..(self.cursor_x + n).min(self.cols) {
                    self.grid[self.cursor_y][c] = blank;
                }
            }
            'S' => {
                // SU: Scroll Up
                let n = param_or(params, 0, 1);
                self.scroll_up_in_region(n);
            }
            'T' => {
                // SD: Scroll Down
                let n = param_or(params, 0, 1);
                self.scroll_down_in_region(n);
            }
            'r' => {
                // DECSTBM: Set Top and Bottom Margins
                let top = param_or(params, 0, 1).saturating_sub(1);
                let bottom = param_or(params, 1, self.rows).saturating_sub(1);
                if top < bottom && bottom < self.rows {
                    self.scroll_top = top;
                    self.scroll_bottom = bottom;
                } else {
                    self.scroll_top = 0;
                    self.scroll_bottom = self.rows - 1;
                }
                self.cursor_x = 0;
                self.cursor_y = 0;
                self.wrap_pending = false;
            }
            's' => {
                self.saved_cursor = (self.cursor_x, self.cursor_y, self.attrs);
            }
            'u' => {
                let (x, y, attrs) = self.saved_cursor;
                self.cursor_x = x.min(self.cols - 1);
                self.cursor_y = y.min(self.rows - 1);
                self.attrs = attrs;
                self.wrap_pending = false;
            }
            'm' => self.apply_sgr(params),
            'n' => {
                // DSR: Device Status Report
                if param_raw(params, 0, 0) == 6 {
                    let resp = format!("\x1b[{};{}R", self.cursor_y + 1, self.cursor_x + 1);
                    self.pending_responses.push(resp.into_bytes());
                }
            }
            'c' => {
                // DA1: Primary Device Attributes
                if param_raw(params, 0, 0) == 0 {
                    self.pending_responses.push(b"\x1b[?1;2c".to_vec());
                }
            }
            _ => {}
        }
    }

    fn esc_dispatch(&mut self, _intermediates: &[u8], _ignore: bool, byte: u8) {
        match byte {
            b'7' => self.saved_cursor = (self.cursor_x, self.cursor_y, self.attrs),
            b'8' => {
                let (x, y, attrs) = self.saved_cursor;
                self.cursor_x = x.min(self.cols - 1);
                self.cursor_y = y.min(self.rows - 1);
                self.attrs = attrs;
                self.wrap_pending = false;
            }
            b'M' => self.reverse_index(),
            b'D' => self.line_feed(),
            b'E' => {
                self.cursor_x = 0;
                self.line_feed();
            }
            b'c' => {
                // RIS: Full reset
                let cols = self.cols;
                let rows = self.rows;
                *self = Terminal::new(cols, rows);
            }
            _ => {}
        }
    }

    fn osc_dispatch(&mut self, params: &[&[u8]], _bell_terminated: bool) {
        if params.len() >= 2 && (params[0] == b"0" || params[0] == b"2") {
            if let Ok(title) = std::str::from_utf8(params[1]) {
                self.title = title.to_string();
                self.title_dirty = true;
            }
        }
    }
}

pub fn resolve_color(color: Color, default_fg: [f32; 4], default_bg: [f32; 4]) -> [f32; 4] {
    match color {
        Color::DefaultFg => default_fg,
        Color::DefaultBg => default_bg,
        Color::Rgb(r, g, b) => [r as f32 / 255.0, g as f32 / 255.0, b as f32 / 255.0, 1.0],
        Color::Indexed(idx) => indexed_color(idx),
    }
}

fn indexed_color(idx: u8) -> [f32; 4] {
    const ANSI16: [[u8; 3]; 16] = [
        [24, 24, 37],    // 0: Black
        [243, 139, 168], // 1: Red
        [166, 227, 161], // 2: Green
        [249, 226, 175], // 3: Yellow
        [137, 180, 250], // 4: Blue
        [203, 166, 247], // 5: Magenta
        [148, 226, 213], // 6: Cyan
        [186, 194, 222], // 7: White
        [88, 91, 112],   // 8: Bright Black
        [243, 139, 168], // 9: Bright Red
        [166, 227, 161], // 10: Bright Green
        [249, 226, 175], // 11: Bright Yellow
        [137, 180, 250], // 12: Bright Blue
        [203, 166, 247], // 13: Bright Magenta
        [148, 226, 213], // 14: Bright Cyan
        [205, 214, 244], // 15: Bright White
    ];

    let [r, g, b] = match idx {
        0..=15 => ANSI16[idx as usize],
        16..=231 => {
            let n = idx - 16;
            let r = n / 36;
            let g = (n % 36) / 6;
            let b = n % 6;
            let to_u8 = |v: u8| if v == 0 { 0 } else { 55 + v * 40 };
            [to_u8(r), to_u8(g), to_u8(b)]
        }
        232..=255 => {
            let v = 8 + (idx - 232) * 10;
            [v, v, v]
        }
    };
    [r as f32 / 255.0, g as f32 / 255.0, b as f32 / 255.0, 1.0]
}
