//! Windows PTY implementation — ConPTY (Windows 10 1809+).
//!
//! Uses CreatePseudoConsole + CreateProcessW to spawn a shell under
//! a pseudo-console, matching upstream's node-pty ConPTY integration.

#![cfg(windows)]

use super::keys::{KeyEvent, StdinKind, decode_key_event};
use super::{PtyHandle, PtyResult, RawDescriptor, Waker};
use std::mem;
use std::ptr;
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Storage::FileSystem::*;
use windows_sys::Win32::System::Console::*;
use windows_sys::Win32::System::Diagnostics::ToolHelp::*;
use windows_sys::Win32::System::Pipes::*;
use windows_sys::Win32::System::Threading::*;

const PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE: usize = 0x00020016;

/// Probe what stdin is. A console input buffer is the only handle kind
/// `GetConsoleMode` succeeds on, which is exactly the kind
/// `ReadConsoleInputW` needs; everything else is classified for the byte
/// relay (#50).
fn classify_stdin(handle: HANDLE) -> StdinKind {
    unsafe {
        let valid = !handle.is_null() && handle != INVALID_HANDLE_VALUE;
        let mut mode: u32 = 0;
        let is_console = valid && GetConsoleMode(handle, &mut mode) != 0;
        let file_type = if valid {
            GetFileType(handle)
        } else {
            FILE_TYPE_UNKNOWN
        };
        StdinKind::from_parts(is_console, valid, file_type)
    }
}

/// Releases a process thread attribute list on drop.
///
/// `InitializeProcThreadAttributeList` allocates internal structures that
/// MSDN requires be released with `DeleteProcThreadAttributeList` before the
/// backing memory is freed. Nothing called it, so every spawn leaked — on the
/// success path and on both failure paths after initialization succeeded
/// (#75).
struct AttrListGuard {
    list: LPPROC_THREAD_ATTRIBUTE_LIST,
}

impl Drop for AttrListGuard {
    fn drop(&mut self) {
        unsafe { DeleteProcThreadAttributeList(self.list) };
    }
}

/// Reads a pipe on a thread of its own.
///
/// A pipe cannot be waited on. Its handle counts as signaled whether or not
/// there is anything to read, so the event loop never slept: an idle session
/// polled 400,000 times a second (#275). The thread blocks in `ReadFile` and
/// raises an event, which can be waited on.
struct Relay {
    shared: std::sync::Arc<RelayShared>,
    thread: Option<std::thread::JoinHandle<()>>,
}

struct RelayShared {
    state: std::sync::Mutex<RelayState>,
    /// Bytes were taken out of a full buffer.
    room: std::sync::Condvar,
    /// Manual-reset event, set while there is something to report. Changed
    /// only with `state` locked.
    ready: HANDLE,
}

#[derive(Default)]
struct RelayState {
    bytes: std::collections::VecDeque<u8>,
    ended: bool,
    /// Nobody will read any more: do not wait for room.
    abandoned: bool,
}

// SAFETY: an event handle may be used from any thread.
unsafe impl Send for RelayShared {}
unsafe impl Sync for RelayShared {}

impl RelayShared {
    fn state(&self) -> std::sync::MutexGuard<'_, RelayState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl Drop for RelayShared {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.ready) };
    }
}

impl Relay {
    /// Unread bytes at which reading pauses, so that a program writing faster
    /// than the terminal can show it is slowed down instead.
    const LIMIT: usize = 64 * 1024;

    fn start(source: HANDLE) -> PtyResult<Self> {
        let ready = unsafe { CreateEventW(ptr::null(), TRUE, FALSE, ptr::null()) };
        if ready.is_null() {
            return Err("CreateEventW failed".into());
        }
        let shared = std::sync::Arc::new(RelayShared {
            state: Default::default(),
            room: Default::default(),
            ready,
        });
        let source = source as isize;
        let relay = shared.clone();
        let thread = std::thread::spawn(move || {
            let mut buf = vec![0u8; 16 * 1024];
            loop {
                let mut n: u32 = 0;
                let ok = unsafe {
                    ReadFile(
                        source as HANDLE,
                        buf.as_mut_ptr(),
                        buf.len() as u32,
                        &mut n,
                        ptr::null_mut(),
                    )
                };
                let mut state = relay.state();
                state.bytes.extend(&buf[..n as usize]);
                // Zero bytes without an error is an empty write, not the end.
                state.ended = ok == 0;
                unsafe { SetEvent(relay.ready) };
                if state.ended {
                    return;
                }
                while state.bytes.len() >= Self::LIMIT && !state.abandoned {
                    state = relay.room.wait(state).unwrap_or_else(|e| e.into_inner());
                }
                if state.abandoned {
                    state.bytes.clear();
                }
            }
        });
        Ok(Self {
            shared,
            thread: Some(thread),
        })
    }

    /// Take what has arrived, without waiting. -1 once the pipe has ended.
    fn read(&self, buf: &mut [u8]) -> isize {
        let mut state = self.shared.state();
        let n = buf.len().min(state.bytes.len());
        for (to, from) in buf.iter_mut().zip(state.bytes.drain(..n)) {
            *to = from;
        }
        // The end is reported by a read of its own, once.
        if state.bytes.is_empty() && !(state.ended && n > 0) {
            unsafe { ResetEvent(self.shared.ready) };
        }
        self.shared.room.notify_one();
        if n == 0 && state.ended {
            -1
        } else {
            n as isize
        }
    }

    /// Keep reading, but for nobody.
    fn abandon(&self) {
        self.shared.state().abandoned = true;
        self.shared.room.notify_one();
    }
}

pub struct WindowsPty {
    hpc: HPCON,
    child_process: HANDLE,
    child_thread: HANDLE,
    pty_input_write: HANDLE,
    pty_output_read: HANDLE,
    output: Relay,
    /// The child has been waited for, so its handle stays signaled.
    exited: std::cell::Cell<bool>,
    stdin_handle: HANDLE,
    /// Set when stdin is a pipe.
    stdin_relay: Option<Relay>,
    /// How stdin must be read — console events, a byte relay, or nothing (#50).
    stdin_kind: StdinKind,
    /// Set once the byte relay hits EOF/error so poll stops signaling it.
    stdin_eof: std::cell::Cell<bool>,
    /// High half of a UTF-16 surrogate pair, awaiting its low half.
    pending_surrogate: std::cell::Cell<u16>,
    /// Auto-reset event in every wait set; `waker` signals it (#226).
    wake_event: HANDLE,
    waker: Waker,
}

/// An auto-reset event that ends `WaitForMultipleObjects` in `poll`.
pub struct WakeSource {
    event: HANDLE,
}

// SAFETY: an event handle may be signaled from any thread.
unsafe impl Send for WakeSource {}
unsafe impl Sync for WakeSource {}

impl WakeSource {
    pub(super) fn wake(&self) {
        unsafe { SetEvent(self.event) };
    }
}

impl Drop for WakeSource {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.event) };
    }
}

/// Write to the outer console.
pub fn write_terminal(data: &[u8]) {
    use std::io::Write;
    let mut out = std::io::stdout().lock();
    out.write_all(data).ok();
    out.flush().ok();
}

impl WindowsPty {
    pub fn spawn(
        _bin: &str,
        argv: &[String],
        env: &[(String, String)],
        rows: u16,
        cols: u16,
    ) -> PtyResult<Self> {
        unsafe {
            // Create pipes for ConPTY I/O.
            let mut pty_input_read: HANDLE = INVALID_HANDLE_VALUE;
            let mut pty_input_write: HANDLE = INVALID_HANDLE_VALUE;
            let mut pty_output_read: HANDLE = INVALID_HANDLE_VALUE;
            let mut pty_output_write: HANDLE = INVALID_HANDLE_VALUE;

            if CreatePipe(&mut pty_input_read, &mut pty_input_write, ptr::null(), 0) == 0 {
                return Err("CreatePipe (input) failed".into());
            }
            if CreatePipe(&mut pty_output_read, &mut pty_output_write, ptr::null(), 0) == 0 {
                CloseHandle(pty_input_read);
                CloseHandle(pty_input_write);
                return Err("CreatePipe (output) failed".into());
            }

            // Create the pseudo-console.
            let size = COORD {
                X: cols as i16,
                Y: rows as i16,
            };
            let mut hpc: HPCON = 0;
            let hr = CreatePseudoConsole(size, pty_input_read, pty_output_write, 0, &mut hpc);
            if hr != 0 {
                CloseHandle(pty_input_read);
                CloseHandle(pty_input_write);
                CloseHandle(pty_output_read);
                CloseHandle(pty_output_write);
                return Err(format!("CreatePseudoConsole failed: HRESULT 0x{:08x}", hr).into());
            }

            // Close pipe ends the child will use — parent keeps
            // pty_input_write (→ child stdin) and pty_output_read (← child stdout).
            CloseHandle(pty_input_read);
            CloseHandle(pty_output_write);

            // Prepare the process attribute list with the ConPTY handle.
            let mut attr_size: usize = 0;
            InitializeProcThreadAttributeList(ptr::null_mut(), 1, 0, &mut attr_size);
            let attr_buf = vec![0u8; attr_size];
            let attr_list: LPPROC_THREAD_ATTRIBUTE_LIST = attr_buf.as_ptr() as _;

            if InitializeProcThreadAttributeList(attr_list as _, 1, 0, &mut attr_size) == 0 {
                ClosePseudoConsole(hpc);
                CloseHandle(pty_input_write);
                CloseHandle(pty_output_read);
                return Err("InitializeProcThreadAttributeList failed".into());
            }

            // Initialized: the internals must be deleted before `attr_buf`
            // drops. Declared after it, so the guard drops first on every
            // path out of this scope (both error returns and success).
            let _attr_guard = AttrListGuard { list: attr_list };

            if UpdateProcThreadAttribute(
                attr_list as _,
                0,
                PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE,
                hpc as *const _,
                mem::size_of::<HPCON>(),
                ptr::null_mut(),
                ptr::null(),
            ) == 0
            {
                ClosePseudoConsole(hpc);
                CloseHandle(pty_input_write);
                CloseHandle(pty_output_read);
                return Err("UpdateProcThreadAttribute failed".into());
            }

            // Build the command line as a wide string, quoting any
            // arguments that contain spaces or quotes.
            let cmd_line = argv
                .iter()
                .map(|arg| {
                    if arg.contains(' ') || arg.contains('"') {
                        format!("\"{}\"", arg.replace('"', "\\\""))
                    } else {
                        arg.clone()
                    }
                })
                .collect::<Vec<_>>()
                .join(" ");
            let mut cmd_wide: Vec<u16> =
                cmd_line.encode_utf16().chain(std::iter::once(0)).collect();

            // Build environment block (null-separated, double-null terminated).
            let env_block = build_env_block(env);

            let mut si: STARTUPINFOEXW = mem::zeroed();
            si.StartupInfo.cb = mem::size_of::<STARTUPINFOEXW>() as u32;
            si.lpAttributeList = attr_list as _;
            // Without this the child gets copies of our own standard handles.
            // Where those are pipes, as under mintty, its output went there
            // directly and never passed through the pseudo-console.
            si.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
            si.StartupInfo.hStdInput = INVALID_HANDLE_VALUE;
            si.StartupInfo.hStdOutput = INVALID_HANDLE_VALUE;
            si.StartupInfo.hStdError = INVALID_HANDLE_VALUE;

            let mut pi: PROCESS_INFORMATION = mem::zeroed();

            let flags = EXTENDED_STARTUPINFO_PRESENT | CREATE_UNICODE_ENVIRONMENT;

            let ok = CreateProcessW(
                ptr::null(),
                cmd_wide.as_mut_ptr(),
                ptr::null(),
                ptr::null(),
                FALSE,
                flags,
                env_block.as_ptr() as *const _,
                ptr::null(),
                &si.StartupInfo as *const _,
                &mut pi,
            );

            if ok == 0 {
                ClosePseudoConsole(hpc);
                CloseHandle(pty_input_write);
                CloseHandle(pty_output_read);
                return Err(
                    format!("CreateProcessW failed: {}", std::io::Error::last_os_error()).into(),
                );
            }

            let stdin_handle = GetStdHandle(STD_INPUT_HANDLE);
            let stdin_kind = classify_stdin(stdin_handle);
            let stdin_relay = match stdin_kind {
                StdinKind::Pipe => Some(Relay::start(stdin_handle)?),
                _ => None,
            };
            let wake_event = CreateEventW(ptr::null(), FALSE, FALSE, ptr::null());
            let waker = if wake_event.is_null() {
                Waker::noop()
            } else {
                // The source owns the handle and closes it when the last
                // waker is gone; `wake_event` is only used while `self` lives.
                Waker::from_source(std::sync::Arc::new(WakeSource { event: wake_event }))
            };

            Ok(Self {
                wake_event,
                waker,
                hpc,
                child_process: pi.hProcess,
                child_thread: pi.hThread,
                pty_input_write,
                pty_output_read,
                output: Relay::start(pty_output_read)?,
                exited: std::cell::Cell::new(false),
                stdin_handle,
                stdin_relay,
                stdin_kind,
                stdin_eof: std::cell::Cell::new(false),
                pending_surrogate: std::cell::Cell::new(0),
            })
        }
    }

    /// Byte relay for stdin that is not a console input buffer: a pipe
    /// (mintty / standalone Git Bash), a redirected file, or a device. Bytes
    /// are forwarded verbatim into the PTY, which is exactly what those
    /// sources carry — already-encoded keys, not console events (#50).
    fn read_stdin_bytes(&self, buf: &mut [u8]) -> isize {
        unsafe {
            if self.stdin_eof.get() {
                return -1;
            }
            if let Some(relay) = &self.stdin_relay {
                let n = relay.read(buf);
                if n < 0 {
                    // Broken pipe — nothing more will ever arrive.
                    self.stdin_eof.set(true);
                }
                return n;
            }
            let mut read: u32 = 0;
            let ok = ReadFile(
                self.stdin_handle,
                buf.as_mut_ptr(),
                buf.len() as u32,
                &mut read,
                ptr::null_mut(),
            );
            if ok == 0 || read == 0 {
                // Error or EOF: latch it so poll() drops stdin from its wait
                // set instead of reporting readiness nothing can consume.
                self.stdin_eof.set(true);
                return -1;
            }
            read as isize
        }
    }

    /// The console-input-buffer path: KEY_EVENT records to VT bytes.
    fn read_console_events(&self, buf: &mut [u8]) -> isize {
        unsafe {
            // Read console input events directly — no relay thread/pipe.
            // ReadConsoleInputW returns individual INPUT_RECORD events
            // regardless of console mode, so it never blocks on line
            // input. Non-key events are consumed and discarded.
            let mut total: usize = 0;
            loop {
                // Stop if we'd overflow the buffer.
                if total + 16 > buf.len() {
                    break;
                }
                // Check for pending events before reading.
                let mut pending: u32 = 0;
                if GetNumberOfConsoleInputEvents(self.stdin_handle, &mut pending) == 0
                    || pending == 0
                {
                    break;
                }
                let mut rec: INPUT_RECORD = mem::zeroed();
                let mut num_read: u32 = 0;
                if ReadConsoleInputW(self.stdin_handle, &mut rec, 1, &mut num_read) == 0
                    || num_read == 0
                {
                    break;
                }
                // Only process key-down events.
                if rec.EventType != KEY_EVENT as u16 {
                    continue;
                }
                let key = rec.Event.KeyEvent;

                // Windows collapses auto-repeat into one record. Emitting the
                // key once dropped every repeat but the first.
                let repeat = key.wRepeatCount.max(1) as usize;

                // Decoding lives in keys::decode_key_event so it stays
                // unit-testable off-Windows; in particular a vk=0 record that
                // carries a character is real text (paste / IME / unmapped
                // characters), not synthetic noise.
                let event = KeyEvent {
                    key_down: key.bKeyDown,
                    repeat_count: key.wRepeatCount,
                    virtual_key_code: key.wVirtualKeyCode,
                    control_key_state: key.dwControlKeyState,
                    unicode_char: key.uChar.UnicodeChar,
                };
                let mut scratch = [0u8; 8];
                let Some(bytes) = decode_key_event(&self.pending_surrogate, event, &mut scratch)
                else {
                    continue;
                };

                for _ in 0..repeat {
                    if total + bytes.len() > buf.len() {
                        break;
                    }
                    buf[total..total + bytes.len()].copy_from_slice(bytes);
                    total += bytes.len();
                }
            }
            if total == 0 { -1 } else { total as isize }
        }
    }
}

/// Build the child's environment block (null-separated, double-null
/// terminated).
///
/// Windows uses the FIRST occurrence of a duplicate key, so overrides come
/// before inherited vars. Keys are uppercased (Windows env vars are
/// case-insensitive) to deduplicate, and the sorted output satisfies
/// Windows' expectation of a sorted environment block.
///
/// Inherited variables go through `vars_os` with lossy conversion: `vars()`
/// panics the whole process when any variable is not valid Unicode, and one
/// stray variable in the environment must not take the wrapper down (#76).
fn build_env_block(overrides: &[(String, String)]) -> Vec<u16> {
    let mut env_map = std::collections::BTreeMap::<String, String>::new();
    // Overrides first — these must win.
    for (k, v) in overrides {
        env_map.insert(k.to_uppercase(), v.clone());
    }
    // Inherit parent vars only if not already overridden.
    for (k, v) in std::env::vars_os() {
        let k = k.to_string_lossy().into_owned();
        let v = v.to_string_lossy().into_owned();
        env_map.entry(k.to_uppercase()).or_insert(v);
    }
    let mut env_block: Vec<u16> = Vec::new();
    for (k, v) in &env_map {
        let entry = format!("{}={}", k, v);
        env_block.extend(entry.encode_utf16());
        env_block.push(0);
    }
    env_block.push(0); // double-null terminator
    env_block
}

impl PtyHandle for WindowsPty {
    fn output_fd(&self) -> RawDescriptor {
        self.pty_output_read as _
    }

    fn stdin_fd(&self) -> RawDescriptor {
        self.stdin_handle as _
    }

    fn pty_write(&self, data: &[u8]) {
        let mut written: u32 = 0;
        unsafe {
            // Loop like the Unix implementation: `WriteFile` may report a
            // short write on a full pipe, and its failure was ignored
            // entirely, so the remainder of a keystroke burst was dropped.
            let mut offset = 0usize;
            while offset < data.len() {
                let ok = WriteFile(
                    self.pty_input_write,
                    data[offset..].as_ptr(),
                    (data.len() - offset) as u32,
                    &mut written,
                    ptr::null_mut(),
                );
                if ok == 0 || written == 0 {
                    break;
                }
                offset += written as usize;
            }
        }
    }

    fn resize(&self, rows: u16, cols: u16) {
        let size = COORD {
            X: cols as i16,
            Y: rows as i16,
        };
        unsafe { ResizePseudoConsole(self.hpc, size) };
    }

    fn try_wait(&mut self) -> Option<i32> {
        unsafe {
            let result = WaitForSingleObject(self.child_process, 0);
            if result == WAIT_OBJECT_0 {
                let mut exit_code: u32 = 0;
                GetExitCodeProcess(self.child_process, &mut exit_code);
                self.exited.set(true);
                Some(exit_code as i32)
            } else {
                None
            }
        }
    }

    fn poll(&self, timeout_ms: i32) -> (bool, bool) {
        // Console input handles are signaled when ANY event (key, mouse,
        // focus, resize) is queued — read_stdin() filters for key-down events
        // via ReadConsoleInputW.
        //
        // stdin that cannot be read (no handle, or a relayed stream that
        // hit EOF/error) stays out of the wait set: an invalid handle
        // makes the whole wait fail instantly and forever, starving PTY
        // reads until the screen freezes, and a spent file/device handle
        // is signaled permanently, which spun one core at 100% (#50).
        let output = self.output.shared.ready;
        let stdin =
            self.stdin_kind
                .pollable(self.stdin_eof.get())
                .then(|| match &self.stdin_relay {
                    Some(relay) => relay.shared.ready,
                    None => self.stdin_handle,
                });
        let mut handles = vec![output];
        handles.extend(stdin);
        // Finished suggestions, and the shell's exit, end the wait too.
        if !self.wake_event.is_null() {
            handles.push(self.wake_event);
        }
        if !self.exited.get() {
            handles.push(self.child_process);
        }
        let signaled =
            |handle, timeout| unsafe { WaitForSingleObject(handle, timeout) == WAIT_OBJECT_0 };
        let result = unsafe {
            WaitForMultipleObjects(
                handles.len() as u32,
                handles.as_ptr(),
                FALSE,
                timeout_ms as u32,
            )
        };
        if result == WAIT_FAILED {
            // A failing wait must degrade rather than wedge or busy-spin:
            // wait for the PTY alone so output keeps flowing (#50).
            return (signaled(output, timeout_ms.max(1) as u32), false);
        }
        // Only the first signaled handle is reported; look at both.
        (
            signaled(output, 0),
            stdin.is_some_and(|handle| signaled(handle, 0)),
        )
    }

    fn read_pty(&self, buf: &mut [u8]) -> isize {
        self.output.read(buf)
    }

    fn read_stdin(&self, buf: &mut [u8]) -> isize {
        match self.stdin_kind {
            StdinKind::Console => self.read_console_events(buf),
            StdinKind::Pipe | StdinKind::Stream => self.read_stdin_bytes(buf),
            StdinKind::None => -1,
        }
    }

    fn close(&mut self) {
        unsafe {
            // node-pty PR #415 two-thread shutdown: ClosePseudoConsole
            // emits a final frame on the output pipe and blocks until
            // it's consumed. The relay thread reads it, then ends with the
            // pipe.
            CloseHandle(self.pty_input_write);
            self.output.abandon();
            ClosePseudoConsole(self.hpc);
            if let Some(thread) = self.output.thread.take() {
                let _ = thread.join();
            }

            CloseHandle(self.pty_output_read);
            CloseHandle(self.child_process);
            CloseHandle(self.child_thread);
        }
    }

    fn waker(&self) -> Waker {
        self.waker.clone()
    }
}

/// The file name of the parent's executable, e.g. `pwsh.exe`.
pub fn parent_process_name() -> Option<String> {
    let mut processes = Vec::new();
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snapshot == INVALID_HANDLE_VALUE {
            return None;
        }
        let mut entry: PROCESSENTRY32W = mem::zeroed();
        entry.dwSize = mem::size_of::<PROCESSENTRY32W>() as u32;
        let mut more = Process32FirstW(snapshot, &mut entry) != 0;
        while more {
            let name = &entry.szExeFile;
            let len = name.iter().position(|c| *c == 0).unwrap_or(name.len());
            processes.push((
                entry.th32ProcessID,
                entry.th32ParentProcessID,
                String::from_utf16_lossy(&name[..len]),
            ));
            more = Process32NextW(snapshot, &mut entry) != 0;
        }
        CloseHandle(snapshot);
    }
    let own = std::process::id();
    let (_, parent, _) = processes.iter().find(|(id, ..)| *id == own)?;
    let (.., name) = processes.iter().find(|(id, ..)| id == parent)?;
    Some(name.clone())
}

/// Saved original console modes for restore.
static mut ORIG_INPUT_MODE: u32 = 0;
static mut ORIG_OUTPUT_MODE: u32 = 0;
static mut INPUT_MODE_SAVED: bool = false;
static mut OUTPUT_MODE_SAVED: bool = false;

pub fn term_size() -> Option<(u16, u16)> {
    unsafe {
        let h = GetStdHandle(STD_OUTPUT_HANDLE);
        let mut info: CONSOLE_SCREEN_BUFFER_INFO = mem::zeroed();
        if GetConsoleScreenBufferInfo(h, &mut info) != 0 {
            let cols = (info.srWindow.Right - info.srWindow.Left + 1) as u16;
            let rows = (info.srWindow.Bottom - info.srWindow.Top + 1) as u16;
            if cols > 0 && rows > 0 {
                return Some((cols, rows));
            }
        }
        None
    }
}

/// Enable raw mode. Returns false when stdin has no console mode (piped or
/// missing stdin), which the caller treats as fatal (#50/#61).
pub fn enable_raw_mode() -> bool {
    unsafe {
        // Save and modify input and output INDEPENDENTLY — in Git
        // Bash (MSYS2), stdout may be a pipe so GetConsoleMode fails
        // on it. We must still change the input mode to disable echo
        // and VT input artifacts.
        let mut input_ok = false;
        let h_in = GetStdHandle(STD_INPUT_HANDLE);
        if GetConsoleMode(h_in, std::ptr::addr_of_mut!(ORIG_INPUT_MODE)) != 0 {
            INPUT_MODE_SAVED = true;
            input_ok = SetConsoleMode(h_in, ENABLE_WINDOW_INPUT) != 0;
        }
        let h_out = GetStdHandle(STD_OUTPUT_HANDLE);
        if GetConsoleMode(h_out, std::ptr::addr_of_mut!(ORIG_OUTPUT_MODE)) != 0 {
            OUTPUT_MODE_SAVED = true;
            // Enable VT output (needed for powershell.exe). Do NOT
            // set DISABLE_NEWLINE_AUTO_RETURN — causes flash on exit.
            SetConsoleMode(h_out, ORIG_OUTPUT_MODE | ENABLE_VIRTUAL_TERMINAL_PROCESSING);
        }
        input_ok
    }
}

pub fn disable_raw_mode() {
    unsafe {
        if INPUT_MODE_SAVED {
            let h_in = GetStdHandle(STD_INPUT_HANDLE);
            SetConsoleMode(h_in, ORIG_INPUT_MODE);
        }
        if OUTPUT_MODE_SAVED {
            let h_out = GetStdHandle(STD_OUTPUT_HANDLE);
            SetConsoleMode(h_out, ORIG_OUTPUT_MODE);
        }
    }
}

pub fn install_signal_handlers() {
    // On Windows, Ctrl-C is handled by SetConsoleCtrlHandler.
    // With ENABLE_PROCESSED_INPUT disabled it normally arrives as a key event
    // and is forwarded through ConPTY. If Windows still delivers a console
    // control event, consume Ctrl-C/Ctrl-Break so the wrapper does not die
    // before the child shell can handle the interrupt.
    unsafe extern "system" fn handler(ctrl_type: u32) -> windows_sys::core::BOOL {
        match ctrl_type {
            CTRL_C_EVENT | CTRL_BREAK_EVENT => TRUE,
            _ => {
                disable_raw_mode();
                FALSE
            }
        }
    }
    unsafe {
        SetConsoleCtrlHandler(Some(handler), TRUE);
    }
}

/// Search known Git Bash installation paths (matches upstream's gitBashPath).
#[cfg(windows)]
pub fn find_git_bash() -> Option<String> {
    let candidates = [
        ("ProgramW6432", r"Git\bin\bash.exe"),
        ("ProgramW6432", r"Git\usr\bin\bash.exe"),
        ("ProgramFiles", r"Git\bin\bash.exe"),
        ("ProgramFiles(x86)", r"Git\bin\bash.exe"),
        ("LocalAppData", r"Programs\Git\bin\bash.exe"),
        ("UserProfile", r"scoop\apps\git\current\bin\bash.exe"),
        (
            "UserProfile",
            r"scoop\apps\git-with-openssh\current\bin\bash.exe",
        ),
    ];
    for (env_var, suffix) in &candidates {
        if let Ok(base) = std::env::var(env_var) {
            let path = std::path::Path::new(&base).join(suffix);
            if path.exists() {
                return Some(path.to_string_lossy().into_owned());
            }
        }
    }
    None
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    fn entries(block: &[u16]) -> Vec<String> {
        String::from_utf16_lossy(block)
            .split('\0')
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect()
    }

    /// Overrides must win over inherited variables even though Windows
    /// matches keys case-insensitively, and the emitted block must stay
    /// sorted (CreateProcessW requires it).
    #[test]
    fn overrides_win_over_inherited_vars() {
        // PATH exists in every Windows environment.
        let block = build_env_block(&[("pAtH".into(), r"C:\override".into())]);
        let all = entries(&block);
        let path_entries: Vec<_> = all.iter().filter(|e| e.starts_with("PATH=")).collect();
        assert_eq!(path_entries, [r"PATH=C:\override"]);

        let keys: Vec<String> = all
            .iter()
            .map(|e| e.split('=').next().unwrap_or_default().to_uppercase())
            .collect();
        let mut sorted = keys.clone();
        sorted.sort();
        assert_eq!(keys, sorted);
    }

    /// The block is double-null terminated as CreateProcessW requires.
    #[test]
    fn block_is_double_null_terminated() {
        let block = build_env_block(&[]);
        assert_eq!(&block[block.len() - 2..], &[0, 0]);
        assert!(!entries(&block).is_empty());
    }
}

/// These drive real shells through ConPTY, which nothing else in the suite
/// does.
#[cfg(test)]
mod conpty_tests {
    use super::*;
    use std::time::{Duration, Instant};

    fn spawn(argv: &[&str]) -> WindowsPty {
        let argv: Vec<_> = argv.iter().map(|arg| arg.to_string()).collect();
        WindowsPty::spawn(&argv[0], &argv, &[], 30, 100).unwrap()
    }

    struct Seen {
        screen: vt100::Parser,
    }

    impl Seen {
        fn text(&self) -> String {
            self.screen.screen().contents()
        }

        fn wait(&mut self, pty: &WindowsPty, done: impl Fn(&str) -> bool) -> bool {
            let started = Instant::now();
            let mut buf = vec![0; 4096];
            while !done(&self.text()) {
                if started.elapsed() > Duration::from_secs(30) {
                    return false;
                }
                let n = pty.read_pty(&mut buf);
                if n > 0 {
                    self.screen.process(&buf[..n as usize]);
                } else {
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
            true
        }
    }

    fn seen() -> Seen {
        Seen {
            screen: vt100::Parser::new(30, 100, 0),
        }
    }

    /// #275: how often does an idle session wake up?
    #[test]
    fn idle_session_sleeps() {
        let mut pty = spawn(&["cmd.exe", "/Q", "/K", "prompt $G"]);
        let mut seen = seen();
        assert!(
            seen.wait(&pty, |text| text.contains('>')),
            "{}",
            seen.text()
        );
        std::thread::sleep(Duration::from_secs(1));
        let mut buf = vec![0; 4096];
        while pty.read_pty(&mut buf) > 0 {}
        let started = Instant::now();
        let (mut polls, mut pty_ready) = (0, 0);
        while started.elapsed() < Duration::from_secs(1) {
            let (output, input) = pty.poll(crate::platform::IDLE_POLL_MS);
            if output {
                pty_ready += 1;
                pty.read_pty(&mut buf);
            }
            if input {
                pty.read_stdin(&mut buf);
            }
            polls += 1;
        }
        eprintln!("idle: {polls} polls in a second, {pty_ready} of them for output");
        pty.close();
        assert!(polls < 20, "{polls} polls, {pty_ready} for output");
    }

    /// The shell's exit ends the wait, and its last output is not lost.
    #[test]
    fn exit_is_noticed_at_once_and_output_is_complete() {
        let script = "for /L %i in (1,1,3000) do @echo line %i";
        let mut pty = spawn(&["cmd.exe", "/Q", "/C", script]);
        let mut buf = vec![0; 4096];
        let mut seen = seen();
        let started = Instant::now();
        while pty.try_wait().is_none() {
            assert!(started.elapsed() < Duration::from_secs(60));
            if pty.poll(10_000).0 {
                let n = pty.read_pty(&mut buf);
                seen.screen.process(&buf[..n.max(0) as usize]);
            }
        }
        assert!(
            started.elapsed() < Duration::from_secs(9),
            "waited for the timeout"
        );
        let complete = seen.wait(&pty, |text| text.contains("line 3000"));
        pty.close();
        assert!(complete, "{}", seen.text());
    }

    /// Which byte erases one character? ConPTY turns it into a key press.
    #[test]
    fn erase_byte_deletes_one_character() {
        for (shell, argv, prompt) in [
            (
                "powershell",
                &["powershell.exe", "-NoLogo", "-NoProfile"][..],
                "> ",
            ),
            ("cmd", &["cmd.exe", "/Q", "/K", "prompt $G$S"][..], "> "),
        ] {
            for erase in ["\x7f", "\x08"] {
                let mut pty = spawn(argv);
                let mut seen = seen();
                assert!(
                    seen.wait(&pty, |text| text.ends_with(prompt.trim_end())
                        || text.ends_with(prompt)),
                    "{shell}: {}",
                    seen.text()
                );
                std::thread::sleep(Duration::from_millis(1500));
                pty.pty_write(b"echo one two");
                assert!(seen.wait(&pty, |text| text.contains("echo one two")));
                pty.pty_write(format!("{erase}X").as_bytes());
                assert!(
                    seen.wait(&pty, |text| text.contains('X')),
                    "{}",
                    seen.text()
                );
                std::thread::sleep(Duration::from_millis(300));
                seen.wait(&pty, |_| true);
                let text = seen.text();
                let one = text.contains("echo one twX");
                pty.close();
                assert_eq!(one, erase == "\x7f", "{shell} after {erase:?}: {text}");
            }
        }
    }
}
