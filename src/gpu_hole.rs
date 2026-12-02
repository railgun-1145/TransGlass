//! GPU 实时光洞 v3：任意形状按水平带拆成多个小窗口，每个窗口贴一张 DWM 缩略图。
//!
//! 背景：
//! - DWM 缩略图**不认** `SetWindowRgn` 区域（Vista 起的老问题），所以不能"整窗贴一张"；
//! - 但缩略图会被**窗口边界**裁住，所以把形状拆成若干矩形带、每条带一个窗口，就能近似任意形状。
//! - 矩形洞 = 一条带，跟 v2 行为一致；椭圆/自由形状 = 若干水平带。
//!
//! 缩略图注册失败 / 找不到下层窗口 → `using()` 为 false，调用方回退 CPU 快照方案。

use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::Mutex;
use windows::core::w;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Dwm::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::*;

const WM_GPU_REQ: u32 = WM_APP + 0x700;
const WM_GPU_HIDE: u32 = WM_APP + 0x701;
const MAX_WINS: usize = 16;

static GPU_HWND: AtomicIsize = AtomicIsize::new(0);
static GPU_USING: AtomicBool = AtomicBool::new(false);

#[derive(Clone)]
struct Req {
    target: isize,
    /// 归一化客户区多边形（只含 enabled 且 opacity>0 的）
    polys: Vec<Vec<(f32, f32)>>,
    opacity: u8,
}

static REQ: Mutex<Option<Req>> = Mutex::new(None);

struct Win {
    hwnd: isize,
    thumb: isize,
    source: isize,
    rect: (i32, i32, i32, i32),
    opacity: u8,
    rects: usize,
}

static WINS: Mutex<Vec<Win>> = Mutex::new(Vec::new());

static LAST_SCAN: std::sync::OnceLock<Mutex<Option<(std::time::Instant, isize, isize)>>> =
    std::sync::OnceLock::new();

pub fn using() -> bool {
    GPU_USING.load(Ordering::Relaxed)
}

pub fn update(target: isize, polys: Vec<Vec<(f32, f32)>>, opacity: u8) {
    if let Ok(mut r) = REQ.lock() {
        *r = Some(Req {
            target,
            polys,
            opacity,
        });
    }
    let h = GPU_HWND.load(Ordering::Relaxed);
    if h != 0 {
        unsafe {
            let _ = PostMessageW(HWND(h as *mut _), WM_GPU_REQ, WPARAM(0), LPARAM(0));
        }
    }
}

pub fn hide() {
    if let Ok(mut r) = REQ.lock() {
        *r = None;
    }
    GPU_USING.store(false, Ordering::Relaxed);
    let h = GPU_HWND.load(Ordering::Relaxed);
    if h != 0 {
        unsafe {
            let _ = PostMessageW(HWND(h as *mut _), WM_GPU_HIDE, WPARAM(0), LPARAM(0));
        }
    }
}

pub fn init() {
    std::thread::Builder::new()
        .name("tg-gpu-hole".into())
        .spawn(|| unsafe { thread_main() })
        .ok();
}

unsafe fn thread_main() {
    let hinst = match GetModuleHandleW(None) {
        Ok(h) => h,
        Err(_) => return,
    };
    let cls = w!("TransGlassGpuHole3");
    let wc = WNDCLASSW {
        style: WNDCLASS_STYLES(0),
        lpfnWndProc: Some(wndproc),
        hInstance: HINSTANCE(hinst.0),
        lpszClassName: cls,
        ..Default::default()
    };
    let _ = RegisterClassW(&wc);
    // 消息窗口：隐藏、0×0，只用来收定时器/消息
    let hwnd = match CreateWindowExW(
        WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TRANSPARENT,
        cls,
        w!(""),
        WS_POPUP,
        0,
        0,
        0,
        0,
        HWND(std::ptr::null_mut()),
        HMENU(std::ptr::null_mut()),
        HINSTANCE(hinst.0),
        None,
    ) {
        Ok(h) => h,
        Err(_) => return,
    };
    GPU_HWND.store(hwnd.0 as isize, Ordering::Relaxed);
    let _ = WINS_HWND.set(hwnd.0 as isize);
    // 计时器懒开：有洞要跟才开，全部隐藏后关掉
    let mut msg = MSG::default();
    while GetMessageW(&mut msg, None, 0, 0).as_bool() {
        let _ = TranslateMessage(&msg);
        DispatchMessageW(&msg);
    }
}

unsafe fn make_win(hinst: HINSTANCE) -> Option<Win> {
    let cls = w!("TransGlassGpuHole3");
    let hwnd = CreateWindowExW(
        WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TRANSPARENT,
        cls,
        w!(""),
        WS_POPUP,
        0,
        0,
        0,
        0,
        HWND(std::ptr::null_mut()),
        HMENU(std::ptr::null_mut()),
        hinst,
        None,
    )
    .ok()?;
    let _ = ShowWindow(hwnd, SW_HIDE);
    Some(Win {
        hwnd: hwnd.0 as isize,
        thumb: 0,
        source: 0,
        rect: (0, 0, 0, 0),
        opacity: 0,
        rects: 0,
    })
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    match msg {
        WM_ERASEBKGND => LRESULT(1),
        WM_PAINT => {
            let _ = BeginPaint(hwnd, &mut PAINTSTRUCT::default());
            let _ = EndPaint(hwnd, &PAINTSTRUCT::default());
            LRESULT(0)
        }
        WM_SETCURSOR => {
            if let Ok(cur) = LoadCursorW(None, IDC_ARROW) {
                let _ = SetCursor(cur);
            }
            LRESULT(1)
        }
        WM_TIMER => {
            apply();
            LRESULT(0)
        }
        WM_GPU_REQ => {
            apply();
            LRESULT(0)
        }
        WM_GPU_HIDE => {
            hide_all();
            LRESULT(0)
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, w, l),
    }
}

static WINS_HWND: std::sync::OnceLock<isize> = std::sync::OnceLock::new();

unsafe fn hide_all() {
    GPU_USING.store(false, Ordering::Relaxed);
    if let Some(h) = WINS_HWND.get() {
        let _ = KillTimer(HWND(*h as *mut _), 1);
    }
    if let Ok(mut wins) = WINS.lock() {
        for win in wins.iter_mut() {
            if win.thumb != 0 {
                let _ = DwmUnregisterThumbnail(win.thumb);
                win.thumb = 0;
                win.source = 0;
            }
            win.opacity = 0;
            win.rects = 0;
            let _ = ShowWindow(HWND(win.hwnd as *mut _), SW_HIDE);
        }
    }
}

unsafe fn apply() {
    let Some(req) = REQ.lock().ok().and_then(|mut r| r.take()) else {
        return;
    };
    if req.target == 0 || req.polys.is_empty() || req.opacity == 0 {
        hide_all();
        return;
    }
    let target = HWND(req.target as *mut _);
    if !IsWindow(target).as_bool() || !IsWindowVisible(target).as_bool() || IsIconic(target).as_bool() {
        hide_all();
        return;
    }
    let mut rc = RECT::default();
    if GetClientRect(target, &mut rc).is_err() {
        hide_all();
        return;
    }
    let cw = rc.right - rc.left;
    let ch = rc.bottom - rc.top;
    if cw <= 0 || ch <= 0 {
        hide_all();
        return;
    }
    let mut origin = POINT { x: 0, y: 0 };
    if !ClientToScreen(target, &mut origin).as_bool() {
        hide_all();
        return;
    }
    let (cx, cy) = (origin.x, origin.y);

    // 目标在洞里必须露着（用第一个多边形的中心）
    let Some((sx, sy)) = sample_point(&req.polys, cx, cy, cw, ch) else {
        hide_all();
        return;
    };
    if top_foreign_at(sx, sy) != req.target {
        hide_all();
        return;
    }
    // z 序扫描缓存：目标/洞中心没变时 120ms 内复用下层窗口
    let source = {
        let cached = {
            let mut g = LAST_SCAN.get_or_init(|| Mutex::new(None)).lock().unwrap();
            match *g {
                Some((at, tgt, src)) if tgt == req.target && at.elapsed().as_millis() < 120 => {
                    Some(src)
                }
                _ => None,
            }
        };
        match cached {
            Some(s) => s,
            None => {
                let s = lower_window_at(sx, sy, req.target);
                if s == 0 {
                    hide_all();
                    return;
                }
                if let Ok(mut g) = LAST_SCAN.get_or_init(|| Mutex::new(None)).lock() {
                    *g = Some((std::time::Instant::now(), req.target, s));
                }
                s
            }
        }
    };

    let rects = decompose(&req.polys, cx, cy, cw, ch);
    if rects.is_empty() {
        hide_all();
        return;
    }

    let hinst = match GetModuleHandleW(None) {
        Ok(h) => HINSTANCE(h.0),
        Err(_) => {
            hide_all();
            return;
        }
    };
    let mut wins = match WINS.lock() {
        Ok(w) => w,
        Err(_) => return,
    };
    while wins.len() < rects.len() {
        match make_win(hinst) {
            Some(w) => wins.push(w),
            None => break,
        }
    }
    let mut any = false;
    for (i, r) in rects.iter().enumerate() {
        let Some(win) = wins.get_mut(i) else { break };
        if win.thumb == 0 || win.source != source {
            if win.thumb != 0 {
                let _ = DwmUnregisterThumbnail(win.thumb);
                win.thumb = 0;
            }
            match DwmRegisterThumbnail(HWND(win.hwnd as *mut _), HWND(source as *mut _)) {
                Ok(t) => {
                    win.thumb = t;
                    win.source = source;
                    win.opacity = 0;
                    win.rects = 0;
                }
                Err(_) => {
                    let _ = ShowWindow(HWND(win.hwnd as *mut _), SW_HIDE);
                    continue;
                }
            }
        }
        let mut sr = RECT::default();
        if GetWindowRect(HWND(source as *mut _), &mut sr).is_err() {
            let _ = ShowWindow(HWND(win.hwnd as *mut _), SW_HIDE);
            continue;
        }
        let (l, t, rr, b) = *r;
        // 位置/透明度都没变就不重复设置
        if IsWindowVisible(HWND(win.hwnd as *mut _)).as_bool()
            && win.rect == (l, t, rr, b)
            && win.opacity == req.opacity
            && win.rects == rects.len()
        {
            any = true;
            continue;
        }
        let props = DWM_THUMBNAIL_PROPERTIES {
            dwFlags: DWM_TNP_RECTDESTINATION
                | DWM_TNP_OPACITY
                | DWM_TNP_VISIBLE
                | DWM_TNP_SOURCECLIENTAREAONLY,
            rcDestination: RECT {
                left: sr.left - l,
                top: sr.top - t,
                right: sr.right - l,
                bottom: sr.bottom - t,
            },
            rcSource: RECT::default(),
            opacity: (req.opacity as u32 * 255 / 100).min(255) as u8,
            fVisible: TRUE,
            fSourceClientAreaOnly: FALSE,
        };
        let _ = DwmUpdateThumbnailProperties(win.thumb, &props);
        let _ = SetWindowPos(
            HWND(win.hwnd as *mut _),
            HWND_TOPMOST,
            l,
            t,
            rr - l,
            b - t,
            SWP_NOACTIVATE | SWP_SHOWWINDOW,
        );
        let _ = ShowWindow(HWND(win.hwnd as *mut _), SW_SHOW);
        if let Some(h) = WINS_HWND.get() {
            let _ = SetTimer(HWND(*h as *mut _), 1, 16, None);
        }
        win.rect = (l, t, rr, b);
        win.opacity = req.opacity;
        win.rects = rects.len();
        any = true;
    }
    // 多余窗口收起来
    for win in wins.iter_mut().skip(rects.len()) {
        if IsWindowVisible(HWND(win.hwnd as *mut _)).as_bool() {
            let _ = ShowWindow(HWND(win.hwnd as *mut _), SW_HIDE);
        }
    }
    GPU_USING.store(any, Ordering::Relaxed);
}

/// 把归一化多边形拆成屏幕矩形带：矩形洞一条带，任意形状按水平带近似。
fn decompose(polys: &[Vec<(f32, f32)>], cx: i32, cy: i32, cw: i32, ch: i32) -> Vec<(i32, i32, i32, i32)> {
    let mut out: Vec<(i32, i32, i32, i32)> = Vec::new();
    for poly in polys {
        if poly.len() < 3 {
            continue;
        }
        let (mut minx, mut miny, mut maxx, mut maxy) = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
        for (x, y) in poly {
            minx = minx.min(*x);
            miny = miny.min(*y);
            maxx = maxx.max(*x);
            maxy = maxy.max(*y);
        }
        let px0 = cx + (minx * cw as f32).floor() as i32;
        let py0 = cy + (miny * ch as f32).floor() as i32;
        let px1 = cx + (maxx * cw as f32).ceil() as i32;
        let py1 = cy + (maxy * ch as f32).ceil() as i32;
        if px1 <= px0 || py1 <= py0 {
            continue;
        }
        // 4 点轴对齐矩形 → 一条带；四点但不是轴对齐（比如菱形）
        // 要走下面的水平带分解，否则会把整个包围盒当成洞。
        let axis_rect = poly.len() == 4 && {
            let distinct = |vals: [f32; 4]| -> usize {
                let mut u: Vec<f32> = Vec::new();
                for v in vals {
                    if !u.iter().any(|x| (*x - v).abs() < 1e-4) {
                        u.push(v);
                    }
                }
                u.len()
            };
            distinct([poly[0].0, poly[1].0, poly[2].0, poly[3].0]) <= 2
                && distinct([poly[0].1, poly[1].1, poly[2].1, poly[3].1]) <= 2
        };
        if axis_rect {
            out.push((px0, py0, px1, py1));
            if out.len() >= MAX_WINS {
                break;
            }
            continue;
        }
        let height = py1 - py0;
        let bands = ((height / 12).max(1)).min(12);
        let step = (height as f32 / bands as f32).max(1.0);
        let mut y = py0 as f32;
        while y < py1 as f32 && out.len() < MAX_WINS {
            let yc = (y + step * 0.5).min(py1 as f32 - 0.5);
            let ny = (yc - cy as f32) / ch as f32;
            let mut xs: Vec<f32> = Vec::new();
            let n = poly.len();
            for i in 0..n {
                let (ax, ay) = poly[i];
                let (bx, by) = poly[(i + 1) % n];
                if (ay > ny) != (by > ny) {
                    let t = (ny - ay) / (by - ay);
                    xs.push(ax + t * (bx - ax));
                }
            }
            if xs.len() >= 2 {
                let lo = xs.iter().cloned().fold(f32::MAX, f32::min);
                let hi = xs.iter().cloned().fold(f32::MIN, f32::max);
                let sx0 = cx + (lo * cw as f32).floor() as i32;
                let sx1 = cx + (hi * cw as f32).ceil() as i32;
                let sy0 = y as i32;
                let sy1 = (y + step).min(py1 as f32) as i32;
                if sx1 > sx0 && sy1 > sy0 {
                    out.push((sx0.max(px0), sy0, sx1.min(px1), sy1));
                }
            }
            y += step;
        }
    }
    out
}

fn sample_point(polys: &[Vec<(f32, f32)>], cx: i32, cy: i32, cw: i32, ch: i32) -> Option<(i32, i32)> {
    for poly in polys {
        if poly.len() < 3 {
            continue;
        }
        let (mut minx, mut miny, mut maxx, mut maxy) = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
        for (x, y) in poly {
            minx = minx.min(*x);
            miny = miny.min(*y);
            maxx = maxx.max(*x);
            maxy = maxy.max(*y);
        }
        return Some((
            cx + ((minx + maxx) * 0.5 * cw as f32) as i32,
            cy + ((miny + maxy) * 0.5 * ch as f32) as i32,
        ));
    }
    None
}

unsafe fn top_foreign_at(x: i32, y: i32) -> isize {
    let mut h = match GetTopWindow(HWND(std::ptr::null_mut())) {
        Ok(h) => h,
        Err(_) => return 0,
    };
    while !h.0.is_null() {
        if !crate::is_hole_overlay(h) && !crate::is_shell_hwnd(h) {
            let mut r = RECT::default();
            if IsWindowVisible(h).as_bool()
                && GetWindowRect(h, &mut r).is_ok()
                && x >= r.left
                && x < r.right
                && y >= r.top
                && y < r.bottom
            {
                return h.0 as isize;
            }
        }
        h = match GetWindow(h, GW_HWNDNEXT) {
            Ok(n) => n,
            Err(_) => return 0,
        };
    }
    0
}

unsafe fn lower_window_at(x: i32, y: i32, target: isize) -> isize {
    let mut h = match GetTopWindow(HWND(std::ptr::null_mut())) {
        Ok(h) => h,
        Err(_) => return 0,
    };
    let mut passed = false;
    while !h.0.is_null() {
        let v = h.0 as isize;
        if v == target {
            passed = true;
        } else if passed && !crate::is_hole_overlay(h) && !crate::is_shell_hwnd(h) {
            let mut r = RECT::default();
            if IsWindowVisible(h).as_bool()
                && GetWindowRect(h, &mut r).is_ok()
                && x >= r.left
                && x < r.right
                && y >= r.top
                && y < r.bottom
            {
                return v;
            }
        }
        h = match GetWindow(h, GW_HWNDNEXT) {
            Ok(n) => n,
            Err(_) => return 0,
        };
    }
    0
}
