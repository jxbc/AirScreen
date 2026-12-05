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
    pressed: [bool; 256],
    events: mpsc::SyncSender<Shortcut>,
}

impl HookState {
    fn key_event(&mut self, key: usize, down: bool) -> Option<Shortcut> {
        if key >= self.pressed.len() {
            return None;
        }
        let was_down = self.pressed[key];
        self.pressed[key] = down;
        match key {
            0xa0 | 0xa1 => self.pressed[0x10] = self.pressed[0xa0] || self.pressed[0xa1],
            0xa2 | 0xa3 => self.pressed[0x11] = self.pressed[0xa2] || self.pressed[0xa3],
            0xa4 | 0xa5 => self.pressed[0x12] = self.pressed[0xa4] || self.pressed[0xa5],
            _ => {}
        }
        if !down || was_down || matches!(key, 0x10..=0x12 | 0x5b..=0x5c | 0xa0..=0xa5) {
            return None;
        }
        let p = &self.pressed;
        let modifiers = u32::from(p[0x11] || p[0xa2] || p[0xa3]) * 2
            | u32::from(p[0x12] || p[0xa4] || p[0xa5])
            | u32::from(p[0x10] || p[0xa0] || p[0xa1]) * 4
            | u32::from(p[0x5b] || p[0x5c]) * 8;
        Some(Shortcut {
            modifiers,
            key: key as u32,
        })
    }
}

thread_local! { static HOOK: RefCell<Option<HookState>> = const { RefCell::new(None) }; }

unsafe extern "system" fn keyboard_hook(code: i32, wp: usize, lp: isize) -> isize {
    unsafe {
        if code == HC_ACTION as i32 {
            let key = (*(lp as *const KBDLLHOOKSTRUCT)).vkCode as usize;
            if key < 256 {
                HOOK.with(|hook| {
                    if let Some(state) = hook.borrow_mut().as_mut() {
                        let down = wp == WM_KEYDOWN as usize || wp == WM_SYSKEYDOWN as usize;
                        if let Some(shortcut) = state.key_event(key, down) {
                            if GetForegroundWindow() as usize != APP_WINDOW.load(Ordering::Relaxed)
                            {
                                let _ = state.events.try_send(shortcut);
                            }
                        }
                    }
                });
            }
        }
        CallNextHookEx(std::ptr::null_mut(), code, wp, lp)
    }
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
                    pressed: std::array::from_fn(|key| GetAsyncKeyState(key as i32) < 0),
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
        let (events, _) = mpsc::sync_channel(1);
        let mut state = HookState {
            pressed: [false; 256],
            events,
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
