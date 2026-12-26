//! Per-pixel-alpha layered-window presenter (std-only, raw FFI).
//!
//! Workaround for wgpu 24 on Windows: DX12/Vulkan surfaces only report
//! `Opaque` alpha-composite modes, so a transparent surface cannot show
//! through. Instead the caller renders offscreen, hands us premultiplied
//! RGBA, and we blit it with `UpdateLayeredWindow(ULW_ALPHA)`, which gives
//! true per-pixel alpha compositing by DWM regardless of surface modes.
//!
//! Integration: thread-affine (create/use/drop on the UI thread), HWND is
//! the winit window's `HWND` (`isize`). See `present` for the frame contract.

use std::ffi::c_void;
use std::ptr;

// ---- Win32 constants -------------------------------------------------------
const GWL_EXSTYLE: i32 = -20;
const WS_EX_LAYERED: isize = 0x0008_0000;
const SWP_NOSIZE: u32 = 0x0001;
const SWP_NOMOVE: u32 = 0x0002;
const SWP_NOZORDER: u32 = 0x0004;
const SWP_NOACTIVATE: u32 = 0x0010;
const SWP_FRAMECHANGED: u32 = 0x0020;
const DIB_RGB_COLORS: u32 = 0;
const BI_RGB: u32 = 0;
const ULW_ALPHA: u32 = 0x0000_0002;
const AC_SRC_OVER: u8 = 0;
const AC_SRC_ALPHA: u8 = 1;
const DWMWA_SYSTEMBACKDROP_TYPE: u32 = 38;
const DWMSBT_ACRYLIC: i32 = 4;

// ---- Win32 structs (repr(C), pointers/sizes as on x86_64) ------------------
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
struct POINT {
    x: i32,
    y: i32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
struct SIZE {
    cx: i32,
    cy: i32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
struct RECT {
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct BLENDFUNCTION {
    blend_op: u8, // BYTE BlendOp
    blend_flags: u8, // BYTE BlendFlags
    source_constant_alpha: u8, // BYTE SourceConstantAlpha
    alpha_format: u8, // BYTE AlphaFormat
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
struct BITMAPINFOHEADER {
    bi_size: u32,
    bi_width: i32,
    bi_height: i32, // negative => top-down
    bi_planes: u16,
    bi_bit_count: u16,
    bi_compression: u32,
    bi_size_image: u32,
    bi_x_pels_per_meter: i32,
    bi_y_pels_per_meter: i32,
    bi_clr_used: u32,
    bi_clr_important: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
struct BITMAPINFO {
    bmi_header: BITMAPINFOHEADER,
    bmi_colors: [u32; 1], // unused for BI_RGB 32bpp; keeps layout honest
}

// ---- Raw FFI (no crates) ---------------------------------------------------
#[link(name = "user32")]
unsafe extern "system" {
    fn GetWindowLongPtrW(hwnd: isize, index: i32) -> isize;
    fn SetWindowLongPtrW(hwnd: isize, index: i32, new_long: isize) -> isize;
    fn SetWindowPos(hwnd: isize, after: isize, x: i32, y: i32, cx: i32, cy: i32, flags: u32) -> i32;
    fn GetWindowRect(hwnd: isize, rect: *mut RECT) -> i32;
    fn GetDC(hwnd: isize) -> isize;
    fn ReleaseDC(hwnd: isize, dc: isize) -> i32;
    fn UpdateLayeredWindow(
        hwnd: isize,
        dst_dc: isize,
        dst_point: *const POINT,
        size: *const SIZE,
        src_dc: isize,
        src_point: *const POINT,
        color_key: u32,
        blend: *const BLENDFUNCTION,
        flags: u32,
    ) -> i32;
}

#[link(name = "gdi32")]
unsafe extern "system" {
    fn CreateCompatibleDC(dc: isize) -> isize;
    fn DeleteDC(dc: isize) -> i32;
    fn CreateDIBSection(
        dc: isize,
        info: *const BITMAPINFO,
        usage: u32,
        bits: *mut *mut u8,
        section: isize,
        offset: u32,
    ) -> isize;
    fn SelectObject(dc: isize, obj: isize) -> isize;
    fn DeleteObject(obj: isize) -> i32;
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetLastError() -> u32;
    fn SetLastError(code: u32);
}

#[link(name = "dwmapi")]
unsafe extern "system" {
    fn DwmSetWindowAttribute(hwnd: isize, attr: u32, value: *const c_void, size: u32) -> i32;
}

/// Always true on Win10+: `UpdateLayeredWindow` + `ULW_ALPHA` have existed
/// since Win2000/XP; no runtime probe needed. Kept as the caller's gate.
pub fn is_supported() -> bool {
    true
}

/// Request the DWM Acrylic system-backdrop on `hwnd`.
///
/// Best-effort/no-op pre-Win11 (attribute 38 arrived with Win11 22H2):
/// failure (`HRESULT != 0`, null hwnd) is silently ignored. Note a layered
/// window may not show the backdrop — transparent pixels composite over the
/// desktop — so this only helps if/when the window is also non-layered or
/// DWM chooses to honor it; it never affects correctness of `present`.
pub fn set_acrylic(hwnd: isize) {
    if hwnd == 0 {
        return;
    }
    let backdrop = DWMSBT_ACRYLIC;
    // SAFETY: hwnd checked non-null; `backdrop` outlives the call; size is
    // exactly the value's size as DwmSetWindowAttribute requires; the callee
    // only reads `size` bytes.
    unsafe {
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_SYSTEMBACKDROP_TYPE,
            ptr::addr_of!(backdrop) as *const c_void,
            std::mem::size_of_val(&backdrop) as u32,
        );
    }
}

/// Presenter bound to one HWND. Create/present/drop on the UI thread only;
/// the DIB bits pointer is owned by GDI (`CreateDIBSection`), not Rust.
#[derive(Debug)]
pub struct LayeredPresenter {
    hwnd: isize,
    mem_dc: isize,
    dib: isize, // HBITMAP selected only transiently inside `present`
    bits: *mut u8,
    width: u32,
    height: u32,
}

impl LayeredPresenter {
    /// Supported? See module-level [`is_supported`].
    pub fn is_supported() -> bool {
        is_supported()
    }

    /// Make `hwnd` layered and allocate the memory DC. `None` on any failure.
    pub fn new(hwnd: isize) -> Option<LayeredPresenter> {
        if hwnd == 0 {
            return None;
        }
        // SAFETY: hwnd non-null valid window (caller contract); indices are
        // the documented GWL_EXSTYLE. Clear last-error first so a legitimate
        // 0 return from SetWindowLongPtrW is not confused with failure.
        let style_ok = unsafe {
            SetLastError(0);
            let old = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
            let new = SetWindowLongPtrW(hwnd, GWL_EXSTYLE, old | WS_EX_LAYERED);
            new != 0 || GetLastError() == 0
        };
        if !style_ok {
            return None;
        }
        // SAFETY: hwnd valid; zero insert-after with NOZORDER, no move/size —
        // only SWP_FRAMECHANGED applies the new ex-style. Null-sized no-op.
        unsafe {
            SetWindowPos(
                hwnd,
                0,
                0,
                0,
                0,
                0,
                SWP_FRAMECHANGED | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
            );
        }
        // SAFETY: screen DC (null hwnd) is released immediately; the
        // compatible DC is an independent handle owned by this presenter.
        let (screen_dc, mem_dc) = unsafe {
            let screen = GetDC(0);
            if screen == 0 {
                return None;
            }
            let mem = CreateCompatibleDC(screen);
            ReleaseDC(0, screen);
            (screen, mem)
        };
        let _ = screen_dc;
        if mem_dc == 0 {
            return None;
        }
        Some(Self {
            hwnd,
            mem_dc,
            dib: 0,
            bits: ptr::null_mut(),
            width: 0,
            height: 0,
        })
    }

    pub fn width(&self) -> u32 {
        self.width
    }
    pub fn height(&self) -> u32 {
        self.height
    }

    /// (Re)create the DIB section at `width`×`height` (physical pixels,
    /// 32bpp top-down). No-op if already that size — this guard is what
    /// keeps resize storms from churning GDI handles. Zero size frees the
    /// DIB. On allocation failure the presenter is left empty; `present`
    /// will retry via its own size check and return `false`.
    pub fn resize(&mut self, width: u32, height: u32) {
        if self.mem_dc == 0 || self.hwnd == 0 {
            return;
        }
        if width == self.width && height == self.height && self.dib != 0 {
            return;
        }
        // Free the old DIB. Safe to delete: `present` always restores the
        // previously selected object, so our DIB is never selected here.
        if self.dib != 0 {
            // SAFETY: dib is a live HBITMAP owned by us, not selected into
            // any DC (see above); deleted exactly once, then forgotten.
            unsafe {
                DeleteObject(self.dib);
            }
            self.dib = 0;
            self.bits = ptr::null_mut();
        }
        self.width = 0;
        self.height = 0;
        if width == 0 || height == 0 || width > i32::MAX as u32 || height > i32::MAX as u32 {
            return;
        }
        let info = BITMAPINFO {
            bmi_header: BITMAPINFOHEADER {
                bi_size: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                bi_width: width as i32,
                bi_height: -(height as i32), // top-down: row 0 is the top row
                bi_planes: 1,
                bi_bit_count: 32,
                bi_compression: BI_RGB,
                bi_size_image: 0, // allowed (0) for BI_RGB
                bi_x_pels_per_meter: 0,
                bi_y_pels_per_meter: 0,
                bi_clr_used: 0,
                bi_clr_important: 0,
            },
            bmi_colors: [0],
        };
        let mut bits: *mut u8 = ptr::null_mut();
        // SAFETY: `info` is a valid stack BITMAPINFO read synchronously by
        // the callee; `bits` outlives the call and receives the GDI-owned
        // pixel buffer (valid until DeleteObject(dib)); null section/offset.
        let dib = unsafe {
            let screen_dc = GetDC(0);
            if screen_dc == 0 {
                return;
            }
            let dib = CreateDIBSection(screen_dc, ptr::addr_of!(info), DIB_RGB_COLORS, &mut bits, 0, 0);
            ReleaseDC(0, screen_dc);
            dib
        };
        if dib == 0 || bits.is_null() {
            if dib != 0 {
                // SAFETY: dib just created by us and not selected anywhere.
                unsafe {
                    DeleteObject(dib);
                }
            }
            return;
        }
        self.dib = dib;
        self.bits = bits;
        self.width = width;
        self.height = height;
    }

    /// Copy `rgba_premult` (premultiplied RGBA8, row-major, `stride` bytes
    /// per row incl. padding) into the DIB as BGRA and push it to the screen
    /// with `UpdateLayeredWindow`. Implicitly resizes if the DIB size
    /// differs. Returns `false` on any failure — caller falls back (e.g.
    /// to the wgpu surface, accepting opaque alpha).
    pub fn present(&mut self, rgba_premult: &[u8], width: u32, height: u32, stride: usize) -> bool {
        if self.hwnd == 0 || self.mem_dc == 0 || width == 0 || height == 0 {
            return false;
        }
        if (width, height) != (self.width, self.height) {
            self.resize(width, height);
        }
        if self.dib == 0 || self.bits.is_null() || (width, height) != (self.width, self.height) {
            return false;
        }
        let row_bytes = match width.checked_mul(4) {
            Some(n) => n as usize,
            None => return false,
        };
        if stride < row_bytes {
            return false;
        }
        // Needed source bytes: full rows except the last need no tail pad.
        let needed = match stride.checked_mul((height - 1) as usize).and_then(|n| n.checked_add(row_bytes)) {
            Some(n) => n,
            None => return false,
        };
        if rgba_premult.len() < needed {
            return false;
        }
        let dst_len = match row_bytes.checked_mul(height as usize) {
            Some(n) => n,
            None => return false,
        };
        // SAFETY: bits is the CreateDIBSection buffer of exactly
        // width*height*4 bytes (top-down, no per-row padding at 32bpp),
        // owned exclusively by us while not selected into any other DC;
        // dst_len verified above against that allocation.
        let dst: &mut [u8] = unsafe { std::slice::from_raw_parts_mut(self.bits, dst_len) };
        for y in 0..height as usize {
            let src_row = &rgba_premult[y * stride..y * stride + row_bytes];
            let dst_row = &mut dst[y * row_bytes..(y + 1) * row_bytes];
            // Source is already BGRA (Bgra8UnormSrgb readback) and the DIB
            // is BGRA too — copy straight through. (An R/B swap here was
            // the white-window bug: it moved alpha into the colour channels.)
            dst_row.copy_from_slice(src_row);
        }
        // SAFETY: mem_dc/dib are our live GDI handles; returns the object
        // previously selected (a stock 1x1 bitmap), restored below.
        let prev_obj = unsafe { SelectObject(self.mem_dc, self.dib) };
        if prev_obj == 0 {
            return false;
        }
        let mut rect = RECT::default();
        // SAFETY: rect is a valid out-param; hwnd is a live window.
        let got_rect = unsafe { GetWindowRect(self.hwnd, &mut rect) };
        if got_rect == 0 {
            // SAFETY: prev_obj is the object SelectObject reported, still
            // valid; deselecting our DIB before returning.
            unsafe {
                SelectObject(self.mem_dc, prev_obj);
            }
            return false;
        }
        let src_point = POINT { x: 0, y: 0 };
        let blend = BLENDFUNCTION {
            blend_op: AC_SRC_OVER,
            blend_flags: 0,
            source_constant_alpha: 255,
            alpha_format: AC_SRC_ALPHA,
        };
        let _ = rect; // window position/size are owned by winit, not the presenter
        // SAFETY: dst_dc null (screen); NULL dst point/size leaves the
        // window's position and size untouched (passing the window rect
        // here fights winit's resize handling and can shrink the window).
        // Our DIB (with the converted pixels) is selected into mem_dc for
        // the call's duration; ULW_ALPHA + AC_SRC_ALPHA means per-pixel
        // alpha from the BGRA premult data.
        let ok = unsafe {
            UpdateLayeredWindow(
                self.hwnd,
                0,
                ptr::null(),
                ptr::null(),
                self.mem_dc,
                ptr::addr_of!(src_point),
                0,
                ptr::addr_of!(blend),
                ULW_ALPHA,
            )
        };
        // SAFETY: prev_obj valid as above; restore so the DC is back to its
        // stock object and the DIB is deletable by a later `resize`.
        unsafe {
            SelectObject(self.mem_dc, prev_obj);
        }
        ok != 0
    }
}

impl Drop for LayeredPresenter {
    fn drop(&mut self) {
        // SAFETY: dib (if any) is ours and unselected (present restores);
        // mem_dc (if any) is ours. Each deleted exactly once, then forgotten.
        // WS_EX_LAYERED is deliberately left set on the hwnd: removing it
        // on teardown would clear the layered image / fight DWM while the
        // window may still be on screen, and the window is destroyed with
        // the process anyway. Callers reusing the hwnd as a plain window
        // must clear WS_EX_LAYERED themselves before doing so.
        unsafe {
            if self.dib != 0 {
                DeleteObject(self.dib);
                self.dib = 0;
            }
            if self.mem_dc != 0 {
                DeleteDC(self.mem_dc);
                self.mem_dc = 0;
            }
        }
        self.bits = ptr::null_mut();
    }
}
