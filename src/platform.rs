use crate::settings::Shortcut;
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use std::{
    cell::RefCell,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
        mpsc,
    },
    thread,
};
use windows_capture::{monitor::Monitor, window::Window as CaptureWindow};
use windows_sys::Win32::{
    Foundation::*,
    Graphics::{Dwm::*, Gdi::*},
    System::{LibraryLoader::GetModuleHandleW, Threading::*},
    UI::{Input::KeyboardAndMouse::*, WindowsAndMessaging::*},
};

static APP_WINDOW: AtomicUsize = AtomicUsize::new(0);

pub fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(Some(0)).collect()
}

pub fn hwnd(window: &slint::Window) -> HWND {
    match window.window_handle().window_handle().map(|h| h.as_raw()) {
        Ok(RawWindowHandle::Win32(h)) => h.hwnd.get() as HWND,
        _ => std::ptr::null_mut(),
    }
}

pub fn prepare(window: &slint::Window) {
    unsafe {
        let h = hwnd(window);
        APP_WINDOW.store(h as usize, Ordering::Relaxed);
        if std::env::var_os("AIRSCREEN_CAPTURE_CONTROLS").is_none() {
            SetWindowDisplayAffinity(h, WDA_EXCLUDEFROMCAPTURE);
        }
        let corners = 2u32;
        DwmSetWindowAttribute(
            h,
            DWMWA_WINDOW_CORNER_PREFERENCE as u32,
            &corners as *const _ as _,
            4,
        );
        let dark = 1i32;
        DwmSetWindowAttribute(
            h,
            DWMWA_USE_IMMERSIVE_DARK_MODE as u32,
            &dark as *const _ as _,
            4,
        );
    }
}

pub fn priority(index: usize) -> Result<(), String> {
    let flags = [
        BELOW_NORMAL_PRIORITY_CLASS,
        NORMAL_PRIORITY_CLASS,
        ABOVE_NORMAL_PRIORITY_CLASS,
        HIGH_PRIORITY_CLASS,
    ];
    if unsafe { SetPriorityClass(GetCurrentProcess(), flags[index.min(3)]) } == 0 {
        Err("Could not change Windows priority".into())
    } else {
        Ok(())
    }
}

pub fn shortcut_from_text(text: &str, modifiers: u32) -> Option<Shortcut> {
    let mut chars = text.chars();
    let value = chars.next()?;
    if chars.next().is_some() {
        return None;
    }
    let key = match value as u32 {
        0x10..=0x13 | 0x15..=0x18 => return None,
        0x08 => 0x08,
        0x09 | 0x19 => 0x09,
        0x0a | 0x0d => 0x0d,
        0x1b => 0x1b,
        0x7f => 0x2e,
        0xf700 => 0x26,
        0xf701 => 0x28,
        0xf702 => 0x25,
        0xf703 => 0x27,
        0xf704..=0xf71b => value as u32 - 0xf704 + 0x70,
        0xf727 => 0x2d,
        0xf729 => 0x24,
        0xf72b => 0x23,
        0xf72c => 0x21,
        0xf72d => 0x22,
        _ if value.is_ascii_alphanumeric() => value.to_ascii_uppercase() as u32,
        _ => {
            let code = unsafe { VkKeyScanW(value as u16) };
            if code == -1 {
                return None;
            }
            (code as u32) & 0xff
        }
    };
    Some(Shortcut {
        modifiers: modifiers & 15,
        key,
    })
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Region {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

pub struct Display {
    pub monitor: Monitor,
    pub bounds: Region,
    pub label: String,
}
pub struct TargetWindow {
    pub handle: usize,
    pub label: String,
}

pub fn sources() -> Result<(Vec<Display>, Vec<TargetWindow>), String> {
    let displays = Monitor::enumerate()
        .map_err(|e| e.to_string())?
        .into_iter()
        .enumerate()
        .map(|(index, monitor)| {
            let mut info = MONITORINFO {
                cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            unsafe {
                GetMonitorInfoW(monitor.as_raw_hmonitor(), &mut info);
            }
            let bounds = Region {
                x: info.rcMonitor.left,
                y: info.rcMonitor.top,
                width: (info.rcMonitor.right - info.rcMonitor.left) as u32,
                height: (info.rcMonitor.bottom - info.rcMonitor.top) as u32,
            };
            let label = format!(
                "Display {}   {} × {}",
                index + 1,
                bounds.width,
                bounds.height
            );
            Display {
                monitor,
                bounds,
                label,
            }
        })
        .collect();
    let windows = CaptureWindow::enumerate()
        .map_err(|e| e.to_string())?
        .into_iter()
        .filter_map(|w| {
            let label = w.title().ok()?;
            if label.is_empty() || w.process_id().ok() == Some(std::process::id()) {
                return None;
            }
            Some(TargetWindow {
                handle: w.as_raw_hwnd() as usize,
                label,
            })
        })
        .collect();
    Ok((displays, windows))
}

pub fn fit_region(display: Region, size: (u32, u32)) -> Region {
    let scale = ((display.width.saturating_sub(16)) as f64 / size.0 as f64)
        .min((display.height.saturating_sub(48)) as f64 / size.1 as f64)
        .min(1.0);
    let width = crate::settings::even((size.0 as f64 * scale) as u32);
    let height = crate::settings::even((size.1 as f64 * scale) as u32);
    Region {
        x: display.x + (display.width as i32 - width as i32) / 2,
        y: display.y + (display.height as i32 - height as i32) / 2,
        width,
        height,
    }
}

struct OverlayState {
    region: Arc<Mutex<Region>>,
    display: Region,
    selecting: bool,
    origin: Option<POINT>,
    selection: Option<Region>,
    resized: bool,
}

pub struct Overlay {
    handle: HWND,
    state: Box<OverlayState>,
}

impl Overlay {
    pub fn new(
        region: Arc<Mutex<Region>>,
        display: Region,
        selecting: bool,
    ) -> Result<Self, String> {
        let mut state = Box::new(OverlayState {
            region,
            display,
            selecting,
            origin: None,
            selection: None,
            resized: false,
        });
        let class = wide("AirScreenRegion");
        unsafe {
            let instance = GetModuleHandleW(std::ptr::null());
            let wc = WNDCLASSW {
                lpfnWndProc: Some(overlay_proc),
                hInstance: instance,
                lpszClassName: class.as_ptr(),
                hCursor: LoadCursorW(
                    std::ptr::null_mut(),
                    if selecting { IDC_CROSS } else { IDC_SIZEALL },
                ),
                ..Default::default()
            };
            RegisterClassW(&wc);
            let r = if selecting {
                display
            } else {
                *state.region.lock().unwrap()
            };
            let h = CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_LAYERED,
                class.as_ptr(),
                wide("AirScreen region").as_ptr(),
                WS_POPUP,
                if selecting { r.x } else { r.x - 4 },
                if selecting { r.y } else { r.y - 24 },
                r.width as i32 + if selecting { 0 } else { 8 },
                r.height as i32 + if selecting { 0 } else { 28 },
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                instance,
                std::ptr::null(),
            );
            if h.is_null() {
                return Err("Could not show capture frame".into());
            }
            SetWindowLongPtrW(
                h,
                GWLP_USERDATA,
                state.as_mut() as *mut OverlayState as isize,
            );
            SetWindowDisplayAffinity(h, WDA_EXCLUDEFROMCAPTURE);
            SetLayeredWindowAttributes(
                h,
                0,
                if selecting { 90 } else { 255 },
                if selecting { LWA_ALPHA } else { LWA_COLORKEY },
            );
            ShowWindow(
                h,
                if selecting {
                    SW_SHOW
                } else {
                    SW_SHOWNOACTIVATE
                },
            );
            if selecting {
                SetForegroundWindow(h);
            }
            Ok(Self { handle: h, state })
        }
    }

    pub fn selection(&mut self) -> Option<Region> {
        self.state.selection.take()
    }
    pub fn take_resize(&mut self) -> bool {
        std::mem::take(&mut self.state.resized)
    }
    pub fn cancelled(&self) -> bool {
        unsafe { IsWindowVisible(self.handle) == 0 && self.state.selection.is_none() }
    }
}

impl Drop for Overlay {
    fn drop(&mut self) {
        unsafe {
            DestroyWindow(self.handle);
        }
    }
}

unsafe extern "system" fn overlay_proc(h: HWND, msg: u32, wp: usize, lp: isize) -> isize {
    unsafe {
        let ptr = GetWindowLongPtrW(h, GWLP_USERDATA) as *mut OverlayState;
        if ptr.is_null() {
            return DefWindowProcW(h, msg, wp, lp);
        }
        let state = &mut *ptr;
        match msg {
            WM_KEYDOWN if wp == VK_ESCAPE as usize => {
                ShowWindow(h, SW_HIDE);
                return 0;
            }
            WM_LBUTTONDOWN => {
                if state.selecting {
                    let mut point = POINT::default();
                    GetCursorPos(&mut point);
                    state.origin = Some(point);
                    SetCapture(h);
                } else {
                    let mut r = RECT::default();
                    GetWindowRect(h, &mut r);
                    let mut p = POINT::default();
                    GetCursorPos(&mut p);
                    ReleaseCapture();
                    SendMessageW(
                        h,
                        WM_NCLBUTTONDOWN,
                        if p.x > r.right - 18 && p.y > r.bottom - 18 {
                            HTBOTTOMRIGHT
                        } else {
                            HTCAPTION
                        } as usize,
                        lp,
                    );
                }
                return 0;
            }
            WM_MOUSEMOVE if state.selecting && state.origin.is_some() => {
                InvalidateRect(h, std::ptr::null(), 1);
                return 0;
            }
            WM_LBUTTONUP if state.selecting => {
                if let Some(origin) = state.origin.take() {
                    let mut end = POINT::default();
                    GetCursorPos(&mut end);
                    ReleaseCapture();
                    let x = origin.x.min(end.x).max(state.display.x);
                    let y = origin.y.min(end.y).max(state.display.y);
                    let right = origin
                        .x
                        .max(end.x)
                        .min(state.display.x + state.display.width as i32);
                    let bottom = origin
                        .y
                        .max(end.y)
                        .min(state.display.y + state.display.height as i32);
                    if right - x >= 32 && bottom - y >= 32 {
                        state.selection = Some(Region {
                            x,
                            y,
                            width: crate::settings::even((right - x) as u32),
                            height: crate::settings::even((bottom - y) as u32),
                        });
                        ShowWindow(h, SW_HIDE);
                    }
                }
                return 0;
            }
            WM_WINDOWPOSCHANGING if !state.selecting => {
                let pos = &mut *(lp as *mut WINDOWPOS);
                let d = state.display;
                let mut rect = RECT::default();
                GetWindowRect(h, &mut rect);
                let (width, height) = if pos.flags & SWP_NOSIZE != 0 {
                    (rect.right - rect.left, rect.bottom - rect.top)
                } else {
                    pos.cx = pos.cx.clamp(40, d.width as i32 + 8);
                    pos.cy = pos.cy.clamp(60, d.height as i32 + 28);
                    (pos.cx, pos.cy)
                };
                if pos.flags & SWP_NOMOVE == 0 {
                    pos.x = pos.x.clamp(d.x - 4, d.x + d.width as i32 + 4 - width);
                    pos.y = pos.y.clamp(d.y - 24, d.y + d.height as i32 + 4 - height);
                }
            }
            WM_MOVE | WM_SIZE if !state.selecting => {
                let mut rect = RECT::default();
                GetWindowRect(h, &mut rect);
                let next = Region {
                    x: rect.left + 4,
                    y: rect.top + 24,
                    width: crate::settings::even((rect.right - rect.left - 8).max(32) as u32),
                    height: crate::settings::even((rect.bottom - rect.top - 28).max(32) as u32),
                };
                let mut region = state.region.lock().unwrap();
                state.resized |= region.width != next.width || region.height != next.height;
                *region = next;
                InvalidateRect(h, std::ptr::null(), 1);
            }
            WM_PAINT => {
                let mut paint = PAINTSTRUCT::default();
                let dc = BeginPaint(h, &mut paint);
                let mut rect = RECT::default();
                GetClientRect(h, &mut rect);
                FillRect(dc, &rect, GetStockObject(BLACK_BRUSH) as HBRUSH);
                let brush = CreateSolidBrush(0x00accc8c);
                if state.selecting {
                    if let Some(origin) = state.origin {
                        let mut end = POINT::default();
                        GetCursorPos(&mut end);
                        let r = RECT {
                            left: origin.x.min(end.x) - state.display.x,
                            top: origin.y.min(end.y) - state.display.y,
                            right: origin.x.max(end.x) - state.display.x,
                            bottom: origin.y.max(end.y) - state.display.y,
                        };
                        FrameRect(dc, &r, brush);
                    }
                } else {
                    for r in [
                        RECT { bottom: 24, ..rect },
                        RECT {
                            top: rect.bottom - 4,
                            ..rect
                        },
                        RECT { right: 4, ..rect },
                        RECT {
                            left: rect.right - 4,
                            ..rect
                        },
                    ] {
                        FillRect(dc, &r, brush);
                    }
                    SetBkMode(dc, TRANSPARENT as i32);
                    SetTextColor(dc, 0x00191413);
                    let r = *state.region.lock().unwrap();
                    let label = wide(&format!("{} × {}", r.width, r.height));
                    let mut title = RECT {
                        left: 10,
                        top: 3,
                        right: rect.right,
                        bottom: 24,
                    };
                    DrawTextW(dc, label.as_ptr(), -1, &mut title, DT_LEFT | DT_SINGLELINE);
                }
                DeleteObject(brush as _);
                EndPaint(h, &paint);
                return 0;
            }
            WM_ERASEBKGND => return 1,
            _ => {}
        }
        DefWindowProcW(h, msg, wp, lp)
    }
}

pub struct Keys {
    events: mpsc::Receiver<Shortcut>,
    thread_id: u32,
    worker: Option<thread::JoinHandle<()>>,
    pub error: Option<String>,
}

struct HookState {
    keyboard: KeyboardState,
    events: mpsc::SyncSender<Shortcut>,
}

const MODIFIER_KEYS: [(u32, [u16; 3]); 3] = [
    (MOD_CONTROL, [VK_CONTROL, VK_LCONTROL, VK_RCONTROL]),
    (MOD_ALT, [VK_MENU, VK_LMENU, VK_RMENU]),
    (MOD_SHIFT, [VK_SHIFT, VK_LSHIFT, VK_RSHIFT]),
];

struct KeyboardState {
    pressed: [bool; 256],
}

impl KeyboardState {
    fn is_pressed(&self, key: u16) -> bool {
        self.pressed[usize::from(key)]
    }

    fn modifiers(&self) -> u32 {
        let mut modifiers = 0;
        for (mask, keys) in MODIFIER_KEYS {
            if keys.into_iter().any(|key| self.is_pressed(key)) {
                modifiers |= mask;
            }
        }
        if self.is_pressed(VK_LWIN) || self.is_pressed(VK_RWIN) {
            modifiers |= MOD_WIN;
        }
        modifiers
    }

    fn key_event(&mut self, key: usize, down: bool) -> Option<Shortcut> {
        let pressed = self.pressed.get_mut(key)?;
        let was_down = std::mem::replace(pressed, down);
        let virtual_key = key as u16;
        let mut modifier = matches!(virtual_key, VK_LWIN | VK_RWIN);
        for (_, [generic, left, right]) in MODIFIER_KEYS {
            if virtual_key == left || virtual_key == right {
                self.pressed[usize::from(generic)] =
                    self.is_pressed(left) || self.is_pressed(right);
            }
            modifier |= [generic, left, right].contains(&virtual_key);
        }
        if !down || was_down || modifier {
            return None;
        }
        Some(Shortcut {
            modifiers: self.modifiers(),
            key: key as u32,
        })
    }
}

thread_local! { static HOOK: RefCell<Option<HookState>> = const { RefCell::new(None) }; }

unsafe extern "system" fn keyboard_hook(code: i32, wp: usize, lp: isize) -> isize {
    if code == HC_ACTION as i32 {
        let down = match wp {
            value if value == WM_KEYDOWN as usize || value == WM_SYSKEYDOWN as usize => Some(true),
            value if value == WM_KEYUP as usize || value == WM_SYSKEYUP as usize => Some(false),
            _ => None,
        };
        if let Some(down) = down {
            let key = unsafe { (*(lp as *const KBDLLHOOKSTRUCT)).vkCode as usize };
            HOOK.with(|hook| {
                if let Some(state) = hook.borrow_mut().as_mut()
                    && let Some(shortcut) = state.keyboard.key_event(key, down)
                    && unsafe { GetForegroundWindow() } as usize
                        != APP_WINDOW.load(Ordering::Relaxed)
                {
                    let _ = state.events.try_send(shortcut);
                }
            });
        }
    }
    unsafe { CallNextHookEx(std::ptr::null_mut(), code, wp, lp) }
}

impl Default for Keys {
    fn default() -> Self {
        let (sender, events) = mpsc::sync_channel(64);
        let (ready, startup) = mpsc::sync_channel(1);
        let worker = thread::spawn(move || unsafe {
            let mut message = MSG::default();
            PeekMessageW(&mut message, std::ptr::null_mut(), 0, 0, PM_NOREMOVE);
            HOOK.with(|hook| {
                *hook.borrow_mut() = Some(HookState {
                    keyboard: KeyboardState {
                        pressed: std::array::from_fn(|key| GetAsyncKeyState(key as i32) < 0),
                    },
                    events: sender,
                })
            });
            let hook = SetWindowsHookExW(
                WH_KEYBOARD_LL,
                Some(keyboard_hook),
                GetModuleHandleW(std::ptr::null()),
                0,
            );
            let _ = ready.send((GetCurrentThreadId(), hook.is_null()));
            if hook.is_null() {
                return;
            }
            while GetMessageW(&mut message, std::ptr::null_mut(), 0, 0) > 0 {
                TranslateMessage(&message);
                DispatchMessageW(&message);
            }
            UnhookWindowsHookEx(hook);
            HOOK.with(|hook| *hook.borrow_mut() = None);
        });
        let (thread_id, failed) = startup.recv().unwrap_or((0, true));
        Self {
            events,
            thread_id,
            worker: Some(worker),
            error: failed.then(|| "Global shortcuts are unavailable".into()),
        }
    }
}

impl Keys {
    pub fn begin_binding(&mut self) {
        while self.events.try_recv().is_ok() {}
    }

    pub fn poll(&mut self) -> Option<Shortcut> {
        self.events.try_recv().ok()
    }
}

impl Drop for Keys {
    fn drop(&mut self) {
        unsafe {
            PostThreadMessageW(self.thread_id, WM_QUIT, 0, 0);
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn binding_keeps_the_first_combination_after_activation() {
        let (sender, events) = mpsc::sync_channel(4);
        let mut keys = Keys {
            events,
            thread_id: 0,
            worker: None,
            error: None,
        };
        sender
            .send(Shortcut {
                modifiers: 0,
                key: 0x0d,
            })
            .unwrap();
        keys.begin_binding();
        let shortcut = Shortcut {
            modifiers: 2,
            key: 0x31,
        };
        sender.send(shortcut).unwrap();
        assert_eq!(keys.poll(), Some(shortcut));
        assert_eq!(keys.poll(), None);
    }

    #[test]
    fn keyboard_hook_captures_ctrl_alt_and_combined_modifiers() {
        let mut state = KeyboardState {
            pressed: [false; 256],
        };
        for (modifier, mask, key) in [(0xa2, 2, 0x31), (0xa4, 1, 0x41), (0xa3, 2, 0x70)] {
            assert_eq!(state.key_event(modifier, true), None);
            assert_eq!(
                state.key_event(key, true),
                Some(Shortcut {
                    modifiers: mask,
                    key: key as u32
                })
            );
            assert_eq!(state.key_event(key, true), None);
            assert_eq!(state.key_event(key, false), None);
            assert_eq!(state.key_event(modifier, false), None);
        }
        state.key_event(0xa2, true);
        state.key_event(0xa4, true);
        state.key_event(0xa0, true);
        assert_eq!(
            state.key_event(0x32, true),
            Some(Shortcut {
                modifiers: 7,
                key: 0x32
            })
        );
        state.pressed = [false; 256];
        state.pressed[0x11] = true;
        state.pressed[0xa2] = true;
        assert_eq!(state.key_event(0xa2, false), None);
        assert_eq!(
            state.key_event(0x31, true),
            Some(Shortcut {
                modifiers: 0,
                key: 0x31
            })
        );
    }

    #[test]
    fn releasing_one_modifier_side_keeps_the_other_side_active() {
        for (left, right, mask) in [
            (VK_LCONTROL, VK_RCONTROL, MOD_CONTROL),
            (VK_LMENU, VK_RMENU, MOD_ALT),
            (VK_LSHIFT, VK_RSHIFT, MOD_SHIFT),
            (VK_LWIN, VK_RWIN, MOD_WIN),
        ] {
            for (first, second) in [(left, right), (right, left)] {
                let mut state = KeyboardState {
                    pressed: [false; 256],
                };
                assert_eq!(state.key_event(usize::from(first), true), None);
                assert_eq!(state.key_event(usize::from(second), true), None);
                assert_eq!(state.key_event(usize::from(first), false), None);
                assert_eq!(
                    state.key_event(usize::from(VK_F8), true),
                    Some(Shortcut {
                        modifiers: mask,
                        key: u32::from(VK_F8)
                    })
                );
                assert_eq!(state.key_event(usize::from(VK_F8), false), None);
                assert_eq!(state.key_event(usize::from(second), false), None);
                assert_eq!(
                    state.key_event(usize::from(VK_F8), true),
                    Some(Shortcut {
                        modifiers: 0,
                        key: u32::from(VK_F8)
                    })
                );
            }
        }
    }

    #[test]
    fn initially_held_modifiers_clear_on_release_and_repeats_do_not_retrigger() {
        let mut state = KeyboardState {
            pressed: [false; 256],
        };
        for (_, [generic, left, _]) in MODIFIER_KEYS {
            state.pressed[usize::from(generic)] = true;
            state.pressed[usize::from(left)] = true;
        }
        state.pressed[usize::from(VK_RWIN)] = true;
        assert_eq!(
            state.key_event(usize::from(VK_F8), true),
            Some(Shortcut {
                modifiers: MOD_CONTROL | MOD_ALT | MOD_SHIFT | MOD_WIN,
                key: u32::from(VK_F8)
            })
        );
        assert_eq!(state.key_event(usize::from(VK_F8), true), None);
        assert_eq!(state.key_event(usize::from(VK_F8), false), None);
        for (_, [_, left, _]) in MODIFIER_KEYS {
            assert_eq!(state.key_event(usize::from(left), false), None);
        }
        assert_eq!(state.key_event(usize::from(VK_RWIN), false), None);
        assert_eq!(
            state.key_event(usize::from(VK_F8), true),
            Some(Shortcut {
                modifiers: 0,
                key: u32::from(VK_F8)
            })
        );
    }

    #[test]
    fn out_of_range_keys_leave_keyboard_state_unchanged() {
        let mut state = KeyboardState {
            pressed: [false; 256],
        };
        state.key_event(usize::from(VK_LCONTROL), true);
        for key in [256, usize::MAX] {
            assert_eq!(state.key_event(key, true), None);
            assert_eq!(state.key_event(key, false), None);
        }
        assert_eq!(state.modifiers(), MOD_CONTROL);
    }

    #[test]
    fn portrait_frame_fits_a_landscape_display_with_negative_origin() {
        let display = Region {
            x: -1920,
            y: 0,
            width: 1920,
            height: 1080,
        };
        let r = fit_region(display, (1080, 1920));
        assert!(r.x >= display.x && r.x + r.width as i32 <= 0);
        assert!(r.height < display.height);
        assert!((r.width as f64 / r.height as f64 - 1080.0 / 1920.0).abs() < 0.003);
    }
}

struct QuickOverlayState {
    phase: i32,
    clicked: bool,
}

pub struct QuickOverlay {
    handle: HWND,
    state: Box<QuickOverlayState>,
    x: f64,
    hovered: bool,
    mode: usize,
    bounds: Option<(i32, i32, i32, i32)>,
}

impl QuickOverlay {
    pub fn new(display: Region, mode: usize) -> Result<Self, String> {
        unsafe {
            let class = wide("AirScreenQuickRecord");
            let instance = GetModuleHandleW(std::ptr::null());
            RegisterClassW(&WNDCLASSW {
                lpfnWndProc: Some(quick_overlay_proc),
                hInstance: instance,
                lpszClassName: class.as_ptr(),
                hCursor: LoadCursorW(std::ptr::null_mut(), IDC_ARROW),
                ..Default::default()
            });
            let mut state = Box::new(QuickOverlayState {
                phase: 0,
                clicked: false,
            });
            let x = display.x + display.width as i32 - 21;
            let handle = CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_LAYERED | WS_EX_NOACTIVATE,
                class.as_ptr(),
                wide("AirScreen quick recording").as_ptr(),
                WS_POPUP,
                x,
                display.y + (display.height as i32 - 64) / 2,
                72,
                64,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                instance,
                std::ptr::null(),
            );
            if handle.is_null() {
                return Err("Could not show recording overlay".into());
            }
            SetWindowLongPtrW(
                handle,
                GWLP_USERDATA,
                state.as_mut() as *mut QuickOverlayState as isize,
            );
            if std::env::var_os("AIRSCREEN_CAPTURE_CONTROLS").is_none() {
                SetWindowDisplayAffinity(handle, WDA_EXCLUDEFROMCAPTURE);
            }
            let mut overlay = Self {
                handle,
                state,
                x: f64::from(x),
                hovered: false,
                mode,
                bounds: None,
            };
            overlay.update(display, 0, mode);
            ShowWindow(handle, SW_SHOWNOACTIVATE);
            Ok(overlay)
        }
    }

    pub fn update(&mut self, display: Region, phase: i32, mode: usize) -> bool {
        unsafe {
            let scale =
                f64::from(windows_sys::Win32::UI::HiDpi::GetDpiForWindow(self.handle).max(96))
                    / 96.0;
            let (width, height, _) =
                quick_overlay_layout(display.height, scale, phase, false, mode);
            let edge = display.x + display.width as i32;
            let y = display.y + (display.height as i32 - height) / 2;
            let mut cursor = POINT::default();
            let cursor_available = GetCursorPos(&mut cursor) != 0;
            let hovered = cursor_available
                && cursor.x >= self.x.round() as i32
                && cursor.x < edge
                && cursor.y >= y
                && cursor.y < y + height;
            let (_, _, visible) = quick_overlay_layout(display.height, scale, phase, hovered, mode);
            let target = f64::from(edge) - visible;
            let mode_changed = self.mode != mode;
            if self.bounds.is_none() || mode_changed {
                self.x = target;
            } else {
                self.x += (target - self.x) * 0.35;
            }
            if (target - self.x).abs() < 0.5 {
                self.x = target;
            }
            let x = self.x.round() as i32;
            let size_changed = self
                .bounds
                .is_none_or(|(_, _, w, h)| w != width || h != height);
            if self.bounds != Some((x, y, width, height)) {
                let clip = CreateRectRgn(0, 0, (edge - x).clamp(0, width), height);
                SetWindowRgn(self.handle, clip, 0);
                SetWindowPos(
                    self.handle,
                    HWND_TOPMOST,
                    x,
                    y,
                    width,
                    height,
                    SWP_NOACTIVATE,
                );
                self.bounds = Some((x, y, width, height));
            }
            if size_changed || self.state.phase != phase || self.hovered != hovered || mode_changed
            {
                self.state.phase = phase;
                self.hovered = hovered;
                self.mode = mode;
                let screen = GetDC(std::ptr::null_mut());
                let dc = CreateCompatibleDC(screen);
                let info = BITMAPINFO {
                    bmiHeader: BITMAPINFOHEADER {
                        biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                        biWidth: width,
                        biHeight: -height,
                        biPlanes: 1,
                        biBitCount: 32,
                        biCompression: BI_RGB,
                        ..Default::default()
                    },
                    ..Default::default()
                };
                let mut bits = std::ptr::null_mut();
                let bitmap = CreateDIBSection(
                    screen,
                    &info,
                    DIB_RGB_COLORS,
                    &mut bits,
                    std::ptr::null_mut(),
                    0,
                );
                if !bitmap.is_null() && !bits.is_null() && !dc.is_null() {
                    let pixels =
                        quick_overlay_pixels(width as usize, height as usize, phase, hovered, mode);
                    std::ptr::copy_nonoverlapping(pixels.as_ptr(), bits as *mut u8, pixels.len());
                    let old = SelectObject(dc, bitmap as _);
                    let position = POINT { x, y };
                    let size = SIZE {
                        cx: width,
                        cy: height,
                    };
                    let source = POINT::default();
                    let blend = BLENDFUNCTION {
                        BlendOp: AC_SRC_OVER as u8,
                        BlendFlags: 0,
                        SourceConstantAlpha: 255,
                        AlphaFormat: AC_SRC_ALPHA as u8,
                    };
                    UpdateLayeredWindow(
                        self.handle,
                        screen,
                        &position,
                        &size,
                        dc,
                        &source,
                        0,
                        &blend,
                        ULW_ALPHA,
                    );
                    SelectObject(dc, old);
                }
                if !bitmap.is_null() {
                    DeleteObject(bitmap as _);
                }
                if !dc.is_null() {
                    DeleteDC(dc);
                }
                ReleaseDC(std::ptr::null_mut(), screen);
            }
            std::mem::take(&mut self.state.clicked)
        }
    }
}

impl Drop for QuickOverlay {
    fn drop(&mut self) {
        unsafe {
            DestroyWindow(self.handle);
        }
    }
}

unsafe extern "system" fn quick_overlay_proc(h: HWND, msg: u32, wp: usize, lp: isize) -> isize {
    unsafe {
        let ptr = GetWindowLongPtrW(h, GWLP_USERDATA) as *mut QuickOverlayState;
        if ptr.is_null() {
            return DefWindowProcW(h, msg, wp, lp);
        }
        let state = &mut *ptr;
        match msg {
            WM_MOUSEACTIVATE => MA_NOACTIVATE as isize,
            WM_LBUTTONUP => {
                if state.phase < 4 {
                    state.clicked = true;
                }
                0
            }
            WM_ERASEBKGND => 1,
            WM_PAINT => {
                let mut paint = PAINTSTRUCT::default();
                BeginPaint(h, &mut paint);
                EndPaint(h, &paint);
                0
            }
            _ => DefWindowProcW(h, msg, wp, lp),
        }
    }
}

fn quick_overlay_layout(
    screen_height: u32,
    scale: f64,
    phase: i32,
    hovered: bool,
    mode: usize,
) -> (i32, i32, f64) {
    let width = (72.0 * scale).round() as i32;
    let compact_height = (64.0 * scale).round() as i32;
    let height = match mode {
        1 => (72.0 * scale).round() as i32,
        2 => (f64::from(screen_height) * 0.7).round().max(1.0) as i32,
        _ => compact_height,
    };
    let center = f64::from(width) / 2.0;
    let icon_radius = f64::from(compact_height) / 2.0 * if phase == 0 { 0.52 } else { 0.45 };
    let visible = if mode == 2 && !hovered {
        2.0
    } else {
        let visible = if hovered {
            center
        } else {
            center - icon_radius + 2.0 * scale
        };
        visible - if mode == 1 { 2.0 * scale } else { 0.0 }
    };
    (width, height, visible)
}

fn quick_overlay_pixels(
    width: usize,
    height: usize,
    phase: i32,
    hovered: bool,
    mode: usize,
) -> Vec<u8> {
    let mut pixels = vec![0u8; width * height * 4];
    let half_width = width as f64 / 2.0;
    let half_height = height as f64 / 2.0;
    let radius = half_width.min(half_height);
    let control_height = if mode == 0 {
        half_height
    } else {
        half_width * 64.0 / 72.0
    };
    let icon_radius = control_height * if phase == 0 { 0.52 } else { 0.45 };
    let icon_corner = control_height * 0.18;
    let background_alpha = if hovered && mode != 2 { 0.94 } else { 0.82 };
    let opacity = match mode {
        1 => 0.8,
        2 => 0.65,
        _ => 1.0,
    };
    let foreground = if phase >= 4 {
        [138.0, 138.0, 138.0]
    } else {
        [48.0, 59.0, 255.0]
    };
    for y in 0..height {
        for x in 0..width {
            let dx = (x as f64 + 0.5 - half_width).abs();
            let dy = (y as f64 + 0.5 - half_height).abs();
            let qx = dx - (half_width - radius);
            let qy = dy - (half_height - radius);
            let distance = qx.max(0.0).hypot(qy.max(0.0)) + qx.max(qy).min(0.0) - radius;
            let background = (0.5 - distance).clamp(0.0, 1.0) * background_alpha;
            let icon_distance = if phase == 0 && mode != 2 {
                dx.hypot(dy) - icon_radius
            } else {
                let corner = if phase == 0 { icon_radius } else { icon_corner };
                let icon_height = if mode == 2 {
                    (half_height - (half_width - icon_radius)).max(icon_radius)
                } else {
                    icon_radius
                };
                let ix = dx - (icon_radius - corner);
                let iy = dy - (icon_height - corner);
                ix.max(0.0).hypot(iy.max(0.0)) + ix.max(iy).min(0.0) - corner
            };
            let icon = (0.5 - icon_distance).clamp(0.0, 1.0);
            let alpha = icon + background * (1.0 - icon);
            let at = (y * width + x) * 4;
            for channel in 0..3 {
                pixels[at + channel] = ((icon * foreground[channel]
                    + (1.0 - icon) * background * [37.0, 28.0, 23.0][channel])
                    * opacity)
                    .round() as u8;
            }
            pixels[at + 3] = (alpha * opacity * 255.0).round() as u8;
        }
    }
    pixels
}

#[cfg(test)]
mod quick_overlay_tests {
    use super::*;

    #[test]
    fn overlay_modes_keep_the_edge_targets_and_opacity() {
        for scale in [1.0, 1.5, 2.0] {
            for phase in [0, 2, 4] {
                for hovered in [false, true] {
                    let compact = quick_overlay_layout(1440, scale, phase, hovered, 0);
                    let invisible = quick_overlay_layout(1440, scale, phase, hovered, 1);
                    let convenient = quick_overlay_layout(1440, scale, phase, hovered, 2);
                    assert_eq!(invisible.0, compact.0);
                    assert!(invisible.1 > compact.1);
                    assert!((compact.2 - invisible.2 - 2.0 * scale).abs() < 0.001);
                    assert_eq!(convenient.1, 1008);
                    assert_eq!(
                        convenient.2,
                        if hovered {
                            f64::from(convenient.0) / 2.0
                        } else {
                            2.0
                        }
                    );
                }
            }
        }
        for phase in [0, 2, 4] {
            let invisible = quick_overlay_pixels(72, 72, phase, true, 1);
            assert_eq!(invisible[(36 * 72 + 36) * 4 + 3], 204);
            let convenient = quick_overlay_pixels(72, 1008, phase, false, 2);
            assert_eq!(convenient, quick_overlay_pixels(72, 1008, phase, true, 2));
            for y in [100, 504, 900] {
                assert_eq!(convenient[(y * 72 + 36) * 4 + 3], 166);
            }
            assert!(convenient.chunks_exact(4).all(|pixel| pixel[3] <= 166));
        }
    }

    #[test]
    fn overlay_has_smooth_capsule_edges_and_a_large_centered_control() {
        let directory =
            std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target/previews");
        std::fs::create_dir_all(&directory).unwrap();
        for (name, phase) in [("overlay-ready", 0), ("overlay-stop", 2)] {
            let pixels = quick_overlay_pixels(72, 64, phase, true, 0);
            assert_eq!(pixels[3], 0);
            assert_eq!(pixels[(32 * 72 + 36) * 4 + 3], 255);
            assert!(
                pixels
                    .chunks_exact(4)
                    .any(|pixel| pixel[3] > 0 && pixel[3] < 200)
            );
            let image: Vec<u8> = pixels
                .chunks_exact(4)
                .flat_map(|pixel| {
                    [pixel[2], pixel[1], pixel[0]].map(|color| {
                        (u16::from(color) + 20 * (255 - u16::from(pixel[3])) / 255).min(255) as u8
                    })
                })
                .collect();
            image::save_buffer(
                directory.join(format!("{name}.png")),
                &image,
                72,
                64,
                image::ColorType::Rgb8,
            )
            .unwrap();
        }
    }
}
