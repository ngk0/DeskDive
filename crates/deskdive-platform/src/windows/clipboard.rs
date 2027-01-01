//! Pastes text through the clipboard and puts the previous contents back.
//!
//! The text is offered with delayed rendering: Windows asks for it only when an application reads
//! it. That shows whether the paste was taken and when the clipboard can safely be restored.

use crate::windows::win32_ffi as ffi;
use std::cell::{Cell, RefCell};
use std::ptr::{copy_nonoverlapping, null};
use std::thread;
use std::time::{Duration, Instant};

const OPEN_ATTEMPTS: u32 = 10;
const OPEN_RETRY: Duration = Duration::from_millis(20);
const TAKE_TIMEOUT: Duration = Duration::from_millis(2_000);
/// Keeps the text available after the first read, for applications that read it twice.
const SETTLE: Duration = Duration::from_millis(250);
const MAX_SAVED_BYTES: usize = 32 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PasteOutcome {
    Pasted,
    /// No application read the text, so nothing was inserted.
    NotTaken,
    /// The clipboard was busy or holds contents that could not be put back. Nothing was changed.
    Unavailable,
    /// The paste shortcut was not sent.
    NotSent,
}

thread_local! {
    static OFFERED: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
    static TAKEN: Cell<bool> = const { Cell::new(false) };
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

    fn open(&self) -> Option<OpenClipboard> {
        for attempt in 0..OPEN_ATTEMPTS {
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
            TAKEN.set(true);
        }
        return 0;
    }
    unsafe { ffi::DefWindowProcW(hwnd, msg, wparam, lparam) }
}

/// Pastes `text` into the focused window. `send_paste` presses the paste shortcut.
pub fn paste(text: &str, send_paste: impl FnOnce() -> bool) -> PasteOutcome {
    let Some(window) = OwnerWindow::create() else {
        return PasteOutcome::Unavailable;
    };
    let saved = {
        let Some(_open) = window.open() else {
            return PasteOutcome::Unavailable;
        };
        let Some(saved) = save() else {
            return PasteOutcome::Unavailable;
        };
        // Windows text uses CRLF; a lone LF shows as one line in classic edit controls.
        let text = text.replace("\r\n", "\n").replace('\n', "\r\n");
        OFFERED.set(wide(&text).into_iter().flat_map(u16::to_le_bytes).collect());
        TAKEN.set(false);
        unsafe {
            ffi::EmptyClipboard();
            ffi::SetClipboardData(ffi::CF_UNICODETEXT, 0);
        }
        keep_out_of_history();
        saved
    };

    let sent = window.owns_clipboard() && send_paste();
    if sent {
        let started = Instant::now();
        let mut taken_at = None;
        loop {
            window.pump();
            if taken_at.is_none() && TAKEN.get() {
                taken_at = Some(Instant::now());
            }
            let done = match taken_at {
                Some(at) => at.elapsed() >= SETTLE,
                None => started.elapsed() >= TAKE_TIMEOUT,
            };
            if done {
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
    }

    // Leave the clipboard alone when someone copied something else in the meantime.
    if window.owns_clipboard()
        && let Some(_open) = window.open()
        && window.owns_clipboard()
    {
        unsafe { ffi::EmptyClipboard() };
        for (format, bytes) in &saved {
            put(*format, bytes);
        }
        keep_out_of_history();
    }
    match (sent, TAKEN.get()) {
        (false, _) => PasteOutcome::NotSent,
        (true, true) => PasteOutcome::Pasted,
        (true, false) => PasteOutcome::NotTaken,
    }
}

/// Copies the formats people paste: text, HTML, RTF, images and files. Returns `None` when the
/// clipboard holds something else only, or too much, because that could not be put back.
fn save() -> Option<Vec<(u32, Vec<u8>)>> {
    if unsafe { ffi::CountClipboardFormats() } == 0 {
        return Some(Vec::new());
    }
    let mut saved = Vec::new();
    let mut total = 0;
    for format in [
        ffi::CF_UNICODETEXT,
        registered("HTML Format"),
        registered("Rich Text Format"),
        ffi::CF_HDROP,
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
                continue;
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

/// Asks clipboard history, cloud sync and clipboard managers to skip the current contents.
fn keep_out_of_history() {
    for name in [
        "ExcludeClipboardContentFromMonitorProcessing",
        "CanIncludeInClipboardHistory",
        "CanUploadToCloudClipboard",
    ] {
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
