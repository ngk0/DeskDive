//! Windows input injection (`SendInput`) + physical takeover monitor + isolated
//! `emergency_release` (`B1 <= 100 ms & held_after = 0`).

use crate::windows::clipboard::{self, PasteOutcome};
use crate::windows::win32_ffi::{self, INPUT, INPUT_0, KEYBDINPUT, MOUSEINPUT, POINT};
use deskdive_core::{
    Action, HoldInputs, InputCommand, InputOutcome, MouseButton, ReleaseOutcome, SessionClock,
    TakeoverDeadbandFilter, TakeoverEvent, TakeoverReceiver, TakeoverSender, TakeoverSource,
    Target, ViewportTransform,
};
use std::collections::HashSet;
use std::mem::size_of;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

struct HookState {
    clock: SessionClock,
    armed: Arc<AtomicBool>,
    interrupt_gen: Arc<AtomicU64>,
    tx: TakeoverSender,
    filter: TakeoverDeadbandFilter,
}

impl HookState {
    fn emit(&self, mono_us: u64, source: TakeoverSource) {
        self.interrupt_gen.fetch_add(1, Ordering::AcqRel);
        let _ = self.tx.send(TakeoverEvent { mono_us, source });
    }
}

static HOOK_STATE: Mutex<Option<HookState>> = Mutex::new(None);

/// Gap between typed characters. Slow receivers (Windows 11 Notepad, Electron) mistranslate or
/// drop queued `VK_PACKET` events when a whole string arrives in one burst.
const TEXT_CHAR_GAP: Duration = Duration::from_millis(15);

/// Longer text is pasted. Shorter text is typed, which is quick and leaves the clipboard alone.
const TYPED_TEXT_MAX_CHARS: usize = 16;

/// Event times inside one multi-click. Another program's mouse hook can hold every press for
/// hundreds of milliseconds; without explicit times a double-click then arrives as two clicks.
const MULTI_CLICK_STEP_MS: u32 = 60;
const MULTI_CLICK_RELEASE_MS: u32 = 10;

pub struct Win32Input {
    held_buttons: Mutex<HashSet<MouseButton>>,
    held_vks: Mutex<HashSet<u16>>,
    synthetic_until_us: Arc<AtomicU64>,
    armed: Arc<AtomicBool>,
    disarm_gen: Arc<AtomicU64>,
    /// Bumped by every takeover event and emergency release, so paced typing stops at once.
    interrupt_gen: Arc<AtomicU64>,
    takeover_tx: TakeoverSender,
    stop: Arc<AtomicBool>,
    hook_thread_id: Arc<AtomicU32>,
    monitor_thread: Option<JoinHandle<()>>,
    clock: SessionClock,
}

impl Win32Input {
    pub fn new(clock: SessionClock) -> Self {
        win32_ffi::enable_dpi_awareness();
        let (takeover_tx, _) = TakeoverReceiver::channel(64);
        let synthetic_until_us = Arc::new(AtomicU64::new(0));
        let armed = Arc::new(AtomicBool::new(true));
        let disarm_gen = Arc::new(AtomicU64::new(0));
        let interrupt_gen = Arc::new(AtomicU64::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let hook_thread_id = Arc::new(AtomicU32::new(0));
        let tx = takeover_tx.clone();
        let mon_stop = Arc::clone(&stop);
        let mon_synth = Arc::clone(&synthetic_until_us);
        let mon_armed = Arc::clone(&armed);
        let mon_disarm = Arc::clone(&disarm_gen);
        let mon_interrupt = Arc::clone(&interrupt_gen);
        let mon_tid = Arc::clone(&hook_thread_id);
        let mon_clock = clock.clone();

        let monitor_thread = thread::Builder::new()
            .name("deskdive-win32-takeover".to_string())
            .spawn(move || {
                run_takeover_monitor(
                    mon_clock,
                    mon_synth,
                    mon_armed,
                    mon_disarm,
                    mon_interrupt,
                    tx,
                    mon_stop,
                    mon_tid,
                );
            })
            .ok();

        Self {
            held_buttons: Mutex::new(HashSet::new()),
            held_vks: Mutex::new(HashSet::new()),
            synthetic_until_us,
            armed,
            disarm_gen,
            interrupt_gen,
            takeover_tx,
            stop,
            hook_thread_id,
            monitor_thread,
            clock,
        }
    }

    pub fn set_takeover_armed(&self, armed: bool) {
        self.armed.store(armed, Ordering::Release);
        if !armed {
            self.disarm_gen.fetch_add(1, Ordering::AcqRel);
            if let Ok(mut guard) = HOOK_STATE.lock()
                && let Some(state) = guard.as_mut()
            {
                state.filter.reset();
            }
        }
    }

    pub fn inject(&self, cmd: InputCommand) -> InputOutcome {
        let interrupt_gen = self.interrupt_gen.load(Ordering::Acquire);
        let vt = cmd
            .transform
            .unwrap_or_else(current_virtual_screen_transform);
        self.synthetic_until_us.store(
            self.clock.now_us().saturating_add(45_000),
            Ordering::Release,
        );

        let resolve_xy = |target: &Target| -> Result<(i32, i32), InputOutcome> {
            match target {
                Target::Point(pt) => Ok(vt.project_physical_point(*pt)),
                Target::Query(_) | Target::Node(_) => Err(InputOutcome::Rejected {
                    reason: "Win32 input requires resolved normalized Target::Point".to_string(),
                }),
            }
        };

        match &cmd.action {
            Action::Move { target } => match resolve_xy(target) {
                Ok((x, y)) => send_mouse_abs_move(x, y),
                Err(e) => e,
            },
            Action::Click {
                target,
                button,
                count,
            } => {
                let (x, y) = match resolve_xy(target) {
                    Ok(pt) => pt,
                    Err(e) => return e,
                };
                if let Err(reason) = send_mouse_abs_move_res(x, y) {
                    return InputOutcome::Rejected { reason };
                }
                let (down, up) = mouse_flags(*button);
                let count = (*count).max(1);
                let base = unsafe { win32_ffi::GetTickCount() };
                for idx in 0..u32::from(count) {
                    // `time: 0` lets Windows stamp each event on arrival, which is all one click needs.
                    let [pressed_at, released_at] = if count > 1 {
                        let at = base.wrapping_add(idx * MULTI_CLICK_STEP_MS);
                        [at, at.wrapping_add(MULTI_CLICK_RELEASE_MS)]
                    } else {
                        [0, 0]
                    };
                    // A button whose release was refused stays tracked for the next release.
                    if let Ok(mut held) = self.held_buttons.lock() {
                        held.insert(*button);
                    }
                    let pressed = send_mouse_flags_at(down, pressed_at);
                    let released = send_mouse_flags_at(up, released_at);
                    if released && let Ok(mut held) = self.held_buttons.lock() {
                        held.remove(button);
                    }
                    if !pressed || !released {
                        return InputOutcome::Uncertain {
                            reason: "Win32 SendInput did not accept the click".to_string(),
                        };
                    }
                }
                InputOutcome::Applied {
                    partial_count: None,
                }
            }
            Action::Drag { from, to } => {
                let (fx, fy) = match resolve_xy(from) {
                    Ok(pt) => pt,
                    Err(e) => return e,
                };
                let (tx, ty) = match resolve_xy(to) {
                    Ok(pt) => pt,
                    Err(e) => return e,
                };
                let (down, up) = mouse_flags(MouseButton::Left);
                if let Err(reason) = send_mouse_abs_move_res(fx, fy) {
                    return InputOutcome::Rejected { reason };
                }
                if let Ok(mut held) = self.held_buttons.lock() {
                    held.insert(MouseButton::Left);
                }
                send_mouse_flags(down);
                let _ = send_mouse_abs_move_res(tx, ty);
                send_mouse_flags(up);
                if let Ok(mut held) = self.held_buttons.lock() {
                    held.remove(&MouseButton::Left);
                }
                InputOutcome::Applied {
                    partial_count: None,
                }
            }
            Action::Scroll { target, delta } => {
                if let Ok((x, y)) = resolve_xy(target) {
                    let _ = send_mouse_abs_move_res(x, y);
                }
                if *delta != 0 {
                    send_mouse_wheel(win32_ffi::MOUSEEVENTF_WHEEL, (-*delta) * 120);
                }
                InputOutcome::Applied {
                    partial_count: None,
                }
            }
            Action::Text { value } => self.enter_text(value, interrupt_gen),
            Action::Key { chord } => {
                let mut vks: Vec<u16> = Vec::with_capacity(chord.len());
                for k in chord {
                    match key_name_to_vks(k) {
                        Some(keys) => {
                            for vk in keys {
                                if !vks.contains(&vk) {
                                    vks.push(vk);
                                }
                            }
                        }
                        None => {
                            return InputOutcome::Rejected {
                                reason: format!("unknown Windows hotkey token '{k}'"),
                            };
                        }
                    }
                }
                self.press_vks(&vks)
            }
            Action::Hold { inputs, .. } => match inputs {
                HoldInputs::Keys { keys, modifier } => {
                    let mut vks = Vec::new();
                    if let Some(m) = modifier
                        && let Some(vk) = key_name_to_vk(m)
                    {
                        vks.push(vk);
                    }
                    for k in keys {
                        if let Some(vk) = key_name_to_vk(k) {
                            vks.push(vk);
                        }
                    }
                    if vks.is_empty() {
                        return InputOutcome::Rejected {
                            reason: "unmapped Windows hold key tokens".to_string(),
                        };
                    }
                    if let Ok(mut held) = self.held_vks.lock() {
                        for &vk in &vks {
                            held.insert(vk);
                        }
                    }
                    for vk in vks {
                        send_vk(vk, false);
                    }
                    InputOutcome::Applied {
                        partial_count: None,
                    }
                }
                HoldInputs::Button { button, anchor } => {
                    let (px, py) = vt.project_physical_point(*anchor);
                    let _ = send_mouse_abs_move_res(px, py);
                    if let Ok(mut held) = self.held_buttons.lock() {
                        held.insert(*button);
                    }
                    let (down, _) = mouse_flags(*button);
                    send_mouse_flags_outcome(down)
                }
            },
            Action::Release | Action::ReleaseAll => {
                let rel = if matches!(cmd.action, Action::Release) {
                    self.release_owned_holds()
                } else {
                    self.emergency_release()
                };
                rel.into_input_outcome()
            }
            Action::Wait { duration } => {
                thread::sleep(*duration);
                InputOutcome::Applied {
                    partial_count: None,
                }
            }
            Action::Inspect { .. } | Action::Annotate { .. } => InputOutcome::Applied {
                partial_count: None,
            },
        }
    }

    /// Presses the keys in order and releases them in reverse.
    fn press_vks(&self, vks: &[u16]) -> InputOutcome {
        if let Ok(mut held) = self.held_vks.lock() {
            for &vk in vks {
                held.insert(vk);
            }
        }
        let pressed = vks.iter().take_while(|&&vk| send_vk(vk, false)).count();
        let mut released = true;
        for &vk in vks[..pressed].iter().rev() {
            released &= send_vk(vk, true);
        }
        // A key whose release was refused stays tracked, so the next release retries it.
        if released && let Ok(mut held) = self.held_vks.lock() {
            for &vk in vks {
                held.remove(&vk);
            }
        }
        if pressed < vks.len() || !released {
            let reason = "Win32 SendInput did not accept the whole key press".to_string();
            return if pressed == 0 {
                InputOutcome::Rejected { reason }
            } else {
                InputOutcome::Uncertain { reason }
            };
        }
        InputOutcome::Applied {
            partial_count: None,
        }
    }

    /// Pastes longer text in one step and types it when pasting is not possible.
    fn enter_text(&self, value: &str, interrupt_gen: u64) -> InputOutcome {
        let modifier_down = any_vk_down(&[
            win32_ffi::VK_SHIFT,
            win32_ffi::VK_CONTROL,
            win32_ffi::VK_MENU,
            win32_ffi::VK_LWIN,
            win32_ffi::VK_RWIN,
        ]);
        if value.chars().count() <= TYPED_TEXT_MAX_CHARS || modifier_down {
            return self.type_text(value, interrupt_gen);
        }
        let mut outcome = InputOutcome::Applied {
            partial_count: None,
        };
        let interrupted = || self.interrupt_gen.load(Ordering::Acquire) != interrupt_gen;
        let (pasted, restored) = clipboard::paste(
            value,
            || {
                outcome = if interrupted() {
                    InputOutcome::Rejected {
                        reason: "paste interrupted by takeover or stop".to_string(),
                    }
                } else {
                    self.press_vks(&[win32_ffi::VK_CONTROL, u16::from(b'V')])
                };
                !matches!(outcome, InputOutcome::Rejected { .. })
            },
            interrupted,
        );
        if !matches!(outcome, InputOutcome::Applied { .. }) {
            return outcome;
        }
        match pasted {
            PasteOutcome::Pasted if restored => outcome,
            PasteOutcome::Pasted => InputOutcome::Uncertain {
                reason: "text pasted, but the previous clipboard contents were not restored"
                    .to_string(),
            },
            PasteOutcome::Unknown => InputOutcome::Uncertain {
                reason: "paste sent, but the window did not confirm it read the text; observe before retrying"
                    .to_string(),
            },
            PasteOutcome::NotSent | PasteOutcome::NotTaken | PasteOutcome::Unavailable => {
                self.type_text(value, interrupt_gen)
            }
        }
    }

    /// Types one character at a time and reports how many were sent when it has to stop early.
    fn type_text(&self, value: &str, interrupt_gen: u64) -> InputOutcome {
        let stopped = |submitted: usize, reason: &str| {
            if submitted == 0 {
                InputOutcome::Rejected {
                    reason: reason.to_string(),
                }
            } else {
                InputOutcome::Partial {
                    submitted: submitted as u32,
                    expected: value.chars().count() as u32,
                    reason: reason.to_string(),
                }
            }
        };
        for (idx, ch) in value.chars().enumerate() {
            if idx > 0 {
                thread::sleep(TEXT_CHAR_GAP);
            }
            if self.interrupt_gen.load(Ordering::Acquire) != interrupt_gen {
                return stopped(idx, "typing interrupted by takeover or stop");
            }
            if !send_unicode_char(ch) {
                return stopped(idx, "Win32 SendInput did not accept the next character");
            }
        }
        InputOutcome::Applied {
            partial_count: None,
        }
    }

    fn release_inputs(&self, sweep_os_state: bool) -> ReleaseOutcome {
        let started = Instant::now();
        self.synthetic_until_us.store(
            self.clock.now_us().saturating_add(45_000),
            Ordering::Release,
        );

        if let Ok(mut held) = self.held_buttons.lock() {
            for btn in held.drain() {
                let (_, up) = mouse_flags(btn);
                send_mouse_flags(up);
            }
        }
        if let Ok(mut held) = self.held_vks.lock() {
            for vk in held.drain() {
                send_vk(vk, true);
            }
        }

        if sweep_os_state {
            // Forcibly release any modifier or mouse button still marked down in OS state.
            for vk in [
                win32_ffi::VK_LBUTTON,
                win32_ffi::VK_RBUTTON,
                win32_ffi::VK_MBUTTON,
                win32_ffi::VK_SHIFT,
                win32_ffi::VK_CONTROL,
                win32_ffi::VK_MENU,
                win32_ffi::VK_LWIN,
                win32_ffi::VK_RWIN,
            ] {
                if unsafe { win32_ffi::GetAsyncKeyState(vk as i32) } < 0 {
                    match vk {
                        win32_ffi::VK_LBUTTON => send_mouse_flags(win32_ffi::MOUSEEVENTF_LEFTUP),
                        win32_ffi::VK_RBUTTON => send_mouse_flags(win32_ffi::MOUSEEVENTF_RIGHTUP),
                        win32_ffi::VK_MBUTTON => send_mouse_flags(win32_ffi::MOUSEEVENTF_MIDDLEUP),
                        _ => {
                            send_vk(vk, true);
                        }
                    }
                }
            }
        }

        let held_after = self.held_buttons.lock().map_or(0, |g| g.len() as u32)
            + self.held_vks.lock().map_or(0, |g| g.len() as u32);
        ReleaseOutcome {
            held_after,
            elapsed_ms: started.elapsed().as_millis() as u64,
            error: None,
        }
    }

    pub fn release_owned_holds(&self) -> ReleaseOutcome {
        self.release_inputs(false)
    }

    pub fn emergency_release(&self) -> ReleaseOutcome {
        self.interrupt_gen.fetch_add(1, Ordering::AcqRel);
        self.release_inputs(true)
    }

    pub fn subscribe_takeover(&self) -> TakeoverReceiver {
        self.takeover_tx.subscribe()
    }
}

impl Drop for Win32Input {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let tid = self.hook_thread_id.load(Ordering::SeqCst);
        if tid != 0 {
            unsafe {
                win32_ffi::PostThreadMessageW(tid, win32_ffi::WM_QUIT, 0, 0);
            }
        }
        if let Some(h) = self.monitor_thread.take() {
            let _ = h.join();
        }
    }
}

unsafe extern "system" fn ll_mouse_proc(n_code: i32, w_param: usize, l_param: isize) -> isize {
    if n_code >= 0
        && l_param != 0
        && let Ok(mut guard) = HOOK_STATE.lock()
        && let Some(state) = guard.as_mut()
    {
        let ms = unsafe { *(l_param as *const win32_ffi::MSLLHOOKSTRUCT) };
        let msg = w_param as u32;
        if ms.dwExtraInfo == win32_ffi::DESKDIVE_WIN_EXTRA_INFO {
            if msg == win32_ffi::WM_MOUSEMOVE {
                state.filter.reseed_abs_origin(ms.pt.x, ms.pt.y);
            }
        } else if !state.armed.load(Ordering::Acquire) {
            state.filter.reset();
        } else {
            let emit = match msg {
                win32_ffi::WM_MOUSEMOVE => state.filter.on_abs_position(ms.pt.x, ms.pt.y),
                win32_ffi::WM_LBUTTONDOWN
                | win32_ffi::WM_RBUTTONDOWN
                | win32_ffi::WM_MBUTTONDOWN => true,
                _ => false,
            };
            if emit {
                state.emit(state.clock.now_us(), TakeoverSource::Mouse);
            }
        }
    }
    unsafe { win32_ffi::CallNextHookEx(0, n_code, w_param, l_param) }
}

unsafe extern "system" fn ll_keyboard_proc(n_code: i32, w_param: usize, l_param: isize) -> isize {
    if n_code >= 0 && l_param != 0 {
        let kb = unsafe { *(l_param as *const win32_ffi::KBDLLHOOKSTRUCT) };
        let msg = w_param as u32;
        if kb.dwExtraInfo != win32_ffi::DESKDIVE_WIN_EXTRA_INFO
            && (msg == win32_ffi::WM_KEYDOWN || msg == win32_ffi::WM_SYSKEYDOWN)
            && let Ok(mut guard) = HOOK_STATE.lock()
            && let Some(state) = guard.as_mut()
        {
            let now = state.clock.now_us();
            let source = if kb.vkCode == u32::from(win32_ffi::VK_ESCAPE)
                && state.filter.on_escape_press(now)
            {
                Some(TakeoverSource::Hotkey)
            } else if state.armed.load(Ordering::Acquire) {
                Some(TakeoverSource::Keyboard)
            } else {
                state.filter.reset();
                None
            };
            if let Some(source) = source {
                state.emit(now, source);
            }
        }
    }
    unsafe { win32_ffi::CallNextHookEx(0, n_code, w_param, l_param) }
}

fn cleanup_hooks(mouse_hook: isize, kbd_hook: isize, hook_thread_id: &AtomicU32) {
    unsafe {
        if kbd_hook != 0 {
            win32_ffi::UnhookWindowsHookEx(kbd_hook);
        }
        if mouse_hook != 0 {
            win32_ffi::UnhookWindowsHookEx(mouse_hook);
        }
    }
    if let Ok(mut guard) = HOOK_STATE.lock() {
        *guard = None;
    }
    hook_thread_id.store(0, Ordering::Release);
}

fn any_vk_down(vks: &[u16]) -> bool {
    vks.iter()
        .any(|&vk| unsafe { win32_ffi::GetAsyncKeyState(i32::from(vk)) } < 0)
}

#[allow(clippy::too_many_arguments)]
fn run_takeover_monitor(
    clock: SessionClock,
    synthetic_until_us: Arc<AtomicU64>,
    armed: Arc<AtomicBool>,
    disarm_gen: Arc<AtomicU64>,
    interrupt_gen: Arc<AtomicU64>,
    tx: TakeoverSender,
    stop: Arc<AtomicBool>,
    hook_thread_id: Arc<AtomicU32>,
) {
    let mut msg = win32_ffi::MSG::default();
    unsafe {
        // Ensure the thread message queue exists before exposing the thread ID to Drop.
        win32_ffi::PeekMessageW(&mut msg, 0, 0, 0, win32_ffi::PM_NOREMOVE);
    }
    let tid = unsafe { win32_ffi::GetCurrentThreadId() };
    hook_thread_id.store(tid, Ordering::SeqCst);
    if stop.load(Ordering::SeqCst) {
        hook_thread_id.store(0, Ordering::Release);
        return;
    }

    if let Ok(mut guard) = HOOK_STATE.lock() {
        *guard = Some(HookState {
            clock: clock.clone(),
            armed: Arc::clone(&armed),
            interrupt_gen: Arc::clone(&interrupt_gen),
            tx: tx.clone(),
            filter: TakeoverDeadbandFilter::new(12),
        });
    }

    let hmod = unsafe { win32_ffi::GetModuleHandleW(std::ptr::null()) };
    let mouse_hook =
        unsafe { win32_ffi::SetWindowsHookExW(win32_ffi::WH_MOUSE_LL, ll_mouse_proc, hmod, 0) };
    let kbd_hook = if mouse_hook != 0 {
        unsafe {
            win32_ffi::SetWindowsHookExW(win32_ffi::WH_KEYBOARD_LL, ll_keyboard_proc, hmod, 0)
        }
    } else {
        0
    };

    if mouse_hook == 0 || kbd_hook == 0 {
        cleanup_hooks(mouse_hook, 0, &hook_thread_id);
        run_takeover_polling_fallback(
            clock,
            synthetic_until_us,
            armed,
            disarm_gen,
            interrupt_gen,
            tx,
            stop,
        );
        return;
    }

    while !stop.load(Ordering::Acquire) {
        let ret = unsafe { win32_ffi::GetMessageW(&mut msg, 0, 0, 0) };
        if ret <= 0 {
            break;
        }
    }

    cleanup_hooks(mouse_hook, kbd_hook, &hook_thread_id);
}

fn run_takeover_polling_fallback(
    clock: SessionClock,
    synthetic_until_us: Arc<AtomicU64>,
    armed: Arc<AtomicBool>,
    disarm_gen: Arc<AtomicU64>,
    interrupt_gen: Arc<AtomicU64>,
    tx: TakeoverSender,
    stop: Arc<AtomicBool>,
) {
    let mut filter = TakeoverDeadbandFilter::new(12);
    let mut seen_disarm_gen = disarm_gen.load(Ordering::Acquire);
    let mut pt = POINT::default();
    if unsafe { win32_ffi::GetCursorPos(&mut pt) } != 0 {
        let _ = filter.on_abs_position(pt.x, pt.y);
    }
    let mut esc_was_down = false;

    while !stop.load(Ordering::Acquire) {
        thread::sleep(Duration::from_millis(25));
        if stop.load(Ordering::Acquire) {
            break;
        }
        let now_us = clock.now_us();
        let is_armed = armed.load(Ordering::Acquire);
        let cur_gen = disarm_gen.load(Ordering::Acquire);
        if cur_gen != seen_disarm_gen {
            seen_disarm_gen = cur_gen;
            filter.reset();
        }
        let synth_active = now_us <= synthetic_until_us.load(Ordering::Acquire);
        let mut cur = POINT::default();
        let got_pt = unsafe { win32_ffi::GetCursorPos(&mut cur) } != 0;

        let esc_down = any_vk_down(&[win32_ffi::VK_ESCAPE]);
        let esc_edge = esc_down && !esc_was_down;
        esc_was_down = esc_down;
        let double_esc = !synth_active && esc_edge && filter.on_escape_press(now_us);

        if double_esc {
            interrupt_gen.fetch_add(1, Ordering::AcqRel);
            let _ = tx.send(TakeoverEvent {
                mono_us: now_us,
                source: TakeoverSource::Hotkey,
            });
            continue;
        }
        if !is_armed {
            filter.reset();
            continue;
        }
        if synth_active {
            if got_pt {
                filter.reseed_abs_origin(cur.x, cur.y);
            }
            continue;
        }

        let moved = got_pt && filter.on_abs_position(cur.x, cur.y);
        let mod_key_down = any_vk_down(&[
            win32_ffi::VK_CONTROL,
            win32_ffi::VK_SHIFT,
            win32_ffi::VK_MENU,
        ]);
        let mouse_btn_down = any_vk_down(&[
            win32_ffi::VK_LBUTTON,
            win32_ffi::VK_RBUTTON,
            win32_ffi::VK_MBUTTON,
        ]);

        let source = if esc_down || mod_key_down {
            Some(TakeoverSource::Keyboard)
        } else if moved || mouse_btn_down {
            Some(TakeoverSource::Mouse)
        } else {
            None
        };

        if let Some(source) = source {
            interrupt_gen.fetch_add(1, Ordering::AcqRel);
            let _ = tx.send(TakeoverEvent {
                mono_us: now_us,
                source,
            });
        }
    }
}

fn current_virtual_screen_transform() -> ViewportTransform {
    unsafe {
        let vx = win32_ffi::GetSystemMetrics(win32_ffi::SM_XVIRTUALSCREEN);
        let vy = win32_ffi::GetSystemMetrics(win32_ffi::SM_YVIRTUALSCREEN);
        let vw = win32_ffi::GetSystemMetrics(win32_ffi::SM_CXVIRTUALSCREEN).max(1) as u32;
        let vh = win32_ffi::GetSystemMetrics(win32_ffi::SM_CYVIRTUALSCREEN).max(1) as u32;
        ViewportTransform {
            monitor_id: "win32-virtual-screen".to_string(),
            virtual_x: vx,
            virtual_y: vy,
            width: vw,
            height: vh,
            scale_factor: 1.0,
        }
    }
}

fn to_normalized_65535(x: i32, y: i32) -> (i32, i32) {
    unsafe {
        let vx = win32_ffi::GetSystemMetrics(win32_ffi::SM_XVIRTUALSCREEN);
        let vy = win32_ffi::GetSystemMetrics(win32_ffi::SM_YVIRTUALSCREEN);
        let vw = win32_ffi::GetSystemMetrics(win32_ffi::SM_CXVIRTUALSCREEN)
            .max(win32_ffi::GetSystemMetrics(win32_ffi::SM_CXSCREEN))
            .max(1);
        let vh = win32_ffi::GetSystemMetrics(win32_ffi::SM_CYVIRTUALSCREEN)
            .max(win32_ffi::GetSystemMetrics(win32_ffi::SM_CYSCREEN))
            .max(1);
        let nx = (((x - vx) as f64) * 65535.0 / (vw as f64)).clamp(0.0, 65535.0) as i32;
        let ny = (((y - vy) as f64) * 65535.0 / (vh as f64)).clamp(0.0, 65535.0) as i32;
        (nx, ny)
    }
}

fn send_input(inp: INPUT) -> bool {
    unsafe { win32_ffi::SendInput(1, &inp, size_of::<INPUT>() as i32) == 1 }
}

fn mouse_input(dx: i32, dy: i32, mouse_data: u32, flags: u32) -> INPUT {
    INPUT {
        r#type: win32_ffi::INPUT_MOUSE,
        u: INPUT_0 {
            mi: MOUSEINPUT {
                dx,
                dy,
                mouseData: mouse_data,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: win32_ffi::DESKDIVE_WIN_EXTRA_INFO,
            },
        },
    }
}

fn keybd_input(vk: u16, scan: u16, flags: u32) -> INPUT {
    INPUT {
        r#type: win32_ffi::INPUT_KEYBOARD,
        u: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: vk,
                wScan: scan,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: win32_ffi::DESKDIVE_WIN_EXTRA_INFO,
            },
        },
    }
}

fn send_mouse_abs_move_res(x: i32, y: i32) -> Result<(), String> {
    let (nx, ny) = to_normalized_65535(x, y);
    let flags = win32_ffi::MOUSEEVENTF_MOVE
        | win32_ffi::MOUSEEVENTF_ABSOLUTE
        | win32_ffi::MOUSEEVENTF_VIRTUALDESK;
    if send_input(mouse_input(nx, ny, 0, flags)) {
        Ok(())
    } else {
        Err("Win32 SendInput mouse move returned 0".to_string())
    }
}

fn send_mouse_abs_move(x: i32, y: i32) -> InputOutcome {
    match send_mouse_abs_move_res(x, y) {
        Ok(()) => InputOutcome::Applied {
            partial_count: None,
        },
        Err(reason) => InputOutcome::Rejected { reason },
    }
}

/// Presses and releases a mouse button with an explicit event time (`0` = stamped on arrival).
fn send_mouse_flags_at(flags: u32, time: u32) -> bool {
    let mut input = mouse_input(0, 0, 0, flags);
    input.u.mi.time = time;
    send_input(input)
}

fn send_mouse_flags(flags: u32) {
    let _ = send_input(mouse_input(0, 0, 0, flags));
}

fn send_mouse_flags_outcome(flags: u32) -> InputOutcome {
    if send_input(mouse_input(0, 0, 0, flags)) {
        InputOutcome::Applied {
            partial_count: None,
        }
    } else {
        InputOutcome::Rejected {
            reason: "Win32 SendInput mouse button returned 0".to_string(),
        }
    }
}

fn send_mouse_wheel(flags: u32, amount: i32) {
    let _ = send_input(mouse_input(0, 0, amount as u32, flags));
}

/// Sends a key with its scan code. Arrow and navigation keys share scan codes with the numeric
/// keypad, so without `KEYEVENTF_EXTENDEDKEY` browsers report `Numpad2` instead of `ArrowDown`.
fn send_vk(vk: u16, key_up: bool) -> bool {
    let code = unsafe {
        win32_ffi::MapVirtualKeyExW(
            u32::from(vk),
            win32_ffi::MAPVK_VK_TO_VSC_EX,
            focused_layout(),
        )
    };
    let mut flags = if key_up {
        win32_ffi::KEYEVENTF_KEYUP
    } else {
        0
    };
    if code >> 8 == 0xE0 || is_navigation_key(vk) {
        flags |= win32_ffi::KEYEVENTF_EXTENDEDKEY;
    }
    send_input(keybd_input(vk, (code & 0xFF) as u16, flags))
}

/// Keyboard layout of the focused window (`0` when it has none, for example a console).
fn focused_layout() -> isize {
    unsafe {
        let thread = win32_ffi::GetWindowThreadProcessId(
            win32_ffi::GetForegroundWindow(),
            std::ptr::null_mut(),
        );
        win32_ffi::GetKeyboardLayout(thread)
    }
}

fn is_navigation_key(vk: u16) -> bool {
    matches!(
        vk,
        win32_ffi::VK_LEFT
            | win32_ffi::VK_UP
            | win32_ffi::VK_RIGHT
            | win32_ffi::VK_DOWN
            | win32_ffi::VK_HOME
            | win32_ffi::VK_END
            | win32_ffi::VK_PRIOR
            | win32_ffi::VK_NEXT
            | win32_ffi::VK_INSERT
            | win32_ffi::VK_DELETE
    )
}

/// Sends one character as a single batch, keeping both halves of a surrogate pair together.
fn send_unicode_char(ch: char) -> bool {
    let down = win32_ffi::KEYEVENTF_UNICODE;
    let up = down | win32_ffi::KEYEVENTF_KEYUP;
    let mut units = [0u16; 2];
    let inputs: Vec<INPUT> = ch
        .encode_utf16(&mut units)
        .iter()
        .flat_map(|&unit| [keybd_input(0, unit, down), keybd_input(0, unit, up)])
        .collect();
    let sent = unsafe {
        win32_ffi::SendInput(
            inputs.len() as u32,
            inputs.as_ptr(),
            size_of::<INPUT>() as i32,
        )
    } as usize;
    if sent % 2 == 1 {
        // Never leave the last accepted key-down without its key-up.
        let _ = send_input(inputs[sent]);
    }
    sent == inputs.len()
}

fn mouse_flags(button: MouseButton) -> (u32, u32) {
    match button {
        MouseButton::Left => (
            win32_ffi::MOUSEEVENTF_LEFTDOWN,
            win32_ffi::MOUSEEVENTF_LEFTUP,
        ),
        MouseButton::Right => (
            win32_ffi::MOUSEEVENTF_RIGHTDOWN,
            win32_ffi::MOUSEEVENTF_RIGHTUP,
        ),
        MouseButton::Middle => (
            win32_ffi::MOUSEEVENTF_MIDDLEDOWN,
            win32_ffi::MOUSEEVENTF_MIDDLEUP,
        ),
    }
}

/// Resolves a key name, or a symbol such as `,` with the modifiers the focused window's keyboard
/// layout needs for it.
fn key_name_to_vks(key: &str) -> Option<Vec<u16>> {
    if let Some(vk) = key_name_to_vk(key) {
        return Some(vec![vk]);
    }
    let mut units = key.trim().encode_utf16();
    let unit = units.next()?;
    if units.next().is_some() || unit < 0x20 {
        return None;
    }
    let scan = match focused_layout() {
        0 => unsafe { win32_ffi::VkKeyScanW(unit) },
        layout => unsafe { win32_ffi::VkKeyScanExW(unit, layout) },
    };
    let [vk, shift_state] = scan.to_le_bytes();
    // -1 means the layout has no such key. States above 7 need keys we do not send.
    if scan == -1 || shift_state > 7 {
        return None;
    }
    let mut vks: Vec<u16> = [
        (1, win32_ffi::VK_SHIFT),
        (2, win32_ffi::VK_CONTROL),
        (4, win32_ffi::VK_MENU),
    ]
    .into_iter()
    .filter(|(bit, _)| shift_state & bit != 0)
    .map(|(_, modifier)| modifier)
    // Releasing a modifier that is already held would end that hold early.
    .filter(|&modifier| !any_vk_down(&[modifier]))
    .collect();
    vks.push(u16::from(vk));
    Some(vks)
}

fn key_name_to_vk(key: &str) -> Option<u16> {
    let lower = key.trim().to_ascii_lowercase();
    match lower.as_str() {
        "return" | "enter" => Some(win32_ffi::VK_RETURN),
        "escape" | "esc" => Some(win32_ffi::VK_ESCAPE),
        "tab" => Some(win32_ffi::VK_TAB),
        "backspace" => Some(win32_ffi::VK_BACK),
        "space" => Some(win32_ffi::VK_SPACE),
        "capslock" => Some(win32_ffi::VK_CAPITAL),
        "insert" => Some(win32_ffi::VK_INSERT),
        "delete" | "del" => Some(win32_ffi::VK_DELETE),
        "home" => Some(win32_ffi::VK_HOME),
        "end" => Some(win32_ffi::VK_END),
        "pageup" | "page_up" | "prior" => Some(win32_ffi::VK_PRIOR),
        "pagedown" | "page_down" | "next" => Some(win32_ffi::VK_NEXT),
        "left" | "arrowleft" => Some(win32_ffi::VK_LEFT),
        "right" | "arrowright" => Some(win32_ffi::VK_RIGHT),
        "up" | "arrowup" => Some(win32_ffi::VK_UP),
        "down" | "arrowdown" => Some(win32_ffi::VK_DOWN),
        "ctrl" | "control" => Some(win32_ffi::VK_CONTROL),
        "shift" => Some(win32_ffi::VK_SHIFT),
        "alt" | "menu" => Some(win32_ffi::VK_MENU),
        "win" | "windows" | "super" | "meta" | "cmd" => Some(win32_ffi::VK_LWIN),
        _ if lower.len() == 1 => {
            let b = lower.as_bytes()[0];
            if b.is_ascii_lowercase() {
                Some(b.to_ascii_uppercase() as u16)
            } else if b.is_ascii_digit() {
                Some(b as u16)
            } else {
                None
            }
        }
        name => {
            let number: u16 = name.strip_prefix('f')?.parse().ok()?;
            (1..=24)
                .contains(&number)
                .then(|| win32_ffi::VK_F1 + number - 1)
        }
    }
}
