//! Transparent taskbar and a desktop clock that stays above every wallpaper.

use std::{
    ffi::c_void,
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering::Relaxed},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

use m7wall_shared::config_dir;
use windows::{
    Win32::{
        Foundation::{COLORREF, HWND, POINT, RECT, SIZE, SYSTEMTIME},
        Graphics::Gdi::*,
        System::{
            LibraryLoader::{GetModuleHandleW, GetProcAddress},
            SystemInformation::GetLocalTime,
        },
        UI::WindowsAndMessaging::*,
    },
    core::{BOOL, PCWSTR, s, w},
};

static CLOCK: AtomicBool = AtomicBool::new(true);
static TASKBAR: AtomicBool = AtomicBool::new(true);
static RUNNING: AtomicBool = AtomicBool::new(true);
static WORKER: Mutex<Option<JoinHandle<()>>> = Mutex::new(None);

#[derive(Clone, Copy)]
pub enum Feature {
    Clock,
    Taskbar,
}

impl Feature {
    fn flag(self) -> &'static AtomicBool {
        match self {
            Self::Clock => &CLOCK,
            Self::Taskbar => &TASKBAR,
        }
    }
    fn off_file(self) -> &'static str {
        match self {
            Self::Clock => "clock.off",
            Self::Taskbar => "taskbar.off",
        }
    }
    pub fn enabled(self) -> bool {
        self.flag().load(Relaxed)
    }
    pub fn toggle(self) {
        let on = !self.flag().fetch_xor(true, Relaxed);
        if let Ok(dir) = config_dir() {
            let path = dir.join(self.off_file());
            let _ = if on {
                std::fs::remove_file(path)
            } else {
                std::fs::write(path, b"")
            };
        }
    }
}

pub fn start() {
    if let Ok(dir) = config_dir() {
        for feature in [Feature::Clock, Feature::Taskbar] {
            feature
                .flag()
                .store(!dir.join(feature.off_file()).exists(), Relaxed);
        }
    }
    RUNNING.store(true, Relaxed);
    if let Ok(mut worker) = WORKER.lock() {
        *worker = Some(thread::spawn(run));
    }
}

/// Restores the normal taskbar before the daemon exits.
pub fn stop() {
    RUNNING.store(false, Relaxed);
    if let Some(worker) = WORKER.lock().ok().and_then(|mut w| w.take()) {
        let _ = worker.join();
    }
}

#[repr(C)]
struct AccentPolicy {
    state: u32,
    flags: u32,
    color: u32,
    animation: u32,
}

#[repr(C)]
struct CompositionData {
    attribute: u32,
    data: *mut c_void,
    size: usize,
}

type SetComposition = unsafe extern "system" fn(HWND, *mut CompositionData) -> BOOL;

fn style_taskbars(transparent: bool) {
    // SAFETY: Undocumented user32 call; the structs match its layout and outlive it.
    unsafe {
        let Ok(user32) = GetModuleHandleW(w!("user32.dll")) else {
            return;
        };
        let Some(address) = GetProcAddress(user32, s!("SetWindowCompositionAttribute")) else {
            return;
        };
        let set: SetComposition = std::mem::transmute(address);
        let apply = |taskbar: HWND| {
            let mut accent = AccentPolicy {
                // 2 = transparent gradient, 0 = Windows default
                state: if transparent { 2 } else { 0 },
                flags: 2,
                color: 0,
                animation: 0,
            };
            let mut data = CompositionData {
                attribute: 19,
                data: (&raw mut accent).cast(),
                size: size_of::<AccentPolicy>(),
            };
            let _ = set(taskbar, &mut data);
        };
        if let Ok(primary) = FindWindowW(w!("Shell_TrayWnd"), None) {
            apply(primary);
        }
        let mut after = None;
        while let Ok(next) = FindWindowExW(None, after, w!("Shell_SecondaryTrayWnd"), None) {
            apply(next);
            after = Some(next);
        }
    }
}

const WIDTH: i32 = 460;
const HEIGHT: i32 = 320;
const MONTHS: [&str; 12] = [
    "JANUARY", "FEBRUARY", "MARCH", "APRIL", "MAY", "JUNE", "JULY", "AUGUST", "SEPTEMBER",
    "OCTOBER", "NOVEMBER", "DECEMBER",
];

/// Blends one line of centred text into a premultiplied BGRA canvas.
#[allow(clippy::too_many_arguments)]
unsafe fn text(
    dc: HDC,
    mask: &[u32],
    out: &mut [u32],
    value: &str,
    size: i32,
    spacing: i32,
    y: i32,
    gray: u32,
    opacity: u32,
    offset: i32,
) {
    // SAFETY: `dc` draws into the DIB behind `mask`; every GDI object is released.
    unsafe {
        let font = CreateFontW(
            -size,
            0,
            0,
            0,
            700,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_DEFAULT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            ANTIALIASED_QUALITY,
            0,
            w!("Bahnschrift Condensed"),
        );
        let previous = SelectObject(dc, font.into());
        let _ = PatBlt(dc, 0, 0, WIDTH, HEIGHT, BLACKNESS);
        SetBkMode(dc, TRANSPARENT);
        SetTextColor(dc, COLORREF(0x00FF_FFFF));
        SetTextCharacterExtra(dc, spacing);
        let wide: Vec<u16> = value.encode_utf16().collect();
        let mut extent = SIZE::default();
        let _ = GetTextExtentPoint32W(dc, &wide, &mut extent);
        let _ = TextOutW(dc, (WIDTH - extent.cx) / 2 + offset, y + offset, &wide);
        let _ = GdiFlush();
        SelectObject(dc, previous);
        let _ = DeleteObject(font.into());
    }
    for (pixel, coverage) in out.iter_mut().zip(mask) {
        let alpha = (coverage & 0xFF) * opacity / 255;
        if alpha == 0 {
            continue;
        }
        let keep = 255 - alpha;
        let blue = gray * alpha / 255 + (*pixel & 0xFF) * keep / 255;
        let total = alpha + (*pixel >> 24) * keep / 255;
        *pixel = total << 24 | blue << 16 | blue << 8 | blue;
    }
}

/// Draws the big date number with the month across it and the time below.
unsafe fn draw_clock(window: HWND, now: &SYSTEMTIME) -> Option<()> {
    // SAFETY: Both DIBs are WIDTH x HEIGHT 32-bit and live until the DC is deleted.
    unsafe {
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: WIDTH,
                biHeight: -HEIGHT,
                biPlanes: 1,
                biBitCount: 32,
                ..Default::default()
            },
            ..Default::default()
        };
        let dc = CreateCompatibleDC(None);
        let (mut mask_bits, mut out_bits) = (std::ptr::null_mut(), std::ptr::null_mut());
        let mask_bmp = CreateDIBSection(None, &info, DIB_RGB_COLORS, &mut mask_bits, None, 0).ok()?;
        let out_bmp = CreateDIBSection(None, &info, DIB_RGB_COLORS, &mut out_bits, None, 0).ok()?;
        let count = (WIDTH * HEIGHT) as usize;
        let mask = std::slice::from_raw_parts(mask_bits.cast::<u32>(), count);
        let out = std::slice::from_raw_parts_mut(out_bits.cast::<u32>(), count);
        out.fill(0);
        let original = SelectObject(dc, mask_bmp.into());

        let day = format!("{:02}", now.wDay);
        let month = MONTHS[usize::from(now.wMonth.clamp(1, 12) - 1)];
        let hour = match now.wHour % 12 {
            0 => 12,
            h => h,
        };
        let half = if now.wHour < 12 { "AM" } else { "PM" };
        let time = format!("{hour}:{:02} {half}", now.wMinute);

        text(dc, mask, out, &day, 270, 0, 0, 0, 110, 4);
        text(dc, mask, out, &day, 270, 0, 0, 255, 120, 0);
        text(dc, mask, out, month, 56, 9, 105, 0, 200, 3);
        text(dc, mask, out, month, 56, 9, 105, 255, 255, 0);
        text(dc, mask, out, &time, 44, 3, 262, 0, 200, 2);
        text(dc, mask, out, &time, 44, 3, 262, 255, 235, 0);

        SelectObject(dc, out_bmp.into());
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            SourceConstantAlpha: 255,
            AlphaFormat: AC_SRC_ALPHA as u8,
            ..Default::default()
        };
        let size = SIZE {
            cx: WIDTH,
            cy: HEIGHT,
        };
        let _ = UpdateLayeredWindow(
            window,
            None,
            None,
            Some(&size),
            Some(dc),
            Some(&POINT::default()),
            COLORREF(0),
            Some(&blend),
            ULW_ALPHA,
        );
        SelectObject(dc, original);
        let _ = DeleteObject(mask_bmp.into());
        let _ = DeleteObject(out_bmp.into());
        let _ = DeleteDC(dc);
    }
    Some(())
}

/// Keeps the clock behind apps, but in front when the desktop itself is focused.
unsafe fn place(window: HWND) {
    // SAFETY: Read-only queries and SetWindowPos on our own window.
    unsafe {
        let mut class = [0u16; 32];
        let length = GetClassNameW(GetForegroundWindow(), &mut class).max(0) as usize;
        let name = String::from_utf16_lossy(&class[..length]);
        let desktop = name == "Progman" || name == "WorkerW";

        let mut area = RECT::default();
        let _ = SystemParametersInfoW(
            SPI_GETWORKAREA,
            0,
            Some((&raw mut area).cast()),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        );
        let (x, y) = (area.right - WIDTH - 40, area.top + 40);
        let flags = SWP_NOACTIVATE | SWP_NOSIZE | SWP_SHOWWINDOW;
        if desktop {
            let _ = SetWindowPos(window, Some(HWND_TOPMOST), x, y, 0, 0, flags);
        } else {
            let _ = SetWindowPos(window, Some(HWND_NOTOPMOST), x, y, 0, 0, flags);
            let _ = SetWindowPos(window, Some(HWND_BOTTOM), x, y, 0, 0, flags);
        }
    }
}

fn run() {
    // SAFETY: The window is created, pumped and destroyed on this thread.
    unsafe {
        let Ok(window) = CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            w!("STATIC"),
            PCWSTR::null(),
            WS_POPUP,
            0,
            0,
            WIDTH,
            HEIGHT,
            None,
            None,
            None,
            None,
        ) else {
            return;
        };
        let mut drawn = None;
        let mut styled = false;
        while RUNNING.load(Relaxed) {
            let mut message = MSG::default();
            while PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
                DispatchMessageW(&message);
            }
            if Feature::Clock.enabled() {
                let now = GetLocalTime();
                let stamp = (now.wDay, now.wHour, now.wMinute);
                if drawn != Some(stamp) && draw_clock(window, &now).is_some() {
                    drawn = Some(stamp);
                }
                place(window);
            } else {
                let _ = ShowWindow(window, SW_HIDE);
            }
            // Explorer resets the taskbar now and then, so keep re-applying.
            let transparent = Feature::Taskbar.enabled();
            if transparent || styled {
                style_taskbars(transparent);
                styled = transparent;
            }
            thread::sleep(Duration::from_millis(250));
        }
        if styled {
            style_taskbars(false);
        }
        let _ = DestroyWindow(window);
    }
}
