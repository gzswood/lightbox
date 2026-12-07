//! 自绘调色板（替代 `<input type="color">` 的系统对话框）+ 屏幕吸管。
//!
//! 为什么不用系统取色对话框：它弹的是**普通顶层窗口**，而设置窗口是置顶的 ——
//! 对话框直接被压在设置窗口底下，用户看到的就是「点了没反应」（换台机器、
//! 换一个 Windows 版本表现还不一样）。自己画就没有这些问题。
//!
//! 调色板是一个普通窗口（要和设置窗口同一套配色），里面是：
//! 常用色 → 饱和/明度方块 → 色相条 → hex 输入 + 吸管。
//! 吸管走后端开全屏取色，取到的颜色直接填进正在调的那个色块。

use std::sync::{Mutex, OnceLock};

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, CreateDIBSection, DeleteDC,
    DeleteObject, EndPaint, GetDC, GetPixel, HDC, HBITMAP, InvalidateRect, ReleaseDC, ScreenToClient,
    SelectObject, UpdateWindow, BITMAPINFO, BITMAPINFOHEADER, CAPTUREBLT, CLR_INVALID,
    DIB_RGB_COLORS, HGDIOBJ, PAINTSTRUCT, ROP_CODE, SRCCOPY,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, GetKeyState, ReleaseCapture, SetCapture, SetFocus, VK_CONTROL, VK_ESCAPE,
    VK_SHIFT,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, GetClientRect, GetCursorPos, GetWindowRect,
    KillTimer, LoadCursorW, RegisterClassW, SetCursor, SetForegroundWindow, SetTimer, SetWindowPos,
    ShowWindow, WM_CHAR, WM_DESTROY, WM_ERASEBKGND, WM_KEYDOWN, WM_LBUTTONDOWN, WM_LBUTTONUP,
    WM_MOUSEMOVE, WM_PAINT, WM_RBUTTONUP, WM_SETCURSOR, WM_TIMER, WNDCLASSW, WS_EX_NOACTIVATE,
    WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP, HWND_TOPMOST, IDC_ARROW, IDC_CROSS,
    IDC_HAND, IDC_IBEAM, SW_HIDE, SW_SHOW, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_SHOWWINDOW,
};

use crate::app::app;
use crate::theme::{self, ColorTarget};
use crate::ui::{self, Align, Gfx};
use crate::util::wide;
use crate::log;

const CLASS_NAME: &str = "LightBoxPicker";
const MAG_CLASS: &str = "LightBoxMagnifier";
const SHIELD_CLASS: &str = "LightBoxPickShield";
/// 光标闪烁的计时器编号
const CARET_TIMER: usize = 1;
/// 放大镜跟随鼠标的计时器编号
const MAG_TIMER: usize = 2;

/// 常用色（10 列 × 1 行：白 → 黑 的中性灰阶）
///
/// 早先是 2 行 20 个，第二行是蓝 / 绿 / 橙 / 红这些彩色。实际上给收纳盒和
/// 面板挑底色时几乎只用得到中性色，彩色那行基本没人点，还把窗口撑高了一行 ——
/// 直接去掉（要彩色在下面的色相条上随便调）。
const PRESETS: [&str; 10] = [
    "#FFFFFF", "#F5F6F8", "#E7E9ED", "#CFD3DA", "#9AA0AA", "#5A606B", "#2B2F36", "#1B1B1F",
    "#0E1116", "#000000",
];

// —— 布局（设计单位 = 96 DPI）——
const DW: f32 = 300.0;
const DPAD: f32 = 12.0;
const DTITLE: f32 = 34.0;
const DCHIP: f32 = 24.0;
const DGAP: f32 = 4.0;
const DSV: f32 = 150.0;
const DHUE: f32 = 16.0;
const DHEX: f32 = 28.0;

/// 取色器自己的底色：**固定浅灰**，不跟「弹出窗口」色走。
///
/// 取色器永远贴着设置页弹出来，两边用同一个颜色就分不出前后；
/// 固定成浅灰之后，设置页再把它加深，层次一眼就出来了。
/// 浅底上色卡都带深色描边，白色 / 浅灰色卡也不会和底色糊在一起。
const PICKER_BG: (u8, u8, u8) = (0xF3, 0xF4, 0xF6);

/// 吸管放大镜：取样窗口大小（物理像素）与放大倍数
const MAG_SAMPLE: i32 = 15;
const MAG_ZOOM: i32 = 8;

/// 吸管取色时鼠标停在哪
#[derive(Clone, Copy, PartialEq)]
enum Drag {
    Sv,
    Hue,
    /// 在 hex 框里按住左键拖选
    Hex,
}

#[derive(Clone, Copy, PartialEq)]
enum Hit {
    Close,
    Preset(usize),
    Sv,
    Hue,
    Pipette,
    Done,
    /// hex 输入框（点一下把光标放进去）
    Hex,
}

/// 吸管的「取色遮罩」：一张全屏快照 + 盖住整个桌面的窗口
///
/// 以前吸管靠全局鼠标钩子收点击，钩子只「看得到」点击、**拦不住**它 ——
/// 点在别的软件按钮上，按钮照样被按下去，界面一变，吸到的就不是用户看到的颜色；
/// Esc 也收不到，因为放大镜是「不激活」窗口，永远没有键盘焦点。
///
/// 现在换成最笨但最可靠的做法：激活吸管时先截一张全屏快照，再铺一块盖住整个
/// 虚拟桌面的普通窗口，把快照原样画上去（看着和原屏幕一模一样）。之后所有点击、
/// 按键都落在我们自己的窗口上，别的软件碰都碰不到；取色从快照里读，
/// 和用户眼睛看到的像素严格一致。
struct Snap {
    /// 遮罩窗口（全屏、置顶）
    hwnd: HWND,
    /// 快照位图：既画在遮罩上，也是取色源
    dc: HDC,
    bmp: HBITMAP,
    old: HGDIOBJ,
    /// 快照左上角在屏幕坐标里的位置（虚拟屏原点）
    x: i32,
    y: i32,
}

impl Snap {
    /// 释放 GDI 资源（窗口由调用方先 DestroyWindow）
    fn release(&self) {
        unsafe {
            SelectObject(self.dc, self.old);
            let _ = DeleteObject(HGDIOBJ(self.bmp.0));
            let _ = DeleteDC(self.dc);
        }
    }
}

struct Picker {
    hwnd: Option<HWND>,
    /// 放大镜窗口
    mag: Option<HWND>,
    /// 取色遮罩（吸管期间才有）
    snap: Option<Snap>,
    owner: Option<HWND>,
    target: ColorTarget,
    color: (u8, u8, u8),
    /// 正在调哪个（方块 / 色相条）
    drag: Option<Drag>,
    hover: Option<Hit>,
    /// hex 输入框里的文字（始终 "#" + 最多 6 位十六进制）
    hex: String,
    /// 光标位置：数字部分的下标（0 = 在第一位前面）
    caret: usize,
    /// hex 框里的选区：(起点, 终点)，都是数字部分的下标，**没有排序** ——
    /// 拖选时起点是按下那一刻的位置，终点跟着鼠标走，画的时候再排。
    /// `None` = 没选区。
    sel: Option<(usize, usize)>,
    /// 用户动过输入框没有。没动过时第一次输入 = 整串替换掉
    typed: bool,
    /// 光标闪烁的计时器
    blink: bool,
    /// 正在吸管取色
    picking: bool,
    /// 放大镜上一次落点（没挪动就跳过重绘，省得 15ms 一次空转）
    mag_pos: (i32, i32),
    /// 按下了吸管按钮（松手时还在按钮上才启动取色）
    armed: bool,
}

static STATE: OnceLock<Mutex<Picker>> = OnceLock::new();

// 全部状态只在主线程里读写（窗口消息都在主线程），HWND 只是句柄。
unsafe impl Send for Picker {}

fn state() -> &'static Mutex<Picker> {
    STATE.get_or_init(|| {
        Mutex::new(Picker {
            hwnd: None,
            mag: None,
            snap: None,
            owner: None,
            target: ColorTarget::Box,
            color: (0x5A, 0x60, 0x6B),
            drag: None,
            hover: None,
            hex: String::new(),
            caret: 0,
            sel: None,
            typed: false,
            blink: true,
            picking: false,
            mag_pos: (i32::MIN, i32::MIN),
            armed: false,
        })
    })
}

/// 吸管图标位图缓存：(key, 不透明 BGRA)。光标闪烁会定期重绘，不必每次重算。
static PIPETTE_CACHE: Mutex<Vec<(u64, Vec<u8>)>> = Mutex::new(Vec::new());

/// 打开调色板。`owner` 是设置窗口（调色板是它的子窗口层级的弹出层）。
pub fn open(target: ColorTarget, hex: &str, owner: HWND) {
    close();
    let rgb = crate::util::parse_hex(hex).unwrap_or((0x5A, 0x60, 0x6B));
    let scale = display_scale();
    let (h, _hits) = layout(scale);
    let hwnd = match create_window(h, scale, owner) {
        Ok(x) => x,
        Err(e) => {
            log::info(&format!("创建调色板失败：{e}"));
            return;
        }
    };
    {
        let mut s = state().lock().unwrap();
        s.hwnd = Some(hwnd);
        s.owner = Some(owner);
        s.target = target;
        s.color = rgb;
        s.hex = hex.to_uppercase();
        s.caret = digits_len(&s.hex);
        s.sel = None;
        s.typed = false;
        s.drag = None;
        s.hover = None;
    }
    // 摆在设置窗口中间
    let mut orect = RECT::default();
    unsafe {
        let _ = GetWindowRect(owner, &mut orect);
    }
    let r = |v: f32| (v * scale).round() as i32;
    let w = r(DW);
    let x = orect.left + ((orect.right - orect.left - w) / 2).max(0);
    let y = orect.top + ((orect.bottom - orect.top - h) / 2).max(0);
    unsafe {
        let _ = SetWindowPos(hwnd, None, x, y, w, h, SWP_SHOWWINDOW);
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = SetFocus(Some(hwnd));
        // 光标闪烁
        let _ = SetTimer(Some(hwnd), CARET_TIMER, 500, None);
    }
    // 设置页临时加深 —— 两个窗口底色一样就分不出层次，看不出谁在上面
    crate::settings::set_dimmed(true);
}

/// 关掉调色板
pub fn close() {
    let (hwnd, mag, snap) = {
        let mut s = state().lock().unwrap();
        let h = s.hwnd.take();
        let m = s.mag.take();
        let k = s.snap.take();
        s.owner = None;
        s.drag = None;
        s.hover = None;
        s.picking = false;
        (h, m, k)
    };
    unsafe {
        if let Some(sn) = snap {
            let _ = DestroyWindow(sn.hwnd);
            sn.release();
        }
        if let Some(h) = hwnd {
            let _ = KillTimer(Some(h), CARET_TIMER);
            let _ = DestroyWindow(h);
        }
        if let Some(m) = mag {
            let _ = DestroyWindow(m);
        }
    }
    // 设置页恢复正常底色
    crate::settings::set_dimmed(false);
}

// —— hex 输入 ——

/// hex 文本里的数字部分（去掉开头的 #）
fn digits(hex: &str) -> &str {
    hex.trim_start_matches('#')
}

/// 数字部分的个数
fn digits_len(hex: &str) -> usize {
    digits(hex).chars().count()
}

/// 当前编辑区间（数字部分下标）：有选区就用选区，没有就是光标处一个空区间
fn edit_range(s: &Picker) -> (usize, usize) {
    let n = digits_len(&s.hex);
    match s.sel {
        Some((a, b)) => {
            let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
            (lo.min(n), hi.min(n))
        }
        None => {
            let c = s.caret.min(n);
            (c, c)
        }
    }
}

/// 选区排好序的区间；起止相同（= 空的）当作没有选区
fn sel_norm(s: &Picker) -> Option<(usize, usize)> {
    let (a, b) = s.sel?;
    let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
    let n = digits_len(&s.hex);
    let (lo, hi) = (lo.min(n), hi.min(n));
    if lo == hi {
        None
    } else {
        Some((lo, hi))
    }
}

/// 把输入框恢复到「跟着当前颜色走」的状态（外部改了颜色之后调用）
fn reset_edit() {
    let mut s = state().lock().unwrap();
    s.caret = digits_len(&s.hex);
    s.sel = None;
    s.typed = false;
}

// —— 布局 ——

fn layout(scale: f32) -> (i32, Vec<(Hit, RECT)>) {
    let r = |v: f32| (v * scale).round() as i32;
    let w = r(DW);
    let pad = r(DPAD);
    let mut hits: Vec<(Hit, RECT)> = Vec::new();

    // 标题
    hits.push((
        Hit::Close,
        RECT {
            left: w - r(34.0),
            top: r(4.0),
            right: w - r(6.0),
            bottom: r(30.0),
        },
    ));

    // 常用色：10 列，行数按色卡数量算
    let chip = r(DCHIP);
    let gap = r(DGAP);
    let cols = 10usize;
    let rows = PRESETS.len().div_ceil(cols);
    let grid_w = cols as i32 * chip + (cols as i32 - 1) * gap;
    let gx = pad + (w - pad * 2 - grid_w) / 2;
    let gy = r(DTITLE) + r(4.0);
    for i in 0..PRESETS.len() {
        let cx = gx + (i % cols) as i32 * (chip + gap);
        let cy = gy + (i / cols) as i32 * (chip + gap);
        hits.push((
            Hit::Preset(i),
            RECT {
                left: cx,
                top: cy,
                right: cx + chip,
                bottom: cy + chip,
            },
        ));
    }

    let sv_y = gy + chip * rows as i32 + gap + r(8.0);
    hits.push((
        Hit::Sv,
        RECT {
            left: pad,
            top: sv_y,
            right: w - pad,
            bottom: sv_y + r(DSV),
        },
    ));
    let hue_y = sv_y + r(DSV) + r(8.0);
    hits.push((
        Hit::Hue,
        RECT {
            left: pad,
            top: hue_y,
            right: w - pad,
            bottom: hue_y + r(DHUE),
        },
    ));
    let hex_y = hue_y + r(DHUE) + r(10.0);

    // 底部一行：色块 + hex + 吸管 + 完成
    hits.push((
        Hit::Pipette,
        RECT {
            left: w - pad - r(96.0),
            top: hex_y,
            right: w - pad - r(60.0),
            bottom: hex_y + r(DHEX),
        },
    ));
    hits.push((
        Hit::Done,
        RECT {
            left: w - pad - r(52.0),
            top: hex_y,
            right: w - pad,
            bottom: hex_y + r(DHEX),
        },
    ));
    // hex 输入框（左边让出当前色的小方块）
    hits.push((
        Hit::Hex,
        RECT {
            left: pad + r(32.0),
            top: hex_y,
            right: w - pad - r(96.0),
            bottom: hex_y + r(DHEX),
        },
    ));

    (hex_y + r(DHEX) + pad, hits)
}

fn hit_at(x: i32, y: i32, scale: f32) -> Option<Hit> {
    let (_h, hits) = layout(scale);
    for (hit, r) in hits {
        if x >= r.left && x < r.right && y >= r.top && y < r.bottom {
            return Some(hit);
        }
    }
    None
}

fn display_scale() -> f32 {
    let cfg = app().cfg.lock().unwrap().clone();
    let mon = crate::geom::work_area_at(cfg.bar.x, cfg.bar.y);
    mon.scale as f32 / 96.0
}

/// Ctrl 键按着吗
fn ctrl_down() -> bool {
    unsafe { GetKeyState(VK_CONTROL.0 as i32) < 0 }
}

/// Shift 键按着吗（配合方向键 / Home / End 扩选）
fn shift_down() -> bool {
    unsafe { GetKeyState(VK_SHIFT.0 as i32) < 0 }
}

// —— 窗口 ——

unsafe extern "system" fn wnd_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_ERASEBKGND => LRESULT(1),
        WM_PAINT => {
            paint(hwnd);
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            on_down(hwnd, x_of(lp), y_of(lp));
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            on_up(hwnd, x_of(lp), y_of(lp));
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            on_move(hwnd, x_of(lp), y_of(lp));
            LRESULT(0)
        }
        WM_CHAR => {
            on_char(wp.0 as u32);
            LRESULT(0)
        }
        WM_KEYDOWN => {
            let vk = (wp.0 & 0xffff) as u32;
            if vk == 0x1b {
                close();
                return LRESULT(0);
            }
            if vk == 0x08 {
                on_backspace();
                return LRESULT(0);
            }
            if vk == 0x2e {
                on_delete();
                return LRESULT(0);
            }
            if vk == 0x25 {
                move_caret(-1, shift_down());
                return LRESULT(0);
            }
            if vk == 0x27 {
                move_caret(1, shift_down());
                return LRESULT(0);
            }
            if vk == 0x24 {
                caret_edge(false);
                return LRESULT(0);
            }
            if vk == 0x23 {
                caret_edge(true);
                return LRESULT(0);
            }
            // 剪贴板 / 全选：和普通输入框一套快捷键
            if ctrl_down() {
                match vk {
                    0x41 => select_all(),  // Ctrl+A
                    0x43 => copy_sel(),    // Ctrl+C
                    0x56 => paste_sel(),   // Ctrl+V
                    0x58 => cut_sel(),     // Ctrl+X
                    _ => return DefWindowProcW(hwnd, msg, wp, lp),
                }
                return LRESULT(0);
            }
            DefWindowProcW(hwnd, msg, wp, lp)
        }
        WM_SETCURSOR => {
            // WM_SETCURSOR 的 lParam 是命中测试码、不是鼠标坐标，
            // 要判断「悬停在哪块」得自己取一次光标位置再换算成客户区坐标。
            let mut pt = POINT::default();
            let hit = unsafe {
                (GetCursorPos(&mut pt).is_ok() && ScreenToClient(hwnd, &mut pt).as_bool())
                    .then(|| hit_at(pt.x, pt.y, display_scale()))
                    .flatten()
            };
            let cur = match hit {
                Some(Hit::Hex) => IDC_IBEAM,
                Some(_) => IDC_HAND,
                None => IDC_ARROW,
            };
            unsafe {
                let _ = SetCursor(LoadCursorW(None, cur).ok());
            }
            LRESULT(1)
        }
        WM_TIMER => {
            // 光标闪烁
            let mut s = state().lock().unwrap();
            s.blink = !s.blink;
            drop(s);
            repaint_self();
            LRESULT(0)
        }
        WM_DESTROY => {
            state().lock().unwrap().hwnd = None;
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

fn x_of(lp: LPARAM) -> i32 {
    (lp.0 & 0xffff) as i16 as i32
}

fn y_of(lp: LPARAM) -> i32 {
    ((lp.0 >> 16) & 0xffff) as i16 as i32
}

fn create_window(height: i32, scale: f32, owner: HWND) -> Result<HWND, String> {
    unsafe {
        let hinstance = GetModuleHandleW(None).map_err(|e| e.to_string())?;
        let cls = wide(CLASS_NAME);
        let wc = WNDCLASSW {
            lpfnWndProc: Some(wnd_proc),
            hInstance: hinstance.into(),
            lpszClassName: windows::core::PCWSTR(cls.as_ptr()),
            ..Default::default()
        };
        RegisterClassW(&wc);
        let w = (DW * scale).round() as i32;
        let hwnd = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
            windows::core::PCWSTR(cls.as_ptr()),
            windows::core::PCWSTR::null(),
            WS_POPUP,
            0,
            0,
            w,
            height,
            Some(owner),
            None,
            Some(hinstance.into()),
            None,
        )
        .map_err(|e| e.to_string())?;
        round_corners(hwnd, w, height);
        Ok(hwnd)
    }
}

/// 圆角：跟「窗口圆角」开关走。
///
/// 两种系统都靠 `SetWindowRgn` 硬裁（原因见 `settings::round_corners`：
/// Win11 的 DWM 圆角只圆边框，客户区还是方的，四角会露白直角）。
fn round_corners(hwnd: HWND, w: i32, h: i32) {
    let radius = app().cfg.lock().unwrap().panel_radius;
    unsafe {
        let _ = windows::Win32::Graphics::Dwm::DwmSetWindowAttribute(
            hwnd,
            windows::Win32::Graphics::Dwm::DWMWA_WINDOW_CORNER_PREFERENCE,
            &windows::Win32::Graphics::Dwm::DWMWCP_DONOTROUND as *const _
                as *const core::ffi::c_void,
            std::mem::size_of::<i32>() as u32,
        );
        // 先把上一次的区域清掉，再按开关决定要不要圆角
        let _ = windows::Win32::Graphics::Gdi::SetWindowRgn(hwnd, None, false);
        if radius {
            // 半径和自绘那圈描边必须一致（见 `settings::corner_radius`）
            let r = (8.0 * display_scale()).round().max(4.0) as i32;
            let region =
                windows::Win32::Graphics::Gdi::CreateRoundRectRgn(0, 0, w + 1, h + 1, r * 2, r * 2);
            let _ = windows::Win32::Graphics::Gdi::SetWindowRgn(hwnd, Some(region), true);
        }
    }
}

// —— 绘制 ——

fn paint(hwnd: HWND) {
    let scale = display_scale();
    let (_height, hits) = layout(scale);
    let s = state().lock().unwrap();
    let target = s.target;
    let color = s.color;
    let hex = s.hex.clone();
    let caret = s.caret;
    let blink = s.blink;
    let hover = s.hover;
    // 选区：排好序、夹在数字长度内；起止相同就是没选
    let sel = {
        let n = digits(&s.hex).chars().count();
        s.sel.and_then(|(a, b)| {
            let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
            let (lo, hi) = (lo.min(n), hi.min(n));
            if lo == hi {
                None
            } else {
                Some((lo, hi))
            }
        })
    };
    drop(s);

    unsafe {
        let mut ps = PAINTSTRUCT::default();
        let hdc = BeginPaint(hwnd, &mut ps);
        // 双缓冲：先画在离屏位图上，画完一次性贴到窗口 —— 拖色块时不会闪
        let mut rc = RECT::default();
        let _ = GetClientRect(hwnd, &mut rc);
        let cw = (rc.right - rc.left).max(1);
        let ch = (rc.bottom - rc.top).max(1);
        let buf = ui::Buf::new(cw, ch);
        let dc = match &buf {
            Some(b) => b.hdc(),
            None => hdc,
        };
        let mut g = Gfx::new(dc);
        // 色卡 / 按钮的圆角走像素直写通道画抗锯齿（没有离屏位图就自动退回 GDI）
        if let Some(b) = &buf {
            g.attach(b.surface());
        }
        let r = |v: f32| (v * scale).round() as i32;
        let w = r(DW);
        let pad = r(DPAD);
        // 固定浅灰底：和设置页同色就分不出层次（设置页在下面临时加深）
        let bg = PICKER_BG;
        let sunken = theme::mix(bg, (0, 0, 0), 0.07);
        let fg = theme::text_on(bg);
        let accent = theme::accent_on(bg);
        // 色卡描边：所有色卡用同一条中性深边，浅色卡（白 / 浅灰）也有轮廓
        let edge = theme::mix(bg, (0, 0, 0), 0.42);

        g.fill_rect(0, 0, cw, ch, bg);
        // 窗口边缘描边：和设置页同一套 —— 圆角裁区是 1 像素台阶，
        // 靠这圈抗锯齿描边把它压住，看起来才是平滑的边。
        if app().cfg.lock().unwrap().panel_radius {
            g.stroke_round_aa(
                0,
                0,
                cw,
                ch,
                r(8.0),
                theme::mix(bg, fg, 0.32),
                1,
            );
        }
        g.font(r(13.0), true);
        g.text(
            pad,
            0,
            w - pad * 2,
            r(DTITLE),
            &format!("{}背景色", target.label()),
            fg,
            Align::Left,
        );
        let cr = hits
            .iter()
            .find(|(h, _)| *h == Hit::Close)
            .map(|(_, r)| *r)
            .unwrap_or_default();
        if hover == Some(Hit::Close) {
            g.fill_round_aa(cr.left, cr.top, cr.right - cr.left, cr.bottom - cr.top, r(6.0), theme::mix(bg, fg, 0.14));
        }
        g.font(r(13.0), false);
        g.text(cr.left, cr.top, cr.right - cr.left, cr.bottom - cr.top, "✕", fg, Align::Center);
        g.hline(0, w, r(DTITLE) - 1, theme::mix(bg, fg, 0.18));

        // 常用色
        for (i, c) in PRESETS.iter().enumerate() {
            let Some((_, rect)) = hits.iter().find(|(h, _)| *h == Hit::Preset(i)) else {
                continue;
            };
            let rgb = crate::util::parse_hex(c).unwrap_or((0, 0, 0));
            let cw = rect.right - rect.left;
            let ch = rect.bottom - rect.top;
            g.fill_round_aa(rect.left, rect.top, cw, ch, r(5.0), rgb);
            g.stroke_round_aa(rect.left, rect.top, cw, ch, r(5.0), edge, 1);
            if hover == Some(Hit::Preset(i)) {
                g.stroke_round_aa(
                    rect.left - r(2.0),
                    rect.top - r(2.0),
                    cw + r(4.0),
                    ch + r(4.0),
                    r(7.0),
                    accent,
                    1,
                );
            }
        }

        // 饱和/明度方块
        let sv = hits
            .iter()
            .find(|(h, _)| *h == Hit::Sv)
            .map(|(_, r)| *r)
            .unwrap_or_default();
        let sv_w = sv.right - sv.left;
        let sv_h = sv.bottom - sv.top;
        if sv_w > 0 && sv_h > 0 {
            let (h, s_, v) = theme::rgb_to_hsv(color);
            let px = sv_pixels(h, sv_w, sv_h);
            blit_bgra(dc, sv.left, sv.top, sv_w, sv_h, &px);
            // 色卡描边：SV 方块和灰色底之间要有一条分界
            g.stroke_round_aa(sv.left, sv.top, sv_w, sv_h, 0, edge, 1);
            // 光标圈
            let cx = sv.left + (sv_w as f32 * s_).round() as i32;
            let cy = sv.bottom - 1 - (sv_h as f32 * v).round() as i32;
            g.stroke_round_aa(cx - r(5.0), cy - r(5.0), r(10.0), r(10.0), r(5.0), (255, 255, 255), 2);
            g.stroke_round_aa(cx - r(6.0), cy - r(6.0), r(12.0), r(12.0), r(6.0), (0, 0, 0), 1);
        }

        // 色相条
        let hue = hits
            .iter()
            .find(|(h, _)| *h == Hit::Hue)
            .map(|(_, r)| *r)
            .unwrap_or_default();
        let hue_w = hue.right - hue.left;
        if hue_w > 0 {
            let px = hue_pixels(hue_w, hue.bottom - hue.top);
            blit_bgra(dc, hue.left, hue.top, hue_w, hue.bottom - hue.top, &px);
            g.stroke_round_aa(hue.left, hue.top, hue_w, hue.bottom - hue.top, 0, edge, 1);
            let (h, _, _) = theme::rgb_to_hsv(color);
            let cx = hue.left + ((hue_w as f32 - 1.0) * h / 360.0).round() as i32;
            g.stroke_round_aa(cx - r(4.0), hue.top - r(2.0), r(8.0), hue.bottom - hue.top + r(4.0), r(4.0), (255, 255, 255), 2);
            g.stroke_round_aa(cx - r(5.0), hue.top - r(3.0), r(10.0), hue.bottom - hue.top + r(6.0), r(5.0), (0, 0, 0), 1);
        }

        // 底部：当前色 + hex + 吸管 + 完成
        let hex_y = hue.bottom + r(10.0);
        let hex_x = pad + r(32.0);
        let hex_w = w - pad - r(96.0) - hex_x;
        g.fill_round_aa(hex_x, hex_y, hex_w, r(DHEX), r(6.0), sunken);
        g.stroke_round_aa(hex_x, hex_y, hex_w, r(DHEX), r(6.0), theme::mix(bg, (0, 0, 0), 0.18), 1);
        g.font(r(13.0), false);
        let text_x = hex_x + r(8.0);
        // 选区底色：先铺一层浅蓝再写字，文字仍是深色压在上面 ——
        // 只画一笔 g.text 的写法下，这样最省事，观感也和系统输入框一致。
        let chars: Vec<char> = digits(&hex).chars().collect();
        if let Some((lo, hi)) = sel {
            let pre = |n: usize| -> String {
                std::iter::once('#')
                    .chain(chars.iter().copied().take(n))
                    .collect()
            };
            let x0 = text_x + g.text_w_exact(&pre(lo));
            let x1 = text_x + g.text_w_exact(&pre(hi));
            if x1 > x0 {
                g.fill_rect(
                    x0,
                    hex_y + r(4.0),
                    x1 - x0,
                    r(DHEX) - r(8.0),
                    theme::mix(sunken, accent, 0.30),
                );
            }
        }
        g.text(text_x, hex_y, hex_w - r(16.0), r(DHEX), &hex, fg, Align::Left);
        // 光标：画在第几位前面；有选区时不画（选中块已经把位置讲清楚了）。
        // 用 text_w_exact 而不是 text_w：后者量的比实际绘制宽，光标会离文字空半格。
        if blink && sel.is_none() {
            let prefix: String = std::iter::once('#')
                .chain(chars.iter().copied().take(caret))
                .collect();
            let cx = text_x + g.text_w_exact(&prefix);
            g.fill_rect(cx, hex_y + r(5.0), 2, r(DHEX) - r(10.0), fg);
        }
        // 当前颜色的小方块（同样带一条深边，白 / 浅色也看得见）
        g.fill_round_aa(pad, hex_y + r(2.0), r(24.0), r(24.0), r(4.0), color);
        g.stroke_round_aa(pad, hex_y + r(2.0), r(24.0), r(24.0), r(4.0), edge, 1);

        let pip = hits
            .iter()
            .find(|(h, _)| *h == Hit::Pipette)
            .map(|(_, r)| *r)
            .unwrap_or_default();
        let pip_hot = hover == Some(Hit::Pipette);
        if pip_hot {
            g.fill_round_aa(
                pip.left,
                pip.top,
                pip.right - pip.left,
                pip.bottom - pip.top,
                r(6.0),
                theme::mix(bg, fg, 0.12),
            );
        }
        // 图标走 4× 超采样位图（直接画会全是锯齿），底色要跟着悬停色走
        let icon_bg = if pip_hot { theme::mix(bg, fg, 0.12) } else { bg };
        let icon_size = (pip.bottom - pip.top - r(2.0)).max(r(18.0));
        if let Some(px) = pipette_bitmap(icon_size, icon_bg, fg) {
            let ix = (pip.left + pip.right) / 2 - icon_size / 2;
            let iy = (pip.top + pip.bottom) / 2 - icon_size / 2;
            blit_bgra(dc, ix, iy, icon_size, icon_size, &px);
        }

        let done = hits
            .iter()
            .find(|(h, _)| *h == Hit::Done)
            .map(|(_, r)| *r)
            .unwrap_or_default();
        if hover == Some(Hit::Done) {
            g.fill_round_aa(done.left, done.top, done.right - done.left, done.bottom - done.top, r(6.0), accent);
        }
        g.font(r(12.0), false);
        // 悬停时按钮是蓝底，字得跟着蓝底走（不然深色字压在深蓝上看不清）
        let done_fg = if hover == Some(Hit::Done) {
            theme::text_on(accent)
        } else {
            fg
        };
        g.text(
            done.left,
            done.top,
            done.right - done.left,
            done.bottom - done.top,
            "完成",
            done_fg,
            Align::Center,
        );

        // 一次性贴到窗口：用户只看到画完的一帧
        drop(g);
        if let Some(b) = &buf {
            b.blit_to(hdc);
        }
        let _ = EndPaint(hwnd, &ps);
    }
}

/// 吸管的小图标
///
/// 为什么不是竖着画：竖着（圆头 + 直杆）无论怎么调都像话筒 —— 话筒就是这个
/// 骨架。这版按图标的通行画法**斜 40° 摆**：右上捏的胶头 → 略宽的箍 →
/// 细长越走越细的针 → 尖嘴，尖嘴外悬着一滴颜色。有「头、细管、尖、一滴」
/// 这四段，配上左边 hex 输入框的语境，一眼能认出是取色用的吸管。
///
/// 小尺寸直接画会全是锯齿（画笔只有 1px），所以先按 4 倍画再降采样，
/// 见 `pipette_bitmap`。
fn draw_pipette(g: &Gfx, cx: f32, cy: f32, s: f32, fg: (u8, u8, u8)) {
    let f = |v: f32| v * s;
    let (ux, uy) = (-0.766f32, 0.643f32); // 轴向：左下
    let (nx, ny) = (-uy, ux); // 法向
    let len = f(21.0);
    let bx = cx - ux * len / 2.0;
    let by = cy - uy * len / 2.0;

    let xy = |d: f32, off: f32| {
        (
            (bx + ux * f(d) + nx * off).round() as i32,
            (by + uy * f(d) + ny * off).round() as i32,
        )
    };
    // 沿轴的一段梯形：(起点距离, 终点距离, 起点半宽, 终点半宽)
    let band = |d0: f32, d1: f32, hw0: f32, hw1: f32| {
        let a1 = xy(d0, f(hw0));
        let a2 = xy(d1, f(hw1));
        let a3 = xy(d1, -f(hw1));
        let a4 = xy(d0, -f(hw0));
        g.fill_poly(&[a1, a2, a3, a4], fg);
    };
    // 沿轴的胶囊：矩形段 + 两端圆
    let capsule = |d0: f32, d1: f32, hw: f32| {
        band(d0, d1, hw, hw);
        for d in [d0, d1] {
            let (px, py) = xy(d, 0.0);
            let rr = f(hw).round() as i32;
            g.fill_round_aa(px - rr, py - rr, rr * 2, rr * 2, rr, fg);
        }
    };

    // 胶头：短胖的胶囊，明显比管身粗
    capsule(0.0, 2.4, 3.4);
    // 箍：胶头下面那道略宽的收口，有它才不会连成一根棉签
    band(2.4, 4.2, 2.6, 2.1);
    // 针管：细长，越走越细
    band(4.2, 15.8, 1.5, 0.65);
    // 尖嘴：收成针尖
    band(15.8, 18.4, 0.65, 0.15);

    // 尖嘴外悬着一滴：说明这是「吸」颜色的
    let (qx, qy) = xy(18.4, 0.0);
    let (dx, dy) = (qx as f32 + ux * f(1.7), qy as f32 + uy * f(1.7));
    let rr = f(1.4).round() as i32;
    g.fill_round_aa(dx as i32 - rr, dy as i32 - rr, rr * 2, rr * 2, rr, fg);
}

/// 吸管位图：4× 超采样后按块平均，得到不透明 BGRA（已合成到底色上）
///
/// 结果按 (尺寸, 底色) 缓存：光标闪烁会 500ms 重绘一次，没必要每次都重算。
fn pipette_bitmap(size: i32, bg: (u8, u8, u8), fg: (u8, u8, u8)) -> Option<Vec<u8>> {
    const SS: i32 = 4;
    if size <= 0 {
        return None;
    }
    let key: u64 = ((size as u64) << 24)
        | ((bg.0 as u64) << 16)
        | ((bg.1 as u64) << 8)
        | bg.2 as u64;
    if let Some((_, px)) = PIPETTE_CACHE
        .lock()
        .unwrap()
        .iter()
        .find(|(k, _)| *k == key)
    {
        return Some(px.clone());
    }

    let big = size * SS;
    let px = unsafe {
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: big,
                biHeight: -big,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: 0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
        let hbmp = CreateDIBSection(None, &bmi, DIB_RGB_COLORS, &mut bits, None, 0).ok()?;
        if bits.is_null() {
            return None;
        }
        let dc = CreateCompatibleDC(None);
        let old = SelectObject(dc, HGDIOBJ(hbmp.0));
        let g = Gfx::new(dc);
        g.fill_rect(0, 0, big, big, bg);
        // 图形按设计高度 24.2 单位算：占画布 85%，左右留白（竖直的一支，本来就不宽）
        draw_pipette(
            &g,
            big as f32 / 2.0,
            big as f32 / 2.0,
            big as f32 * 0.85 / 24.2,
            fg,
        );
        drop(g);

        let src = bits as *const u8;
        let mut out = vec![255u8; (size * size * 4) as usize];
        let n = (SS * SS) as u32;
        for y in 0..size {
            for x in 0..size {
                let (mut sb, mut sg, mut sr) = (0u32, 0u32, 0u32);
                for dy in 0..SS {
                    for dx in 0..SS {
                        let i = (((y * SS + dy) * big + (x * SS + dx)) * 4) as isize;
                        let p = src.offset(i);
                        sb += *p as u32;
                        sg += *p.add(1) as u32;
                        sr += *p.add(2) as u32;
                    }
                }
                let o = ((y * size + x) * 4) as usize;
                out[o] = (sb / n) as u8;
                out[o + 1] = (sg / n) as u8;
                out[o + 2] = (sr / n) as u8;
            }
        }
        let _ = SelectObject(dc, old);
        let _ = DeleteObject(HGDIOBJ(hbmp.0));
        let _ = DeleteDC(dc);
        out
    };

    let mut cache = PIPETTE_CACHE.lock().unwrap();
    if cache.len() >= 8 {
        cache.clear();
    }
    cache.push((key, px.clone()));
    Some(px)
}

/// 饱和/明度方块的像素（BGRA）
///
/// 顶边是纯色相，往下混白（饱和度低），再叠一层黑（明度低）。
fn sv_pixels(hue: f32, w: i32, h: i32) -> Vec<u8> {
    let mut px = vec![0u8; (w * h * 4) as usize];
    for x in 0..w {
        let s = if w > 1 { x as f32 / (w - 1) as f32 } else { 0.0 };
        let base = theme::hsv_to_rgb(hue, 1.0, 1.0);
        let top = theme::mix(base, (255, 255, 255), 1.0 - s);
        for y in 0..h {
            let v = if h > 1 { 1.0 - y as f32 / (h - 1) as f32 } else { 1.0 };
            let c = theme::mix(top, (0, 0, 0), 1.0 - v);
            let i = ((y * w + x) * 4) as usize;
            px[i] = c.2;
            px[i + 1] = c.1;
            px[i + 2] = c.0;
            px[i + 3] = 255;
        }
    }
    px
}

/// 色相条的像素（BGRA）
fn hue_pixels(w: i32, h: i32) -> Vec<u8> {
    let mut px = vec![0u8; (w * h * 4) as usize];
    for x in 0..w {
        let hue = if w > 1 { x as f32 / (w - 1) as f32 * 359.0 } else { 0.0 };
        let c = theme::hsv_to_rgb(hue, 1.0, 1.0);
        for y in 0..h {
            let i = ((y * w + x) * 4) as usize;
            px[i] = c.2;
            px[i + 1] = c.1;
            px[i + 2] = c.0;
            px[i + 3] = 255;
        }
    }
    px
}

/// 把一段 BGRA 像素按 1:1 画到窗口上
fn blit_bgra(hdc: windows::Win32::Graphics::Gdi::HDC, x: i32, y: i32, w: i32, h: i32, px: &[u8]) {
    if w <= 0 || h <= 0 {
        return;
    }
    unsafe {
        let screen = GetDC(None);
        let mem = CreateCompatibleDC(Some(screen));
        let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: 0,
                biSizeImage: 0,
                biXPelsPerMeter: 0,
                biYPelsPerMeter: 0,
                biClrUsed: 0,
                biClrImportant: 0,
            },
            bmiColors: [Default::default()],
        };
        let hbmp = match CreateDIBSection(Some(mem), &bmi, DIB_RGB_COLORS, &mut bits, None, 0) {
            Ok(b) => b,
            Err(_) => {
                let _ = ReleaseDC(None, screen);
                return;
            }
        };
        let old = SelectObject(mem, HGDIOBJ(hbmp.0));
        std::ptr::copy_nonoverlapping(px.as_ptr(), bits as *mut u8, px.len());
        let _ = windows::Win32::Graphics::Gdi::BitBlt(
            hdc,
            x,
            y,
            w,
            h,
            Some(mem),
            0,
            0,
            SRCCOPY,
        );
        SelectObject(mem, old);
        let _ = DeleteObject(HGDIOBJ(hbmp.0));
        let _ = DeleteDC(mem);
        let _ = ReleaseDC(None, screen);
    }
}

// —— 交互 ——

fn on_down(hwnd: HWND, x: i32, y: i32) {
    let scale = display_scale();
    let Some(hit) = hit_at(x, y, scale) else { return };
    match hit {
        Hit::Close => close(),
        Hit::Preset(i) => {
            let c = PRESETS[i];
            if let Some(rgb) = crate::util::parse_hex(c) {
                set_color(rgb, Some(c.to_string()));
                reset_edit();
            }
        }
        Hit::Sv => {
            state().lock().unwrap().drag = Some(Drag::Sv);
            apply_sv(x, y, scale);
        }
        Hit::Hue => {
            state().lock().unwrap().drag = Some(Drag::Hue);
            apply_hue(x, scale);
        }
        Hit::Pipette => {
            // 只记下「按在吸管上」，真正启动放到松手那一步（见 on_up）
            state().lock().unwrap().armed = true;
        }
        Hit::Done => {
            commit_hex();
            close();
        }
        Hit::Hex => {
            // 点一下输入框：按点击位置放光标，并把这里当拖选的起点
            let caret = caret_at(x, scale) as usize;
            {
                let mut s = state().lock().unwrap();
                s.caret = caret;
                s.sel = Some((caret, caret));
                s.typed = true;
                s.drag = Some(Drag::Hex);
            }
            // 抓住鼠标：拖到窗口外面也继续扩选
            unsafe {
                SetCapture(hwnd);
            }
            repaint_self();
        }
    }
    let _ = hwnd;
}

/// 松手：吸管在**松手**这一刻才启动。
///
/// 之前是「按下就启动」：鼠标钩子刚装好，这次点击的「松手」就到了，
/// 钩子立刻把刚起来的吸管又收掉 —— 表现就是「点了吸管，什么都没发生」。
/// 改到松手再启动，那次松手已经在钩子装好之前发生掉了，不会再被吃掉。
fn on_up(hwnd: HWND, x: i32, y: i32) {
    let scale = display_scale();
    let hit = hit_at(x, y, scale);
    let (armed, was_hex_drag) = {
        let mut s = state().lock().unwrap();
        let was = s.drag == Some(Drag::Hex);
        s.drag = None;
        (std::mem::replace(&mut s.armed, false), was)
    };
    if was_hex_drag {
        unsafe {
            let _ = ReleaseCapture();
        }
    }
    if armed && hit == Some(Hit::Pipette) {
        begin_pick();
    }
    let _ = hwnd;
}

/// 点在输入框的哪个位置 → 光标放哪
///
/// 以前用「每个字符约 13px」估位置，字号 / 字体一变就对不上（点在第 3 位，
/// 光标跑到第 4 位）。现在按真实进位宽度算每个卡位的 x，取离得最近的那个。
fn caret_at(x: i32, scale: f32) -> i32 {
    let rect = {
        let (_h, hits) = layout(scale);
        hits.iter()
            .find(|(h, _)| *h == Hit::Hex)
            .map(|(_, r)| *r)
            .unwrap_or_default()
    };
    let r = |v: f32| (v * scale).round() as i32;
    let text_x = rect.left + r(8.0);
    let hex = state().lock().unwrap().hex.clone();
    let chars: Vec<char> = digits(&hex).chars().collect();
    let Some(buf) = ui::Buf::new(8, 8) else {
        return 0;
    };
    let mut g = Gfx::new(buf.hdc());
    g.font(r(13.0), false);
    let mut best = 0;
    let mut best_d = i32::MAX;
    for i in 0..=chars.len() {
        let prefix: String = std::iter::once('#').chain(chars[..i].iter().copied()).collect();
        let cx = text_x + g.text_w_exact(&prefix);
        let d = (x - cx).abs();
        if d < best_d {
            best_d = d;
            best = i as i32;
        }
    }
    best
}

/// 输入框里的 hex 是完整的就按它改一次颜色（点「完成」时用）
fn commit_hex() {
    let hex = state().lock().unwrap().hex.clone();
    if let Some(rgb) = crate::util::parse_hex(&hex) {
        set_color(rgb, Some(hex));
    }
}

fn on_move(hwnd: HWND, x: i32, y: i32) {
    let scale = display_scale();
    let drag = state().lock().unwrap().drag;
    match drag {
        Some(Drag::Sv) => apply_sv(x, y, scale),
        Some(Drag::Hue) => apply_hue(x, scale),
        Some(Drag::Hex) => {
            // 拖选：起点不动，终点跟着鼠标（按真实进位宽度算，见 caret_at）
            let caret = caret_at(x, scale) as usize;
            let changed = {
                let mut s = state().lock().unwrap();
                let anchor = s.sel.map(|(a, _)| a).unwrap_or(caret);
                let changed = s.caret != caret || s.sel != Some((anchor, caret));
                s.caret = caret;
                s.sel = Some((anchor, caret));
                changed
            };
            if changed {
                repaint_self();
            }
        }
        None => {
            let hit = hit_at(x, y, scale);
            let changed = {
                let mut s = state().lock().unwrap();
                let c = s.hover != hit;
                s.hover = hit;
                c
            };
            if changed {
                repaint_self();
            }
        }
    }
    let _ = hwnd;
}

/// 方块里的位置 → 饱和/明度
fn apply_sv(x: i32, y: i32, scale: f32) {
    let rect = {
        let (_h, hits) = layout(scale);
        hits
            .iter()
            .find(|(h, _)| *h == Hit::Sv)
            .map(|(_, r)| *r)
            .unwrap_or_default()
    };
    let w = (rect.right - rect.left).max(1);
    let h = (rect.bottom - rect.top).max(1);
    let s = (((x - rect.left) as f32 / (w - 1) as f32).clamp(0.0, 1.0) * 100.0).round() / 100.0;
    let v = (1.0 - ((y - rect.top) as f32 / (h - 1) as f32)).clamp(0.0, 1.0);
    let (hue, _, _) = {
        let st = state().lock().unwrap();
        theme::rgb_to_hsv(st.color)
    };
    set_color(theme::hsv_to_rgb(hue, s, v), None);
    reset_edit();
}

/// 色相条上的位置 → 色相
fn apply_hue(x: i32, scale: f32) {
    let rect = {
        let (_h, hits) = layout(scale);
        hits
            .iter()
            .find(|(h, _)| *h == Hit::Hue)
            .map(|(_, r)| *r)
            .unwrap_or_default()
    };
    let w = (rect.right - rect.left).max(1);
    let hue = (((x - rect.left) as f32 / (w - 1) as f32).clamp(0.0, 1.0) * 360.0) % 360.0;
    let (_old_hue, s, v) = {
        let st = state().lock().unwrap();
        theme::rgb_to_hsv(st.color)
    };
    set_color(theme::hsv_to_rgb(hue, s, v), None);
    reset_edit();
}

/// 改颜色：写配置 + 刷新界面
///
/// `hex` 为 None 时由 rgb 推出来。这里**不动**光标和 typed 标志 ——
/// 调用方（拖色块、点预设、吸管）改完颜色后自己调 `reset_edit()`。
fn set_color(rgb: (u8, u8, u8), hex: Option<String>) {
    let target = {
        let mut s = state().lock().unwrap();
        s.color = rgb;
        s.hex = hex
            .unwrap_or_else(|| crate::util::hex(rgb.0, rgb.1, rgb.2))
            .to_uppercase();
        s.target
    };
    crate::settings::apply_color(target, rgb);
    repaint_self();
}

/// hex 输入：只收十六进制数字
///
/// 规则和常见取色器一致：
/// - 没动过输入框时，第一次输入 = 整串替换（直接敲「5A606B」就行）；
/// - 动过之后就在光标位置插入，敲满 6 位为止；
/// - 敲满 6 位就实时生效。
fn on_char(code: u32) {
    let Some(ch) = char::from_u32(code) else { return };
    if !ch.is_ascii_hexdigit() {
        return;
    }
    let ch = ch.to_ascii_uppercase();
    let (text, complete) = {
        let mut s = state().lock().unwrap();
        let mut d: Vec<char> = digits(&s.hex).chars().collect();
        let (mut lo, mut hi) = edit_range(&s);
        if !s.typed {
            // 第一次输入 = 整串替换掉
            lo = 0;
            hi = d.len();
            s.typed = true;
        }
        // 已经 6 位、又没选中任何东西：覆盖掉一位（再插就 7 位了）。
        // 光标在最前面时覆盖第一位，否则覆盖光标前面那位。
        if d.len() >= 6 && lo == hi {
            if lo > 0 {
                lo -= 1;
            } else {
                hi = 1;
            }
        }
        d.splice(lo..hi, std::iter::once(ch));
        let caret = (lo + 1).min(d.len());
        let text: String = d.iter().collect();
        s.hex = format!("#{text}");
        s.caret = caret;
        s.sel = None;
        (text, d.len() == 6)
    };
    if complete {
        if let Some(rgb) = crate::util::parse_hex(&text) {
            set_color(rgb, Some(format!("#{text}")));
            return;
        }
    }
    repaint_self();
}

/// 退格：有选区就删选区，否则删掉光标前面那一位
fn on_backspace() {
    let (text, complete) = {
        let mut s = state().lock().unwrap();
        let mut d: Vec<char> = digits(&s.hex).chars().collect();
        // 还没动过：第一次退格 = 进入编辑模式并删掉最后一位
        s.typed = true;
        let (mut lo, hi) = edit_range(&s);
        if lo == hi && lo > 0 {
            lo -= 1;
        }
        if hi > lo {
            d.drain(lo..hi);
        }
        let caret = lo.min(d.len());
        let text: String = d.iter().collect();
        s.hex = format!("#{text}");
        s.caret = caret;
        s.sel = None;
        (text, d.len() == 6)
    };
    if complete {
        if let Some(rgb) = crate::util::parse_hex(&text) {
            set_color(rgb, Some(format!("#{text}")));
            return;
        }
    }
    repaint_self();
}

/// Delete：有选区就删选区，否则删掉光标后面那一位
fn on_delete() {
    let (text, complete) = {
        let mut s = state().lock().unwrap();
        let mut d: Vec<char> = digits(&s.hex).chars().collect();
        s.typed = true;
        let (lo, mut hi) = edit_range(&s);
        if lo == hi && hi < d.len() {
            hi += 1;
        }
        if hi > lo {
            d.drain(lo..hi);
        }
        let caret = lo.min(d.len());
        let text: String = d.iter().collect();
        s.hex = format!("#{text}");
        s.caret = caret;
        s.sel = None;
        (text, d.len() == 6)
    };
    if complete {
        if let Some(rgb) = crate::util::parse_hex(&text) {
            set_color(rgb, Some(format!("#{text}")));
            return;
        }
    }
    repaint_self();
}

/// 左右方向键：移动光标；按着 Shift 就是扩选
fn move_caret(delta: i32, shift: bool) {
    // 先把值取出来再调用：`state().lock()` 的临时守卫会活到整条语句结束，
    // 直接写 `set_caret(state().lock().unwrap().caret ...)` 的话，
    // 守卫还握着锁，set_caret 里再锁一次就是自己等自己 —— 当场卡死。
    let (caret, anchor) = {
        let s = state().lock().unwrap();
        (s.caret, s.sel.map(|(a, _)| a).unwrap_or(s.caret))
    };
    if shift {
        set_sel(anchor, caret as i32 + delta);
    } else {
        set_caret(caret as i32 + delta);
    }
}

/// 把光标放到第 n 位（数字部分的下标），顺手清掉选区
fn set_caret(n: i32) {
    {
        let mut s = state().lock().unwrap();
        let max = digits_len(&s.hex) as i32;
        s.caret = n.clamp(0, max) as usize;
        s.sel = None;
        s.typed = true;
    }
    repaint_self();
}

/// 光标挪到第 n 位，同时把选区做成 `anchor..n`（Shift + 方向键 / 拖选）
fn set_sel(anchor: usize, n: i32) {
    {
        let mut s = state().lock().unwrap();
        let max = digits_len(&s.hex) as i32;
        let caret = n.clamp(0, max) as usize;
        s.caret = caret;
        s.sel = Some((anchor.min(max as usize), caret));
        s.typed = true;
    }
    repaint_self();
}

/// Home / End：光标跳到头上 / 尾上；按着 Shift 就是扩选
fn caret_edge(to_end: bool) {
    let (n, anchor) = {
        let s = state().lock().unwrap();
        (
            digits_len(&s.hex),
            s.sel.map(|(a, _)| a).unwrap_or(s.caret),
        )
    };
    let target = if to_end { n as i32 } else { 0 };
    if shift_down() {
        set_sel(anchor, target);
    } else {
        set_caret(target);
    }
}

/// 全选数字部分
fn select_all() {
    {
        let mut s = state().lock().unwrap();
        let n = digits_len(&s.hex);
        s.caret = n;
        s.sel = Some((0, n));
        s.typed = true;
    }
    repaint_self();
}

/// 复制：有选区就复制选区（带 `#`），没选区就复制整串
fn copy_sel() {
    let text = {
        let s = state().lock().unwrap();
        match sel_norm(&s) {
            Some((lo, hi)) => {
                let d: Vec<char> = digits(&s.hex).chars().collect();
                let t: String = d[lo..hi].iter().collect();
                format!("#{t}")
            }
            None => s.hex.clone(),
        }
    };
    if let Err(e) = crate::clip::set_text(&text) {
        log::info(&format!("复制颜色失败：{e}"));
    }
}

/// 剪切：复制选区并删掉它（没选区就什么也不做，和常见输入框一致）
fn cut_sel() {
    let (text, complete) = {
        let mut s = state().lock().unwrap();
        let Some((lo, hi)) = sel_norm(&s) else {
            return;
        };
        let mut d: Vec<char> = digits(&s.hex).chars().collect();
        let copied: String = d[lo..hi].iter().collect();
        d.drain(lo..hi);
        let text: String = d.iter().collect();
        s.hex = format!("#{text}");
        s.caret = lo.min(d.len());
        s.sel = None;
        s.typed = true;
        (format!("#{copied}"), d.len() == 6)
    };
    if let Err(e) = crate::clip::set_text(&text) {
        log::info(&format!("复制颜色失败：{e}"));
    }
    // 剪切之后剩下的可能还是完整颜色，按它改一次
    let hex = state().lock().unwrap().hex.clone();
    if complete {
        if let Some(rgb) = crate::util::parse_hex(&hex) {
            set_color(rgb, Some(hex));
            return;
        }
    }
    repaint_self();
}

/// 粘贴：从剪贴板取文本，只留十六进制字符，最多 6 位
fn paste_sel() {
    let Some(raw) = crate::clip::text() else {
        return;
    };
    let ins: Vec<char> = raw
        .chars()
        .filter(|c| c.is_ascii_hexdigit())
        .map(|c| c.to_ascii_uppercase())
        .take(6)
        .collect();
    if ins.is_empty() {
        return;
    }
    let (text, complete) = {
        let mut s = state().lock().unwrap();
        let mut d: Vec<char> = digits(&s.hex).chars().collect();
        let (mut lo, mut hi) = edit_range(&s);
        if !s.typed {
            // 和手输一样：没动过输入框时第一次粘贴 = 整串替换
            lo = 0;
            hi = d.len();
            s.typed = true;
        }
        // 粘进去会超过 6 位（比如光标停在中间）就整串替换 —— 用户粘的大多是
        // 一个完整颜色，硬塞进去一半反而是错的
        let remaining = d.len() - (hi - lo);
        if ins.len() + remaining > 6 {
            lo = 0;
            hi = d.len();
        }
        let n = ins.len();
        d.splice(lo..hi, ins);
        let caret = (lo + n).min(d.len());
        let text: String = d.iter().collect();
        s.hex = format!("#{text}");
        s.caret = caret;
        s.sel = None;
        (text, d.len() == 6)
    };
    if complete {
        if let Some(rgb) = crate::util::parse_hex(&text) {
            set_color(rgb, Some(format!("#{text}")));
            return;
        }
    }
    repaint_self();
}

/// 让调色板重画一遍
///
/// 只标脏、**不**用 `UpdateWindow` 当场同步重画：这个函数是从按键 / 鼠标
/// 消息里调的，同步重画等于在消息处理里再跑一遍绘制，绘制里再碰同一把锁
/// 就是死锁（按键一按就卡死）。标脏之后消息循环下一轮就会画，肉眼看不出延迟。
fn repaint_self() {
    let hwnd = state().lock().unwrap().hwnd;
    if let Some(h) = hwnd {
        unsafe {
            let _ = InvalidateRect(Some(h), None, false);
        }
    }
}

// —— 吸管 ——

/// 开始吸管取色：收起设置窗口和调色板，铺一张全屏快照当「取色板」
///
/// 顺序很关键：先把我们自己的窗口藏起来 → 等桌面重画完 → 再截屏。
/// 反过来的话，快照里会留下我们自己的设置窗口。
fn begin_pick() {
    // 自己的界面先让开，别把用户吸到自己的颜色
    // （锁先取出句柄再 ShowWindow：ShowWindow 会同步派发消息）
    let self_hwnd = { state().lock().unwrap().hwnd };
    unsafe {
        if let Some(h) = self_hwnd {
            let _ = ShowWindow(h, SW_HIDE);
        }
        let _ = crate::settings::hide();
    }
    // 刚藏起来的窗口露出的那块区域，要由底下的软件自己重画才算数；
    // 留一点时间给它们（实测 120ms 足够，画面早就是静止的了）
    std::thread::sleep(std::time::Duration::from_millis(120));

    let snap = match create_shield() {
        Ok(s) => s,
        Err(e) => {
            log::info(&format!("吸管：创建取色遮罩失败：{e}"));
            end_pick(None);
            return;
        }
    };
    let mag = match create_magnifier() {
        Ok(m) => m,
        Err(e) => {
            log::info(&format!("创建放大镜失败：{e}"));
            {
                let mut s = state().lock().unwrap();
                s.snap = Some(snap);
            }
            end_pick(None);
            return;
        }
    };
    {
        let mut s = state().lock().unwrap();
        s.mag = Some(mag);
        s.snap = Some(snap);
        s.picking = true;
        // 新的一轮：清掉上次的落点，第一次 update 必定摆一次位置
        s.mag_pos = (i32::MIN, i32::MIN);
    }
    let shield = { state().lock().unwrap().snap.as_ref().map(|s| s.hwnd) };
    unsafe {
        if let Some(sh) = shield {
            let _ = ShowWindow(sh, SW_SHOW);
            // 桌面上还有别的置顶窗口（任务栏），显式再顶一次
            let _ = SetWindowPos(sh, Some(HWND_TOPMOST), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE);
            // 拿到前台 + 焦点：点击落在遮罩上，Esc 也才收得到
            let _ = SetForegroundWindow(sh);
            let _ = SetFocus(Some(sh));
            let _ = SetCapture(sh);
            // 先把快照画上去，再放放大镜（放大镜取色的就是这块快照）
            let _ = UpdateWindow(sh);
        }
        let _ = ShowWindow(mag, SW_SHOW);
        let _ = SetCursor(LoadCursorW(None, IDC_CROSS).ok());
    }
    update_magnifier();
}

/// 结束吸管：取色 / 取消
fn end_pick(commit: Option<(u8, u8, u8)>) {
    let (mag, snap) = {
        let mut s = state().lock().unwrap();
        s.picking = false;
        (s.mag.take(), s.snap.take())
    };
    unsafe {
        let _ = ReleaseCapture();
        if let Some(m) = mag {
            let _ = ShowWindow(m, SW_HIDE);
            let _ = DestroyWindow(m);
        }
        if let Some(sn) = snap {
            let _ = ShowWindow(sn.hwnd, SW_HIDE);
            let _ = DestroyWindow(sn.hwnd);
            sn.release();
        }
        // 把自己的界面放回来：先设置窗口（它是调色板的宿主），再调色板
        let _ = crate::settings::show();
        let self_hwnd = { state().lock().unwrap().hwnd };
        if let Some(h) = self_hwnd {
            let _ = ShowWindow(h, SW_SHOW);
            // 遮罩把焦点带走了，还回来，hex 框才能直接接着敲键盘
            let _ = SetFocus(Some(h));
        }
    }
    if let Some(rgb) = commit {
        set_color(rgb, None);
        reset_edit();
    }
    repaint_self();
}

/// 建全屏遮罩：截一张虚拟桌面的快照，再用一个普通窗口把它铺满
fn create_shield() -> Result<Snap, String> {
    unsafe {
        let virt = crate::geom::virtual_rect();
        let (w, h) = (virt.right - virt.left, virt.bottom - virt.top);
        if w <= 0 || h <= 0 {
            return Err(format!("虚拟屏尺寸异常 {w}x{h}"));
        }

        // 1. 截屏：CAPTUREBLT 把分层窗口（提示框、菜单）也算进去，否则会漏一块
        let screen = GetDC(None);
        if screen.is_invalid() {
            return Err("取屏幕 DC 失败".into());
        }
        let dc = CreateCompatibleDC(Some(screen));
        let bmp = CreateCompatibleBitmap(screen, w, h);
        if bmp.is_invalid() {
            let _ = ReleaseDC(None, screen);
            let _ = DeleteDC(dc);
            return Err("建快照位图失败".into());
        }
        let old = SelectObject(dc, HGDIOBJ(bmp.0));
        let rop = ROP_CODE(SRCCOPY.0 | CAPTUREBLT.0);
        let shot = BitBlt(dc, 0, 0, w, h, Some(screen), virt.left, virt.top, rop).is_ok();
        let _ = ReleaseDC(None, screen);
        if !shot {
            SelectObject(dc, old);
            let _ = DeleteObject(HGDIOBJ(bmp.0));
            let _ = DeleteDC(dc);
            return Err("截屏失败".into());
        }

        // 2. 遮罩窗口：**普通**窗口（不是分层、不是穿透），点击才会落在它身上；
        //    WS_EX_TOOLWINDOW 让它别出现在 Alt+Tab 里
        let hinstance = GetModuleHandleW(None).map_err(|e| e.to_string())?;
        let cls = wide(SHIELD_CLASS);
        let wc = WNDCLASSW {
            lpfnWndProc: Some(shield_proc),
            hInstance: hinstance.into(),
            // 类光标也设成十字：WM_SETCURSOR 被别的情况绕过时也不会闪回箭头
            hCursor: LoadCursorW(None, IDC_CROSS).unwrap_or_default(),
            lpszClassName: windows::core::PCWSTR(cls.as_ptr()),
            ..Default::default()
        };
        RegisterClassW(&wc);
        let hwnd = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
            windows::core::PCWSTR(cls.as_ptr()),
            windows::core::PCWSTR::null(),
            WS_POPUP,
            virt.left,
            virt.top,
            w,
            h,
            None,
            None,
            Some(hinstance.into()),
            None,
        );
        let hwnd = match hwnd {
            Ok(h) => h,
            Err(e) => {
                SelectObject(dc, old);
                let _ = DeleteObject(HGDIOBJ(bmp.0));
                let _ = DeleteDC(dc);
                return Err(e.to_string());
            }
        };
        Ok(Snap {
            hwnd,
            dc,
            bmp,
            old,
            x: virt.left,
            y: virt.top,
        })
    }
}

/// 把快照按脏矩形画到遮罩上（1:1，不缩放，颜色绝对不变）
fn paint_shield(hwnd: HWND) {
    unsafe {
        let mut ps = PAINTSTRUCT::default();
        let hdc = BeginPaint(hwnd, &mut ps);
        let r = ps.rcPaint;
        let src = {
            let s = state().lock().unwrap();
            s.snap.as_ref().map(|sn| (sn.dc, sn.x, sn.y))
        };
        if let Some((dc, ox, oy)) = src {
            let _ = BitBlt(
                hdc,
                r.left,
                r.top,
                r.right - r.left,
                r.bottom - r.top,
                Some(dc),
                r.left + ox,
                r.top + oy,
                SRCCOPY,
            );
        }
        let _ = EndPaint(hwnd, &ps);
    }
}

/// 遮罩窗口的消息：点击 = 取色，右键 / Esc = 取消
///
/// 它盖住了整个桌面，所以这些消息**不可能**漏到别的软件 —— 这正是修
/// 「点在别人按钮上把按钮按下去了」的关键。
unsafe extern "system" fn shield_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_ERASEBKGND => LRESULT(1),
        WM_PAINT => {
            paint_shield(hwnd);
            LRESULT(0)
        }
        WM_SETCURSOR => {
            let _ = SetCursor(LoadCursorW(None, IDC_CROSS).ok());
            LRESULT(1)
        }
        WM_MOUSEMOVE => {
            // 遮罩没有自己的光标，系统每次移动都按客户区默认值重置，得跟着设
            let _ = SetCursor(LoadCursorW(None, IDC_CROSS).ok());
            LRESULT(0)
        }
        WM_LBUTTONDOWN => LRESULT(0),
        WM_LBUTTONUP => {
            let mut pt = POINT::default();
            let _ = GetCursorPos(&mut pt);
            let rgb = pixel_at(pt.x, pt.y);
            end_pick(rgb);
            LRESULT(0)
        }
        WM_RBUTTONUP => {
            end_pick(None);
            LRESULT(0)
        }
        WM_KEYDOWN => {
            let vk = (wp.0 & 0xffff) as u32;
            if vk == VK_ESCAPE.0 as u32 {
                end_pick(None);
                return LRESULT(0);
            }
            DefWindowProcW(hwnd, msg, wp, lp)
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

/// 放大镜跟着鼠标走，并刷新显示
///
/// 由放大镜自己的 15ms 计时器驱动（`MAG_TIMER`）。光标没挪动就直接返回 ——
/// 不然吸管待机时每秒 60 多次取屏重绘，白烧 CPU。
fn update_magnifier() {
    // 兜底：万一遮罩没抢到焦点（前台锁定、别的软件抢焦点），Esc 也必须能退出。
    // 15ms 一轮，按下就断开，不会漏。
    if unsafe { GetAsyncKeyState(VK_ESCAPE.0 as i32) < 0 } {
        end_pick(None);
        return;
    }
    let mag = {
        let mut s = state().lock().unwrap();
        let Some(m) = s.mag else { return };
        let mut pt = POINT::default();
        unsafe {
            let _ = GetCursorPos(&mut pt);
        }
        let size = (MAG_SAMPLE * MAG_ZOOM + 12) as i32;
        // 放在光标的右下；贴到屏幕边就翻到另一边
        let mut x = pt.x + 24;
        let mut y = pt.y + 24;
        let virt = crate::geom::virtual_rect();
        if x + size > virt.right {
            x = pt.x - size - 24;
        }
        if y + size > virt.bottom {
            y = pt.y - size - 24;
        }
        if s.mag_pos == (x, y) {
            return;
        }
        s.mag_pos = (x, y);
        (m, x, y, size)
    };
    let (m, x, y, size) = mag;
    unsafe {
        let _ = SetWindowPos(m, None, x, y, size, size, SWP_NOACTIVATE);
        let _ = InvalidateRect(Some(m), None, false);
        let _ = UpdateWindow(m);
    }
}

fn create_magnifier() -> Result<HWND, String> {
    unsafe {
        let hinstance = GetModuleHandleW(None).map_err(|e| e.to_string())?;
        let cls = wide(MAG_CLASS);
        let wc = WNDCLASSW {
            lpfnWndProc: Some(mag_proc),
            hInstance: hinstance.into(),
            lpszClassName: windows::core::PCWSTR(cls.as_ptr()),
            ..Default::default()
        };
        RegisterClassW(&wc);
        let size = (MAG_SAMPLE * MAG_ZOOM + 12) as i32;
        // WS_EX_TRANSPARENT：鼠标能穿过去，吸到的是放大镜**底下**那个像素
        // WS_EX_NOACTIVATE：不吃焦点，不打断用户正在做的事
        let hwnd = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_TRANSPARENT | WS_EX_NOACTIVATE,
            windows::core::PCWSTR(cls.as_ptr()),
            windows::core::PCWSTR::null(),
            WS_POPUP,
            0,
            0,
            size,
            size,
            None,
            None,
            Some(hinstance.into()),
            None,
        )
        .map_err(|e| e.to_string())?;
        // 跟随鼠标靠**自己的计时器**，不靠鼠标消息：遮罩盖着屏幕，鼠标移动全被
        // 它吃掉；而且 15ms 一轮也够稳，不会像低层钩子那样一次超时就被系统摘掉。
        let _ = SetTimer(Some(hwnd), MAG_TIMER, 15, None);
        Ok(hwnd)
    }
}

unsafe extern "system" fn mag_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_ERASEBKGND => LRESULT(1),
        WM_TIMER => {
            // 15ms 挪一次：放大镜跟着光标，顺带把底下那圈像素重取一遍
            update_magnifier();
            LRESULT(0)
        }
        WM_DESTROY => {
            let _ = KillTimer(Some(hwnd), MAG_TIMER);
            LRESULT(0)
        }
        WM_PAINT => {
            paint_magnifier(hwnd);
            LRESULT(0)
        }
        WM_KEYDOWN => {
            let vk = (wp.0 & 0xffff) as u32;
            if vk == 0x1b {
                end_pick(None);
                return LRESULT(0);
            }
            DefWindowProcW(hwnd, msg, wp, lp)
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

/// 读屏幕上一个物理像素的颜色
///
/// 吸管期间从**快照**里读：这时候屏幕已被遮罩盖住，读屏幕等于读我们自己的
/// 遮罩，而且还要赌它画完了没有；快照就是用户眼睛看到的那一帧，最准。
fn pixel_at(x: i32, y: i32) -> Option<(u8, u8, u8)> {
    unsafe {
        let shot = {
            let s = state().lock().unwrap();
            s.snap.as_ref().map(|sn| (sn.dc, sn.x, sn.y))
        };
        let (dc, ox, oy, own) = match shot {
            Some((dc, ox, oy)) => (dc, ox, oy, false),
            None => (GetDC(None), 0, 0, true),
        };
        let c = GetPixel(dc, x - ox, y - oy);
        if own {
            let _ = ReleaseDC(None, dc);
        }
        if c.0 == CLR_INVALID {
            return None;
        }
        Some((
            (c.0 & 0xff) as u8,
            ((c.0 >> 8) & 0xff) as u8,
            ((c.0 >> 16) & 0xff) as u8,
        ))
    }
}

/// 截取光标周围一小块屏幕
fn sample_region(cx: i32, cy: i32, n: i32) -> Option<Vec<u8>> {
    unsafe {
        // 吸管期间从快照里取（屏幕被遮罩盖住了，读屏幕读到的也是快照，
        // 但快照不受遮罩重绘时机影响，永远是对的）
        let shot = {
            let s = state().lock().unwrap();
            s.snap.as_ref().map(|sn| (sn.dc, sn.x, sn.y))
        };
        let (screen, ox, oy, own) = match shot {
            Some((dc, ox, oy)) => (dc, ox, oy, false),
            None => (GetDC(None), 0, 0, true),
        };
        let mem = CreateCompatibleDC(Some(screen));
        let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: n,
                biHeight: -n,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: 0,
                biSizeImage: 0,
                biXPelsPerMeter: 0,
                biYPelsPerMeter: 0,
                biClrUsed: 0,
                biClrImportant: 0,
            },
            bmiColors: [Default::default()],
        };
        let hbmp = CreateDIBSection(Some(mem), &bmi, DIB_RGB_COLORS, &mut bits, None, 0).ok()?;
        let old = SelectObject(mem, HGDIOBJ(hbmp.0));
        let ok = BitBlt(
            mem,
            0,
            0,
            n,
            n,
            Some(screen),
            cx - n / 2 - ox,
            cy - n / 2 - oy,
            SRCCOPY,
        )
        .is_ok();
        let len = (n * n * 4) as usize;
        let mut px = vec![0u8; len];
        if ok {
            std::ptr::copy_nonoverlapping(bits as *const u8, px.as_mut_ptr(), len);
        }
        SelectObject(mem, old);
        let _ = DeleteObject(HGDIOBJ(hbmp.0));
        let _ = DeleteDC(mem);
        if own {
            let _ = ReleaseDC(None, screen);
        }
        if ok {
            Some(px)
        } else {
            None
        }
    }
}

/// 画放大镜：放大后的像素 + 中心格的框
fn paint_magnifier(hwnd: HWND) {
    let mut pt = POINT::default();
    unsafe {
        let _ = GetCursorPos(&mut pt);
    }
    let n = MAG_SAMPLE;
    let zoom = MAG_ZOOM;
    let size = n * zoom + 12;
    let region = sample_region(pt.x, pt.y, n);

    unsafe {
        let mut ps = PAINTSTRUCT::default();
        let hdc = BeginPaint(hwnd, &mut ps);
        let g = Gfx::new(hdc);
        g.fill_rect(0, 0, size, size, (0x1E, 0x20, 0x26));
        if let Some(px) = region {
            // 放大：每个源像素画成一个 zoom×zoom 的块
            for sy in 0..n {
                for sx in 0..n {
                    let i = ((sy * n + sx) * 4) as usize;
                    let (b, gr, r) = (px[i], px[i + 1], px[i + 2]);
                    g.fill_rect(
                        6 + sx * zoom,
                        6 + sy * zoom,
                        zoom,
                        zoom,
                        (r, gr, b),
                    );
                }
            }
            // 中心格描边（白框 + 黑框，看得清选中的是哪一格）
            let cx = 6 + (n / 2) * zoom;
            let cy = 6 + (n / 2) * zoom;
            g.stroke_round_aa(cx - 1, cy - 1, zoom + 2, zoom + 2, 0, (255, 255, 255), 2);
            g.stroke_round_aa(cx - 2, cy - 2, zoom + 4, zoom + 4, 0, (0, 0, 0), 1);
        }
        g.stroke_round_aa(0, 0, size, size, 6, (0x60, 0x66, 0x72), 1);
        let _ = EndPaint(hwnd, &ps);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::Buf;

    /// 手动跑：`cargo test --release 导出吸管图标预览 -- --ignored --nocapture`
    /// 把吸管图标放大 10 倍存到临时目录，肉眼确认造型（别再画成话筒）。
    #[test]
    #[ignore]
    fn 导出吸管图标预览() {
        let (size, zoom) = (26i32, 12u32);
        let bg = (0xF3, 0xF4, 0xF6);
        let fg = (0x28, 0x2C, 0x34);
        let px = pipette_bitmap(size, bg, fg).unwrap();
        let mut img = image::RgbaImage::new((size as u32) * zoom, (size as u32) * zoom);
        for y in 0..size {
            for x in 0..size {
                let i = ((y * size + x) * 4) as usize;
                let c = image::Rgba([px[i + 2], px[i + 1], px[i], 255]);
                for dy in 0..zoom {
                    for dx in 0..zoom {
                        img.put_pixel((x as u32) * zoom + dx, (y as u32) * zoom + dy, c);
                    }
                }
            }
        }
        let p = std::env::temp_dir().join("lightbox-pipette-preview.png");
        img.save(&p).unwrap();
        println!("{}", p.display());
    }

    /// hex 文字用「逐字进位」量宽度：和 `GetTextExtentPoint32W` 的估值差一格以内
    #[test]
    fn 十六进制宽度用逐字进位量() {
        let buf = Buf::new(8, 8).unwrap();
        let mut g = Gfx::new(buf.hdc());
        g.font(16, false);
        let exact = g.text_w_exact("#00393B");
        let rough = g.text_w("#00393B");
        // 实测：exact=65、rough=73（就是原来光标空出小半格的原因）
        assert!(
            exact < rough,
            "逐字进位 {exact} 应该小于 Point32 的 {rough}"
        );
        assert!(exact >= 55 && exact <= 70, "宽度看着不对：{exact}");
        // 单字符与累加一致（'#' 比数字宽，但都必须是正数）
        assert!(g.text_w_exact("#") > 0);
        assert_eq!(g.text_w_exact(""), 0);
    }

    /// 常用色只剩一行（白 → 黑）：色卡全部同高，SV 方块紧跟在它下面
    ///
    /// 去掉第二行彩色之后，窗口高度要跟着收一行；这条测试防的是
    /// 「色卡改少了、`sv_y` 还按两行算」这种留一大块空白的回归。
    #[test]
    fn 常用色只有一行() {
        let (h, hits) = layout(1.0);
        let presets: Vec<(Hit, RECT)> = hits
            .iter()
            .filter(|(hit, _)| matches!(hit, Hit::Preset(_)))
            .copied()
            .collect();
        assert_eq!(presets.len(), PRESETS.len());
        assert_eq!(presets.len(), 10);
        let top = presets[0].1.top;
        assert!(
            presets.iter().all(|(_, r)| r.top == top),
            "常用色应该只剩一行"
        );
        // 一行 = 标题 + 边距 + 一颗色卡 + 间隙 + 8，SV 方块就贴在这之后
        let sv = hits
            .iter()
            .find(|(hit, _)| *hit == Hit::Sv)
            .map(|(_, r)| *r)
            .expect("没有 SV 方块");
        assert_eq!(sv.top, top + 24 + 4 + 8);
        // 底部 hex 框还在窗口里（高度没算漏）
        let hex = hits
            .iter()
            .find(|(hit, _)| *hit == Hit::Hex)
            .map(|(_, r)| *r)
            .expect("没有 hex 输入框");
        assert!(hex.bottom < h, "hex 输入框掉到窗口外面了：{hex:?} / h={h}");
    }
}
