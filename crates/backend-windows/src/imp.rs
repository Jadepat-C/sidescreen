use anyhow::{anyhow, bail, Context, Result};
use sidescreen_display::{
    CreatedDisplay, DisplayBackend, DisplayId, DisplaySpec, FrameSource, InputEvent, WindowInfo,
};
use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicU64, Ordering},
        Mutex,
    },
    thread,
    time::{Duration, Instant},
};
use windows::{
    core::{BOOL, PCWSTR, PWSTR},
    Win32::{
        Foundation::{CloseHandle, HWND, LPARAM, POINT, RECT},
        Graphics::Gdi::{
            ChangeDisplaySettingsExW, EnumDisplayDevicesW, EnumDisplayMonitors, EnumDisplaySettingsExW,
            GetMonitorInfoW, CDS_NORESET, CDS_UPDATEREGISTRY, DEVMODEW, DISPLAY_DEVICEW,
            DISPLAY_DEVICE_ATTACHED_TO_DESKTOP, DISPLAY_DEVICE_PRIMARY_DEVICE, DISP_CHANGE_SUCCESSFUL,
            DM_DISPLAYFREQUENCY, DM_PELSHEIGHT, DM_PELSWIDTH, DM_POSITION, ENUM_CURRENT_SETTINGS, HDC,
            HMONITOR, MONITORINFOEXW, MONITOR_DEFAULTTONEAREST, MONITOR_DEFAULTTOPRIMARY, MonitorFromPoint,
            MonitorFromWindow,
        },
        Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED},
        System::Threading::{OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION},
        UI::{
            HiDpi::{SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2},
            Input::{
                KeyboardAndMouse::{
                    SendInput, INPUT, INPUT_0, INPUT_MOUSE, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_HWHEEL,
                    MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP,
                    MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK,
                    MOUSEEVENTF_WHEEL, MOUSEINPUT,
                },
                Pointer::{
                    InitializeTouchInjection, InjectTouchInput, POINTER_FLAGS, POINTER_FLAG_DOWN,
                    POINTER_FLAG_INCONTACT, POINTER_FLAG_INRANGE, POINTER_FLAG_UP, POINTER_FLAG_UPDATE,
                    POINTER_INFO, POINTER_TOUCH_INFO, TOUCH_FEEDBACK_DEFAULT,
                },
            },

            WindowsAndMessaging::{
                EnumWindows, GetSystemMetrics, GetWindow, GetWindowLongPtrW, GetWindowRect, GetWindowTextLengthW,
                GetWindowTextW, GetWindowThreadProcessId, IsIconic, IsWindow, IsWindowVisible, IsZoomed,
                SetForegroundWindow, SetWindowPos, ShowWindow, GWL_EXSTYLE, GW_OWNER, SWP_NOACTIVATE, SWP_NOZORDER,
                SW_MAXIMIZE, SW_RESTORE, WS_EX_TOOLWINDOW, PT_TOUCH, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN,
                SM_YVIRTUALSCREEN, TOUCH_FLAG_NONE, TOUCH_MASK_CONTACTAREA, TOUCH_MASK_ORIENTATION,
                TOUCH_MASK_PRESSURE,
            },
        },
    },
};

/// Substrings (lower case) that identify a virtual display in Windows' device
/// strings. Override with `SIDESCREEN_VIRTUAL_DISPLAY_MATCH` (comma separated)
/// if your driver names itself differently.
const KNOWN_VIRTUAL: &[&str] = &[
    "virtual display",
    "iddsample",
    "mttvdd",
    "parsec virtual",
    "usb mobile monitor",
    "indirect display",
];

const MAX_TOUCHES: u32 = 10;

struct Claimed {
    /// `\\.\DISPLAYn`
    device: String,
    /// Size we asked for; touch/pointer coordinates arrive in this space.
    width: u32,
    height: u32,
}

#[derive(Default)]
struct Touches {
    initialised: bool,
    /// Touch injection unavailable: emulate with the mouse instead.
    use_mouse: bool,
    /// (display, slot) -> (pointer id, screen position) of every finger down, on every
    /// device. Pointer ids come from one shared pool because Windows sees a single
    /// touch digitizer no matter how many phones and tablets are connected.
    down: HashMap<(DisplayId, u32), (u32, POINT)>,
}

impl Touches {
    fn free_pointer_id(&self) -> Option<u32> {
        (0..MAX_TOUCHES).find(|id| !self.down.values().any(|(used, _)| used == id))
    }
}

pub struct WindowsBackend {
    next_id: AtomicU64,
    claimed: Mutex<HashMap<DisplayId, Claimed>>,
    touches: Mutex<Touches>,
    extra_match: Vec<String>,
}

// ---- small helpers ---------------------------------------------------------------

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn from_wide(buf: &[u16]) -> String {
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end])
}

fn new_devmode() -> DEVMODEW {
    DEVMODEW { dmSize: std::mem::size_of::<DEVMODEW>() as u16, ..Default::default() }
}

fn current_mode(device: &str) -> Option<DEVMODEW> {
    let name = wide(device);
    let mut dm = new_devmode();
    unsafe { EnumDisplaySettingsExW(PCWSTR(name.as_ptr()), ENUM_CURRENT_SETTINGS, &mut dm, Default::default()) }
        .as_bool()
        .then_some(dm)
}

fn position_of(dm: &DEVMODEW) -> POINT {
    // SAFETY: for display devices the union holds the position variant.
    unsafe { POINT { x: dm.Anonymous1.Anonymous2.dmPosition.x, y: dm.Anonymous1.Anonymous2.dmPosition.y } }
}

fn set_position(dm: &mut DEVMODEW, x: i32, y: i32) {
    dm.Anonymous1.Anonymous2.dmPosition.x = x;
    dm.Anonymous1.Anonymous2.dmPosition.y = y;
}

/// Every mode the device offers as (width, height, refresh Hz).
fn modes_of(device: &str) -> Vec<(u32, u32, u32)> {
    let name = wide(device);
    let mut out = Vec::new();
    let mut i = 0;
    loop {
        let mut dm = new_devmode();
        if !unsafe { EnumDisplaySettingsExW(PCWSTR(name.as_ptr()), windows::Win32::Graphics::Gdi::ENUM_DISPLAY_SETTINGS_MODE(i), &mut dm, Default::default()) }
            .as_bool()
        {
            break;
        }
        out.push((dm.dmPelsWidth, dm.dmPelsHeight, dm.dmDisplayFrequency));
        i += 1;
    }
    out
}

/// Closest mode to what the device asked for: exact size if offered, otherwise
/// the same aspect ratio nearest in area, otherwise nearest in area. Prefers 60 Hz.
fn pick_mode(modes: &[(u32, u32, u32)], w: u32, h: u32) -> Option<(u32, u32, u32)> {
    let aspect = w as f64 / h as f64;
    let area = (w as f64) * (h as f64);
    let score = |&(mw, mh, hz): &(u32, u32, u32)| {
        let a = mw as f64 / mh as f64;
        let aspect_err = ((a - aspect) / aspect).abs();
        let area_err = ((mw as f64 * mh as f64) - area).abs() / area;
        // exact size wins, then aspect fidelity, then area, then ~60 Hz
        let exact = if (mw, mh) == (w, h) { 0.0 } else { 1.0 };
        exact * 1000.0 + aspect_err * 100.0 + area_err + ((hz as f64) - 60.0).abs() * 0.001
    };
    modes.iter().copied().min_by(|a, b| score(a).total_cmp(&score(b)))
}

/// Right edge of the desktop, ignoring one device (the one we are placing).
fn desktop_right_edge(except_device: &str) -> i32 {
    let mut right = 0;
    for dev in attached_devices() {
        if dev == except_device {
            continue;
        }
        if let Some(dm) = current_mode(&dev) {
            right = right.max(position_of(&dm).x + dm.dmPelsWidth as i32);
        }
    }
    right
}

fn attached_devices() -> Vec<String> {
    let mut out = Vec::new();
    for i in 0.. {
        let mut dd = DISPLAY_DEVICEW { cb: std::mem::size_of::<DISPLAY_DEVICEW>() as u32, ..Default::default() };
        if !unsafe { EnumDisplayDevicesW(PCWSTR::null(), i, &mut dd, 0) }.as_bool() {
            break;
        }
        if dd.StateFlags.0 & DISPLAY_DEVICE_ATTACHED_TO_DESKTOP.0 != 0 {
            out.push(from_wide(&dd.DeviceName));
        }
    }
    out
}

/// Apply a mode change to one device and commit it.
fn apply_mode(device: &str, dm: &DEVMODEW) -> Result<()> {
    let name = wide(device);
    let r = unsafe {
        ChangeDisplaySettingsExW(PCWSTR(name.as_ptr()), Some(dm), None, CDS_UPDATEREGISTRY | CDS_NORESET, None)
    };
    if r != DISP_CHANGE_SUCCESSFUL {
        bail!("Windows refused the display change for {device} (code {})", r.0);
    }
    // A null device commits all pending changes at once.
    let r = unsafe { ChangeDisplaySettingsExW(PCWSTR::null(), None, None, Default::default(), None) };
    if r != DISP_CHANGE_SUCCESSFUL {
        bail!("Windows could not apply the display layout (code {})", r.0);
    }
    Ok(())
}

/// The `HMONITOR` for a `\\.\DISPLAYn` device, once Windows has it in the desktop.
fn monitor_handle(device: &str) -> Option<HMONITOR> {
    struct Search<'a> {
        device: &'a str,
        found: Option<HMONITOR>,
    }
    unsafe extern "system" fn each(hmon: HMONITOR, _: HDC, _: *mut RECT, data: LPARAM) -> BOOL {
        let search = &mut *(data.0 as *mut Search);
        let mut info = MONITORINFOEXW::default();
        info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
        if GetMonitorInfoW(hmon, &mut info as *mut _ as *mut _).as_bool() && from_wide(&info.szDevice) == search.device {
            search.found = Some(hmon);
            return BOOL(0); // stop
        }
        BOOL(1)
    }
    let mut search = Search { device, found: None };
    unsafe {
        let _ = EnumDisplayMonitors(None, None, Some(each), LPARAM(&mut search as *mut _ as isize));
    }
    search.found
}

// ---- windows ---------------------------------------------------------------------

fn window_title(hwnd: HWND) -> String {
    let len = unsafe { GetWindowTextLengthW(hwnd) };
    if len <= 0 {
        return String::new();
    }
    let mut buf = vec![0u16; len as usize + 1];
    let n = unsafe { GetWindowTextW(hwnd, &mut buf) };
    String::from_utf16_lossy(&buf[..n.max(0) as usize])
}

/// The program's file name without ".exe", e.g. "chrome".
fn window_app(hwnd: HWND) -> String {
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    let Ok(process) = (unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }) else {
        return String::new();
    };
    let mut buf = [0u16; 520];
    let mut len = buf.len() as u32;
    let ok = unsafe { QueryFullProcessImageNameW(process, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut len) }.is_ok();
    unsafe { CloseHandle(process).ok() };
    if !ok {
        return String::new();
    }
    let path = String::from_utf16_lossy(&buf[..len as usize]);
    let file = path.rsplit(['\\', '/']).next().unwrap_or(&path);
    file.strip_suffix(".exe").unwrap_or(file).to_string()
}

/// Windows that show up in Alt+Tab: visible, titled, not a tool window, no owner and
/// not a hidden "cloaked" one (other virtual desktops, suspended store apps).
fn top_level_windows() -> Vec<HWND> {
    unsafe extern "system" fn each(hwnd: HWND, data: LPARAM) -> BOOL {
        let out = &mut *(data.0 as *mut Vec<HWND>);
        let tool = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32 & WS_EX_TOOLWINDOW.0 != 0;
        let owned = GetWindow(hwnd, GW_OWNER).is_ok_and(|o| !o.0.is_null());
        let mut cloaked = 0u32;
        let _ = DwmGetWindowAttribute(hwnd, DWMWA_CLOAKED, &mut cloaked as *mut _ as *mut _, 4);
        if IsWindowVisible(hwnd).as_bool() && !tool && !owned && cloaked == 0 && GetWindowTextLengthW(hwnd) > 0 {
            out.push(hwnd);
        }
        BOOL(1)
    }
    let mut out: Vec<HWND> = Vec::new();
    unsafe {
        let _ = EnumWindows(Some(each), LPARAM(&mut out as *mut _ as isize));
    }
    out
}

fn hwnd_of(id: u64) -> HWND {
    HWND(id as usize as *mut core::ffi::c_void)
}

fn work_area(monitor: HMONITOR) -> Option<RECT> {
    let mut info = MONITORINFOEXW::default();
    info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
    unsafe { GetMonitorInfoW(monitor, &mut info as *mut _ as *mut _) }.as_bool().then_some(info.monitorInfo.rcWork)
}

// ---- backend -----------------------------------------------------------------------

impl WindowsBackend {
    pub fn new() -> Result<Self> {
        // Without this, Windows reports scaled coordinates and our pixel maths is off.
        unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) }
            .map_err(|e| anyhow!("could not make the process DPI aware: {e}"))
            .ok();
        let extra_match = std::env::var("SIDESCREEN_VIRTUAL_DISPLAY_MATCH")
            .map(|v| v.split(',').map(|s| s.trim().to_lowercase()).filter(|s| !s.is_empty()).collect())
            .unwrap_or_default();
        let backend = Self {
            next_id: AtomicU64::new(1),
            claimed: Mutex::new(HashMap::new()),
            touches: Mutex::new(Touches::default()),
            extra_match,
        };
        let n = backend.virtual_devices().len();
        if n == 0 {
            tracing::warn!(
                "no virtual display found. Install a virtual display driver (for example the open-source \
                 Virtual Display Driver) and give it at least one monitor; set \
                 SIDESCREEN_VIRTUAL_DISPLAY_MATCH if it names itself unusually"
            );
        } else {
            tracing::info!("{n} virtual display(s) available");
        }
        Ok(backend)
    }

    fn is_virtual(&self, description: &str) -> bool {
        let d = description.to_lowercase();
        KNOWN_VIRTUAL.iter().any(|k| d.contains(k)) || self.extra_match.iter().any(|k| d.contains(k.as_str()))
    }

    /// `\\.\DISPLAYn` names of virtual (non-primary) displays, claimed or not.
    fn virtual_devices(&self) -> Vec<String> {
        let mut out = Vec::new();
        for i in 0.. {
            let mut adapter = DISPLAY_DEVICEW { cb: std::mem::size_of::<DISPLAY_DEVICEW>() as u32, ..Default::default() };
            if !unsafe { EnumDisplayDevicesW(PCWSTR::null(), i, &mut adapter, 0) }.as_bool() {
                break;
            }
            if adapter.StateFlags.0 & DISPLAY_DEVICE_PRIMARY_DEVICE.0 != 0 {
                continue;
            }
            let adapter_name = from_wide(&adapter.DeviceName);
            let mut text = from_wide(&adapter.DeviceString);
            // The monitor attached to the adapter often carries the driver's name.
            let name = wide(&adapter_name);
            let mut monitor = DISPLAY_DEVICEW { cb: std::mem::size_of::<DISPLAY_DEVICEW>() as u32, ..Default::default() };
            if unsafe { EnumDisplayDevicesW(PCWSTR(name.as_ptr()), 0, &mut monitor, 0) }.as_bool() {
                text.push(' ');
                text.push_str(&from_wide(&monitor.DeviceString));
            }
            if self.is_virtual(&text) {
                out.push(adapter_name);
            }
        }
        out
    }

    fn free_device(&self) -> Result<String> {
        let taken: Vec<String> = self.claimed.lock().unwrap().values().map(|c| c.device.clone()).collect();
        self.virtual_devices()
            .into_iter()
            .find(|d| !taken.contains(d))
            .ok_or_else(|| anyhow!("no free virtual display: add another monitor to your virtual display driver"))
    }

    fn set_size(&self, device: &str, width: u32, height: u32, x: i32, y: i32) -> Result<(u32, u32)> {
        let (w, h, hz) = pick_mode(&modes_of(device), width, height)
            .ok_or_else(|| anyhow!("{device} offers no display modes"))?;
        if (w, h) != (width, height) {
            tracing::warn!(
                "{device} has no {width}x{height} mode; using {w}x{h}. Add the size to your virtual display \
                 driver's resolution list for an exact fit (touch input is only exact when sizes match)"
            );
        }
        let mut dm = new_devmode();
        dm.dmPelsWidth = w;
        dm.dmPelsHeight = h;
        dm.dmDisplayFrequency = hz;
        set_position(&mut dm, x, y);
        dm.dmFields = DM_PELSWIDTH | DM_PELSHEIGHT | DM_POSITION | DM_DISPLAYFREQUENCY;
        apply_mode(device, &dm)?;
        Ok((w, h))
    }

    /// The monitor's rectangle on the virtual desktop, in physical pixels.
    fn rect_of(&self, id: DisplayId) -> Result<(Claimed2, i32, i32, u32, u32)> {
        let claimed = self.claimed.lock().unwrap();
        let c = claimed.get(&id).ok_or_else(|| anyhow!("unknown display"))?;
        let dm = current_mode(&c.device).ok_or_else(|| anyhow!("{} is no longer attached", c.device))?;
        let p = position_of(&dm);
        Ok((Claimed2 { width: c.width, height: c.height }, p.x, p.y, dm.dmPelsWidth, dm.dmPelsHeight))
    }

    /// Map a position in the requested-size space to a screen pixel.
    fn to_screen(&self, id: DisplayId, x: f64, y: f64) -> Result<POINT> {
        let (asked, left, top, w, h) = self.rect_of(id)?;
        let sx = left as f64 + x * (w as f64 / asked.width as f64);
        let sy = top as f64 + y * (h as f64 / asked.height as f64);
        Ok(POINT {
            x: (sx.round() as i32).clamp(left, left + w as i32 - 1),
            y: (sy.round() as i32).clamp(top, top + h as i32 - 1),
        })
    }
}

struct Claimed2 {
    width: u32,
    height: u32,
}

fn mouse_event(flags: windows::Win32::UI::Input::KeyboardAndMouse::MOUSE_EVENT_FLAGS, dx: i32, dy: i32, data: i32) -> Result<()> {
    let input = INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 { mi: MOUSEINPUT { dx, dy, mouseData: data as u32, dwFlags: flags, time: 0, dwExtraInfo: 0 } },
    };
    if unsafe { SendInput(&[input], std::mem::size_of::<INPUT>() as i32) } != 1 {
        bail!("SendInput was refused");
    }
    Ok(())
}

fn move_mouse_to(p: POINT) -> Result<()> {
    let (vx, vy, vw, vh) = unsafe {
        (
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
            GetSystemMetrics(SM_CXVIRTUALSCREEN),
            GetSystemMetrics(SM_CYVIRTUALSCREEN),
        )
    };
    let nx = ((p.x - vx) as i64 * 65535 / (vw.max(2) - 1) as i64) as i32;
    let ny = ((p.y - vy) as i64 * 65535 / (vh.max(2) - 1) as i64) as i32;
    mouse_event(MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK, nx, ny, 0)
}

fn touch_frame(down: &HashMap<(DisplayId, u32), (u32, POINT)>, changed: (DisplayId, u32), flag: POINTER_FLAGS) -> Vec<POINTER_TOUCH_INFO> {
    down.iter()
        .map(|(key, (pointer_id, p))| {
            let mut info = POINTER_TOUCH_INFO::default();
            info.pointerInfo = POINTER_INFO {
                pointerType: PT_TOUCH,
                pointerId: *pointer_id,
                pointerFlags: if *key == changed { flag } else { POINTER_FLAG_UPDATE | POINTER_FLAG_INRANGE | POINTER_FLAG_INCONTACT },
                ptPixelLocation: *p,
                ..Default::default()
            };
            info.touchFlags = TOUCH_FLAG_NONE;
            info.touchMask = TOUCH_MASK_CONTACTAREA | TOUCH_MASK_ORIENTATION | TOUCH_MASK_PRESSURE;
            info.rcContact = RECT { left: p.x - 2, top: p.y - 2, right: p.x + 2, bottom: p.y + 2 };
            info.orientation = 90;
            info.pressure = 32000;
            info
        })
        .collect()
}

impl DisplayBackend for WindowsBackend {
    fn create(&self, spec: &DisplaySpec) -> Result<CreatedDisplay> {
        let device = self.free_device()?;
        let x = desktop_right_edge(&device);
        let (w, h) = self.set_size(&device, spec.width, spec.height, x, 0)?;

        // The monitor needs a moment to show up in the desktop.
        let deadline = Instant::now() + Duration::from_secs(5);
        let hmon = loop {
            if let Some(h) = monitor_handle(&device) {
                break h;
            }
            if Instant::now() > deadline {
                bail!("{device} did not join the desktop in time");
            }
            thread::sleep(Duration::from_millis(100));
        };

        let id = DisplayId(self.next_id.fetch_add(1, Ordering::Relaxed));
        self.claimed.lock().unwrap().insert(id, Claimed { device: device.clone(), width: spec.width, height: spec.height });
        tracing::info!("claimed {device} for '{}' at {w}x{h}", spec.name);
        Ok(CreatedDisplay { id, source: FrameSource::Windows { monitor_handle: hmon.0 as usize as u64, device_name: device } })
    }

    fn resize(&self, id: DisplayId, width: u32, height: u32) -> Result<()> {
        let device = {
            let mut claimed = self.claimed.lock().unwrap();
            let c = claimed.get_mut(&id).ok_or_else(|| anyhow!("unknown display"))?;
            c.width = width;
            c.height = height;
            c.device.clone()
        };
        let dm = current_mode(&device).context("the monitor is not attached")?;
        let p = position_of(&dm);
        self.set_size(&device, width, height, p.x, p.y)?;
        Ok(())
    }

    // set_scale: Windows picks a per-monitor scale itself and exposes no documented API
    // to change it; the user can set it once in Settings > Display and Windows remembers
    // it for the same virtual monitor.

    fn destroy(&self, id: DisplayId) -> Result<()> {
        let Some(c) = self.claimed.lock().unwrap().remove(&id) else { return Ok(()) };
        // Lift any finger this device still has down, or Windows keeps a stuck contact.
        let held: Vec<u32> = self.touches.lock().unwrap().down.keys().filter(|(d, _)| *d == id).map(|(_, slot)| *slot).collect();
        for slot in held {
            let _ = self.touch(id, slot, None, POINTER_FLAG_UP);
        }
        // A zero-size mode detaches the display from the desktop.
        let mut dm = new_devmode();
        dm.dmPelsWidth = 0;
        dm.dmPelsHeight = 0;
        set_position(&mut dm, 0, 0);
        dm.dmFields = DM_PELSWIDTH | DM_PELSHEIGHT | DM_POSITION;
        apply_mode(&c.device, &dm).with_context(|| format!("could not detach {}", c.device))?;
        tracing::info!("released {}", c.device);
        Ok(())
    }

    fn list_windows(&self) -> Result<Vec<WindowInfo>> {
        let ours: Vec<(DisplayId, HMONITOR)> = self
            .claimed
            .lock()
            .unwrap()
            .iter()
            .filter_map(|(id, c)| monitor_handle(&c.device).map(|m| (*id, m)))
            .collect();
        Ok(top_level_windows()
            .into_iter()
            .map(|hwnd| {
                let on = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
                WindowInfo {
                    id: hwnd.0 as usize as u64,
                    title: window_title(hwnd),
                    app: window_app(hwnd),
                    on_display: ours.iter().find(|(_, m)| *m == on).map(|(id, _)| *id),
                    minimized: unsafe { IsIconic(hwnd) }.as_bool(),
                }
            })
            .collect())
    }

    fn move_window(&self, window: u64, to: Option<DisplayId>, fill: bool) -> Result<()> {
        let hwnd = hwnd_of(window);
        if !unsafe { IsWindow(Some(hwnd)) }.as_bool() {
            bail!("that window has closed");
        }
        let monitor = match to {
            Some(id) => {
                let device = self.claimed.lock().unwrap().get(&id).map(|c| c.device.clone());
                device.and_then(|d| monitor_handle(&d)).ok_or_else(|| anyhow!("that device's monitor is not ready"))?
            }
            None => unsafe { MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY) },
        };
        let area = work_area(monitor).ok_or_else(|| anyhow!("could not read the monitor's size"))?;

        unsafe {
            // A minimised or maximised window will not move, so restore it first.
            if IsIconic(hwnd).as_bool() || IsZoomed(hwnd).as_bool() {
                let _ = ShowWindow(hwnd, SW_RESTORE);
            }
            let (x, y, w, h) = if fill {
                (area.left, area.top, area.right - area.left, area.bottom - area.top)
            } else {
                let mut r = RECT::default();
                let _ = GetWindowRect(hwnd, &mut r);
                let (cw, ch) = ((r.right - r.left).min(area.right - area.left - 32), (r.bottom - r.top).min(area.bottom - area.top - 32));
                (area.left + 16, area.top + 16, cw, ch)
            };
            SetWindowPos(hwnd, None, x, y, w, h, SWP_NOZORDER | SWP_NOACTIVATE)
                .map_err(|e| anyhow!("Windows would not move the window: {e}"))?;
            if fill {
                let _ = ShowWindow(hwnd, SW_MAXIMIZE);
            }
            // Windows may refuse to take the foreground from another program; that is fine.
            let _ = SetForegroundWindow(hwnd);
        }
        Ok(())
    }

    fn inject(&self, id: DisplayId, event: &InputEvent) -> Result<()> {
        match *event {
            InputEvent::PointerMove { x, y } => move_mouse_to(self.to_screen(id, x, y)?),
            InputEvent::PointerButton { button, pressed } => {
                let flag = match (button, pressed) {
                    (0, true) => MOUSEEVENTF_LEFTDOWN,
                    (0, false) => MOUSEEVENTF_LEFTUP,
                    (1, true) => MOUSEEVENTF_MIDDLEDOWN,
                    (1, false) => MOUSEEVENTF_MIDDLEUP,
                    (_, true) => MOUSEEVENTF_RIGHTDOWN,
                    (_, false) => MOUSEEVENTF_RIGHTUP,
                };
                mouse_event(flag, 0, 0, 0)
            }
            InputEvent::Scroll { dx, dy } => {
                // Web: positive dy scrolls down. Windows: positive wheel scrolls up; 120 = one notch.
                if dy != 0.0 {
                    mouse_event(MOUSEEVENTF_WHEEL, 0, 0, (-dy * 1.2).round() as i32)?;
                }
                if dx != 0.0 {
                    mouse_event(MOUSEEVENTF_HWHEEL, 0, 0, (dx * 1.2).round() as i32)?;
                }
                Ok(())
            }
            InputEvent::TouchDown { slot, x, y } => self.touch(id, slot, Some((x, y)), POINTER_FLAG_DOWN | POINTER_FLAG_INRANGE | POINTER_FLAG_INCONTACT),
            InputEvent::TouchMove { slot, x, y } => self.touch(id, slot, Some((x, y)), POINTER_FLAG_UPDATE | POINTER_FLAG_INRANGE | POINTER_FLAG_INCONTACT),
            InputEvent::TouchUp { slot } => self.touch(id, slot, None, POINTER_FLAG_UP),
        }
    }
}

impl WindowsBackend {
    fn touch(&self, id: DisplayId, slot: u32, at: Option<(f64, f64)>, flag: POINTER_FLAGS) -> Result<()> {
        let point = match at {
            Some((x, y)) => Some(self.to_screen(id, x, y)?),
            None => None,
        };
        let mut t = self.touches.lock().unwrap();

        if !t.initialised {
            t.initialised = true;
            if unsafe { InitializeTouchInjection(MAX_TOUCHES, TOUCH_FEEDBACK_DEFAULT) }.is_err() {
                tracing::warn!("touch injection is unavailable; emulating touch with the mouse");
                t.use_mouse = true;
            }
        }

        if t.use_mouse {
            // One finger only: tap = left click, drag = held button.
            if slot != 0 {
                return Ok(());
            }
            return match (point, flag) {
                (Some(p), f) if f.0 & POINTER_FLAG_DOWN.0 != 0 => {
                    move_mouse_to(p)?;
                    mouse_event(MOUSEEVENTF_LEFTDOWN, 0, 0, 0)
                }
                (Some(p), _) => move_mouse_to(p),
                (None, _) => mouse_event(MOUSEEVENTF_LEFTUP, 0, 0, 0),
            };
        }

        let key = (id, slot);
        let is_down = flag.0 & POINTER_FLAG_DOWN.0 != 0;
        match point {
            Some(p) if is_down => {
                // A finger that is already down (a repeated DOWN) is treated as a move.
                if let Some(entry) = t.down.get_mut(&key) {
                    entry.1 = p;
                } else {
                    let Some(pointer_id) = t.free_pointer_id() else {
                        tracing::warn!("more than {MAX_TOUCHES} fingers down across all devices; ignoring one");
                        return Ok(());
                    };
                    t.down.insert(key, (pointer_id, p));
                }
            }
            Some(p) => match t.down.get_mut(&key) {
                Some(entry) => entry.1 = p,
                None => return Ok(()), // a move for a finger that is not down
            },
            None if !t.down.contains_key(&key) => return Ok(()),
            None => {}
        }
        let frame = touch_frame(&t.down, key, flag);
        let result = unsafe { InjectTouchInput(&frame) };
        if at.is_none() {
            t.down.remove(&key);
        }
        result.map_err(|e| anyhow!("InjectTouchInput failed: {e}"))
    }
}
