//! Pastes text through the clipboard and puts the previous contents back.
//!
//! The text is offered with delayed rendering: Windows asks for it only when an application reads
//! it. That shows whether the paste was taken and when the clipboard can safely be restored.

use crate::windows::win32_ffi as ffi;
use std::cell::{Cell, RefCell};
use std::ptr::{copy_nonoverlapping, null};
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant};

const OPEN_ATTEMPTS: u32 = 10;
/// Another program may hold the clipboard; giving up here would lose the user's contents.
const RESTORE_ATTEMPTS: u32 = 100;
const OPEN_RETRY: Duration = Duration::from_millis(20);
const TAKE_TIMEOUT: Duration = Duration::from_millis(2_000);
const EARLY_READERS: Duration = Duration::from_millis(60);
const MAX_WAIT: Duration = Duration::from_secs(10);
const INTERRUPT_GRACE: Duration = Duration::from_millis(100);
const PROBE_INTERVAL: Duration = Duration::from_millis(250);
const PROBE_TIMEOUT_MS: u32 = 100;
/// Keeps the text available after the first read, for applications that read it twice.
const SETTLE: Duration = Duration::from_millis(250);
const HISTORY_MARKERS: [&str; 3] = [
    "ExcludeClipboardContentFromMonitorProcessing",
    "CanIncludeInClipboardHistory",
    "CanUploadToCloudClipboard",
];
const MAX_SAVED_BYTES: usize = 32 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PasteOutcome {
    Pasted,
    /// The window responded but did not read the text, so nothing was inserted.
    NotTaken,
    /// The shortcut was sent, but it is not known whether the window inserted the text.
    Unknown,
    /// The clipboard was busy or holds contents that could not be put back. Nothing was changed.
    Unavailable,
    /// The paste shortcut was not sent.
    NotSent,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Reader {
    Nobody,
    /// Opened the clipboard without naming a window, as Chromium and Electron applications do.
    Anonymous,
    /// A clipboard manager, remote desktop, or a window hosted by another process.
    Other,
    Target,
}

thread_local! {
    static OFFERED: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
    static TARGET_PID: Cell<u32> = const { Cell::new(0) };
    static READ_BY: Cell<Reader> = const { Cell::new(Reader::Nobody) };
}

/// Hidden message-only window that owns the offered text on the calling thread.
struct OwnerWindow(isize);

impl OwnerWindow {
    fn create() -> Option<Self> {
        let class = wide("STATIC");
        let hwnd = unsafe {
            ffi::CreateWindowExW(
                0,
                class.as_ptr(),
                null(),
                0,
                0,
                0,
                0,
                0,
                ffi::HWND_MESSAGE,
                0,
                0,
                null(),
            )
        };
        if hwnd == 0 {
            return None;
        }
        let proc: unsafe extern "system" fn(isize, u32, usize, isize) -> isize = owner_proc;
        unsafe { ffi::SetWindowLongPtrW(hwnd, ffi::GWLP_WNDPROC, proc as usize as isize) };
        Some(Self(hwnd))
    }

    fn open(&self, attempts: u32) -> Option<OpenClipboard> {
        for attempt in 0..attempts {
            if attempt > 0 {
                self.pump();
                thread::sleep(OPEN_RETRY);
            }
            if unsafe { ffi::OpenClipboard(self.0) } != 0 {
                return Some(OpenClipboard);
            }
        }
        None
    }

    fn pump(&self) {
        let mut msg = ffi::MSG::default();
        while unsafe { ffi::PeekMessageW(&mut msg, self.0, 0, 0, ffi::PM_REMOVE) } != 0 {
            unsafe { ffi::DispatchMessageW(&msg) };
        }
    }

    fn owns_clipboard(&self) -> bool {
        unsafe { ffi::GetClipboardOwner() == self.0 }
    }
}

impl Drop for OwnerWindow {
    fn drop(&mut self) {
        unsafe { ffi::DestroyWindow(self.0) };
        OFFERED.with_borrow_mut(Vec::clear);
    }
}

struct OpenClipboard;

impl Drop for OpenClipboard {
    fn drop(&mut self) {
        unsafe { ffi::CloseClipboard() };
    }
}

unsafe extern "system" fn owner_proc(hwnd: isize, msg: u32, wparam: usize, lparam: isize) -> isize {
    if msg == ffi::WM_RENDERFORMAT && wparam == ffi::CF_UNICODETEXT as usize {
        // The reading application has the clipboard open; only the data may be set here.
        if OFFERED.with_borrow(|bytes| put(ffi::CF_UNICODETEXT, bytes)) {
            let reader = process_of(unsafe { ffi::GetOpenClipboardWindow() });
            READ_BY.set(match reader {
                0 => Reader::Anonymous,
                pid if pid == TARGET_PID.get() => Reader::Target,
                _ => Reader::Other,
            });
        }
        return 0;
    }
    unsafe { ffi::DefWindowProcW(hwnd, msg, wparam, lparam) }
}

/// Pastes `text` into the focused window. `send_paste` presses the paste shortcut and returns
/// whether it may have reached the window. `interrupted` ends the wait early.
///
/// The second value is false when the previous clipboard contents could not be put back.
pub fn paste(
    text: &str,
    send_paste: impl FnOnce() -> bool,
    interrupted: impl Fn() -> bool,
) -> (PasteOutcome, bool) {
    static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());
    let _turn = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());

    let target = unsafe { ffi::GetForegroundWindow() };
    let Some(window) = OwnerWindow::create() else {
        return (PasteOutcome::Unavailable, true);
    };
    let mut previous = {
        let Some(_open) = window.open(OPEN_ATTEMPTS) else {
            return (PasteOutcome::Unavailable, true);
        };
        let Some(saved) = save() else {
            return (PasteOutcome::Unavailable, true);
        };
        // Windows text uses CRLF; a lone LF shows as one line in classic edit controls.
        let text = text.replace("\r\n", "\n").replace('\n', "\r\n");
        OFFERED.set(wide(&text).into_iter().flat_map(u16::to_le_bytes).collect());
        TARGET_PID.set(process_of(target));
        READ_BY.set(Reader::Nobody);
        let previous = Previous {
            window: &window,
            saved: Some(saved),
        };
        unsafe {
            ffi::EmptyClipboard();
            ffi::SetClipboardData(ffi::CF_UNICODETEXT, 0);
        }
        keep_out_of_history();
        previous
    };

    // Clipboard managers react to the change itself. Whoever reads before the shortcut is sent is
    // not pasting, and hides the later read by the target.
    let offered_at = Instant::now();
    while offered_at.elapsed() < EARLY_READERS {
        window.pump();
        thread::sleep(Duration::from_millis(5));
    }
    if READ_BY.get() != Reader::Nobody {
        READ_BY.set(Reader::Other);
    }

    let outcome = if window.owns_clipboard() && send_paste() {
        wait_for_reader(&window, target, interrupted)
    } else {
        PasteOutcome::NotSent
    };
    (outcome, previous.restore())
}

fn wait_for_reader(
    window: &OwnerWindow,
    target: isize,
    interrupted: impl Fn() -> bool,
) -> PasteOutcome {
    let started = Instant::now();
    let mut responsive_since = started;
    let mut next_probe = started + PROBE_INTERVAL;
    let mut taken_at = None;
    let mut interrupted_at = None;
    loop {
        window.pump();
        let now = Instant::now();
        if matches!(READ_BY.get(), Reader::Target | Reader::Anonymous) {
            taken_at.get_or_insert(now);
        }
        if interrupted() {
            interrupted_at.get_or_insert(now);
        }
        let stopping = interrupted_at.is_some_and(|at| now - at >= INTERRUPT_GRACE);
        if let Some(at) = taken_at {
            if stopping || now - at >= SETTLE {
                return PasteOutcome::Pasted;
            }
        } else if stopping || !window.owns_clipboard() || now - started >= MAX_WAIT {
            return PasteOutcome::Unknown;
        } else if now >= next_probe {
            // A busy window still has the shortcut queued. Restoring now would make it paste the
            // old contents, so the timeout only counts time in which the window responds.
            if !responds(target) {
                responsive_since = Instant::now();
            }
            next_probe = Instant::now() + PROBE_INTERVAL;
        } else if now - responsive_since >= TAKE_TIMEOUT {
            let same_window = unsafe { ffi::GetForegroundWindow() } == target;
            return if READ_BY.get() == Reader::Nobody && same_window {
                PasteOutcome::NotTaken
            } else {
                PasteOutcome::Unknown
            };
        }
        thread::sleep(Duration::from_millis(5));
    }
}

/// The user's clipboard contents, put back on `restore` or when dropped.
struct Previous<'a> {
    window: &'a OwnerWindow,
    saved: Option<Vec<(u32, Vec<u8>)>>,
}

impl Previous<'_> {
    fn restore(&mut self) -> bool {
        let Some(saved) = self.saved.take() else {
            return true;
        };
        // Leave the clipboard alone when someone copied something else in the meantime.
        if !self.window.owns_clipboard() {
            return true;
        }
        let Some(_open) = self.window.open(RESTORE_ATTEMPTS) else {
            return !self.window.owns_clipboard();
        };
        if !self.window.owns_clipboard() {
            return true;
        }
        unsafe { ffi::EmptyClipboard() };
        let mut complete = true;
        for (format, bytes) in &saved {
            complete &= put(*format, bytes);
        }
        // Markers alone would make an empty clipboard look like contents that cannot be saved.
        if !saved.is_empty() {
            keep_out_of_history();
        }
        complete
    }
}

impl Drop for Previous<'_> {
    fn drop(&mut self) {
        self.restore();
    }
}

fn process_of(hwnd: isize) -> u32 {
    let mut pid = 0;
    if hwnd != 0 {
        unsafe { ffi::GetWindowThreadProcessId(hwnd, &mut pid) };
    }
    pid
}

fn responds(hwnd: isize) -> bool {
    let mut result = 0;
    unsafe {
        ffi::SendMessageTimeoutW(
            hwnd,
            ffi::WM_NULL,
            0,
            0,
            ffi::SMTO_ABORTIFHUNG,
            PROBE_TIMEOUT_MS,
            &mut result,
        ) != 0
    }
}

/// Copies the formats people paste: text, HTML, RTF, images and files. Formats private to one
/// application, such as Excel cells, are not kept. Returns `None` when the clipboard holds only
/// those, too much, or contents that cannot be read, because that could not be put back.
fn save() -> Option<Vec<(u32, Vec<u8>)>> {
    if holds_no_contents() {
        return Some(Vec::new());
    }
    // Reading from a program that hangs would block this thread with the clipboard open.
    let owner = unsafe { ffi::GetClipboardOwner() };
    if owner != 0 && unsafe { ffi::IsHungAppWindow(owner) } != 0 {
        return None;
    }
    let mut saved = Vec::new();
    let mut total = 0;
    for format in [
        ffi::CF_UNICODETEXT,
        registered("HTML Format"),
        registered("Rich Text Format"),
        ffi::CF_HDROP,
        // Tells Explorer whether the files were cut or copied.
        registered("Preferred DropEffect"),
        registered("PNG"),
        ffi::CF_DIB,
    ] {
        if format == 0 || unsafe { ffi::IsClipboardFormatAvailable(format) } == 0 {
            continue;
        }
        let bytes = unsafe {
            let handle = ffi::GetClipboardData(format);
            let size = if handle == 0 {
                0
            } else {
                ffi::GlobalSize(handle)
            };
            total += size;
            if total > MAX_SAVED_BYTES {
                return None;
            }
            let source: *const u8 = if size == 0 {
                null()
            } else {
                ffi::GlobalLock(handle).cast()
            };
            if source.is_null() {
                return None;
            }
            let mut bytes = vec![0u8; size];
            copy_nonoverlapping(source, bytes.as_mut_ptr(), size);
            ffi::GlobalUnlock(handle);
            bytes
        };
        saved.push((format, bytes));
    }
    (!saved.is_empty()).then_some(saved)
}

/// Hands a copy of `bytes` to the clipboard, which owns the memory once it accepts it.
fn put(format: u32, bytes: &[u8]) -> bool {
    unsafe {
        let handle = ffi::GlobalAlloc(ffi::GMEM_MOVEABLE, bytes.len().max(1));
        if handle == 0 {
            return false;
        }
        let target: *mut u8 = ffi::GlobalLock(handle).cast();
        if !target.is_null() {
            copy_nonoverlapping(bytes.as_ptr(), target, bytes.len());
            ffi::GlobalUnlock(handle);
            if ffi::SetClipboardData(format, handle) != 0 {
                return true;
            }
        }
        ffi::GlobalFree(handle);
        false
    }
}

/// True when only bookkeeping is present. After an application clears the clipboard through OLE,
/// Windows still lists two formats of its own.
fn holds_no_contents() -> bool {
    let mut bookkeeping = vec![
        ffi::CF_LOCALE,
        registered("DataObject"),
        registered("Ole Private Data"),
    ];
    bookkeeping.extend(HISTORY_MARKERS.map(registered));
    let mut format = 0;
    loop {
        format = unsafe { ffi::EnumClipboardFormats(format) };
        if format == 0 {
            return true;
        }
        if !bookkeeping.contains(&format) {
            return false;
        }
    }
}

/// Asks clipboard history, cloud sync and clipboard managers to skip the current contents.
fn keep_out_of_history() {
    for name in HISTORY_MARKERS {
        let format = registered(name);
        if format != 0 {
            put(format, &0u32.to_le_bytes());
        }
    }
}

fn registered(name: &str) -> u32 {
    unsafe { ffi::RegisterClipboardFormatW(wide(name).as_ptr()) }
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}
