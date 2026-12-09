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

        // ConPTY duplicates these handles internally; close our copies of the PTY-side ends.
        unsafe {
            CloseHandle(pty_in_read);
            CloseHandle(pty_out_write);
        }

        if hr != 0 {
            unsafe {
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

        let mut pi: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };
        let mut cmd_wide: Vec<u16> = shell_cmd.encode_utf16().chain(std::iter::once(0)).collect();

        let created = unsafe {
            CreateProcessW(
                null(),
                cmd_wide.as_mut_ptr(),
                null(),
                null(),
                0,
                EXTENDED_STARTUPINFO_PRESENT,
                null(),
                null(),
                &mut si.StartupInfo,
                &mut pi,
            )
        };

        unsafe {
            DeleteProcThreadAttributeList(attr_list);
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

/// Picks the best available default Windows shell.
pub fn default_shell() -> &'static str {
    if which_in_path("pwsh.exe") {
        "pwsh.exe"
    } else if which_in_path("powershell.exe") {
        "powershell.exe"
    } else {
        "cmd.exe"
    }
}

fn which_in_path(exe: &str) -> bool {
    let Some(path_var) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&path_var).any(|dir| dir.join(exe).is_file())
}
