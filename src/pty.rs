use std::ffi::c_void;
use std::ptr::{null, null_mut};
use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, HANDLE, INVALID_HANDLE_VALUE, WAIT_TIMEOUT,
};
use windows_sys::Win32::Storage::FileSystem::{ReadFile, WriteFile};
use windows_sys::Win32::System::Console::{
    COORD, ClosePseudoConsole, CreatePseudoConsole, HPCON, ResizePseudoConsole,
};
use windows_sys::Win32::System::Pipes::CreatePipe;
use windows_sys::Win32::System::Threading::{
    CreateProcessW, DeleteProcThreadAttributeList, EXTENDED_STARTUPINFO_PRESENT,
    InitializeProcThreadAttributeList, LPPROC_THREAD_ATTRIBUTE_LIST,
    PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE, PROCESS_INFORMATION, STARTUPINFOEXW,
    TerminateProcess, UpdateProcThreadAttribute, WaitForSingleObject,
};

pub struct ConPty {
    hpc: HPCON,
    in_write: HANDLE,
    hprocess: HANDLE,
    hthread: HANDLE,
}

unsafe impl Send for ConPty {}

pub struct PtyReader {
    out_read: HANDLE,
}

unsafe impl Send for PtyReader {}

impl PtyReader {
    /// Reads available bytes from the ConPTY output pipe.
    /// Returns `Ok(0)` on EOF / broken pipe.
    pub fn read(&mut self, buf: &mut [u8]) -> Result<usize, u32> {
        let mut bytes_read: u32 = 0;
        let ok = unsafe {
            ReadFile(
                self.out_read,
                buf.as_mut_ptr(),
                buf.len() as u32,
                &mut bytes_read,
                null_mut(),
            )
        };
        if ok == 0 {
            let err = unsafe { GetLastError() };
            // ERROR_BROKEN_PIPE (109) or ERROR_HANDLE_EOF (38) means child exited.
            if err == 109 || err == 38 {
                return Ok(0);
            }
            return Err(err);
        }
        Ok(bytes_read as usize)
    }
}

impl Drop for PtyReader {
    fn drop(&mut self) {
        if !self.out_read.is_null() && self.out_read != INVALID_HANDLE_VALUE {
            unsafe {
                CloseHandle(self.out_read);
            }
        }
    }
}

impl ConPty {
    pub fn spawn(shell_cmd: &str, cols: u16, rows: u16) -> Result<(Self, PtyReader), String> {
        let mut pty_in_read: HANDLE = null_mut();
        let mut pty_in_write: HANDLE = null_mut();
        let mut pty_out_read: HANDLE = null_mut();
        let mut pty_out_write: HANDLE = null_mut();

        unsafe {
            if CreatePipe(&mut pty_in_read, &mut pty_in_write, null(), 0) == 0 {
                return Err(format!("CreatePipe(in) failed: {}", GetLastError()));
            }
            if CreatePipe(&mut pty_out_read, &mut pty_out_write, null(), 0) == 0 {
                CloseHandle(pty_in_read);
                CloseHandle(pty_in_write);
                return Err(format!("CreatePipe(out) failed: {}", GetLastError()));
            }
        }

        let size = COORD {
            X: cols.max(1) as i16,
            Y: rows.max(1) as i16,
        };
        let mut hpc: HPCON = 0;
        let hr = unsafe { CreatePseudoConsole(size, pty_in_read, pty_out_write, 0, &mut hpc) };

        if hr != 0 {
            unsafe {
                CloseHandle(pty_in_read);
                CloseHandle(pty_out_write);
                CloseHandle(pty_in_write);
                CloseHandle(pty_out_read);
            }
            return Err(format!("CreatePseudoConsole failed: HRESULT 0x{:08X}", hr));
        }

        let mut attr_size: usize = 0;
        unsafe {
            InitializeProcThreadAttributeList(null_mut(), 1, 0, &mut attr_size);
        }
        let mut attr_buf = vec![0u64; attr_size.div_ceil(8)];
        let attr_list = attr_buf.as_mut_ptr() as LPPROC_THREAD_ATTRIBUTE_LIST;

        let ok = unsafe { InitializeProcThreadAttributeList(attr_list, 1, 0, &mut attr_size) };
        if ok == 0 {
            let err = unsafe { GetLastError() };
            unsafe {
                ClosePseudoConsole(hpc);
                CloseHandle(pty_in_write);
                CloseHandle(pty_out_read);
            }
            return Err(format!("InitializeProcThreadAttributeList failed: {}", err));
        }

        let ok = unsafe {
            UpdateProcThreadAttribute(
                attr_list,
                0,
                PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE as usize,
                hpc as *const c_void,
                std::mem::size_of::<HPCON>(),
                null_mut(),
                null_mut(),
            )
        };
        if ok == 0 {
            let err = unsafe { GetLastError() };
            unsafe {
                DeleteProcThreadAttributeList(attr_list);
                ClosePseudoConsole(hpc);
                CloseHandle(pty_in_write);
                CloseHandle(pty_out_read);
            }
            return Err(format!("UpdateProcThreadAttribute failed: {}", err));
        }

        let mut si: STARTUPINFOEXW = unsafe { std::mem::zeroed() };
        si.StartupInfo.cb = std::mem::size_of::<STARTUPINFOEXW>() as u32;
        si.lpAttributeList = attr_list;
        // Explicit std handles to the pseudo-console slave ends. Console
        // apps get these from the pseudo-console attachment automatically,
        // but a GUI-subsystem child (eithne.exe --eithne-shell) does not —
        // without this its stdio is invalid and the shell reads EOF.
        unsafe {
            use windows_sys::Win32::Foundation::{HANDLE_FLAG_INHERIT, SetHandleInformation};
            use windows_sys::Win32::System::Threading::STARTF_USESTDHANDLES;
            SetHandleInformation(pty_in_read, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT);
            SetHandleInformation(pty_out_write, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT);
            SetHandleInformation(pty_in_write, HANDLE_FLAG_INHERIT, 0);
            SetHandleInformation(pty_out_read, HANDLE_FLAG_INHERIT, 0);
            si.StartupInfo.dwFlags |= STARTF_USESTDHANDLES;
            si.StartupInfo.hStdInput = pty_in_read;
            si.StartupInfo.hStdOutput = pty_out_write;
            si.StartupInfo.hStdError = pty_out_write;
        }

        let mut pi: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };
        let mut cmd_wide: Vec<u16> = shell_cmd.encode_utf16().chain(std::iter::once(0)).collect();

        let created = unsafe {
            CreateProcessW(
                null(),
                cmd_wide.as_mut_ptr(),
                null(),
                null(),
                1,
                EXTENDED_STARTUPINFO_PRESENT,
                null(),
                null(),
                &mut si.StartupInfo,
                &mut pi,
            )
        };

        unsafe {
            DeleteProcThreadAttributeList(attr_list);
            // Our copies of the PTY-side ends; the child inherited its own.
            CloseHandle(pty_in_read);
            CloseHandle(pty_out_write);
        }

        if created == 0 {
            let err = unsafe { GetLastError() };
            unsafe {
                ClosePseudoConsole(hpc);
                CloseHandle(pty_in_write);
                CloseHandle(pty_out_read);
            }
            return Err(format!("CreateProcessW({}) failed: {}", shell_cmd, err));
        }

        Ok((
            Self {
                hpc,
                in_write: pty_in_write,
                hprocess: pi.hProcess,
                hthread: pi.hThread,
            },
            PtyReader {
                out_read: pty_out_read,
            },
        ))
    }

    pub fn write_all(&self, mut data: &[u8]) {
        while !data.is_empty() {
            let mut written: u32 = 0;
            let ok = unsafe {
                WriteFile(
                    self.in_write,
                    data.as_ptr(),
                    data.len() as u32,
                    &mut written,
                    null_mut(),
                )
            };
            if ok == 0 || written == 0 {
                break;
            }
            data = &data[written as usize..];
        }
    }

    pub fn resize(&self, cols: u16, rows: u16) {
        let size = COORD {
            X: cols.max(1) as i16,
            Y: rows.max(1) as i16,
        };
        unsafe {
            ResizePseudoConsole(self.hpc, size);
        }
    }

    pub fn is_alive(&self) -> bool {
        unsafe { WaitForSingleObject(self.hprocess, 0) == WAIT_TIMEOUT }
    }
}

impl Drop for ConPty {
    fn drop(&mut self) {
        unsafe {
            ClosePseudoConsole(self.hpc);
            if !self.in_write.is_null() && self.in_write != INVALID_HANDLE_VALUE {
                CloseHandle(self.in_write);
            }
            if !self.hprocess.is_null() && self.hprocess != INVALID_HANDLE_VALUE {
                if WaitForSingleObject(self.hprocess, 0) == WAIT_TIMEOUT {
                    TerminateProcess(self.hprocess, 0);
                }
                CloseHandle(self.hprocess);
            }
            if !self.hthread.is_null() && self.hthread != INVALID_HANDLE_VALUE {
                CloseHandle(self.hthread);
            }
        }
    }
}

/// Clip the window to the floating card shape: a rounded rectangle inset
/// by `CARD_MARGIN`, so everything outside the card (the margin frame) is
/// genuinely transparent and the desktop shows through. When maximised the
/// region is removed (square, edge-to-edge), like SteamIdPatcher. Reapply
/// on every resize. SetWindowRgn takes ownership of the region on success.
pub fn apply_card_shape(window: &winit::window::Window, width: u32, height: u32, maximized: bool) {
    use windows_sys::Win32::Graphics::Gdi::{CreateRoundRectRgn, DeleteObject, SetWindowRgn};
    use winit::raw_window_handle::{HasRawWindowHandle, RawWindowHandle};

    let Ok(RawWindowHandle::Win32(win32)) = window.raw_window_handle() else {
        return;
    };
    let hwnd = win32.hwnd.get() as *mut c_void;

    unsafe {
        if maximized || width == 0 || height == 0 {
            SetWindowRgn(hwnd, null_mut(), 1);
            return;
        }
        let m = crate::renderer::CARD_MARGIN as i32;
        let e = (crate::renderer::CARD_RADIUS * 2.0) as i32;
        let hrgn = CreateRoundRectRgn(
            m,
            m,
            width as i32 - m + 1,
            height as i32 - m + 1,
            e,
            e,
        );
        if hrgn.is_null() {
            return;
        }
        if SetWindowRgn(hwnd, hrgn, 1) == 0 {
            DeleteObject(hrgn as *mut c_void);
        }
    }
}

/// Picks the shell Eithne starts in its pseudo-console.
///
/// Preference order:
/// 1. `$EITHNE_SHELL` — a full command line, if set (e.g. `pwsh.exe`).
/// 2. The built-in personalized shell (native Rust, this same exe
///    re-executed with `--eithne-shell`) — always available, which makes
///    eithne.exe fully portable: copy the one exe to any Windows machine
///    and the shell works with no Python install or loose script files.
/// 3. The Python shell (`windows/eithne_shell.py`) via `py.exe`, if found
///    next to the exe or in the repo layout (kept for development).
/// 4. `pwsh.exe` / `powershell.exe` / `cmd.exe`.
pub fn default_shell() -> String {
    if let Ok(custom) = std::env::var("EITHNE_SHELL") {
        if !custom.trim().is_empty() {
            return custom;
        }
    }

    if let Ok(exe) = std::env::current_exe() {
        return format!("\"{}\" --eithne-shell", exe.display());
    }

    if let Some(script) = find_eithne_shell_script() {
        let python = if which_in_path("py.exe") {
            "py.exe"
        } else if which_in_path("python.exe") {
            "python.exe"
        } else {
            "py"
        };
        return format!("\"{python}\" -u \"{}\"", script.display());
    }

    if which_in_path("pwsh.exe") {
        "pwsh.exe".to_string()
    } else if which_in_path("powershell.exe") {
        "powershell.exe".to_string()
    } else {
        "cmd.exe".to_string()
    }
}

fn find_eithne_shell_script() -> Option<std::path::PathBuf> {
    let mut candidates: Vec<std::path::PathBuf> = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join("eithne_shell.py"));
            candidates.push(dir.join("windows").join("eithne_shell.py"));
            candidates.push(
                dir.join("..")
                    .join("..")
                    .join("windows")
                    .join("eithne_shell.py"),
            );
            candidates.push(
                dir.join("..")
                    .join("..")
                    .join("shell")
                    .join("windows")
                    .join("eithne_shell.py"),
            );
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        candidates.push(cwd.join("windows").join("eithne_shell.py"));
        candidates.push(cwd.join("shell").join("windows").join("eithne_shell.py"));
    }
    candidates.into_iter().find(|candidate| candidate.is_file())
}

fn which_in_path(exe: &str) -> bool {
    let Some(path_var) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&path_var).any(|dir| dir.join(exe).is_file())
}
