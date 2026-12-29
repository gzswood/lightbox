//! 设置窗口：左侧导航（收纳盒 / 外观 / 功能 / 关于）+ 右侧内容。
//!
//! 所有改动先写进 `draft`，**点「应用」或「确定」才落盘**：
//!  · 应用 = 保存并留在窗口里；
//!  · 确定 = 保存并关闭；
//!  · 取消 / 右上角系统关闭按钮 / Esc = 丢弃这次的全部改动。
//! 只有「弹出窗口底色」这类能立刻看见的项在 draft 里做即时预览，
//! 长条和面板本身要等应用后才变。
//!
//! 窗口本体 = **系统的标题栏 + 自绘客户区**（用户 2026-11-26 定的）：
//! 标题栏交给系统画（只有最小化和关闭，没有最大化），窗口名就是「设置面板」，
//! 客户区里不再自己画标题和右上角的 ✕。这样最小化/关闭/拖动/贴边全是系统行为，
//! 不用自己维护，外观也和各家的设置窗口一致。
//!
//! 为什么是普通窗口而不是分层窗口：分层窗口不能当子控件的父窗口
//! （`UpdateLayeredWindow` 会把整个窗口内容换成位图，挂下面的 EDIT 一个像素
//! 都看不见，实测过）。盒子名要支持中文输入就必须用真正的 EDIT，所以走普通窗口。

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, Ordering};
use std::sync::{Mutex, OnceLock};

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, BitBlt, CreateCompatibleDC, CreateDIBSection, CreateSolidBrush, DeleteDC,
    DeleteObject, EndPaint, GetDC, IntersectClipRect, ReleaseDC,
    SelectClipRgn, SelectObject, SetBkColor, SetTextColor, SetViewportOrgEx, BITMAPINFO,
    BITMAPINFOHEADER, DIB_RGB_COLORS,
    HBRUSH, HDC, HGDIOBJ, HFONT, InvalidateRect, PAINTSTRUCT, SRCCOPY,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{AdjustWindowRectExForDpi, GetDpiForWindow, GetSystemMetricsForDpi};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    ReleaseCapture, SetCapture, SetFocus, VK_ESCAPE, VK_RETURN,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, CallWindowProcW, CreateWindowExW, DefWindowProcW, DestroyIcon, DestroyWindow,
    GetClientRect, GetCursorPos, GetWindowLongPtrW, GetWindowRect, GetWindowTextLengthW,
    GetWindowTextW, IsIconic, LoadCursorW, PostMessageW, RegisterClassW, SendMessageW, SetCursor,
    KillTimer, SetTimer, SetWindowLongPtrW, SetWindowPos, SetWindowsHookExW, ShowWindow,
    UnhookWindowsHookEx, GWLP_WNDPROC, HC_ACTION, HHOOK, HICON, ICON_BIG, ICON_SMALL, IDC_ARROW,
    IDC_HAND, KBDLLHOOKSTRUCT, SM_CXICON, SM_CXSMICON,
    SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SWP_SHOWWINDOW, SW_HIDE,
    SW_RESTORE,
    SW_SHOW,
    WINDOW_EX_STYLE, WINDOW_STYLE, WH_KEYBOARD_LL, WM_ACTIVATE, WM_CLOSE, WM_COMMAND, WM_CTLCOLOREDIT,
    WM_DESTROY, WM_DPICHANGED,
    WM_ERASEBKGND,
    WM_KEYDOWN, WM_KEYUP,
    WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_PAINT, WM_SETFONT, WM_SETICON,
    WM_SETTEXT,
    WM_SYSCOMMAND, WM_SYSKEYDOWN, WM_SYSKEYUP, WM_TIMER, SC_CLOSE,
    WNDCLASSW, WNDPROC, WS_CAPTION, WS_CHILD, WS_CLIPCHILDREN,
    WS_MINIMIZEBOX, WS_SYSMENU, WS_TABSTOP,
};

use crate::app::app;
use crate::config;
use crate::desktop;
use crate::geom;
use crate::render::IconBmp;
use crate::theme::{self, ColorTarget};
use crate::ui::{self, Align, Gfx};
use crate::util::wide;
use crate::{autostart, icons, log};

const CLASS_NAME: &str = "LightBoxSettings";

/// `EM_SETSEL`：输入框里全选，别处没引这个常量（要开 Win32_UI_Controls 特性）
const EM_SETSEL: u32 = 0x00B1;

/// 关于页开源链接：左边是按钮标签，右边是网址（点按钮直接用浏览器打开）
const ABOUT_ROWS: [(&str, &str); 1] = [("开源链接", "https://gitee.com/gathon/lightbox")];

/// 关于页标题下面的一句简介（不用加粗，整句常规字重）
const ABOUT_TAGLINE: &str = "一款开源的轻量级 Windows 桌面图标整理工具";

/// 取色器弹出时设置页要临时加深 —— 两个窗口底色一样就分不出层次
static DIMMED: AtomicBool = AtomicBool::new(false);

/// 设置页现在是不是被加深了
fn dimmed() -> bool {
    DIMMED.load(Ordering::Relaxed)
}

// —— 尺寸（设计单位 = 96 DPI 下的逻辑像素）——
/// 客户区宽度
const DW: f32 = 680.0;
/// 客户区高度。标题栏换成系统的之后，这一块不再是「整窗高度」：
/// 外层还要加上系统标题栏（见 `outer_size`）。
///
/// 560 = 旧版的 590 客户区减掉那 30 的自绘标题栏。这样内容区高度（420）和
/// 旧版一致，「5 个盒子不滚动」这类阈值都不用重算。
const DH: f32 = 560.0;
/// 左侧导航距离客户区顶的留白。
///
/// 「设置面板」这几个字已经搬到系统标题栏上了（2026-11-26），侧栏顶部
/// 不再需要留 52 的位置，导航直接贴着顶走。
const DNAV_TOP: f32 = 14.0;
const DSIDEBAR: f32 = 160.0;
const DPAD: f32 = 22.0;
const DFOOT: f32 = 60.0;
const DNAV: f32 = 42.0;
/// 一行的高度。原来 46，加「解散 / 删除」按钮后压到 42：
/// 行内 38 高，刚好还能塞下 32 的图标和 24 的箭头。
const DROW_H: f32 = 42.0;
const DBTN_W: f32 = 84.0;
const DBTN_H: f32 = 34.0;
/// 内容区起始 y。
///
/// 页头标题已经去掉（顶部只剩系统标题栏），内容直接从 30 起 ——
/// 之前 62 是给「页头标题 + 12 呼吸空间」留的，现在这一块全给内容。
/// 收纳盒管理页因此一屏能多看两行。
const DCONTENT_TOP: f32 = 30.0;
/// 内容区下边界：贴着页脚分隔线（页脚线在 DH - DFOOT），留 6 的余量
const DCONTENT_GAP: f32 = 6.0;
/// 列表下方「+」按钮：距最后一行 8、168×34、主色底白加号
const DADD_GAP: f32 = 8.0;
const DADD_W: f32 = 168.0;
const DADD_H: f32 = 34.0;
/// 「主界面模式」页三块设定（相对内容区顶部）。
///
/// 每块 = 一行小标题 + 一行卡片；同类选项横着摆三张卡片（见用户给的示意图），
/// 卡片里左边文字、右边圆点 / 方框，整张卡片都能点。
const DMAIN_CARD_H: f32 = 44.0;
/// 三张卡片之间的横向间隙
const DMAIN_CARD_GAP: f32 = 16.0;
/// 分组小标题占的高度
const DMAIN_TITLE_H: f32 = 20.0;
/// 标题底 → 卡片顶的呼吸
const DMAIN_TITLE_TO_CARD: f32 = 6.0;
/// 上一行卡片底 → 下一块标题顶的空白（比卡片内边距大，块才分得开）
const DMAIN_BLOCK_GAP: f32 = 22.0;

const DMAIN_MODE_TITLE: f32 = 0.0;
/// 主界面模式：任务栏模式 / Dock 模式 / 隐藏盒子名称（三张卡片一行）
const DMAIN_MODE_CARDS: f32 = DMAIN_MODE_TITLE + DMAIN_TITLE_H + DMAIN_TITLE_TO_CARD;
const DMAIN_DOCK_TITLE: f32 = DMAIN_MODE_CARDS + DMAIN_CARD_H + DMAIN_BLOCK_GAP;
/// Dock 位置：屏幕左侧 / 屏幕底部 / 屏幕右侧
const DMAIN_DOCK_CARDS: f32 = DMAIN_DOCK_TITLE + DMAIN_TITLE_H + DMAIN_TITLE_TO_CARD;
const DMAIN_SIZE_TITLE: f32 = DMAIN_DOCK_CARDS + DMAIN_CARD_H + DMAIN_BLOCK_GAP;
/// Dock 图标大小：标题单独一行，下面一整条滑块 + 当前像素值
const DMAIN_SIZE_ROW: f32 = DMAIN_SIZE_TITLE + DMAIN_TITLE_H + DMAIN_TITLE_TO_CARD;
const DMAIN_SIZE_H: f32 = 26.0;
/// 滑块轨道高度（细条）与旋钮直径
const DSLIDER_H: f32 = 4.0;
const DSLIDER_KNOB: f32 = 13.0;
/// 收纳盒列表下方「+」按钮这一块的总高（新建按钮 + 上下留白），
/// 用来算整页要不要滚动。
const DADD_BLOCK_H: f32 = 54.0;
/// 页面滚动条宽度（贴在窗口右边缘的细条）
const DSCROLL_W: f32 = 5.0;
/// 行内「解散 / 删除」按钮宽度。88 是去掉描边后按 11px 字重新量的：
/// 5 个汉字约 55，两侧各留 16，视觉上不再顶到边。
const DROWBTN_W: f32 = 88.0;
/// 快捷键页：表头行高与每行高度（逻辑像素）
const HOTKEY_HEADER_H: f32 = 34.0;
const HOTKEY_ROW_H: f32 = 42.0;
/// 录制快捷键时挂在窗口上的键盘钩子（同一时刻只有一个）。
/// 钩子回调里只读原子量，绝不去碰互斥锁 —— 钩子跑在 UI 线程消息循环里，
/// 一旦和 UI 线程抢锁，整个键盘和界面都会卡死。
static CAPTURE_ACTIVE: AtomicBool = AtomicBool::new(false);
static CAPTURE_HWND: AtomicIsize = AtomicIsize::new(0);
/// 录制期间按下的修饰键位（bit0 Ctrl / bit1 Alt / bit2 Shift / bit3 Win）。
/// 钩子自己增减，不去读 `GetAsyncKeyState` —— 修饰键按下已被吞掉，系统状态可能是 0。
static CAPTURE_MODS: AtomicU32 = AtomicU32::new(0);
/// 关于页顶部那块信息卡片（绝对坐标，整页会被 `content_shift` 平移到内容区顶）：
/// 卡顶 72、高 92，名称行 93、简介行 123 —— 上下留白各 21，两行之间 10。
const DABOUT_CARD_TOP: f32 = 72.0;
const DABOUT_CARD_H: f32 = 92.0;
const DABOUT_NAME_Y: f32 = 93.0;
const DABOUT_TAGLINE_Y: f32 = 123.0;
/// 两个操作按钮（开源链接 / 检查更新）的顶边：卡片下方留 26 / 16
const DABOUT_ROW1_Y: f32 = 190.0;
const DABOUT_ROW2_Y: f32 = 240.0;
/// 关于页「更新信息」文本框（只有查到新版本时才画），在检查更新按钮下方
/// 关于页底部那枚「收纳盒」图标的边长（逻辑像素）。
///
/// 底边贴着内容区下沿、水平居中；点一下盒子会吐出彩色的 LightBox 字母。
const DLOGO: f32 = 110.0;
/// 底座离内容区下沿的距离。
///
/// 悬停光晕是画在图标外面的（左右下各外扩 10），贴到下沿就会被内容区的裁剪区
/// 切掉一块 —— 看着像"悬停效果被下边界吃掉"。这里整体上移，让光晕完整露出来。
const DLOGO_LIFT: f32 = 14.0;
/// 盒子动画定时器（16ms ≈ 60fps）。只在动画期间存在，静止时 KillTimer。
const TIMER_LOGO: usize = 2;

/// 快捷键录制的键盘钩子把状态投回设置窗口。
/// wParam：0 = 取消（Esc），2 = 按下主键后的组合键，3 = 修饰键状态变化（实时显示用）；
/// lParam：wParam=2 时是 mods（bit0 Ctrl / bit1 Alt / bit2 Shift / bit3 Win）<< 16 | vk，
///         wParam=3 时是当前按住的修饰键位。
const WM_HOTKEY_CAPTURE: u32 = 0x8000 + 0x31;

/// 快捷键页最后一行「模式切换」的目标 id（不是收纳盒，收纳盒 id 都以 b 开头）
const MODE_HOTKEY_TARGET: &str = "__lightbox_mode__";

/// 录制快捷键时挂的全局键盘钩子（同一时刻只有一个）。
/// 存成 `usize`：`HHOOK` 内部是裸指针，不能直接放进 static Mutex（不是 Send）。
static CAPTURE_HOOK: Mutex<Option<usize>> = Mutex::new(None);
/// 一次开合动画的总时长（毫秒）。超了就把时钟停掉。
const LOGO_TOTAL: f32 = 320.0;
/// 从盒子里吐出来的那串字母（逐个画，才能各自飞）
const LOGO_WORD: [&str; 8] = ["L", "i", "g", "h", "t", "B", "o", "x"];
/// 八个字母的颜色：红 橙 金 绿 青 蓝 紫 粉
const LOGO_COLORS: [(u8, u8, u8); 8] = [
    (0xED, 0x7B, 0x00),
    (0x43, 0x60, 0xA8),
    (0xFC, 0xCE, 0x00),
    (0x3C, 0xC6, 0xED),
    (0xFF, 0x7D, 0x5E),
    (0x8E, 0xC2, 0x1F),
    (0x3B, 0x73, 0x96),
    (0x8E, 0x02, 0x44),
];

const DNOTES_TOP: f32 = 286.0;
const DNOTES_BOTTOM: f32 = 490.0;
const DNOTES_LINE: f32 = 18.0;

/// 左侧导航页
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Tab {
    /// 收纳盒列表：只放列表管理和新建，界面配置全挪到「主界面模式」页
    Boxes,
    /// 主界面模式 / Dock 位置 / Dock 图标大小 / 隐藏名称
    Main,
    Look,
    Features,
    /// 快捷键：每个收纳盒的开盒组合键单独一页管理
    Hotkeys,
    About,
}

const TABS: [Tab; 6] = [
    Tab::Boxes,
    Tab::Main,
    Tab::Look,
    Tab::Hotkeys,
    Tab::Features,
    Tab::About,
];

impl Tab {
    fn label(self) -> &'static str {
        match self {
            Tab::Boxes => "收纳盒管理",
            Tab::Main => "主界面模式",
            Tab::Look => "外观",
            Tab::Features => "功能设置",
            Tab::Hotkeys => "快捷键",
            Tab::About => "关于",
        }
    }
}

/// 开关项
#[derive(Clone, Copy, PartialEq, Debug)]
enum Setting {
    Acrylic,
    Radius,
    HideLabel,
    Topmost,
    Autostart,
    /// 「打印诊断信息」：写 lightbox.log（默认关）
    Diagnostics,
}

/// 可以点的区域
#[derive(Clone, Copy, PartialEq, Debug)]
enum Hit {
    Nav(Tab),
    BoxRow(usize),
    BoxIcon(usize),
    BoxName(usize),
    /// 快捷键页：按键绑定单元格（点一下变成输入框开始录制）
    HotkeyBind(usize),
    /// 快捷键页：录制中的「确定」按钮
    HotkeyConfirm(usize),
    /// 快捷键页：右侧「清除」按钮（把该盒子的快捷键清空为未设置）
    HotkeyClear(usize),
    /// 行内「解散收纳盒」：图标放回桌面，盒子留着
    BoxDissolve(usize),
    /// 行内「删除收纳盒」：只有空盒子能删
    BoxDelete(usize),
    BoxUp(usize),
    BoxDown(usize),
    /// 列表下方「+」：新建收纳盒
    NewBox,
    /// 列表右侧滚动条（拖动手柄 / 点空白处翻页）
    Scrollbar,
    Swatch(ColorTarget),
    ResetColor,
    Switch(Setting),
    Mode(bool),
    /// Dock 模式贴哪条屏幕边（左 / 底 / 右）
    Dock(config::DockSide),
    /// Dock 图标大小的滑块（命中区是整条轨道，按下即定位）
    DockSize,
    OpenDir,
    CheckUpdate,
    Download,
    /// 状态行右端「手动下载」：自动更新走不通时，自己下 exe 覆盖
    ManualDownload,
    /// 关于页的开源链接：点一下用系统浏览器打开
    OpenLink,
    /// 关于页底部那枚收纳盒：点一下吐出 / 收回彩色字母
    LogoBox,
    Apply,
    Cancel,
    Ok,
}

/// 关于页底座（收纳盒图标 + 吐出来的字母）的动画状态。
///
/// 八个字母不是整块淡入，而是**逐字错开起飞**：每个字晚一拍，收起时倒序，
/// 最后一个字先被吞掉。整条时间轴只由一个 `clock`（毫秒）推，
/// 静止时是 `None` —— 这时定时器可以停掉，不占 CPU。
#[derive(Clone, Copy, Default)]
struct LogoAnim {
    /// 字母最终是否展开
    open: bool,
    /// 动画时钟（毫秒）；None = 完全静止
    clock: Option<f32>,
    /// 悬停过渡 0..1（0=原大，1=放大到最大 + 光晕最亮）
    hover: f32,
    /// 悬停目标（鼠标是不是停在盒子上）
    hover_on: bool,
}

impl LogoAnim {
    /// 第 `i` 个字当前展开程度（0 = 收在盒里，1 = 到位；缓动后可能略大于 1，用于回弹）
    fn letter_p(&self, i: usize) -> f32 {
        let last = (LOGO_WORD.len() - 1) as f32;
        // 起飞间隔 / 单字耗时：展开略慢，收回略快。
        // 2026-11-26 用户要求整体提速一倍：两组数字各减半（总时长 640 → 320）。
        let (gap, dur) = if self.open {
            (20.0, 170.0)
        } else {
            (17.0, 150.0)
        };
        // 收起时倒序，最后那个字先往回缩
        let delay = if self.open {
            i as f32 * gap
        } else {
            (last - i as f32) * gap
        };
        let t = match self.clock {
            Some(ms) => ((ms - delay) / dur).clamp(0.0, 1.0),
            // 静止 = 时间轴已经走完：展开时 p=1，收起时 p=0，两种都靠下面的公式得出
            None => 1.0,
        };
        if self.open {
            // 末尾轻微过冲再落回，弹出去更有劲
            ease_out_back(t)
        } else {
            // 先慢后快地缩回盒口
            1.0 - t * t
        }
    }
}

/// 回弹缓动：结尾略微超过 1 再落回（`easeOutBack`）
fn ease_out_back(t: f32) -> f32 {
    const C1: f32 = 1.70158;
    const C3: f32 = C1 + 1.0;
    let u = t - 1.0;
    1.0 + C3 * u * u * u + C1 * u * u
}

/// 整数插值（`t` 允许大于 1，overshoot 时就是冲过头再回来）
fn lerp_i(a: i32, b: i32, t: f32) -> i32 {
    a + ((b - a) as f32 * t).round() as i32
}

/// 布局结果：命中区域 + 收纳盒列表每一行的矩形（绘制和点击共用）
struct Layout {
    hits: Vec<(Hit, RECT)>,
    rows: Vec<RECT>,
    /// 整页滚动条：（轨道, 手柄）。内容装得下时为 None
    scrollbar: Option<(RECT, RECT)>,
}

fn hit_rect(lay: &Layout, hit: Hit) -> Option<RECT> {
    lay.hits.iter().find(|(h, _)| *h == hit).map(|(_, r)| *r)
}

/// 内容区的上下边界（绘制裁剪、滚动条、滚轮、拖拽手柄共用同一份算术）
fn content_band(scale: f32) -> (i32, i32) {
    let r = |v: f32| (v * scale).round() as i32;
    (
        r(DCONTENT_TOP),
        r(DH) - r(DFOOT) - r(DCONTENT_GAP),
    )
}

/// 外观 / 功能两页的坐标是写死的绝对值（110 / 128 起），
/// 统一上移到 DCONTENT_TOP：绘制时用 `SetViewportOrgEx` 整体平移，
/// 命中测试时把鼠标 y 反向补回来，两边就还是同一套数。
fn content_shift(tab: Tab, scale: f32) -> i32 {
    let r = |v: f32| (v * scale).round() as i32;
    match tab {
        Tab::Look => r(DCONTENT_TOP) - r(110.0),
        // 功能页第一项是开关行，标题画在命中区上方 14 处，
        // 所以要让「命中区顶 128」落到 DCONTENT_TOP + 14，标题才贴着内容区顶。
        Tab::Features => r(DCONTENT_TOP) + r(14.0) - r(128.0),
        // 关于页整页用的是绝对坐标（72 / 104 / 166…），第一行正好落到内容区顶
        Tab::About => r(DCONTENT_TOP) - r(72.0),
        _ => 0,
    }
}

fn contains(r: &RECT, x: i32, y: i32) -> bool {
    x >= r.left && x < r.right && y >= r.top && y < r.bottom
}

/// 绘制上下文：缩放 + 各列边界
#[derive(Clone, Copy)]
struct Ctx {
    scale: f32,
    sx: i32,
    cx: i32,
    cr: i32,
}

impl Ctx {
    fn r(&self, v: f32) -> i32 {
        (v * self.scale).round() as i32
    }
}

/// 一整套配色（全部由底色推出来）
#[derive(Clone, Copy)]
struct Colors {
    bg: (u8, u8, u8),
    fg: (u8, u8, u8),
    muted: (u8, u8, u8),
    accent: (u8, u8, u8),
    line: (u8, u8, u8),
    sunken: (u8, u8, u8),
}

/// 快捷键页正在录制的一行（点按键绑定单元格后进入）
#[derive(Clone)]
struct HotkeyEdit {
    /// 目标：收纳盒 id，或 `MODE_HOTKEY_TARGET`（模式切换）
    target: String,
    /// 输入框里已经按下的组合键（还没点「确定」）
    pending: Option<crate::hotkey::Combo>,
    /// 当前按住的修饰键位（bit0 Ctrl / bit1 Alt / bit2 Shift / bit3 Win）：
    /// 还没按主键时就靠它把「正在按的修饰键」实时显示在输入框里
    held: u32,
    /// 最近一次校验失败的提示（显示在页脚左侧）
    err: Option<String>,
}

impl HotkeyEdit {
    /// 输入框里当前要显示的文字（None = 灰色占位「按下快捷键」）
    fn preview(&self) -> Option<String> {
        if self.held != 0 {
            // 正按着修饰键、还没按主键（或换了新的修饰键组合）：
            // 直接显示按住的修饰键，松开 / 按下都能立刻在输入框里看到反应
            let same_as_pending = self
                .pending
                .as_ref()
                .is_some_and(|c| c.mods_bits() == self.held);
            if !same_as_pending {
                return Some(format!("{}+…", crate::hotkey::mods_label(self.held)));
            }
        }
        self.pending.as_ref().map(|c| c.display())
    }
}

/// 快捷键页所有可绑定项（收纳盒按顺序 + 末尾「模式切换」）：
/// (目标 id, 冲突提示里的称呼, 当前绑定)
fn hotkey_targets(cfg: &config::Config) -> Vec<(String, String, Option<String>)> {
    let mut v: Vec<(String, String, Option<String>)> = cfg
        .boxes
        .iter()
        .map(|b| (b.id.clone(), format!("收纳盒「{}」", b.name), b.hotkey.clone()))
        .collect();
    v.push((
        MODE_HOTKEY_TARGET.to_string(),
        "「模式切换」".to_string(),
        cfg.mode_hotkey.clone(),
    ));
    v
}

/// 快捷键页第 i 行的目标 id（0..boxes.len() 是收纳盒，最后一个下标是模式切换）
fn hotkey_target_at(cfg: &config::Config, i: usize) -> Option<String> {
    if i < cfg.boxes.len() {
        Some(cfg.boxes[i].id.clone())
    } else if i == cfg.boxes.len() {
        Some(MODE_HOTKEY_TARGET.to_string())
    } else {
        None
    }
}

/// 读某个目标当前的快捷键配置（None / 空串 = 未设置）
fn hotkey_of_target(cfg: &config::Config, target: &str) -> Option<String> {
    if target == MODE_HOTKEY_TARGET {
        cfg.mode_hotkey.clone()
    } else {
        cfg.boxes
            .iter()
            .find(|b| b.id == target)
            .and_then(|b| b.hotkey.clone())
    }
}

/// 把某个目标的快捷键写进配置草稿（`Some("")` = 主动清空，重启后不再自动分配）
fn set_hotkey_of(cfg: &mut config::Config, target: &str, value: String) {
    if target == MODE_HOTKEY_TARGET {
        cfg.mode_hotkey = Some(value);
    } else if let Some(b) = cfg.boxes.iter_mut().find(|b| b.id == target) {
        b.hotkey = Some(value);
    }
}

struct Settings {
    hwnd: Option<HWND>,
    tab: Tab,
    /// 正在编辑的配置（应用前都只改这一份）
    draft: config::Config,
    /// 打开窗口时的那一份，用来判断「有没有改动」
    orig: config::Config,
    autostart: bool,
    autostart_orig: bool,
    /// 选中的盒子在 `draft.boxes` 里的下标
    selected: usize,
    /// 收纳盒页整页滚动位移（设备像素，向下为正）
    page: i32,
    /// 正在拖整页滚动条：抓住手柄时的鼠标相对手柄顶部的偏移（像素）
    scroll_drag: Option<i32>,
    /// 正在拖 Dock 图标大小的滑块（按住不放时鼠标横移就连续调）
    size_drag: bool,
    /// 关于页「更新信息」文本框滚到第几行
    notes_scroll: usize,
    hover: Option<Hit>,
    /// 正在拖整个窗口时的「鼠标相对窗口左上角」偏移
    drag_win: Option<POINT>,
    /// 名字输入框（只有一个，反复挪到正在改的那一行）
    edit: Option<HWND>,
    /// 正在改名字的盒子 id
    editing: Option<String>,
    /// 正在编辑（录制）快捷键的那一行
    hotkey_edit: Option<HotkeyEdit>,
    brush: Option<HBRUSH>,
    font: Option<HFONT>,
    /// 自己造的窗口图标（标题栏那两枚 HICON），换掉时要 DestroyIcon
    icons: Vec<HICON>,
    /// 关于页底座的动画状态（是否展开、悬停过渡）
    logo: LogoAnim,
}

static STATE: OnceLock<Mutex<Settings>> = OnceLock::new();

/// 设置页是否开着（原子量，供面板钩子线程无锁让路）
static OPEN: AtomicBool = AtomicBool::new(false);

// 全部状态只在主线程里读写（窗口消息都在主线程），HWND 只是句柄。
unsafe impl Send for Settings {}

fn state() -> &'static Mutex<Settings> {
    STATE.get_or_init(|| {
        Mutex::new(Settings {
            hwnd: None,
            tab: Tab::Boxes,
            draft: config::Config::default(),
            orig: config::Config::default(),
            autostart: false,
            autostart_orig: false,
            selected: 0,
            page: 0,
            scroll_drag: None,
            size_drag: false,
            notes_scroll: 0,
            hover: None,
            drag_win: None,
            edit: None,
            editing: None,
            hotkey_edit: None,
            brush: None,
            font: None,
            icons: Vec::new(),
            logo: LogoAnim::default(),
        })
    })
}

/// 名字输入框的子类化：要在里面拦回车（提交）和 Esc（撤销）
static EDIT_ORIG: OnceLock<WNDPROC> = OnceLock::new();

/// 盒子图标的解码缓存（key = id + 图标数据哈希）
static ICON_CACHE: OnceLock<Mutex<HashMap<String, Option<IconBmp>>>> = OnceLock::new();

// —— 对外接口 ——

/// 打开设置窗口。`box_id` 为空 = 全局设置（托盘「设置…」进来的）；
/// 给了盒子 id = 打开并选中那个盒子。
pub fn open(box_id: Option<&str>) {
    open_inner(box_id, Tab::Boxes);
}

/// 打开（或唤起）设置窗口并停在「关于」页。
/// 托盘「检查更新…」和面板标题栏的「更新」小牌（清单只能手动下载时）都走这里：
/// 版本状态、更新说明、下载入口集中在一处，不再弹结果框。
pub fn open_about() {
    open_inner(None, Tab::About);
}

fn open_inner(box_id: Option<&str>, want_tab: Tab) {
    if is_open() {
        // 切页前先把输入框里没提交的内容收掉，别让 EDIT 留在别的页上
        commit_inline_edit();
        // 窗口被最小化了：先把它放回来。这时候「再点一次就收起」不成立 ——
        // 用户看不见窗口，点托盘只会觉得「点了没反应」。
        let minimized = state()
            .lock()
            .unwrap()
            .hwnd
            .map(|h| unsafe { IsIconic(h).as_bool() })
            .unwrap_or(false);
        // 托盘「设置…」的「再点一次就收起」语义只留给原来的 open(None)
        if !minimized && box_id.is_none() && want_tab == Tab::Boxes {
            close();
            return;
        }
        // 已经开着就只切页，别把用户改了一半的草稿丢掉
        cancel_hotkey_edit();
        let mut s = state().lock().unwrap();
        if let Some(id) = box_id {
            if let Some(i) = s.draft.boxes.iter().position(|b| b.id == id) {
                s.tab = Tab::Boxes;
                s.selected = i;
            }
        } else {
            s.tab = want_tab;
            s.notes_scroll = 0;
        }
        drop(s);
        repaint();
        let hwnd = state().lock().unwrap().hwnd;
        if let Some(h) = hwnd {
            unsafe {
                if minimized {
                    let _ = ShowWindow(h, SW_RESTORE);
                } else {
                    let _ = ShowWindow(h, SW_SHOW);
                }
                let _ = SetFocus(Some(h));
            }
        }
        return;
    }
    let cfg = app().cfg.lock().unwrap().clone();
    let auto = autostart::enabled();
    let id = box_id.unwrap_or("").to_string();
    let scale = display_scale();
    let selected = cfg.boxes.iter().position(|b| b.id == id).unwrap_or(0);
    // 从托盘 / 面板点某个盒子的「设置…」进来时，把它滚到能看见的位置
    let row_h = (DROW_H * scale).round() as i32;
    let (ctop, cbot) = content_band(scale);
    let view = cbot - ctop;
    let content_h = cfg.boxes.len() as i32 * row_h + (DADD_BLOCK_H * scale).round() as i32;
    let max_page = (content_h - view).max(0);
    let page = (((selected as i32) + 1) * row_h - view)
        .max(0)
        .min(max_page);

    {
        let mut s = state().lock().unwrap();
        s.tab = want_tab;
        s.notes_scroll = 0;
        // Dock 模式选的边和任务栏撞了：草稿里先纠正过来（原值不动，
        // 这样「保存」按钮亮着，用户点一下才会真正落盘）
        let mut cfg = cfg.clone();
        normalize_dock(&mut cfg.bar);
        s.draft = cfg.clone();
        s.orig = cfg.clone();
        s.autostart = auto;
        s.autostart_orig = auto;
        s.selected = selected;
        s.page = page;
        s.scroll_drag = None;
        s.hover = None;
        s.drag_win = None;
        s.editing = None;
        s.hotkey_edit = None;
    }

    let hwnd = match create_window(scale) {
        Ok(x) => x,
        Err(e) => {
            log::info(&format!("创建设置窗口失败：{e}"));
            return;
        }
    };
    state().lock().unwrap().hwnd = Some(hwnd);
    OPEN.store(true, Ordering::Release);
    if let Some(cache) = ICON_CACHE.get() {
        cache.lock().unwrap().clear();
    }
    refresh_edit_brush();
    let edit = create_edit(hwnd, scale);
    state().lock().unwrap().edit = Some(edit);
    position(hwnd);
    unsafe {
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = SetFocus(Some(hwnd));
    }
}

/// 关掉设置窗口（未应用的改动直接丢弃）
pub fn close() {
    OPEN.store(false, Ordering::Release);
    // 调色板开着的话先收掉（它会把「加深」状态一起恢复）
    crate::picker::close();
    stop_capture_hook();
    let (hwnd, brush, font) = {
        let mut s = state().lock().unwrap();
        let h = s.hwnd.take();
        s.edit = None;
        s.editing = None;
        s.hotkey_edit = None;
        s.hover = None;
        s.drag_win = None;
        let b = s.brush.take();
        let f = s.font.take();
        (h, b, f)
    };
    unsafe {
        if let Some(h) = hwnd {
            let _ = DestroyWindow(h);
        }
        if let Some(b) = brush {
            let _ = DeleteObject(HGDIOBJ(b.0));
        }
        if let Some(f) = font {
            let _ = DeleteObject(HGDIOBJ(f.0));
        }
    }
    DIMMED.store(false, Ordering::Relaxed);
}

/// 设置窗口开着吗
pub fn is_open() -> bool {
    state().lock().unwrap().hwnd.is_some()
}

/// 设置窗口开着吗（原子量版，供钩子线程无锁判断）
pub fn is_open_fast() -> bool {
    OPEN.load(Ordering::Acquire)
}

/// 设置窗口句柄（没开着就是 `None`）。
///
/// 更新确认框 / 失败框拿它当 owner：对话框跟着设置页居中，也不会盖到别处去。
pub fn hwnd() -> Option<HWND> {
    state().lock().unwrap().hwnd
}

/// 临时加深 / 恢复设置页底色（取色器弹出时用）
pub fn set_dimmed(on: bool) {
    if DIMMED.swap(on, Ordering::Relaxed) == on {
        return;
    }
    refresh_edit_brush();
    repaint();
}

/// 临时藏起设置窗口（吸管取色时用 —— 别让用户吸到自己窗口的颜色）
pub fn hide() {
    let hwnd = state().lock().unwrap().hwnd;
    if let Some(h) = hwnd {
        unsafe {
            let _ = ShowWindow(h, SW_HIDE);
        }
    }
}

/// 把设置窗口放回来（吸管结束）
pub fn show() {
    let hwnd = state().lock().unwrap().hwnd;
    if let Some(h) = hwnd {
        unsafe {
            let _ = ShowWindow(h, SW_SHOW);
        }
    }
}

/// 取色器改了一个底色：只改 draft（预览），应用时才落盘
pub fn apply_color(target: ColorTarget, rgb: (u8, u8, u8)) {
    let hex = crate::util::hex(rgb.0, rgb.1, rgb.2);
    {
        let mut s = state().lock().unwrap();
        match target {
            ColorTarget::Box => s.draft.box_bg = hex,
            ColorTarget::Panel => s.draft.panel_bg = hex,
        }
    }
    // 设置页自己的底色跟着「弹出窗口」色走，输入框的底色要一起换
    refresh_edit_brush();
    repaint();
}

/// 设置窗口重画一遍（外观变了要立刻看到）
///
/// 只标脏、不 `UpdateWindow` 同步重画：这个函数会在别人的消息处理里被调
/// （取色器改色 → 回写设置页），同步重画会让绘制嵌套进当前消息，
/// 绘制里再拿同一把锁就死锁。标脏后下一轮消息循环立刻画，看不出来。
pub fn repaint() {
    let hwnd = state().lock().unwrap().hwnd;
    if let Some(h) = hwnd {
        unsafe {
            let _ = InvalidateRect(Some(h), None, false);
        }
    }
}

// —— 配色 ——

/// 设置窗口底色：固定浅灰，不跟「弹出窗口」的自定义底色走。
///
/// 设置页里有大量输入框、开关和按钮，如果跟着用户把弹窗底色调成深色/彩色，
/// 按钮和文字就只能靠对比度算法硬救，边缘状态（禁用、选中、悬停）容易撞色。
/// 固定浅灰之后，文字永远用深色、强调色永远用深蓝，层次稳定可预期。
fn bg_color() -> (u8, u8, u8) {
    const LIGHT: (u8, u8, u8) = (0xF3, 0xF4, 0xF6);
    if dimmed() {
        theme::mix(LIGHT, (0, 0, 0), 0.28)
    } else {
        LIGHT
    }
}

/// 输入框 / 凹槽的底色：浅色背景上用近白，深色背景上用更深的凹槽
fn sunken_color(bg: (u8, u8, u8)) -> (u8, u8, u8) {
    if theme::rel_lum(bg) > 0.45 {
        theme::mix(bg, theme::SNOW, 0.88)
    } else {
        theme::mix(bg, (0, 0, 0), 0.3)
    }
}

/// 分隔线：比底色略微明显一点
fn line_color(bg: (u8, u8, u8)) -> (u8, u8, u8) {
    theme::mix(bg, theme::text_on(bg), 0.18)
}

/// 重建输入框的背景刷（底色变了要跟着换）
fn refresh_edit_brush() {
    let sunken = sunken_color(bg_color());
    let old = state().lock().unwrap().brush.take();
    unsafe {
        if let Some(b) = old {
            let _ = DeleteObject(HGDIOBJ(b.0));
        }
        let brush = CreateSolidBrush(ui::colorref(sunken.0, sunken.1, sunken.2));
        state().lock().unwrap().brush = Some(brush);
    }
}

/// 有没有未应用的改动
fn dirty() -> bool {
    let s = state().lock().unwrap();
    s.draft != s.orig || s.autostart != s.autostart_orig
}

/// Dock 模式下选的边如果和 Windows 任务栏撞了，换成一条能用的（底 → 左 → 右）。
///
/// 设置页把它们画成灰的、也点不动，但配置可能是旧版本留下的、或者用户在我们
/// 没看着的时候把任务栏挪了过去。落盘前统一纠一次，运行时就一定能贴到边。
fn normalize_dock(bar: &mut config::BarConfig) {
    if !bar.desktop {
        return;
    }
    let before = bar.dock;
    let e = before.edge().free_dock(crate::taskbar::edge());
    if let Some(side) = config::DockSide::of(e) {
        if side != before {
            bar.dock = side;
            // 换了边，旧边上的位置偏移作废，回中间
            bar.x = 0;
            bar.y = 0;
        }
    }
}

// —— 布局 ——

/// 一行三张卡片里第 `i` 张的位置。
///
/// 三张等宽、间隙 `DMAIN_CARD_GAP`：整行铺满内容列，左右两端和上下的标题
/// 对齐。整张卡片都能点（点文字也算），不用非要戳中右边那颗小圆点。
fn card_rect(cx: i32, cr: i32, top: i32, i: usize, scale: f32) -> RECT {
    let r = |v: f32| (v * scale).round() as i32;
    let gap = r(DMAIN_CARD_GAP);
    let w = (cr - cx - gap * 2) / 3;
    let left = cx + (w + gap) * i as i32;
    RECT {
        left,
        top,
        right: left + w,
        bottom: top + r(DMAIN_CARD_H),
    }
}

/// Dock 图标大小滑块在那一行里的轨道左右端。
///
/// 「Dock 图标大小」已经单独占了上面一行，这一行左边不再留标题位；
/// 右边留给当前像素值（「32px」）。layout、绘制、拖动三处共用这一套坐标。
fn dock_slider_track(cx: i32, cr: i32, scale: f32) -> (i32, i32) {
    let r = |v: f32| (v * scale).round() as i32;
    let right = (cr - r(48.0)).max(cx + r(40.0));
    (cx, right)
}

/// 轨道上的 x → 图标边长（像素，夹在配置允许的范围里）
fn dock_px_at(x: i32, tl: i32, tr: i32) -> u32 {
    let span = (tr - tl).max(1);
    let t = ((x - tl) as f32 / span as f32).clamp(0.0, 1.0);
    let lo = config::DOCK_ICON_MIN as f32;
    let hi = config::DOCK_ICON_MAX as f32;
    (lo + (hi - lo) * t).round() as u32
}

/// 图标边长（像素）→ 轨道上的 x
fn dock_px_x(px: u32, tl: i32, tr: i32) -> i32 {
    let lo = config::DOCK_ICON_MIN as f32;
    let hi = config::DOCK_ICON_MAX as f32;
    let t = ((px as f32).clamp(lo, hi) - lo) / (hi - lo);
    tl + ((tr - tl) as f32 * t).round() as i32
}

/// 快捷键页三列的位置（绘制、命中、点击共用同一套坐标）
#[derive(Clone, Copy)]
struct HotkeyCols {
    col1_l: i32,
    col1_r: i32,
    bind_l: i32,
    bind_w: i32,
    ok_l: i32,
    ok_w: i32,
    hint_l: i32,
    del_l: i32,
    del_r: i32,
}

fn hotkey_cols(cx: i32, cr: i32, scale: f32) -> HotkeyCols {
    let r = |v: f32| (v * scale).round() as i32;
    let col1_l = cx + r(8.0);
    // 「按键绑定」列往右挪到内容列中间偏右，均衡利用页面宽度；
    // 录制时输入框 + 确定 + ESC取消 刚好排到卡片右沿（那一行不画清除按钮）。
    let bind_l = cx + r(232.0);
    let bind_w = r(124.0);
    let ok_l = bind_l + bind_w + r(8.0);
    let ok_w = r(46.0);
    let hint_l = ok_l + ok_w + r(8.0);
    let del_l = cr - r(56.0);
    HotkeyCols {
        col1_l,
        col1_r: bind_l - r(14.0),
        bind_l,
        bind_w,
        ok_l,
        ok_w,
        hint_l,
        del_l,
        del_r: cr,
    }
}

fn layout(scale: f32, tab: Tab, box_count: usize, page: i32, has_update: bool) -> Layout {
    let r = |v: f32| (v * scale).round() as i32;
    let w = r(DW);
    let h = r(DH);
    let sx = r(DSIDEBAR);
    let pad = r(DPAD);
    let cx = sx + pad;
    let cr = w - pad;
    let mut hits: Vec<(Hit, RECT)> = Vec::new();
    let mut rows: Vec<RECT> = Vec::new();
    let mut scrollbar: Option<(RECT, RECT)> = None;

    // 左侧导航（窗口关闭交给系统标题栏的 ✕，不再自己画一个）
    let mut ny = r(DNAV_TOP);
    for t in TABS {
        hits.push((
            Hit::Nav(t),
            RECT {
                left: r(10.0),
                top: ny,
                right: sx - r(10.0),
                bottom: ny + r(DNAV) - r(6.0),
            },
        ));
        ny += r(DNAV);
    }

    // 页脚按钮：从右往左 确定 / 取消 / 应用
    let by = h - r(DFOOT) + (r(DFOOT) - r(DBTN_H)) / 2;
    let ok = RECT {
        left: cr - r(DBTN_W),
        top: by,
        right: cr,
        bottom: by + r(DBTN_H),
    };
    let cancel = RECT {
        left: ok.left - r(8.0) - r(DBTN_W),
        top: by,
        right: ok.left - r(8.0),
        bottom: by + r(DBTN_H),
    };
    let apply = RECT {
        left: cancel.left - r(8.0) - r(DBTN_W),
        top: by,
        right: cancel.left - r(8.0),
        bottom: by + r(DBTN_H),
    };
    hits.push((Hit::Ok, ok));
    hits.push((Hit::Cancel, cancel));
    hits.push((Hit::Apply, apply));

    match tab {
        Tab::Boxes => {
            let (top, bottom) = content_band(scale);
            let row_h = r(DROW_H);
            // 行内按钮的左右边界：从右往左 = 箭头(52) → 删除(78) → 解散(78) → 名字
            let del_r = cr + r(8.0) - r(66.0);
            let del_l = del_r - r(DROWBTN_W);
            let dis_r = del_l - r(6.0);
            let dis_l = dis_r - r(DROWBTN_W);
            // 所有盒子都排出来，靠整页滚动看下面的 —— 这里不再截断行数
            for i in 0..box_count {
                let y = top + (i as i32) * row_h - page;
                let row = RECT {
                    left: cx - r(8.0),
                    top: y,
                    right: cr + r(8.0),
                    bottom: y + row_h - r(4.0),
                };
                // 先放整行，再放行内的小块：命中测试从后往前找，
                // 这样图标 / 名字 / 按钮 / 箭头会盖过「整行」的点击区
                hits.push((Hit::BoxRow(i), row));
                rows.push(row);
                hits.push((
                    Hit::BoxIcon(i),
                    RECT {
                        left: row.left + r(7.0),
                        top: y + r(3.0),
                        right: row.left + r(39.0),
                        bottom: y + r(35.0),
                    },
                ));
                hits.push((
                    Hit::BoxName(i),
                    RECT {
                        left: row.left + r(47.0),
                        top: y + r(3.0),
                        right: dis_l - r(8.0),
                        bottom: y + r(35.0),
                    },
                ));
                hits.push((
                    Hit::BoxDissolve(i),
                    RECT {
                        left: dis_l,
                        top: y + r(6.0),
                        right: dis_r,
                        bottom: y + r(32.0),
                    },
                ));
                hits.push((
                    Hit::BoxDelete(i),
                    RECT {
                        left: del_l,
                        top: y + r(6.0),
                        right: del_r,
                        bottom: y + r(32.0),
                    },
                ));
                hits.push((
                    Hit::BoxUp(i),
                    RECT {
                        left: row.right - r(58.0),
                        top: y + r(7.0),
                        right: row.right - r(34.0),
                        bottom: y + r(31.0),
                    },
                ));
                hits.push((
                    Hit::BoxDown(i),
                    RECT {
                        left: row.right - r(30.0),
                        top: y + r(7.0),
                        right: row.right - r(6.0),
                        bottom: y + r(31.0),
                    },
                ));
            }

            // 列表正下方：「+」新建收纳盒（这一页只剩列表和新建，
            // 界面相关的设置在「主界面模式」页）
            let y0 = top + (box_count as i32) * row_h - page;
            let aw = r(DADD_W);
            let ax = cx + (cr - cx - aw) / 2;
            let ay = y0 + r(DADD_GAP);
            hits.push((
                Hit::NewBox,
                RECT {
                    left: ax,
                    top: ay,
                    right: ax + aw,
                    bottom: ay + r(DADD_H),
                },
            ));

            // 整页滚动条：盒子多到装不下才出现，贴在窗口右边缘，不随内容滚动
            let content_h = (box_count as i32) * row_h + r(DADD_BLOCK_H);
            let view_h = bottom - top;
            if content_h > view_h {
                let track = RECT {
                    left: w - r(10.0),
                    top,
                    right: w - r(10.0) + r(DSCROLL_W),
                    bottom,
                };
                let th = ((view_h as f32) * (view_h as f32) / (content_h as f32)).round() as i32;
                let th = th.max(r(32.0)).min(view_h);
                let max_page = content_h - view_h;
                let span = view_h - th;
                let used = page.clamp(0, max_page);
                let ty = top + (span as f32 * used as f32 / max_page as f32).round() as i32;
                let thumb = RECT {
                    left: track.left,
                    top: ty,
                    right: track.right,
                    bottom: ty + th,
                };
                hits.push((Hit::Scrollbar, track));
                scrollbar = Some((track, thumb));
            }
        }
        Tab::Hotkeys => {
            let (top, bottom) = content_band(scale);
            let header_h = r(HOTKEY_HEADER_H);
            let row_h = r(HOTKEY_ROW_H);
            let hx = hotkey_cols(cx, cr, scale);
            // 每个收纳盒一行 + 末尾「模式切换」一行
            let row_count = box_count + 1;
            for i in 0..row_count {
                let y = top + header_h + (i as i32) * row_h - page;
                let row = RECT {
                    left: cx - r(8.0),
                    top: y,
                    right: cr + r(8.0),
                    bottom: y + row_h,
                };
                rows.push(row);
                hits.push((
                    Hit::HotkeyBind(i),
                    RECT {
                        left: hx.bind_l,
                        top: y + r(7.0),
                        right: hx.bind_l + hx.bind_w,
                        bottom: y + r(35.0),
                    },
                ));
                hits.push((
                    Hit::HotkeyConfirm(i),
                    RECT {
                        left: hx.ok_l,
                        top: y + r(8.0),
                        right: hx.ok_l + hx.ok_w,
                        bottom: y + r(34.0),
                    },
                ));
                hits.push((
                    Hit::HotkeyClear(i),
                    RECT {
                        left: hx.del_l,
                        top: y + r(2.0),
                        right: hx.del_r,
                        bottom: y + row_h - r(2.0),
                    },
                ));
            }
            // 行数多到装不下时显示整页滚动条（与收纳盒页同一套算法）
            let content_h = header_h + (row_count as i32) * row_h + r(10.0);
            let view_h = bottom - top;
            if content_h > view_h {
                let track = RECT {
                    left: w - r(10.0),
                    top,
                    right: w - r(10.0) + r(DSCROLL_W),
                    bottom,
                };
                let th = ((view_h as f32) * (view_h as f32) / (content_h as f32)).round() as i32;
                let th = th.max(r(32.0)).min(view_h);
                let max_page = content_h - view_h;
                let span = view_h - th;
                let used = page.clamp(0, max_page);
                let ty = top + (span as f32 * used as f32 / max_page as f32).round() as i32;
                let thumb = RECT {
                    left: track.left,
                    top: ty,
                    right: track.right,
                    bottom: ty + th,
                };
                hits.push((Hit::Scrollbar, track));
                scrollbar = Some((track, thumb));
            }
        }
        Tab::Main => {
            let (top, _bottom) = content_band(scale);
            let y0 = top;
            // 主界面模式：任务栏模式 / Dock 模式 / 隐藏盒子名称 —— 三张卡片一行。
            // 用户给的示意图就是这个样子：同类选项横着摆，各自带一圈细边框。
            let card_y = y0 + r(DMAIN_MODE_CARDS);
            for (i, desktop) in [false, true].into_iter().enumerate() {
                hits.push((Hit::Mode(desktop), card_rect(cx, cr, card_y, i, scale)));
            }
            hits.push((
                Hit::Switch(Setting::HideLabel),
                card_rect(cx, cr, card_y, 2, scale),
            ));

            // Dock 位置：左 / 底 / 右 三选一，同样三张卡片一行
            let dock_y = y0 + r(DMAIN_DOCK_CARDS);
            for (i, side) in config::DockSide::ALL.iter().enumerate() {
                hits.push((Hit::Dock(*side), card_rect(cx, cr, dock_y, i, scale)));
            }

            // Dock 图标大小：左边一个字都没有，整条轨道从内容区左沿开始
            {
                let ry = y0 + r(DMAIN_SIZE_ROW);
                let (tl, tr) = dock_slider_track(cx, cr, scale);
                hits.push((
                    Hit::DockSize,
                    RECT {
                        left: tl - r(6.0),
                        top: ry,
                        right: tr + r(6.0),
                        bottom: ry + r(DMAIN_SIZE_H),
                    },
                ));
            }
        }
        Tab::Look => {
            hits.push((
                Hit::ResetColor,
                RECT {
                    left: cr - r(84.0),
                    top: r(110.0),
                    right: cr,
                    bottom: r(132.0),
                },
            ));
            // 「收纳盒」「弹出窗口」两块色卡并排放，一行看完
            let half = (cr - cx - r(8.0)) / 2;
            hits.push((
                Hit::Swatch(ColorTarget::Box),
                RECT {
                    left: cx,
                    top: r(136.0),
                    right: cx + half,
                    bottom: r(182.0),
                },
            ));
            hits.push((
                Hit::Swatch(ColorTarget::Panel),
                RECT {
                    left: cx + half + r(8.0),
                    top: r(136.0),
                    right: cr,
                    bottom: r(182.0),
                },
            ));
            for (s, top) in [(Setting::Acrylic, 212.0), (Setting::Radius, 258.0)] {
                hits.push((
                    Hit::Switch(s),
                    RECT {
                        left: cr - r(42.0),
                        top: r(top),
                        right: cr,
                        bottom: r(top) + r(22.0),
                    },
                ));
            }
        }
        Tab::Features => {
            for (s, top) in [
                (Setting::Autostart, 128.0),
                (Setting::Topmost, 176.0),
                (Setting::Diagnostics, 224.0),
            ] {
                hits.push((
                    Hit::Switch(s),
                    RECT {
                        left: cr - r(42.0),
                        top: r(top),
                        right: cr,
                        bottom: r(top) + r(22.0),
                    },
                ));
            }
            hits.push((
                Hit::OpenDir,
                RECT {
                    left: cr - r(80.0),
                    // 和「存储位置」标签同一行居中：标签 y=272、高 22，中心 283；
                    // 按钮高 30，所以顶边 268（原来 258，随标签一起下移 10）。
                    top: r(268.0),
                    right: cr,
                    bottom: r(298.0),
                },
            ));
        }
        Tab::About => {
            // 「开源链接」和「检查更新」两个按钮同款同宽、上下对齐
            hits.push((
                Hit::OpenLink,
                RECT {
                    left: cx,
                    top: r(DABOUT_ROW1_Y),
                    right: cx + r(112.0),
                    bottom: r(DABOUT_ROW1_Y) + r(34.0),
                },
            ));
            hits.push((
                Hit::CheckUpdate,
                RECT {
                    left: cx,
                    top: r(DABOUT_ROW2_Y),
                    right: cx + r(112.0),
                    bottom: r(DABOUT_ROW2_Y) + r(34.0),
                },
            ));
            if has_update {
                hits.push((
                    Hit::Download,
                    RECT {
                        left: cx + r(120.0),
                        top: r(DABOUT_ROW2_Y),
                        right: cx + r(232.0),
                        bottom: r(DABOUT_ROW2_Y) + r(34.0),
                    },
                ));
            }
            // 状态行右端的「手动下载」：自动更新走不通时的退路
            if manual_link_on(has_update) {
                hits.push((
                    Hit::ManualDownload,
                    RECT {
                        left: cr - r(72.0),
                        top: r(DABOUT_ROW2_Y),
                        right: cr,
                        bottom: r(DABOUT_ROW2_Y) + r(34.0),
                    },
                ));
            }
            // 底部那枚收纳盒：离内容区下沿留出 `DLOGO_LIFT`（悬停光晕要露全）、水平居中。
            // 有更新说明时整块让位 —— 说明框正好压在这块地方。
            if !has_update {
                let (_, cbot) = content_band(scale);
                let mid = (cx + cr) / 2;
                let half = r(DLOGO) / 2;
                hits.push((
                    Hit::LogoBox,
                    RECT {
                        left: mid - half,
                        top: cbot - r(DLOGO_LIFT) - r(DLOGO),
                        right: mid + half,
                        bottom: cbot - r(DLOGO_LIFT),
                    },
                ));
            }
        }
    }

    Layout {
        hits,
        rows,
        scrollbar,
    }
}

/// 不随内容平移、也不受内容区上下边界限制的命中区：
/// 侧栏、页脚「应用 / 取消 / 确定」都是窗口固定件，画在原始坐标上；
/// 关于页底部那枚收纳盒也是钉死的（整页虽然整体上移过，它的矩形按屏幕坐标给）。
fn pinned_hit(h: &Hit) -> bool {
    matches!(
        h,
        Hit::Nav(_) | Hit::Apply | Hit::Cancel | Hit::Ok | Hit::LogoBox
    )
}

/// 鼠标在某点落在哪个可点区域（从后往前找 = 小块优先于整行）
fn hit_at(x: i32, y: i32, scale: f32) -> Option<Hit> {
    let (tab, count, page) = {
        let s = state().lock().unwrap();
        (s.tab, s.draft.boxes.len(), s.page)
    };
    let lay = layout(scale, tab, count, page, crate::updater::has_update());
    // 外观 / 功能页的内容整体上移过（GDI 视口原点），鼠标坐标要补回来。
    // 注意：侧栏、关闭按钮、页脚那三个按钮**没有**跟着平移，用的是原始坐标。
    let dy = content_shift(tab, scale);
    // 收纳盒页是整页滚动的：滚出去的行 / 按钮不许在页头页脚上接点击
    let (ctop, cbot) = content_band(scale);
    lay.hits
        .iter()
        .rev()
        .find(|(h, r)| {
            if pinned_hit(h) {
                contains(r, x, y)
            } else {
                let cy = y - dy;
                contains(r, x, cy) && cy >= ctop && cy < cbot
            }
        })
        .map(|(h, _)| *h)
}

/// 这个命中区能不能点（边界上的 ↑ / ↓、空盒子的「解散」、没改动时的「应用」是灰的）
fn clickable(h: Hit) -> bool {
    let (is_dirty, count, ids, dock_on) = {
        let s = state().lock().unwrap();
        (
            s.draft != s.orig || s.autostart != s.autostart_orig,
            s.draft.boxes.len(),
            s.draft
                .boxes
                .iter()
                .map(|b| b.id.clone())
                .collect::<Vec<_>>(),
            s.draft.bar.desktop,
        )
    };
    match h {
        Hit::Apply => is_dirty,
        // Dock 图标大小只在 Dock 模式下有意义：任务栏模式里图标由任务栏厚度
        // 决定，滑块拖了也不会有任何变化。灰着就得拖不动，不能骗人。
        Hit::DockSize => dock_on,
        Hit::BoxUp(i) => i > 0,
        Hit::BoxDown(i) => i + 1 < count,
        // 空盒子没有图标可放回桌面，按钮置灰（点下去也不会有任何反应）
        Hit::BoxDissolve(i) => ids.get(i).is_some_and(|id| config::count_items(id) > 0),
        // 「确定」只在那一行正处于录制中时才有意义（平时那里是空白）
        Hit::HotkeyConfirm(i) => {
            let s = state().lock().unwrap();
            let target = hotkey_target_at(&s.draft, i);
            s.hotkey_edit
                .as_ref()
                .is_some_and(|e| Some(&e.target) == target.as_ref())
        }
        // 还没绑定快捷键的项，「清除」是灰的；正在录制的那一行没有清除按钮
        Hit::HotkeyClear(i) => {
            let s = state().lock().unwrap();
            match hotkey_target_at(&s.draft, i) {
                Some(target)
                    if !s.hotkey_edit.as_ref().is_some_and(|e| e.target == target) =>
                {
                    hotkey_of_target(&s.draft, &target)
                        .is_some_and(|h| !h.trim().is_empty())
                }
                _ => false,
            }
        }
        // 更新进行中：检查更新没意义，更新按钮在校验/换文件阶段也不能再点
        Hit::CheckUpdate => !crate::updater::is_working(),
        Hit::Download => !matches!(
            crate::updater::phase(),
            crate::updater::Phase::Verifying | crate::updater::Phase::Applying
        ),
        _ => true,
    }
}

/// 设置窗口自己所在显示器的缩放系数（96 DPI = 1.0）。
///
/// 必须按**窗口自己的 DPI** 算，不能按长条所在显示器算：设置页可以拖到
/// 另一颗屏上（100% ↔ 125%），那时窗口的 DPI 和长条的 DPI 已经不是一回事，
/// 用错了就会出现「内容按新比例画进按旧比例开的窗口里」——右/下被裁掉，
/// 或者右边和底部留一大片空白。
///
/// 窗口还没建出来时按鼠标位置算（窗口就开在鼠标那儿）。
fn display_scale() -> f32 {
    let hwnd_now = state().lock().unwrap().hwnd;
    if let Some(h) = hwnd_now {
        let dpi = unsafe { GetDpiForWindow(h) };
        if dpi > 0 {
            return dpi as f32 / 96.0;
        }
    }
    cursor_scale()
}

/// 鼠标所在显示器的缩放系数（开窗定位、建窗前算尺寸用）
fn cursor_scale() -> f32 {
    let mut pt = POINT::default();
    unsafe {
        let _ = GetCursorPos(&mut pt);
    }
    let mon = geom::work_area_at(pt.x, pt.y);
    mon.scale as f32 / 96.0
}

// —— 窗口 ——

unsafe extern "system" fn wnd_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_ERASEBKGND => LRESULT(1),
        WM_PAINT => {
            paint(hwnd);
            LRESULT(0)
        }
        WM_CTLCOLOREDIT => {
            // 输入框：文字颜色跟底色走，背景色用凹槽色
            let sunken = sunken_color(bg_color());
            let fg = theme::text_on(sunken);
            let hdc = HDC(wp.0 as *mut core::ffi::c_void);
            let _ = SetTextColor(hdc, ui::colorref(fg.0, fg.1, fg.2));
            let _ = SetBkColor(hdc, ui::colorref(sunken.0, sunken.1, sunken.2));
            let brush = state().lock().unwrap().brush;
            match brush {
                Some(b) => LRESULT(b.0 as isize),
                None => LRESULT(0),
            }
        }
        WM_COMMAND => {
            // HIWORD(wp) = 通知码（EN_KILLFOCUS）
            // LOWORD(lp) = 发消息的控件句柄
            let notify_code = ((wp.0 >> 16) & 0xffff) as u32;
            // 输入框失焦 = 提交名字
            if notify_code == 0x0200 {
                commit_inline_edit();
            }
            LRESULT(0)
        }
        WM_TIMER => {
            // 只有关于页那道底座动画在用定时器（16ms 一帧），别的定时器交回系统
            if wp.0 == TIMER_LOGO {
                on_logo_tick(hwnd);
                return LRESULT(0);
            }
            DefWindowProcW(hwnd, msg, wp, lp)
        }
        WM_ACTIVATE => {
            // 窗口失活（点了别的窗口 / 切到别的程序）：正在录制的快捷键取消，
            // 别让键盘钩子继续吞按键
            if (wp.0 & 0xffff) as u32 == 0 {
                cancel_hotkey_edit();
            }
            DefWindowProcW(hwnd, msg, wp, lp)
        }
        WM_LBUTTONDOWN => {
            on_mouse_down(hwnd, x_of(lp), y_of(lp));
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            on_mouse_up();
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            on_mouse_move(hwnd, x_of(lp), y_of(lp));
            LRESULT(0)
        }
        WM_MOUSEWHEEL => {
            on_wheel(((wp.0 >> 16) & 0xffff) as i16);
            LRESULT(0)
        }
        WM_KEYDOWN => {
            let vk = (wp.0 & 0xffff) as u32;
            if vk == VK_ESCAPE.0 as u32 {
                // 录制中按 Esc = 取消本次录制（不是关掉设置窗）
                if state().lock().unwrap().hotkey_edit.is_some() {
                    cancel_hotkey_edit();
                } else {
                    close();
                }
                return LRESULT(0);
            }
            DefWindowProcW(hwnd, msg, wp, lp)
        }
        WM_DPICHANGED => {
            // 窗口被拖到另一颗不同缩放的显示器上。系统只给一个「建议矩形」，
            // 不会替我们重排：必须按新比例把窗口尺寸重新算一遍，否则内容
            // 按新 scale 画进按旧 scale 开的窗口里 —— 100%→125% 时右侧和底部
            // 被裁（应用/取消/确定看不见），反过来则留一大片空白。
            let suggested = unsafe { *(lp.0 as *const RECT) };
            let scale = (wp.0 & 0xffff) as u32 as f32 / 96.0;
            // 外层尺寸（客户区 + 新缩放下的系统标题栏）
            let (w, h) = outer_size(scale);
            // 改名输入框是按旧比例摆的，先提交再重排，免得留一个字号和位置
            // 都对不上的浮窗；输入框的字体也一并按新比例重造
            commit_inline_edit();
            rescale_edit(scale);
            unsafe {
                let _ = SetWindowPos(
                    hwnd,
                    None,
                    suggested.left,
                    suggested.top,
                    w,
                    h,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
            // 标题栏高度是按 DPI 算的，个别缩放比会有 1 像素偏差，实测补一下
            fit_client(hwnd, scale);
            // 标题栏图标也要按新 DPI 重出：16px 的图被系统拉到 20px 会发虚
            apply_window_icon(hwnd);
            repaint();
            LRESULT(0)
        }
        WM_SYSCOMMAND => {
            // 系统标题栏的「关闭」：走自己的 close()，把画笔 / 字体 / 调色板
            // 一并收干净（DefWindowProc 那条路只会 DestroyWindow，资源全靠
            // WM_DESTROY 兜，容易漏）
            if (wp.0 & 0xfff0) as u32 == SC_CLOSE {
                close();
                return LRESULT(0);
            }
            DefWindowProcW(hwnd, msg, wp, lp)
        }
        WM_CLOSE => {
            close();
            LRESULT(0)
        }
        WM_DESTROY => {
            OPEN.store(false, Ordering::Release);
            stop_capture_hook();
            let icons = {
                let mut s = state().lock().unwrap();
                s.hwnd = None;
                s.hotkey_edit = None;
                // 窗口可能在动画半途被关掉：把时钟和悬停清干净，
                // 不然下次打开会停在半空中的一帧上（定时器已经没了，永远动不了）
                s.logo.clock = None;
                s.logo.hover = 0.0;
                s.logo.hover_on = false;
                std::mem::take(&mut s.icons)
            };
            // 动画定时器随窗口走，这里显式收一次，别留半帧状态
            unsafe {
                let _ = KillTimer(Some(hwnd), TIMER_LOGO);
            }
            // 自己造的窗口图标，窗口没了就得自己销毁
            unsafe {
                for h in icons {
                    let _ = DestroyIcon(h);
                }
            }
            LRESULT(0)
        }
        WM_HOTKEY_CAPTURE => {
            finish_hotkey_capture(hwnd, wp.0 as u32, lp.0 as u32);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

/// 点一下底座：展开 / 收起字母。两个方向都从 0 重新计时。
fn toggle_logo(hwnd: HWND) {
    {
        let mut s = state().lock().unwrap();
        s.logo.open = !s.logo.open;
        s.logo.clock = Some(0.0);
    }
    ensure_logo_timer(hwnd);
}

/// 动画期间挂 16ms 定时器。停下时由 `on_logo_tick` 自己 KillTimer
fn ensure_logo_timer(hwnd: HWND) {
    unsafe {
        let _ = SetTimer(Some(hwnd), TIMER_LOGO, 16, None);
    }
}

/// 底座动画的一帧：推进时钟 + 悬停过渡，都到终点了就把定时器关掉。
///
/// 只在动画期间存在定时器 —— 静止时这个页面完全不占 CPU。
fn on_logo_tick(hwnd: HWND) {
    let running = {
        let mut s = state().lock().unwrap();
        if let Some(ms) = s.logo.clock {
            let next = ms + 16.0;
            s.logo.clock = if next > LOGO_TOTAL { None } else { Some(next) };
        }
        // 悬停过渡：每帧靠近目标 35%，8 帧左右到位，再小就吸附到底
        let target = if s.logo.hover_on { 1.0 } else { 0.0 };
        let d = target - s.logo.hover;
        if d.abs() < 0.02 {
            s.logo.hover = target;
        } else {
            s.logo.hover += d * 0.35;
        }
        s.logo.clock.is_some() || s.logo.hover != target
    };
    repaint();
    if !running {
        unsafe {
            let _ = KillTimer(Some(hwnd), TIMER_LOGO);
        }
    }
}

fn x_of(lp: LPARAM) -> i32 {
    (lp.0 & 0xffff) as i16 as i32
}

fn y_of(lp: LPARAM) -> i32 {
    ((lp.0 >> 16) & 0xffff) as i16 as i32
}

/// 设置窗口的样式：系统的标题栏 + 只有最小化 / 关闭。
///
///  · `WS_CAPTION` / `WS_SYSMENU`：让系统画标题栏和左上角的系统菜单；
///  · `WS_MINIMIZEBOX`：留最小化按钮；
///  · 不给 `WS_MAXIMIZEBOX`、也不给 `WS_THICKFRAME`：设置页是固定尺寸，
///    最大化按钮和可拖拽的边框都不该有 —— 正好就是「最小化 + 关闭」两个按钮；
///  · `WS_CLIPCHILDREN`：别让父窗口的绘制盖住子控件（名字输入框），
///    双缓冲贴整张位图时会把 EDIT 一起擦掉，输入框就会一闪一闪。
const WIN_STYLE: WINDOW_STYLE =
    WINDOW_STYLE(WS_CAPTION.0 | WS_SYSMENU.0 | WS_MINIMIZEBOX.0 | WS_CLIPCHILDREN.0);

/// 设置窗口的扩展样式：**不置顶**。
///
/// 早先是 `WS_EX_TOPMOST`，结果点「立即更新」弹出来的确认框（owner 是长条，
/// 不是置顶窗）被设置页整块盖住，用户以为按钮没反应。设置页是普通的工具窗，
/// 跟着用户点谁走就行；提示框那边靠 `MB_TOPMOST` 保证压在最前。
const WIN_EX: WINDOW_EX_STYLE = WINDOW_EX_STYLE(0);

/// 窗口本体（含系统标题栏和边框）的尺寸。
///
/// 客户区必须正好是 `DW × DH`：所有布局都按客户区算尺寸，差一条标题栏
/// 就会出现「内容被裁掉一条」或者「底部多出一条空白」。
/// 用 `AdjustWindowRectExForDpi` 按窗口所在显示器的缩放算边框，别用
/// 不带 DPI 的版本（它按系统 DPI 算，125% 屏上会算少几像素）。
fn outer_size(scale: f32) -> (i32, i32) {
    let mut rc = RECT {
        left: 0,
        top: 0,
        right: (DW * scale).round() as i32,
        bottom: (DH * scale).round() as i32,
    };
    unsafe {
        let _ = AdjustWindowRectExForDpi(
            &mut rc,
            WIN_STYLE,
            false,
            WIN_EX,
            (96.0 * scale).round() as u32,
        );
    }
    (rc.right - rc.left, rc.bottom - rc.top)
}

/// 把外层尺寸校正到「客户区正好 DW × DH」。
///
/// `AdjustWindowRectExForDpi` 在个别缩放比上会差 1 像素（它自己四舍五入），
/// 而差这一点点就会让页脚按钮被裁掉半行 —— 所以建完窗再实测一次、把差额补上。
fn fit_client(hwnd: HWND, scale: f32) {
    let mut rc = RECT::default();
    let mut wrc = RECT::default();
    unsafe {
        let _ = GetClientRect(hwnd, &mut rc);
        let _ = GetWindowRect(hwnd, &mut wrc);
    }
    let dw = (DW * scale).round() as i32;
    let dh = (DH * scale).round() as i32;
    let dcw = dw - (rc.right - rc.left);
    let dch = dh - (rc.bottom - rc.top);
    if dcw == 0 && dch == 0 {
        return;
    }
    unsafe {
        let _ = SetWindowPos(
            hwnd,
            None,
            0,
            0,
            (wrc.right - wrc.left) + dcw,
            (wrc.bottom - wrc.top) + dch,
            SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
        );
    }
}

/// 标题栏 / Alt+Tab 用的窗口图标：直接借托盘那枚 PNG（和托盘图标保持同一个图）。
///
/// 不设的话系统会拿 exe 资源里第一个图标（圆角方块 + 白色方框），
/// 和托盘上那枚蓝底盒子不是一张图，看着像两个程序。
/// 尺寸按窗口 DPI 取 `SM_CXSMICON` / `SM_CXICON`，换屏（WM_DPICHANGED）后重设一次。
fn apply_window_icon(hwnd: HWND) {
    unsafe {
        let dpi = GetDpiForWindow(hwnd);
        let dpi = if dpi == 0 { (96.0 * display_scale()).round() as u32 } else { dpi };
        let small = GetSystemMetricsForDpi(SM_CXSMICON, dpi).max(16);
        let big = GetSystemMetricsForDpi(SM_CXICON, dpi).max(32);
        let mut made: Vec<HICON> = Vec::new();
        for (which, size) in [(ICON_SMALL, small), (ICON_BIG, big)] {
            if let Some(h) = crate::icons::png_to_hicon(crate::tray::ICON_PNG, size) {
                SendMessageW(
                    hwnd,
                    WM_SETICON,
                    Some(WPARAM(which as usize)),
                    Some(LPARAM(h.0 as isize)),
                );
                made.push(h);
            }
        }
        if made.is_empty() {
            return;
        }
        // 换下来的旧图标是我们自己造的，必须自己销毁（系统不会管）
        let old = std::mem::replace(&mut state().lock().unwrap().icons, made);
        for h in old {
            let _ = DestroyIcon(h);
        }
    }
}

fn create_window(scale: f32) -> Result<HWND, String> {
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
        let owner = app().hwnd.lock().unwrap().unwrap_or_default();
        let (w, h) = outer_size(scale);
        // 标题栏上的字就是窗口名 —— 「设置面板」原来画在客户区左上角，
        // 现在交给系统标题栏显示（2026-11-26）
        let title = wide("设置面板");
        let hwnd = CreateWindowExW(
            // 不要 WS_EX_TOOLWINDOW：它会换成细窄的工具窗标题栏，
            // 和普通设置窗口长得不一样。owner 是托盘那个隐藏窗口，
            // 所以照样不会在任务栏 / Alt+Tab 里出现。
            //
            // 也**不要** WS_EX_TOPMOST（见 `WIN_EX` 的注释）：设置页浮在最上面
            // 会把更新时的确认框 / 失败框盖掉。
            WIN_EX,
            windows::core::PCWSTR(cls.as_ptr()),
            windows::core::PCWSTR(title.as_ptr()),
            WIN_STYLE,
            0,
            0,
            w,
            h,
            Some(owner),
            None,
            Some(hinstance.into()),
            None,
        )
        .map_err(|e| e.to_string())?;
        fit_client(hwnd, scale);
        apply_window_icon(hwnd);
        Ok(hwnd)
    }
}

/// 换显示器后把输入框的字号换成新比例。
///
/// EDIT 的字体是 `create_edit` 里按当时的 scale 造一次的，窗口拖到另一颗
/// 屏上（100% ↔ 125%）后如果不重造，改名框里的字会明显比页面上的小/大。
fn rescale_edit(scale: f32) {
    let (edit, old) = {
        let s = state().lock().unwrap();
        (s.edit, s.font)
    };
    let Some(edit) = edit else { return };
    let font = ui::create_font((14.0 * scale).round() as i32, false);
    unsafe {
        // 先把新字体换上去，再删旧的（选进控件的字体不能直接删）
        let _ = SendMessageW(
            edit,
            WM_SETFONT,
            Some(WPARAM(font.0 as usize)),
            Some(LPARAM(1)),
        );
        if let Some(f) = old {
            let _ = DeleteObject(HGDIOBJ(f.0));
        }
    }
    state().lock().unwrap().font = Some(font);
}

/// 名字输入框（建好先藏着，点哪一行就挪到哪一行）
fn create_edit(parent: HWND, scale: f32) -> HWND {
    unsafe {
        let hinstance = GetModuleHandleW(None).unwrap();
        let cls = wide("EDIT");
        let hwnd = match CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            windows::core::PCWSTR(cls.as_ptr()),
            windows::core::PCWSTR::null(),
            WS_CHILD | WS_TABSTOP,
            0,
            0,
            10,
            10,
            Some(parent),
            None,
            Some(hinstance.into()),
            None,
        ) {
            Ok(h) => h,
            Err(e) => {
                log::info(&format!("创建名称输入框失败：{e}"));
                return HWND::default();
            }
        };
        let font = ui::create_font((14.0 * scale).round() as i32, false);
        let _ = SendMessageW(
            hwnd,
            WM_SETFONT,
            Some(WPARAM(font.0 as usize)),
            Some(LPARAM(1)),
        );
        state().lock().unwrap().font = Some(font);
        // 子类化：拦回车（提交）和 Esc（撤销）
        let orig = GetWindowLongPtrW(hwnd, GWLP_WNDPROC);
        let _ = EDIT_ORIG.set(std::mem::transmute::<isize, WNDPROC>(orig));
        let proc: WNDPROC = Some(edit_proc);
        SetWindowLongPtrW(
            hwnd,
            GWLP_WNDPROC,
            proc.map_or(0, |f| f as *const () as isize),
        );
        hwnd
    }
}

/// 输入框的子类过程
unsafe extern "system" fn edit_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if msg == WM_KEYDOWN {
        let vk = (wp.0 & 0xffff) as u32;
        if vk == VK_RETURN.0 as u32 {
            commit_inline_edit();
            return LRESULT(0);
        }
        if vk == VK_ESCAPE.0 as u32 {
            cancel_edit();
            return LRESULT(0);
        }
    }
    match EDIT_ORIG.get().copied().flatten() {
        Some(f) => CallWindowProcW(Some(f), hwnd, msg, wp, lp),
        None => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

/// 把窗口摆在鼠标附近（居中，再夹进工作区）。
/// 尺寸按**鼠标所在那颗屏**的缩放算：窗口就开在那儿。
fn position(hwnd: HWND) {
    let mut pt = POINT::default();
    unsafe {
        let _ = GetCursorPos(&mut pt);
    }
    let mon = geom::work_area_at(pt.x, pt.y);
    let scale = mon.scale as f32 / 96.0;
    let r = |v: f32| (v * scale).round() as i32;
    // 传的是**外层**尺寸（含系统标题栏）：SetWindowPos 要的是整窗宽高
    let (w, h) = outer_size(scale);
    let min_x = mon.work.left + r(12.0);
    let min_y = mon.work.top + r(12.0);
    let max_x = (mon.work.right - w - r(12.0)).max(min_x);
    let max_y = (mon.work.bottom - h - r(12.0)).max(min_y);
    let x = (pt.x - w / 2).clamp(min_x, max_x);
    let y = (pt.y - h / 2).clamp(min_y, max_y);
    unsafe {
        let _ = SetWindowPos(hwnd, None, x, y, w, h, SWP_NOACTIVATE | SWP_SHOWWINDOW);
    }
}

// —— 绘制 ——

fn paint(hwnd: HWND) {
    let scale = display_scale();
    let (
        tab,
        page,
        hover,
        selected,
        editing,
        hotkey_edit,
        draft,
        orig,
        auto_on,
        auto_orig,
        notes_scroll,
        logo,
    ) = {
        let s = state().lock().unwrap();
        (
            s.tab,
            s.page,
            s.hover,
            s.selected,
            s.editing.clone(),
            s.hotkey_edit.clone(),
            s.draft.clone(),
            s.orig.clone(),
            s.autostart,
            s.autostart_orig,
            s.notes_scroll,
            s.logo,
        )
    };
    let is_dirty = draft != orig || auto_on != auto_orig;
    let has_update = crate::updater::has_update();
    let lay = layout(scale, tab, draft.boxes.len(), page, has_update);

    unsafe {
        let mut ps = PAINTSTRUCT::default();
        let hdc = BeginPaint(hwnd, &mut ps);
        // 双缓冲：先画在离屏位图上，画完一次性贴到窗口。
        // 直接往窗口上画是「先擦背景、再逐块画上去」，鼠标一动就重画一遍，
        // 用户能看见中间态 —— 那就是闪烁。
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
        // 开关这类曲线图形走像素直写的抗锯齿通道（没有离屏位图就自动退回 GDI）
        if let Some(b) = &buf {
            g.attach(b.surface());
        }

        let r = |v: f32| (v * scale).round() as i32;
        let c = Ctx {
            scale,
            sx: r(DSIDEBAR),
            cx: r(DSIDEBAR) + r(DPAD),
            cr: cw - r(DPAD),
        };
        let bg = bg_color();
        let col = Colors {
            bg,
            fg: theme::text_on(bg),
            // 次要文字：浅灰底上的小字本来就显得软，往深里收一点才立得住。
            // 0.78 ≈ 旧版 `rgba(0,0,0,.7)` 落在 #f9fafd 上的观感（≈ #4b4b4b），
            // 早先的 0.70 比它浅一档，说明文字看着发灰。
            muted: theme::mix(bg, theme::text_on(bg), 0.78),
            accent: theme::accent_on(bg),
            line: line_color(bg),
            sunken: sunken_color(bg),
        };

        // —— 底色 + 左侧导航 ——
        g.fill_rect(0, 0, cw, ch, bg);
        let sidebar = theme::mix(bg, col.fg, 0.045);
        g.fill_rect(0, 0, c.sx, ch, sidebar);
        // 侧栏顶部只剩一点留白：标题「设置面板」在系统标题栏上（见模块注释）
        for t in TABS {
            let Some(nr) = hit_rect(&lay, Hit::Nav(t)) else { continue };
            let active = t == tab;
            let hot = hover == Some(Hit::Nav(t));
            if active {
                g.fill_round_aa(
                    nr.left,
                    nr.top,
                    nr.right - nr.left,
                    nr.bottom - nr.top,
                    r(7.0),
                    theme::mix(bg, col.accent, 0.16),
                );
            } else if hot {
                g.fill_round_aa(
                    nr.left,
                    nr.top,
                    nr.right - nr.left,
                    nr.bottom - nr.top,
                    r(7.0),
                    theme::mix(bg, col.fg, 0.08),
                );
            }
            g.font(r(12.0), active);
            g.text(
                nr.left + r(12.0),
                nr.top,
                nr.right - nr.left - r(20.0),
                nr.bottom - nr.top,
                t.label(),
                if active { col.accent } else { col.fg },
                Align::Left,
            );
        }
        g.fill_rect(c.sx - 1, 0, 1, ch, col.line);

        // —— 当前页 ——
        // 内容区裁剪：收纳盒页是整页滚动的，滚出去的半行不能画到页头 / 页脚上。
        // 裁剪矩形用设备坐标（此时视口原点还是 0,0）。
        let (ctop, cbot) = content_band(scale);
        let _ = IntersectClipRect(dc, 0, ctop, cw, cbot);
        g.clip_y(Some((ctop, cbot)));
        // 外观 / 功能页整体上移，代码里的绝对坐标不用逐条改
        let dy = content_shift(tab, scale);
        if dy != 0 {
            let _ = SetViewportOrgEx(dc, 0, dy, None);
            g.viewport_y(dy);
        }
        match tab {
            Tab::Boxes => paint_boxes(
                &mut g, &c, &lay, &col, &draft, hover, selected, page, &editing,
            ),
            Tab::Main => paint_main(&mut g, &c, &lay, &col, &draft, hover),
            Tab::Look => paint_look(&mut g, &c, &lay, &col, &draft, hover),
            Tab::Features => paint_features(&mut g, &c, &lay, &col, &draft, hover, auto_on),
            Tab::Hotkeys => paint_hotkeys(
                &mut g,
                &c,
                &lay,
                &col,
                &draft,
                hover,
                hotkey_edit.as_ref(),
            ),
            Tab::About => paint_about(
                &mut g,
                &c,
                &lay,
                &col,
                hover,
                has_update,
                notes_scroll,
                logo,
            ),
        }
        if dy != 0 {
            let _ = SetViewportOrgEx(dc, 0, 0, None);
            g.viewport_y(0);
        }
        let _ = SelectClipRgn(dc, None);
        g.clip_y(None);

        // —— 页脚 ——
        let fy = ch - r(DFOOT);
        g.hline(c.sx, cw, fy, col.line);
        let hk_err = hotkey_edit.as_ref().and_then(|e| e.err.clone());
        if let Some(msg) = hk_err {
            // 快捷键校验没通过：把原因写在页脚左侧（比挤在行内更清楚）
            let avail = hit_rect(&lay, Hit::Apply)
                .map(|a| a.left - r(12.0) - c.cx)
                .unwrap_or(r(220.0))
                .max(r(80.0));
            g.font(r(11.0), false);
            let shown = ui::ellipsize(&msg, avail, |s| g.text_w(s));
            g.text(c.cx, fy, avail, r(DFOOT), &shown, (0xDC, 0x3F, 0x3F), Align::Left);
        } else if is_dirty {
            g.font(r(11.0), false);
            g.text(
                c.cx,
                fy,
                r(220.0),
                r(DFOOT),
                "有未应用的修改",
                col.accent,
                Align::Left,
            );
        }
        for (hit, label, kind) in [
            (Hit::Apply, "应用", if is_dirty { 1 } else { 0 }),
            (Hit::Cancel, "取消", 1),
            (Hit::Ok, "确定", 2),
        ] {
            if let Some(rect) = hit_rect(&lay, hit) {
                draw_button(&mut g, &c, &col, rect, label, kind, hover == Some(hit));
            }
        }

        // 一次性贴到窗口：用户只看到画完的一帧，中间态不会露出来
        drop(g);
        if let Some(b) = &buf {
            b.blit_to(hdc);
        }
        let _ = EndPaint(hwnd, &ps);
    }
}

#[allow(clippy::too_many_arguments)]
fn paint_boxes(
    g: &mut Gfx,
    c: &Ctx,
    lay: &Layout,
    col: &Colors,
    draft: &config::Config,
    hover: Option<Hit>,
    selected: usize,
    _page: i32,
    editing: &Option<String>,
) {
    let r = |v: f32| c.r(v);
    let (top, _bottom) = content_band(c.scale);

    if draft.boxes.is_empty() {
        // 提示画在「+」按钮**下面**：按钮就在内容区顶上，原来提示画在 36 处
        // 正好和按钮叠在一起（空列表时才看得到，一直没人发现）。
        g.font(r(12.0), false);
        g.text(
            c.cx,
            top + r(DADD_GAP + DADD_H + 14.0),
            c.cr - c.cx,
            r(24.0),
            "还没有收纳盒。点上面的「+」新建一个。",
            col.muted,
            Align::Left,
        );
    }

    for (k, row) in lay.rows.iter().enumerate() {
        let i = k;
        let Some(b) = draft.boxes.get(i) else { continue };
        let hot = matches!(
            hover,
            Some(Hit::BoxRow(j)) | Some(Hit::BoxName(j)) | Some(Hit::BoxIcon(j))
                | Some(Hit::BoxDissolve(j)) | Some(Hit::BoxDelete(j))
                | Some(Hit::BoxUp(j)) | Some(Hit::BoxDown(j)) if j == i
        );
        let row_bg = if i == selected {
            theme::mix(col.bg, col.accent, 0.14)
        } else if hot {
            theme::mix(col.bg, col.fg, 0.08)
        } else {
            col.bg
        };
        if i == selected || hot {
            g.fill_round_aa(
                row.left,
                row.top,
                row.right - row.left,
                row.bottom - row.top,
                r(8.0),
                row_bg,
            );
        }
        if i == selected {
            g.fill_round_aa(
                row.left + r(2.0),
                row.top + r(10.0),
                r(3.0),
                row.bottom - row.top - r(20.0),
                r(1.5),
                col.accent,
            );
        }

        // 图标
        if let Some(ir) = hit_rect(lay, Hit::BoxIcon(i)) {
            draw_box_icon(
                g,
                ir,
                b,
                row_bg,
                col.fg,
                hover == Some(Hit::BoxIcon(i)),
                c.scale,
            );
        }

        // 名字（正在编辑的那一行由 EDIT 自己显示）
        if editing.as_deref() != Some(b.id.as_str()) {
            if let Some(nr) = hit_rect(lay, Hit::BoxName(i)) {
                if hover == Some(Hit::BoxName(i)) {
                    g.fill_round_aa(
                        nr.left,
                        nr.top,
                        nr.right - nr.left,
                        nr.bottom - nr.top,
                        r(6.0),
                        theme::mix(row_bg, col.fg, 0.06),
                    );
                }
                g.font(r(12.0), false);
                let tw = (nr.right - nr.left - r(12.0)).max(r(20.0));
                let shown = ui::ellipsize(&b.name, tw, |s| g.text_w(s));
                g.text(
                    nr.left + r(6.0),
                    nr.top,
                    tw,
                    nr.bottom - nr.top,
                    &shown,
                    col.fg,
                    Align::Left,
                );
            }
        }

        // 解散 / 删除：放在名字右边、上下箭头左边。
        // 「解散」把盒子里的图标放回桌面（盒子留着），空盒子时灰掉；
        // 「删除」只删空盒子，里面有图标就弹提示让先解散。
        for (hit, label, enabled) in [
            (
                Hit::BoxDissolve(i),
                "解散收纳盒",
                config::count_items(&b.id) > 0,
            ),
            (Hit::BoxDelete(i), "删除收纳盒", true),
        ] {
            let Some(br) = hit_rect(lay, hit) else { continue };
            draw_row_button(g, c, col, br, label, hover == Some(hit), enabled);
        }

        // 上移 / 下移：标准 ⬆ / ⬇ 比例的蓝色实心箭头（见 ui::Gfx::arrow）。
        // 普通态 = 完整强调蓝（浅底 #2F6FEB / 深底 #6CA8FF），
        // 悬停态 = 往文字色靠一点做加深反馈，禁用态 = 灰。
        // 之前用 mix(bg, accent, 0.45) 得到的是发灰的淡蓝，加上画刷被换空，
        // 实际渲染成黑色空心轮廓 —— 这里直接用强调色。
        let last = draft.boxes.len().saturating_sub(1);
        for (hit, up, on) in [
            (Hit::BoxUp(i), true, i > 0),
            (Hit::BoxDown(i), false, i < last),
        ] {
            let Some(ar) = hit_rect(lay, hit) else { continue };
            let ah = hover == Some(hit);
            let hover_bg = theme::mix(col.bg, col.accent, 0.2);
            if ah && on {
                g.fill_round_aa(
                    ar.left,
                    ar.top,
                    ar.right - ar.left,
                    ar.bottom - ar.top,
                    r(6.0),
                    hover_bg,
                );
            }
            let bg_here = if ah && on { hover_bg } else { col.bg };
            let color = if !on {
                theme::muted_on(bg_here)
            } else if ah {
                // 浅底往黑靠 = 深蓝，深底往白靠 = 亮蓝，两种主题都有「按下去」的反馈
                theme::mix(col.accent, theme::text_on(bg_here), 0.20)
            } else {
                col.accent
            };
            g.arrow(
                (ar.left + ar.right) / 2,
                (ar.top + ar.bottom) / 2,
                // 外接框 16×20 → 12.8×16（缩小 20%）：原来贴着格子边显得太满，
                // 缩一号后留白更匀，蓝色实心也不至于糊成一块。
                r(12.8),
                r(16.0),
                up,
                color,
                r(5.6), // 箭杆整宽：约为头宽的 44%，跟 ⬆ / ⬇ 一致
            );
        }
    }

    // 「+」新建收纳盒（列表正下方，水平居中）
    if let Some(ar) = hit_rect(lay, Hit::NewBox) {
        draw_add_button(g, c, col, ar, hover == Some(Hit::NewBox));
    }

    // 右侧滚动条（盒子多到装不下时才有）
    if let Some((track, thumb)) = lay.scrollbar {
        let hot = hover == Some(Hit::Scrollbar);
        let tw = track.right - track.left;
        g.fill_round_aa(
            track.left,
            track.top,
            tw,
            track.bottom - track.top,
            tw / 2,
            theme::mix(col.bg, col.fg, 0.06),
        );
        g.fill_round_aa(
            thumb.left,
            thumb.top,
            tw,
            thumb.bottom - thumb.top,
            tw / 2,
            if hot {
                theme::mix(col.fg, col.bg, 0.25)
            } else {
                theme::mix(col.fg, col.bg, 0.42)
            },
        );
    }
}

/// 「主界面模式」页：主界面模式（含隐藏名称）/ Dock 位置 / Dock 图标大小
fn paint_main(
    g: &mut Gfx,
    c: &Ctx,
    lay: &Layout,
    col: &Colors,
    draft: &config::Config,
    hover: Option<Hit>,
) {
    let r = |v: f32| c.r(v);
    let dock_on = draft.bar.desktop;
    let tb_edge = crate::taskbar::edge();

    // —— 主界面模式：任务栏模式 / Dock 模式 / 隐藏盒子名称，三张卡片一行 ——
    if let Some(m) = hit_rect(lay, Hit::Mode(false)) {
        group_title(
            g,
            c,
            col,
            m.top - r(DMAIN_TITLE_TO_CARD) - r(DMAIN_TITLE_H),
            "主界面模式",
            true,
        );
    }
    for (val, label) in [(false, "任务栏模式"), (true, "Dock 模式")] {
        let Some(mr) = hit_rect(lay, Hit::Mode(val)) else {
            continue;
        };
        draw_option_card(
            g,
            c,
            col,
            mr,
            label,
            false,
            draft.bar.desktop == val,
            true,
            hover == Some(Hit::Mode(val)),
        );
    }
    if let Some(mr) = hit_rect(lay, Hit::Switch(Setting::HideLabel)) {
        draw_option_card(
            g,
            c,
            col,
            mr,
            "隐藏盒子名称",
            true,
            draft.bar_hide_label,
            true,
            hover == Some(Hit::Switch(Setting::HideLabel)),
        );
    }

    // —— Dock 位置：左 / 底 / 右，三张卡片 ——
    // 不选 Dock 模式时整块灰掉；Windows 任务栏已经占着的那条边也灰掉 ——
    // 长条和任务栏挤在同一条边上，两家会互相顶掉。
    if let Some(m) = hit_rect(lay, Hit::Dock(config::DockSide::Left)) {
        group_title(
            g,
            c,
            col,
            m.top - r(DMAIN_TITLE_TO_CARD) - r(DMAIN_TITLE_H),
            "Dock 位置",
            dock_on,
        );
    }
    for side in config::DockSide::ALL {
        let Some(mr) = hit_rect(lay, Hit::Dock(side)) else {
            continue;
        };
        let usable = dock_on && tb_edge != Some(side.edge());
        draw_option_card(
            g,
            c,
            col,
            mr,
            side.label(),
            false,
            usable && draft.bar.dock == side,
            usable,
            usable && hover == Some(Hit::Dock(side)),
        );
    }

    // —— Dock 图标大小：一整条滑块 + 右端当前像素值 ——
    // 只影响 Dock 模式贴屏幕左/右时的图标（上下贴边是横排，图标由任务栏厚度决定）。
    if let Some(mr) = hit_rect(lay, Hit::DockSize) {
        group_title(
            g,
            c,
            col,
            mr.top - r(DMAIN_TITLE_TO_CARD) - r(DMAIN_TITLE_H),
            "Dock 图标大小",
            dock_on,
        );
        let (tl, tr) = dock_slider_track(c.cx, c.cr, c.scale);
        let size = draft.bar.dock_icon_px();
        let cy = mr.top + (mr.bottom - mr.top) / 2;
        let th = r(DSLIDER_H).max(2);
        g.fill_round_aa(
            tl,
            cy - th / 2,
            tr - tl,
            th,
            th / 2,
            theme::mix(col.bg, col.fg, 0.16),
        );
        let kx = dock_px_x(size, tl, tr);
        if kx > tl {
            g.fill_round_aa(
                tl,
                cy - th / 2,
                kx - tl,
                th,
                th / 2,
                if dock_on {
                    col.accent
                } else {
                    theme::mix(col.bg, col.fg, 0.32)
                },
            );
        }
        let kd = r(DSLIDER_KNOB);
        let k = kd / 2;
        g.fill_round_aa(
            kx - k,
            cy - k,
            kd,
            kd,
            k,
            if dock_on {
                col.accent
            } else {
                theme::mix(col.bg, col.fg, 0.45)
            },
        );
        g.font(r(11.0), false);
        g.text(
            tr + r(8.0),
            mr.top,
            (c.cr - tr - r(8.0)).max(r(30.0)),
            mr.bottom - mr.top,
            &format!("{size}px"),
            if dock_on { col.fg } else { theme::muted_on(col.bg) },
            Align::Right,
        );
    }
}

fn paint_look(
    g: &mut Gfx,
    c: &Ctx,
    lay: &Layout,
    col: &Colors,
    draft: &config::Config,
    hover: Option<Hit>,
) {
    let r = |v: f32| c.r(v);

    // 背景颜色（收纳盒 / 弹出窗口各一个色块）
    // 透明度那一项已经去掉：面板固定完全不透明，这里直接从内容区顶部开始。
    g.font(r(12.0), false);
    g.text(
        c.cx,
        r(110.0),
        r(200.0),
        r(22.0),
        "背景颜色",
        col.fg,
        Align::Left,
    );
    if let Some(rr) = hit_rect(lay, Hit::ResetColor) {
        let hot = hover == Some(Hit::ResetColor);
        g.font(r(10.0), false);
        g.text(
            rr.left,
            rr.top,
            rr.right - rr.left,
            rr.bottom - rr.top,
            "恢复默认",
            if hot { col.accent } else { col.muted },
            Align::Right,
        );
    }
    for (target, label) in [(ColorTarget::Box, "收纳盒"), (ColorTarget::Panel, "弹出窗口")] {
        let Some(rect) = hit_rect(lay, Hit::Swatch(target)) else { continue };
        let hex = match target {
            ColorTarget::Box => &draft.box_bg,
            ColorTarget::Panel => &draft.panel_bg,
        };
        let rgb = crate::util::parse_hex(hex).unwrap_or((0x5A, 0x60, 0x6B));
        let hot = hover == Some(Hit::Swatch(target));
        let sh = rect.bottom - rect.top;
        let cw = rect.right - rect.left;

        // 和「主界面模式」的选项卡同一套外观：浅底 + 1px 常态描边，圆角 6，
        // 悬停只把底色压深一档、边框不动。色块相当于选项卡右边那颗单选点，
        // 这里挪到左边当「图标」，名称与色值的字号也跟选项卡标题对齐。
        let rad = r(6.0);
        g.fill_round_aa(
            rect.left,
            rect.top,
            cw,
            sh,
            rad,
            if hot {
                theme::mix(col.sunken, col.fg, 0.06)
            } else {
                col.sunken
            },
        );
        g.stroke_round_aa(rect.left, rect.top, cw, sh, rad, col.line, 1);

        let sw = r(24.0);
        g.swatch(rect.left + r(12.0), rect.top + (sh - sw) / 2, sw, sw, rgb);
        g.font(r(12.0), false);
        g.text(
            rect.left + r(46.0),
            rect.top,
            r(110.0),
            sh,
            label,
            col.fg,
            Align::Left,
        );
        g.font(r(12.0), false);
        g.text(
            rect.left + r(46.0),
            rect.top,
            cw - r(58.0),
            sh,
            &hex.to_uppercase(),
            col.muted,
            Align::Right,
        );
    }

    draw_switch_row(
        g,
        c,
        lay,
        col,
        Hit::Switch(Setting::Acrylic),
        "毛玻璃",
        draft.panel_acrylic,
    );
    draw_switch_row(
        g,
        c,
        lay,
        col,
        Hit::Switch(Setting::Radius),
        "窗口圆角",
        draft.panel_radius,
    );
}

fn paint_features(
    g: &mut Gfx,
    c: &Ctx,
    lay: &Layout,
    col: &Colors,
    draft: &config::Config,
    hover: Option<Hit>,
    auto_on: bool,
) {
    let r = |v: f32| c.r(v);

    draw_switch_row(
        g,
        c,
        lay,
        col,
        Hit::Switch(Setting::Autostart),
        "开机自启",
        auto_on,
    );
    draw_switch_row(
        g,
        c,
        lay,
        col,
        Hit::Switch(Setting::Topmost),
        "总是置顶",
        draft.bar.topmost,
    );
    draw_switch_row(
        g,
        c,
        lay,
        col,
        Hit::Switch(Setting::Diagnostics),
        "打印诊断信息",
        draft.diagnostics,
    );

    // 存储位置：标签与上面的开关行同款（12px 常规），路径紧跟其后，按钮在右端同一行
    let btn = hit_rect(lay, Hit::OpenDir).unwrap_or_default();
    // 各行开关中心：139 / 187 / 235，下一行应为 283，所以标签顶边 272（行高 22）。
    let row_y = r(272.0);
    let row_h = r(22.0);
    g.font(r(12.0), false);
    g.text(c.cx, row_y, r(200.0), row_h, "存储位置", col.fg, Align::Left);
    let label_w = g.text_w("存储位置");
    let gap = r(12.0);
    let path_x = c.cx + label_w + gap;
    let pw = (btn.left - path_x - r(10.0)).max(r(60.0));
    let dir = config::root_dir().display().to_string();
    g.font(r(11.0), false);
    let shown = ui::ellipsize(&dir, pw, |s| g.text_w(s));
    g.text(path_x, row_y, pw, row_h, &shown, col.muted, Align::Left);
    if let Some(rect) = hit_rect(lay, Hit::OpenDir) {
        draw_button(g, c, col, rect, "打开目录", 1, hover == Some(Hit::OpenDir));
    }
}

fn paint_about(
    g: &mut Gfx,
    c: &Ctx,
    lay: &Layout,
    col: &Colors,
    hover: Option<Hit>,
    has_update: bool,
    notes_scroll: usize,
    logo: LogoAnim,
) {
    let r = |v: f32| c.r(v);

    // —— 顶部一块浅色圆角卡片：名称 + 版本号一行、简介一行，都居中 ——
    // 名称和版本号同一档字（12px 常规），只靠颜色分主次：名称正文色、版本号
    // 次要色。早先名称是 17px 粗体，比下面那句简介抢眼得多，整块看着像
    // 「标题 + 别的东西」，用户要的是几行一样大。
    let card = RECT {
        left: c.cx,
        top: r(DABOUT_CARD_TOP),
        right: c.cr,
        bottom: r(DABOUT_CARD_TOP) + r(DABOUT_CARD_H),
    };
    let rad = r(10.0);
    g.fill_round_aa(
        card.left,
        card.top,
        card.right - card.left,
        card.bottom - card.top,
        rad,
        col.sunken,
    );
    g.stroke_round_aa(
        card.left,
        card.top,
        card.right - card.left,
        card.bottom - card.top,
        rad,
        col.line,
        1,
    );

    // 名称 + 版本号这一行 14px，比下面那句简介大一档（简介仍是 12px）
    g.font(r(14.0), false);
    let name = "LightBox";
    let ver = format!("v{}", env!("CARGO_PKG_VERSION"));
    let name_w = g.text_w(name);
    let ver_w = g.text_w(&ver);
    let gap = r(8.0);
    let mid = (card.left + card.right) / 2;
    let x0 = mid - (name_w + gap + ver_w) / 2;
    g.text(
        x0,
        r(DABOUT_NAME_Y),
        name_w,
        r(20.0),
        name,
        col.fg,
        Align::Left,
    );
    g.text(
        x0 + name_w + gap,
        r(DABOUT_NAME_Y),
        ver_w,
        r(20.0),
        &ver,
        col.muted,
        Align::Left,
    );
    // 一句简介：下一行，同样居中；字号回到 12px（不能沿用上面那行的 14px）
    g.font(r(12.0), false);
    g.text(
        card.left,
        r(DABOUT_TAGLINE_Y),
        card.right - card.left,
        r(20.0),
        ABOUT_TAGLINE,
        col.muted,
        Align::Center,
    );

    // 网址和更新状态共用同一列起点：没有新版本时状态是「已是最新版本」，
    // 两行文字因此上下对齐。按钮也同款同宽（见 layout 里的命中区）。
    let tx = c.cx + r(120.0);
    let tw = (c.cr - tx).max(r(40.0));
    if let Some(rect) = hit_rect(lay, Hit::OpenLink) {
        draw_button(
            g,
            c,
            col,
            rect,
            "开源链接",
            1,
            hover == Some(Hit::OpenLink),
        );
    }
    let hot = hover == Some(Hit::OpenLink);
    g.font(r(12.0), true);
    let shown_url = ui::ellipsize(ABOUT_ROWS[0].1, tw, |s| g.text_w(s));
    g.text(
        tx,
        r(DABOUT_ROW1_Y),
        tw,
        r(34.0),
        &shown_url,
        if hot {
            theme::mix(col.accent, col.fg, 0.2)
        } else {
            col.accent
        },
        Align::Left,
    );

    if let Some(rect) = hit_rect(lay, Hit::CheckUpdate) {
        draw_button(
            g,
            c,
            col,
            rect,
            "检查更新",
            1,
            hover == Some(Hit::CheckUpdate),
        );
    }
    if has_update {
        if let Some(rect) = hit_rect(lay, Hit::Download) {
            draw_update_button(g, c, col, rect, hover == Some(Hit::Download));
        }
        paint_download_progress(g, c, col);
    }
    let (status, accent) = update_status();
    let stx = if has_update {
        c.cx + r(244.0)
    } else {
        tx
    };
    let manual = manual_link_on(has_update);
    let mut sw = (c.cr - stx).max(r(40.0));
    if manual {
        // 给右端的「手动下载」让位，长文案自己省略
        sw = (sw - r(84.0)).max(r(40.0));
    }
    g.font(r(11.0), false);
    let shown = ui::ellipsize(&status, sw, |s| g.text_w(s));
    g.text(
        stx,
        r(DABOUT_ROW2_Y),
        sw,
        r(34.0),
        &shown,
        if accent { col.accent } else { col.muted },
        Align::Left,
    );
    if manual {
        if let Some(rect) = hit_rect(lay, Hit::ManualDownload) {
            g.text(
                rect.left,
                rect.top,
                rect.right - rect.left,
                rect.bottom - rect.top,
                "手动下载",
                if hover == Some(Hit::ManualDownload) {
                    theme::mix(col.accent, col.fg, 0.25)
                } else {
                    col.accent
                },
                Align::Right,
            );
        }
    }

    // 有更新时在按钮下方展示清单里的完整信息（滚轮可翻）
    if has_update {
        paint_update_box(g, c, col, notes_scroll);
    } else {
        // 没有更新说明时这块本来是空的，放一枚会吐字母的收纳盒
        paint_logo(g, c, col, logo);
    }
}

/// 关于页底部的收纳盒 + 从它嘴里飞出来的「LightBox」。
///
/// 绘制顺序是**先字母后盒子**：字母起点在盒口中心，被后画的盒子盖住，
/// 看着就像从盒子里冒出来；收起时反向缩回同一个点，等于被吞回去。
fn paint_logo(g: &mut Gfx, c: &Ctx, col: &Colors, anim: LogoAnim) {
    let r = |v: f32| c.r(v);
    let (_, cbot) = content_band(c.scale);
    let mid = (c.cx + c.cr) / 2;
    // 悬停时底边不动、往上长 6px（量化到整数像素，图标位图按尺寸缓存，别让它每帧新建）
    let grow = (anim.hover * r(6.0) as f32).round() as i32;
    let side = r(DLOGO) + grow;
    if side <= 0 {
        return;
    }
    let left = mid - side / 2;
    // 底边不贴内容区下沿，往上让出 `DLOGO_LIFT`，否则悬停光晕的下半圈会被裁剪区切掉
    let top = cbot - r(DLOGO_LIFT) - side;

    // 关于页整页被视口原点整体上移过（见 content_shift）。这里一律按**屏幕**坐标算，
    // 所以先把视口偏移临时清掉，画完再还原 —— 否则图标会比命中区高出 10px，
    // 而且位图贴图到底吃不吃视口偏移不用再赌。
    let dy = content_shift(Tab::About, c.scale);
    if dy != 0 {
        unsafe {
            let _ = SetViewportOrgEx(g.hdc, 0, 0, None);
        }
        g.viewport_y(0);
    }

    // 光晕：没有 alpha 通道，只能往背景色里混主色来假装「柔和」
    if anim.hover > 0.01 {
        let k = 0.10 * anim.hover;
        g.fill_round_aa(
            left - r(10.0),
            top - r(10.0),
            side + r(20.0),
            side + r(20.0),
            r(30.0),
            theme::mix(col.bg, col.accent, k),
        );
        g.fill_round_aa(
            left - r(5.0),
            top - r(5.0),
            side + r(10.0),
            side + r(10.0),
            r(24.0),
            theme::mix(col.bg, col.accent, k * 1.6),
        );
    }

    paint_logo_letters(g, c, col, anim, mid, top, side);

    // 默认「收纳盒」图标（蓝盒身 + 浅蓝盒盖 + 白卡扣），和任务栏胶囊、列表里是同一枚。
    // 这里必须**按 alpha 逐像素混**：图标四周是透明的，悬停光晕就画在它下面，
    // 走「烤进纯色背板再 BitBlt」会盖出一块底色方块（见 Gfx::draw_bgra）。
    let glyph = icons::box_glyph(side);
    g.draw_bgra(
        left + (side - glyph.w) / 2,
        top + (side - glyph.h) / 2,
        glyph.w,
        glyph.h,
        &glyph.px,
    );

    // 还原视口偏移，后面（页脚等）还要接着按平移后的坐标画
    if dy != 0 {
        unsafe {
            let _ = SetViewportOrgEx(g.hdc, 0, dy, None);
        }
        g.viewport_y(dy);
    }
}

/// 八个字母：各自从盒口飞到自己那一格，中间高两边低排成一道弧
fn paint_logo_letters(
    g: &mut Gfx,
    c: &Ctx,
    col: &Colors,
    anim: LogoAnim,
    mid: i32,
    top: i32,
    side: i32,
) {
    let r = |v: f32| c.r(v);
    // 字号 / 步距 / 字框 / 弧高按 18→36 等比翻倍（用户 2026-11-26 要求放大 2 倍）：
    // 8 个字母 × 44 步距 ≈ 352px，内容区宽 476px，两侧还留得下余量。
    let step = r(44.0);
    let fh = r(56.0);
    // 起点：盒口中心（落后画的盒子挡住，看不见）
    let y0 = top + side / 2 - fh / 2;
    // 终点：盒子上方一条浅弧
    let y1 = top - r(8.0) - fh;
    let n = (LOGO_WORD.len() - 1) as f32;
    g.font(r(36.0), true);
    for (i, word) in LOGO_WORD.iter().enumerate() {
        let p = anim.letter_p(i);
        if p <= 0.002 {
            continue;
        }
        let t = i as f32 / n;
        // 弧顶在中间：中间的字多飞 20px 高
        let arc = ((t * std::f32::consts::PI).sin() * r(20.0) as f32).round() as i32;
        let slot_x = mid + (((i as f32) - n / 2.0) * step as f32).round() as i32;
        let x = lerp_i(mid - step / 2, slot_x, p);
        let y = lerp_i(y0, y1 - arc, p);
        // 颜色从背景色「淡入」到实色 —— 没有 alpha，这样等于淡入
        let color = theme::mix(col.bg, LOGO_COLORS[i], p.clamp(0.0, 1.0));
        g.text(x, y, step, fh, word, color, Align::Center);
    }
}

/// 关于页「更新信息」文本框的内容：第一行版本 + 日期，之后一行一条说明。
fn update_notes_lines() -> Vec<String> {
    let Some(m) = crate::updater::latest_manifest() else {
        return Vec::new();
    };
    let head = if m.date.is_empty() {
        format!("发现新版本 v{}", m.latest)
    } else {
        format!("发现新版本 v{}（{}）", m.latest, m.date)
    };
    let mut out = vec![head];
    for n in &m.notes {
        out.push(format!("· {n}"));
    }
    if out.len() == 1 {
        out.push("（版本清单里没有更新说明）".into());
    }
    out
}

/// 文本框里一屏能放几行说明（标题行另算）
fn notes_visible(scale: f32) -> usize {
    let r = |v: f32| (v * scale).round() as i32;
    let first = r(DNOTES_TOP) + r(8.0) + r(26.0);
    let bottom = r(DNOTES_BOTTOM) - r(8.0);
    let lh = r(DNOTES_LINE).max(1);
    ((bottom - first) / lh).max(1) as usize
}

/// 画「更新信息」文本框。
/// 用自绘而不是真 EDIT：这里只是展示，不需要输入/复制，也省掉分层窗口挂控件的坑。
fn paint_update_box(g: &mut Gfx, c: &Ctx, col: &Colors, scroll: usize) {
    let r = |v: f32| c.r(v);
    let x = c.cx;
    let y = r(DNOTES_TOP);
    let w = c.cr - c.cx;
    let h = r(DNOTES_BOTTOM) - y;
    if w <= 0 || h <= 0 {
        return;
    }
    g.fill_round_aa(x, y, w, h, r(8.0), col.sunken);
    g.stroke_round_aa(x, y, w, h, r(8.0), col.line, 1);

    let lines = update_notes_lines();
    if lines.is_empty() {
        return;
    }
    let pad = r(12.0);
    let inner_w = w - pad * 2;
    let body = &lines[1..];
    let visible = notes_visible(c.scale);
    let start = scroll.min(body.len().saturating_sub(visible));
    let more = start + visible < body.len();

    // 标题行（右侧留一块给「滚轮查看更多」提示）
    let hint_w = r(96.0);
    let head_w = (inner_w - hint_w).max(r(40.0));
    g.font(r(12.0), true);
    let head = ui::ellipsize(&lines[0], head_w, |s| g.text_w(s));
    g.text(
        x + pad,
        y + r(8.0),
        head_w,
        r(20.0),
        &head,
        col.accent,
        Align::Left,
    );
    if more {
        g.font(r(10.0), false);
        g.text(
            x + w - pad - hint_w,
            y + r(9.0),
            hint_w,
            r(18.0),
            "滚轮查看更多",
            col.muted,
            Align::Right,
        );
    }

    let first = y + r(8.0) + r(26.0);
    let lh = r(DNOTES_LINE);
    g.font(r(11.0), false);
    for (i, line) in body.iter().skip(start).take(visible).enumerate() {
        let shown = ui::ellipsize(line, inner_w, |s| g.text_w(s));
        g.text(
            x + pad,
            first + (i as i32) * lh,
            inner_w,
            lh,
            &shown,
            col.fg,
            Align::Left,
        );
    }
}

/// 状态行右端的「手动下载」链接要不要出现。
///
/// 有新版、且没处在「校验 / 换文件」那一瞬间时都给这条出路：自动更新可能被
/// 杀软拦、程序目录不可写，光靠重试永远过不去；这时用户还能像以前一样，
/// 自己到发行版页面下 exe、退出程序覆盖（就是最早那条升级路径）。
fn manual_link_on(has_update: bool) -> bool {
    has_update
        && !matches!(
            crate::updater::phase(),
            crate::updater::Phase::Verifying | crate::updater::Phase::Applying
        )
}

/// 检查更新的状态文字（页面内显示，不弹模态框）
fn update_status() -> (String, bool) {
    use crate::updater::Phase;
    // 自动更新进行中：优先显示进度，别让用户以为点了一下没反应
    match crate::updater::phase() {
        Phase::Downloading => {
            let (got, total) = crate::updater::progress();
            let s = if total > 0 {
                format!("正在下载 {}%", (got as f64 / total as f64 * 100.0) as i32)
            } else {
                "正在下载…".to_string()
            };
            return (s, true);
        }
        Phase::Verifying => return ("正在校验安装包…".into(), true),
        Phase::Applying => return ("正在重启软件…".into(), true),
        Phase::Failed => {
            // 完整原因在弹框 / 日志里，这里只放第一行（放长文本会被截断成半句）
            let why = crate::updater::stage_text();
            let head = why.lines().next().unwrap_or("").trim().to_string();
            let s = if head.is_empty() {
                "更新失败，可再试一次".to_string()
            } else {
                format!("更新失败：{head}")
            };
            return (s, false);
        }
        Phase::Idle => {}
    }
    if crate::updater::is_busy() {
        return ("正在检查…".into(), false);
    }
    if !crate::updater::last_error().is_empty() {
        return ("检查失败（网络或地址问题）".into(), false);
    }
    if crate::updater::has_update() {
        let v = crate::updater::latest_manifest()
            .map(|m| m.latest)
            .unwrap_or_default();
        return (format!("发现新版本 v{v}"), true);
    }
    if crate::updater::latest_manifest().is_some() {
        return ("已是最新版本".into(), false);
    }
    ("点「检查更新」联网获取最新版本".into(), false)
}

/// 关于页第二个按钮：文案跟着自动更新流程走。
///
/// - 有新版且清单能自动更新 → 「立即更新」
/// - 清单只有下载页（老格式） → 仍是「下载新版」，点了开浏览器
/// - 下载中 → 「取消下载」（点了只停下载，不动已装好的程序）
fn draw_update_button(g: &mut Gfx, c: &Ctx, col: &Colors, rect: RECT, hot: bool) {
    use crate::updater::Phase;
    let (label, kind, enabled) = match crate::updater::phase() {
        Phase::Downloading => ("取消下载", 1, true),
        Phase::Verifying | Phase::Applying => ("正在更新…", 0, false),
        _ => (
            if crate::updater::updatable() {
                "立即更新"
            } else {
                "下载新版"
            },
            2,
            true,
        ),
    };
    draw_button(g, c, col, rect, label, kind, hot && enabled);
}

/// 下载进度条：贴在两个按钮下面那条 12px 的空档里（按钮底 274，说明框顶 286）。
///
/// 只有下载阶段才画 —— 校验和换文件都是一瞬间的事，画根不会动的条只会闪。
fn paint_download_progress(g: &mut Gfx, c: &Ctx, col: &Colors) {
    if crate::updater::phase() != crate::updater::Phase::Downloading {
        return;
    }
    let (got, total) = crate::updater::progress();
    if total == 0 {
        return;
    }
    let x = c.cx;
    let w = c.cr - c.cx;
    if w <= 0 {
        return;
    }
    let y = c.r(DABOUT_ROW2_Y) + c.r(34.0) + c.r(4.0);
    let h = c.r(3.0).max(1);
    g.fill_round_aa(x, y, w, h, h / 2, theme::mix(col.bg, col.fg, 0.10));
    let p = (got as f64 / total as f64).clamp(0.0, 1.0);
    let fill = ((w as f64) * p).round() as i32;
    if fill >= h {
        g.fill_round_aa(x, y, fill, h, h / 2, col.accent);
    }
}

/// 一行开关：左边标题，右边开关
fn draw_switch_row(
    g: &mut Gfx,
    c: &Ctx,
    lay: &Layout,
    col: &Colors,
    hit: Hit,
    title: &str,
    on: bool,
) {
    let Some(rect) = hit_rect(lay, hit) else { return };
    let text_w = (rect.left - c.cx - c.r(16.0)).max(c.r(60.0));
    // 标题和开关**同一条基线**：标题框贴开关的上下中缝居中。
    // 早先标题画在开关上方 14（那时下面还有一行说明小字），说明去掉后
    // 标题就和开关错开半个行高，看着是歪的。
    let th = c.r(20.0);
    let ty = rect.top + (rect.bottom - rect.top - th) / 2;
    g.font(c.r(12.0), false);
    g.text(c.cx, ty, text_w, th, title, col.fg, Align::Left);
    g.switch(
        rect.left,
        rect.top,
        rect.right - rect.left,
        rect.bottom - rect.top,
        on,
    );
}

/// 分组小标题（12px 常规）。
///
/// `enabled` = false 时整块（标题 + 下面的选项）都灰掉：Dock 那一组在
/// 任务栏模式下就是这种状态。
fn group_title(g: &mut Gfx, c: &Ctx, col: &Colors, top: i32, title: &str, enabled: bool) {
    g.font(c.r(12.0), false);
    g.text(
        c.cx,
        top,
        (c.cr - c.cx).max(c.r(60.0)),
        c.r(DMAIN_TITLE_H),
        title,
        if enabled {
            col.fg
        } else {
            theme::muted_on(col.bg)
        },
        Align::Left,
    );
}

/// 一张选项卡片：左边文字、右端一枚圆点（单选）或方框（复选）。
///
/// 卡片本身是一圈细边框的浅底圆角矩形，整张都能点 —— 光让人去戳右边那颗
/// 小圆点太小气。`check` = true 画复选方框，否则画单选框。
fn draw_option_card(
    g: &mut Gfx,
    c: &Ctx,
    col: &Colors,
    rect: RECT,
    title: &str,
    check: bool,
    selected: bool,
    enabled: bool,
    hot: bool,
) {
    let r = |v: f32| c.r(v);
    let (x, y) = (rect.left, rect.top);
    let (w, h) = (rect.right - rect.left, rect.bottom - rect.top);

    // —— 卡片底 + 边框 ——
    // 禁用时底色几乎和页面融在一起、边框再淡一档，一眼看出这块动不了。
    // 悬停只把底色压深一档，边框始终保持常态色 —— 边框变色（尤其变强调色）
    // 会让整张卡片像被选中，和右边那颗单选点抢注意力。
    let bgc = if enabled {
        if hot {
            theme::mix(col.sunken, col.fg, 0.06)
        } else {
            col.sunken
        }
    } else {
        theme::mix(col.bg, col.fg, 0.03)
    };
    let border = if !enabled {
        theme::mix(col.bg, col.fg, 0.10)
    } else {
        col.line
    };
    let rad = r(6.0);
    g.fill_round_aa(x, y, w, h, rad, bgc);
    g.stroke_round_aa(x, y, w, h, rad, border, 1);

    // —— 文字 ——
    let d = r(18.0);
    let pad = r(12.0);
    let th = r(20.0);
    let ty = y + (h - th) / 2;
    let tw = (w - pad * 2 - d - r(6.0)).max(r(20.0));
    let tc = if enabled {
        col.fg
    } else {
        theme::muted_on(col.bg)
    };
    g.font(r(12.0), false);
    g.text(x + pad, ty, tw, th, title, tc, Align::Left);

    // —— 控件 ——
    let cx = rect.right - pad - d;
    let cy = rect.top + (h - d) / 2;
    if check {
        let brad = r(4.0).max(2);
        if selected {
            g.fill_round_aa(cx, cy, d, d, brad, col.accent);
            // 对勾的两段：比例按 18px 方框定，随边长等比走
            let p = |fx: f32, fy: f32| {
                (
                    cx + (d as f32 * fx).round() as i32,
                    cy + (d as f32 * fy).round() as i32,
                )
            };
            let (a, b, e) = (p(0.26, 0.52), p(0.44, 0.70), p(0.76, 0.32));
            let t = r(2.0).max(2);
            g.line_aa(a.0, a.1, b.0, b.1, theme::SNOW, t);
            g.line_aa(b.0, b.1, e.0, e.1, theme::SNOW, t);
        } else {
            g.fill_round_aa(cx, cy, d, d, brad, theme::mix(col.bg, col.fg, 0.05));
            let bd = theme::mix(col.bg, col.fg, 0.34);
            g.stroke_round_aa(cx, cy, d, d, brad, bd, r(2.0).max(1));
        }
        return;
    }

    // 圆环一直画：没选是灰环，选了是强调色环 + 中间一颗实心点
    // （不是「实心圆 + 白点」—— 浅底上那样子更像开关，不像单选框）
    let ring = if selected && enabled {
        col.accent
    } else if !enabled {
        theme::mix(col.bg, col.fg, 0.18)
    } else {
        theme::mix(col.bg, col.fg, 0.40)
    };
    // 圆环和圆点都走超采样光栅（`ui::Gfx::stroke_ring_aa`）：
    // 18px 的圆按像素中心算覆盖率会长成八边形，中间那颗 8px 的点更明显，
    // 用户看到的就是「中间有毛刺、不是正圆」。
    g.stroke_ring_aa(cx, cy, d, ring, r(2.0).max(1));
    if selected {
        let dot = r(8.0);
        let off = (d - dot) / 2;
        g.fill_disc_aa(
            cx + off,
            cy + off,
            dot,
            if enabled {
                col.accent
            } else {
                theme::mix(col.bg, col.fg, 0.28)
            },
        );
    }
}

/// 按钮：0 = 禁用，1 = 次要，2 = 主要（强调色）
fn draw_button(
    g: &mut Gfx,
    c: &Ctx,
    col: &Colors,
    rect: RECT,
    label: &str,
    kind: i32,
    hot: bool,
) {
    let (x, y) = (rect.left, rect.top);
    let (w, h) = (rect.right - rect.left, rect.bottom - rect.top);
    // 浅色底上：次要按钮用近白底 + 描边，和灰色页面明确分层；
    // 禁用态只用中灰文字，不再靠「把强调色变淡」区分（浅底上那样最容易糊在一起）
    let (fill, text, border) = match kind {
        2 => (
            if hot {
                theme::mix(col.accent, theme::SNOW, 0.12)
            } else {
                col.accent
            },
            theme::text_on(col.accent),
            None,
        ),
        1 => (
            if hot {
                theme::mix(col.sunken, col.accent, 0.08)
            } else {
                col.sunken
            },
            col.fg,
            Some(theme::mix(col.bg, col.fg, 0.24)),
        ),
        _ => (
            theme::mix(col.bg, col.fg, 0.05),
            theme::muted_on(col.bg),
            None,
        ),
    };
    // 圆角半径 5（不是 7）：26 高的按钮上 7 的圆弧太长，1 像素描边在弧上
    // 会摊成「一格深一格浅」，用户说的圆角颗粒感就是这么来的。收到 5 以后
    // 弧短了，描边在整条边上都是一个像素的墨，看着才干净（Windows 自己的
    // 按钮半径也是这个量级）。
    let radius = c.r(5.0);
    g.fill_round_aa(x, y, w, h, radius, fill);
    if let Some(bd) = border {
        g.stroke_round_aa(x, y, w, h, radius, bd, 1);
    }
    g.font(c.r(12.0), false);
    g.text(x, y, w, h, label, text, Align::Center);
}

/// 快捷键页：一列功能、一列按键绑定（点一下变输入框）、一列清除
fn paint_hotkeys(
    g: &mut Gfx,
    c: &Ctx,
    lay: &Layout,
    col: &Colors,
    draft: &config::Config,
    hover: Option<Hit>,
    edit: Option<&HotkeyEdit>,
) {
    let r = |v: f32| c.r(v);
    let (top, bottom) = content_band(c.scale);
    let hx = hotkey_cols(c.cx, c.cr, c.scale);
    // 白色卡片底，和侧栏 / 页面底色分开
    let card = theme::mix(col.bg, (255, 255, 255), 0.78);
    g.fill_round_aa(
        c.cx - r(10.0),
        top,
        (c.cr - c.cx) + r(20.0),
        bottom - top,
        r(10.0),
        card,
    );

    let header_h = r(HOTKEY_HEADER_H);
    g.font(r(11.0), false);
    g.text(
        hx.col1_l,
        top,
        hx.col1_r - hx.col1_l,
        header_h,
        "功能",
        col.muted,
        Align::Left,
    );
    g.text(
        hx.bind_l,
        top,
        hx.bind_w,
        header_h,
        "按键绑定",
        col.muted,
        Align::Left,
    );
    g.text(
        hx.del_l,
        top,
        hx.del_r - hx.del_l,
        header_h,
        "清除",
        col.muted,
        Align::Center,
    );
    g.hline(c.cx - r(2.0), c.cr + r(2.0), top + header_h - 1, col.line);

    // 每个收纳盒一行，最后一行是「模式切换」
    let targets = hotkey_targets(draft);
    for (i, row) in lay.rows.iter().enumerate() {
        let Some((target, item_label, hotkey)) = targets.get(i) else {
            continue;
        };
        let editing = edit.filter(|e| &e.target == target);
        let hover_bind = hover == Some(Hit::HotkeyBind(i));
        let hover_clear = hover == Some(Hit::HotkeyClear(i));
        if editing.is_some() || hover_bind || hover_clear {
            g.fill_round_aa(
                row.left + r(4.0),
                row.top + r(2.0),
                row.right - row.left - r(8.0),
                row.bottom - row.top - r(4.0),
                r(6.0),
                theme::mix(card, col.fg, if editing.is_some() { 0.05 } else { 0.035 }),
            );
        }

        // 第一列：功能（「模式切换」那一行用不带引号的短名）
        g.font(r(12.0), false);
        let title = if target == MODE_HOTKEY_TARGET {
            "模式切换"
        } else {
            item_label.as_str()
        };
        let tw = (hx.col1_r - hx.col1_l).max(r(20.0));
        let shown = ui::ellipsize(title, tw, |s| g.text_w(s));
        g.text(
            hx.col1_l,
            row.top,
            tw,
            row.bottom - row.top,
            &shown,
            col.fg,
            Align::Left,
        );

        // 第二列：按键绑定
        if let Some(ed) = editing {
            let field = RECT {
                left: hx.bind_l,
                top: row.top + r(7.0),
                right: hx.bind_l + hx.bind_w,
                bottom: row.top + r(35.0),
            };
            let fw = field.right - field.left;
            let fh = field.bottom - field.top;
            let border = if ed.err.is_some() {
                (0xDC, 0x3F, 0x3F)
            } else {
                col.accent
            };
            g.fill_round_aa(field.left, field.top, fw, fh, r(6.0), theme::SNOW);
            g.stroke_round_aa(field.left, field.top, fw, fh, r(6.0), border, 1);
            g.font(r(11.0), false);
            let (txt, color) = match ed.preview() {
                Some(s) => (s, col.fg),
                None => ("按下快捷键".to_string(), theme::muted_on(theme::SNOW)),
            };
            let iw = (fw - r(16.0)).max(r(20.0));
            let shown = ui::ellipsize(&txt, iw, |s| g.text_w(s));
            g.text(
                field.left + r(8.0),
                field.top,
                iw,
                fh,
                &shown,
                color,
                Align::Left,
            );

            let okr = RECT {
                left: hx.ok_l,
                top: row.top + r(8.0),
                right: hx.ok_l + hx.ok_w,
                bottom: row.top + r(34.0),
            };
            draw_button(g, c, col, okr, "确定", 2, hover == Some(Hit::HotkeyConfirm(i)));

            g.font(r(10.0), false);
            // 录制中这一行不画清除按钮，提示直接排到卡片右沿
            let hw = (hx.del_r - r(4.0) - hx.hint_l).max(r(20.0));
            g.text(
                hx.hint_l,
                row.top,
                hw,
                row.bottom - row.top,
                "ESC取消",
                col.muted,
                Align::Left,
            );
        } else {
            let label = hotkey
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty());
            draw_binding_pill(g, c, col, hx.bind_l, *row, hx.bind_w, label, hover_bind, card);

            // 第三列：清除这一项的快捷键绑定（功能本身不动）
            let can_clear = label.is_some();
            draw_clear_button(
                g,
                c,
                col,
                RECT {
                    left: hx.del_l,
                    top: row.top + r(2.0),
                    right: hx.del_r,
                    bottom: row.top + r(40.0),
                },
                hover_clear,
                can_clear,
            );
        }

        // 行分隔线
        g.hline(c.cx - r(2.0), c.cr + r(2.0), row.bottom - 1, col.line);
    }
}

/// 按键绑定胶囊：已设置显示组合键，未设置显示灰色「未设置」
fn draw_binding_pill(
    g: &mut Gfx,
    c: &Ctx,
    col: &Colors,
    x: i32,
    row: RECT,
    max_w: i32,
    label: Option<&str>,
    hot: bool,
    card: (u8, u8, u8),
) {
    let r = |v: f32| c.r(v);
    g.font(r(11.0), false);
    let text = label.unwrap_or("未设置");
    let tw = g.text_w(text);
    let w = (tw + r(18.0)).clamp(r(56.0), max_w);
    let h = r(28.0);
    let y = row.top + (row.bottom - row.top - h) / 2;
    let bg = match (label.is_some(), hot) {
        (true, true) => theme::mix(card, col.accent, 0.20),
        (true, false) => theme::mix(card, col.accent, 0.10),
        (false, true) => theme::mix(card, col.fg, 0.10),
        (false, false) => theme::mix(card, col.fg, 0.05),
    };
    g.fill_round_aa(x, y, w, h, r(6.0), bg);
    if label.is_some() && hot {
        g.stroke_round_aa(x, y, w, h, r(6.0), theme::mix(card, col.accent, 0.45), 1);
    }
    let fg = if label.is_some() {
        col.fg
    } else {
        col.muted
    };
    let shown = ui::ellipsize(text, w - r(10.0), |s| g.text_w(s));
    g.text(x, y, w, h, &shown, fg, Align::Center);
}

/// 第三列：垃圾桶图标（清除快捷键绑定）
fn draw_trash(g: &mut Gfx, c: &Ctx, cx: i32, cy: i32, color: (u8, u8, u8)) {
    let r = |v: f32| c.r(v);
    let w = r(12.0).max(8);
    let h = r(13.0).max(9);
    let x = cx - w / 2;
    let y = cy - h / 2;
    let t = r(1.4).max(1);
    // 盖与提手
    g.fill_rect(x - r(1.0), y + r(1.0), w + r(2.0), t, color);
    g.fill_rect(cx - w / 6, y - r(0.5), (w / 3).max(3), t, color);
    // 桶身
    g.stroke_round_aa(x, y + r(4.0), w, h - r(4.0), r(2.0), color, t);
    // 两条竖线
    let top = y + r(6.5);
    let bot = y + h - r(2.5);
    let vh = (bot - top).max(1);
    g.fill_rect(cx - w / 5 - t / 2, top, t, vh, color);
    g.fill_rect(cx + w / 5 - t / 2, top, t, vh, color);
}

fn draw_clear_button(
    g: &mut Gfx,
    c: &Ctx,
    col: &Colors,
    rect: RECT,
    hot: bool,
    enabled: bool,
) {
    let r = |v: f32| c.r(v);
    let (x, y) = (rect.left, rect.top);
    let (w, h) = (rect.right - rect.left, rect.bottom - rect.top);
    let hot = hot && enabled;
    if hot {
        g.fill_round_aa(
            x + r(8.0),
            y + r(4.0),
            w - r(16.0),
            h - r(8.0),
            r(6.0),
            theme::mix(col.bg, (0xDC, 0x3F, 0x3F), 0.12),
        );
    }
    let color = if !enabled {
        theme::mix(col.bg, col.fg, 0.26)
    } else if hot {
        (0xDC, 0x3F, 0x3F)
    } else {
        theme::mix(col.bg, col.fg, 0.60)
    };
    draw_trash(g, c, x + w / 2, y + h / 2, color);
}

fn draw_row_button(
    g: &mut Gfx,
    c: &Ctx,
    col: &Colors,
    rect: RECT,
    label: &str,
    hot: bool,
    enabled: bool,
) {
    let (x, y) = (rect.left, rect.top);
    let (w, h) = (rect.right - rect.left, rect.bottom - rect.top);
    let radius = c.r(6.0);
    // 只留文字，不画描边也不铺底色。
    //
    // 原来是一圈浅灰描边的实体小按钮：78 宽里塞 5 个汉字，为了不贴边把字号
    // 压到 10px —— 而这个尺寸在 100% 下本就偏虚，到 125% 又取整成 13，
    // 两颗屏一比就像「字变大了」；盒子名 12px 一路是 15，反而稳定。
    // 现在去掉边框（边框才是显得拥塞的主因），按钮加宽到 88、字回到 11px，
    // 只在悬停时浮一层淡蓝底提示可点。
    if hot && enabled {
        g.fill_round_aa(x, y, w, h, radius, theme::mix(col.bg, col.accent, 0.14));
    }
    let text = if !enabled {
        theme::muted_on(col.bg)
    } else if hot {
        col.accent
    } else {
        theme::mix(col.fg, col.bg, 0.12)
    };
    g.font(c.r(11.0), false);
    g.text(x, y, w, h, label, text, Align::Center);
}

/// 列表下方的「+」新建按钮：整条主色底（和页脚「确定」同一套蓝）+ 白色加号
fn draw_add_button(g: &mut Gfx, c: &Ctx, col: &Colors, rect: RECT, hot: bool) {
    let (x, y) = (rect.left, rect.top);
    let (w, h) = (rect.right - rect.left, rect.bottom - rect.top);
    let radius = c.r(7.0);
    let fill = if hot {
        theme::mix(col.accent, theme::SNOW, 0.12)
    } else {
        col.accent
    };
    g.fill_round_aa(x, y, w, h, radius, fill);
    let ink = theme::text_on(col.accent);
    let bar = c.r(14.0);
    let thick = (c.r(2.0)).max(1);
    let cxp = x + w / 2;
    let cyp = y + h / 2;
    g.fill_rect(cxp - bar / 2, cyp - thick / 2, bar, thick, ink);
    g.fill_rect(cxp - thick / 2, cyp - bar / 2, thick, bar, ink);
}

// —— 图标 ——

fn hash_str(s: &str) -> u64 {
    let mut h: u64 = 1469598103934665603;
    for &b in s.as_bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(1099511628211);
    }
    h
}

/// 盒子的自定义图标（解码后缓存）
fn box_icon_bitmap(b: &config::BoxConfig) -> Option<IconBmp> {
    let data = b.icon.as_ref()?;
    let key = format!("{}:{:x}", b.id, hash_str(data));
    {
        let cache = ICON_CACHE
            .get_or_init(|| Mutex::new(HashMap::new()))
            .lock()
            .unwrap();
        if let Some(hit) = cache.get(&key) {
            return hit.clone();
        }
    }
    let value = icons::decode_png_data_url(data);
    ICON_CACHE
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap()
        .insert(key, value.clone());
    value
}

fn draw_box_icon(
    g: &mut Gfx,
    rect: RECT,
    b: &config::BoxConfig,
    bg: (u8, u8, u8),
    fg: (u8, u8, u8),
    hot: bool,
    scale: f32,
) {
    let r = |v: f32| (v * scale).round() as i32;
    let side = rect.right - rect.left;
    // 悬停：图标那一格的底色压深一档（和名字悬停同一档），往外放 2px 让它在
    // 图标周围也露得出来 —— 图标本身几乎铺满整格。这个颜色必须同时交给
    // 下面的 blit_bgra 当合成底色：它按 SRCCOPY 逐像素覆盖，用行底色合成
    // 会把这块加深整个抹掉（之前「移上去没有任何变化」就是这里）。
    let cell_bg = if hot {
        theme::mix(bg, fg, 0.06)
    } else {
        bg
    };
    if hot {
        g.fill_round_aa(
            rect.left - r(2.0),
            rect.top - r(2.0),
            side + r(4.0),
            side + r(4.0),
            r(8.0),
            cell_bg,
        );
    }
    match box_icon_bitmap(b) {
        Some(src) => {
            let tmp = scale_fit(&src, side);
            blit_bgra(
                g.hdc,
                rect.left + (side - tmp.w) / 2,
                rect.top + (side - tmp.h) / 2,
                tmp.w,
                tmp.h,
                cell_bg,
                &tmp.px,
            );
        }
        None => {
            // 没有自定义图标 → 内置「收纳盒」图标（和任务栏胶囊、v0.9.33 一致）
            let glyph = icons::box_glyph(side);
            blit_bgra(
                g.hdc,
                rect.left + (side - glyph.w) / 2,
                rect.top + (side - glyph.h) / 2,
                glyph.w,
                glyph.h,
                cell_bg,
                &glyph.px,
            );
        }
    }
}

/// 等比缩放到不超过 size（允许轻微放大，小图标也别留空）
fn scale_fit(src: &IconBmp, size: i32) -> IconBmp {
    if src.w <= 0 || src.h <= 0 || size <= 0 {
        return IconBmp::empty(0, 0);
    }
    let k = size as f32 / src.w.max(src.h) as f32;
    let dw = ((src.w as f32) * k).round().max(1.0) as i32;
    let dh = ((src.h as f32) * k).round().max(1.0) as i32;
    if dw == src.w && dh == src.h {
        src.clone()
    } else {
        // 面积平均 / 双线性：原来那个「双线性」其实是取整点采样，
        // 图标缩小时圆角和细线全是锯齿
        crate::render::resample(src, dw, dh)
    }
}

/// 把一张非预乘 BGRA 图标贴到 GDI 上。
///
/// GDI 的 `BitBlt` 不做 alpha 混合，所以先在一张 DIB 里把图标和底色逐像素合成
/// （合完 alpha 全是 255），再一次性贴过去。
fn blit_bgra(dst: HDC, x: i32, y: i32, w: i32, h: i32, bg: (u8, u8, u8), px: &[u8]) {
    if w <= 0 || h <= 0 || px.len() < (w * h * 4) as usize {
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
        match CreateDIBSection(Some(mem), &bmi, DIB_RGB_COLORS, &mut bits, None, 0) {
            Ok(hbmp) => {
                if !bits.is_null() {
                    let out = std::slice::from_raw_parts_mut(bits as *mut u8, (w * h * 4) as usize);
                    for i in 0..(w * h) as usize {
                        let si = i * 4;
                        let a = px[si + 3] as u32;
                        let inv = 255 - a;
                        out[si] = ((px[si] as u32 * a + bg.2 as u32 * inv) / 255) as u8;
                        out[si + 1] = ((px[si + 1] as u32 * a + bg.1 as u32 * inv) / 255) as u8;
                        out[si + 2] = ((px[si + 2] as u32 * a + bg.0 as u32 * inv) / 255) as u8;
                        out[si + 3] = 255;
                    }
                    let old = SelectObject(mem, HGDIOBJ(hbmp.0));
                    let _ = BitBlt(dst, x, y, w, h, Some(mem), 0, 0, SRCCOPY);
                    SelectObject(mem, old);
                }
                let _ = DeleteObject(HGDIOBJ(hbmp.0));
                let _ = DeleteDC(mem);
            }
            Err(_) => {
                let _ = DeleteDC(mem);
            }
        }
        let _ = ReleaseDC(None, screen);
    }
}

// —— 交互 ——

fn on_mouse_down(hwnd: HWND, x: i32, y: i32) {
    let scale = display_scale();
    // 点别处 = 结束改名 / 字体输入（没在编辑时是空操作）
    commit_inline_edit();
    let hit = hit_at(x, y, scale);
    // 正在录制快捷键时的点击：
    //   点本行「确定」= 提交；点本行输入框 = 继续录；
    //   点别处 = 取消本次录制，然后照常处理这次点击（点击新一行的输入框则直接录新行）。
    // 注意：锁必须只在一条语句里拿完就放，绝不能持锁再调 cancel（会自死锁）。
    let edit_idx = {
        let s = state().lock().unwrap();
        s.hotkey_edit.as_ref().and_then(|e| {
            hotkey_targets(&s.draft)
                .iter()
                .position(|(id, _, _)| id == &e.target)
        })
    };
    if let Some(ei) = edit_idx {
        match hit {
            Some(Hit::HotkeyConfirm(j)) if j == ei => {
                confirm_hotkey_edit(j);
                return;
            }
            Some(Hit::HotkeyBind(j)) if j == ei => return,
            _ => {
                cancel_hotkey_edit();
                if let Some(Hit::HotkeyBind(j)) = hit {
                    start_hotkey_edit(j);
                    return;
                }
            }
        }
    }
    let Some(hit) = hit else {
        // 左栏空白处还能拖窗口（标题栏已经能拖了，这儿只是顺手）
        if x < (DSIDEBAR * scale).round() as i32 {
            start_window_drag(hwnd);
        }
        return;
    };
    if !clickable(hit) {
        return;
    }
    match hit {
        Hit::Nav(t) => {
            cancel_hotkey_edit();
            {
                let mut s = state().lock().unwrap();
                s.tab = t;
                s.hover = None;
                s.page = 0;
            }
            repaint();
        }
        Hit::BoxRow(i) => select_box(i),
        Hit::BoxName(i) => {
            select_box(i);
            start_edit(i);
        }
        Hit::HotkeyBind(i) => start_hotkey_edit(i),
        Hit::HotkeyConfirm(i) => confirm_hotkey_edit(i),
        Hit::HotkeyClear(i) => clear_hotkey(i),
        Hit::BoxIcon(i) => pick_icon(i),
        Hit::BoxDissolve(i) => dissolve_box(i),
        Hit::BoxDelete(i) => delete_box(i),
        Hit::NewBox => new_box(),
        Hit::Scrollbar => start_scroll_drag(hwnd, y),
        Hit::BoxUp(i) => move_box(i, -1),
        Hit::BoxDown(i) => move_box(i, 1),
        Hit::Swatch(target) => {
            let hex = {
                let s = state().lock().unwrap();
                match target {
                    ColorTarget::Box => s.draft.box_bg.clone(),
                    ColorTarget::Panel => s.draft.panel_bg.clone(),
                }
            };
            crate::picker::open(target, &hex, hwnd);
        }
        Hit::ResetColor => {
            {
                let mut s = state().lock().unwrap();
                s.draft.box_bg = config::default_box_bg();
                s.draft.panel_bg = config::default_panel_bg();
            }
            refresh_edit_brush();
            repaint();
        }
        Hit::Switch(setting) => toggle_switch(setting),
        Hit::Mode(desktop_mode) => {
            // 切到 Dock 模式时，上次选的那条边可能正被任务栏占着 → 换一条能用的；
            // 换过边要回中间，不然会带着旧边上的偏移贴到新边上
            let mut bar = state().lock().unwrap().draft.bar.clone();
            let before = bar.dock;
            bar.desktop = desktop_mode;
            normalize_dock(&mut bar);
            let changed = bar.dock != before;
            let mut s = state().lock().unwrap();
            s.draft.bar.desktop = desktop_mode;
            s.draft.bar.dock = bar.dock;
            if changed {
                s.draft.bar.x = 0;
                s.draft.bar.y = 0;
            }
            drop(s);
            repaint();
        }
        Hit::Dock(side) => {
            // 灰色项点了不生效：任务栏占着那条边，选了也是冲突
            let on = state().lock().unwrap().draft.bar.desktop;
            if !on || crate::taskbar::edge() == Some(side.edge()) {
                return;
            }
            {
                let mut s = state().lock().unwrap();
                if s.draft.bar.dock != side {
                    s.draft.bar.dock = side;
                    // 换边回中间：旧边上的偏移换到新边没有意义
                    s.draft.bar.x = 0;
                    s.draft.bar.y = 0;
                }
            }
            repaint();
        }
        Hit::DockSize => {
            // 按下即定位，之后按住横移连续调（松手在 on_mouse_up 里收尾）
            state().lock().unwrap().size_drag = true;
            unsafe {
                let _ = SetCapture(hwnd);
            }
            set_dock_size(x, scale);
        }
        Hit::OpenDir => {
            let dir = config::root_dir();
            let _ = desktop::shell_open(&dir.to_string_lossy());
        }
        Hit::CheckUpdate => crate::updater::check(false),
        Hit::Download => on_update_click(),
        Hit::ManualDownload => open_download_page(),
        Hit::OpenLink => {
            // 点链接直接用系统浏览器打开仓库
            let _ = desktop::shell_open(ABOUT_ROWS[0].1);
        }
        Hit::LogoBox => toggle_logo(hwnd),
        Hit::Apply => {
            if dirty() {
                apply_changes();
            }
        }
        Hit::Cancel => close(),
        Hit::Ok => {
            apply_changes();
            close();
        }
    }
}

fn on_mouse_up() {
    let was_dragging = {
        let mut s = state().lock().unwrap();
        let d = s.drag_win.is_some() || s.scroll_drag.is_some() || s.size_drag;
        s.drag_win = None;
        s.scroll_drag = None;
        s.size_drag = false;
        d
    };
    unsafe {
        let _ = ReleaseCapture();
    }
    if was_dragging {
        repaint();
    }
}

fn on_mouse_move(hwnd: HWND, x: i32, y: i32) {
    let scale = display_scale();

    if state().lock().unwrap().scroll_drag.is_some() {
        drag_scroll_to(y, scale);
        return;
    }

    // 按住滑块横移 = 连续调 Dock 图标大小
    if state().lock().unwrap().size_drag {
        set_dock_size(x, scale);
        return;
    }

    let drag_off = state().lock().unwrap().drag_win;
    if let Some(off) = drag_off {
        let mut pt = POINT::default();
        unsafe {
            let _ = GetCursorPos(&mut pt);
            let _ = SetWindowPos(
                hwnd,
                None,
                pt.x - off.x,
                pt.y - off.y,
                0,
                0,
                SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
            );
        }
        return;
    }

    let hit = hit_at(x, y, scale);
    let changed = {
        let mut s = state().lock().unwrap();
        if s.hover != hit {
            s.hover = hit;
            true
        } else {
            false
        }
    };
    if changed {
        // 滚动条拖的是位置，不是「点一下」——用箭头，别给手型
        let hand = hit.map_or(false, |h| clickable(h) && h != Hit::Scrollbar);
        unsafe {
            let cur = LoadCursorW(None, if hand { IDC_HAND } else { IDC_ARROW }).ok();
            let _ = SetCursor(cur);
        }
        repaint();
    }

    // 底座悬停：放大 + 光晕交给定时器做过渡，鼠标一移开就反向退回去
    let want = hit == Some(Hit::LogoBox);
    let start = {
        let mut s = state().lock().unwrap();
        let changed = s.logo.hover_on != want;
        if changed {
            s.logo.hover_on = want;
        }
        changed
    };
    if start {
        ensure_logo_timer(hwnd);
    }
}

fn on_wheel(delta: i16) {
    let scale = display_scale();
    let (tab, count, page, notes_scroll) = {
        let s = state().lock().unwrap();
        (s.tab, s.draft.boxes.len(), s.page, s.notes_scroll)
    };
    // 关于页：滚「更新信息」文本框。清单说明常有十条，一屏放不下。
    if tab == Tab::About {
        if !crate::updater::has_update() {
            return;
        }
        let lines = update_notes_lines().len().saturating_sub(1);
        let max_scroll = lines.saturating_sub(notes_visible(scale));
        let next = if delta > 0 {
            notes_scroll.saturating_sub(1)
        } else {
            (notes_scroll + 1).min(max_scroll)
        };
        if next != notes_scroll {
            state().lock().unwrap().notes_scroll = next;
            repaint();
        }
        return;
    }
    // 收纳盒页 / 快捷键页：滚整页
    let row_h = match tab {
        Tab::Boxes => DROW_H,
        Tab::Hotkeys => HOTKEY_ROW_H,
        _ => return,
    };
    // 名字输入框是独立子窗口，不跟着内容走：滚之前先提交，免得它悬在半空
    commit_inline_edit();
    let max_page = max_page_for(tab, scale, count);
    if max_page <= 0 {
        return;
    }
    // 一格滚轮 ≈ 3 行，跟系统设置的节奏接近
    let step = (row_h * scale * 3.0).round() as i32;
    let next = if delta > 0 {
        (page - step).max(0)
    } else {
        (page + step).min(max_page)
    };
    if next != page {
        state().lock().unwrap().page = next;
        repaint();
    }
}

/// 某一页的内容总高（设备像素）
fn page_content_h(tab: Tab, scale: f32, count: usize) -> i32 {
    let r = |v: f32| (v * scale).round() as i32;
    match tab {
        Tab::Boxes => count as i32 * r(DROW_H) + r(DADD_BLOCK_H),
        Tab::Hotkeys => r(HOTKEY_HEADER_H) + (count as i32 + 1) * r(HOTKEY_ROW_H) + r(10.0),
        _ => 0,
    }
}

/// 某一页最多能滚多远（设备像素）；装得下就是 0
fn max_page_for(tab: Tab, scale: f32, count: usize) -> i32 {
    let (ctop, cbot) = content_band(scale);
    (page_content_h(tab, scale, count) - (cbot - ctop)).max(0)
}

/// 收纳盒页最多能滚多远（设备像素）；装得下就是 0
fn max_page(scale: f32, count: usize) -> i32 {
    max_page_for(Tab::Boxes, scale, count)
}

fn start_window_drag(hwnd: HWND) {
    let mut wr = RECT::default();
    let mut pt = POINT::default();
    unsafe {
        let _ = GetWindowRect(hwnd, &mut wr);
        let _ = GetCursorPos(&mut pt);
        let _ = SetCapture(hwnd);
    }
    state().lock().unwrap().drag_win = Some(POINT {
        x: pt.x - wr.left,
        y: pt.y - wr.top,
    });
}

fn select_box(i: usize) {
    state().lock().unwrap().selected = i;
    repaint();
}

/// 把第 i 个盒子滚进可视范围（新建 / 打开指定盒子时用）
fn scroll_into_view(i: usize) {
    let scale = display_scale();
    let (ctop, cbot) = content_band(scale);
    let view = cbot - ctop;
    let row_h = (DROW_H * scale).round() as i32;
    let mut s = state().lock().unwrap();
    let count = s.draft.boxes.len();
    let max = max_page(scale, count);
    let row_top = (i as i32) * row_h - s.page;
    if row_top < 0 {
        s.page = (s.page + row_top).max(0);
    } else if row_top + row_h > view {
        s.page = (s.page + row_top + row_h - view).min(max);
    }
}

// —— 列表下方的三个动作 ——
//
// 这三个都是**立刻生效**的：解散要动文件、删除要删目录、新建要建盒子，
// 没法像名字 / 图标那样攒到「确定」再一起写。做完同步一份到 draft / orig，
// 否则点「确定」时会被 apply_changes 的「以当前配置为准」又补回来。

/// 解散：盒子里所有图标放回桌面，盒子本身留着（变成空盒）
fn dissolve_box(i: usize) {
    let (id, name) = {
        let s = state().lock().unwrap();
        match s.draft.boxes.get(i) {
            Some(b) => (b.id.clone(), b.name.clone()),
            None => return,
        }
    };
    let count = config::count_items(&id);
    if count == 0 {
        return;
    }
    // 先问一句再动手：这一步不可撤销，图标会被真的搬回桌面。
    let hwnd = state().lock().unwrap().hwnd;
    let Some(h) = hwnd else { return };
    if !confirm(
        h,
        &format!(
            "「{name}」里的 {count} 个图标会被放回桌面，盒子保留为空。\n\n确定要解散吗？"
        ),
    ) {
        return;
    }
    let (n, bad) = config::restore_all(&id);
    // 顺序表里的文件名已经不在了，顺手清掉，免得留下空洞
    {
        let mut s = state().lock().unwrap();
        config::prune_order(&mut s.draft, &id);
    }
    crate::bar::refresh();
    crate::panel::reload();
    log::info(&format!("解散收纳盒 {name}：{n} 个图标已放回桌面（失败 {bad}）"));
    repaint();
    if bad > 0 {
        crate::dialog::tell(
            None,
            &format!(
                "有 {bad} 个图标没能放回桌面（文件可能正被其他程序占用）。\n盒子里的图标保持原样，稍后再试一次即可。"
            ),
        );
    }
}

/// 删除：只有空盒子能删（和右键菜单里的规则一致）
fn delete_box(i: usize) {
    let (id, name) = {
        let s = state().lock().unwrap();
        match s.draft.boxes.get(i) {
            Some(b) => (b.id.clone(), b.name.clone()),
            None => return,
        }
    };
    let count = config::count_items(&id);
    if count > 0 {
        if let Some(h) = state().lock().unwrap().hwnd {
            warn(
                h,
                &format!(
                    "「{name}」里还有 {count} 个图标。\n请先「解散收纳盒」把图标放回桌面，再删除。"
                ),
            );
        }
        return;
    }
    {
        let mut g = app().cfg.lock().unwrap();
        config::remove_box(&mut g, &id);
    }
    {
        let mut s = state().lock().unwrap();
        // draft 和 orig 都要摘掉：orig 留着的话「应用」会一直是可点的脏状态
        s.draft.boxes.retain(|b| b.id != id);
        s.orig.boxes.retain(|b| b.id != id);
        s.selected = s.selected.min(s.draft.boxes.len().saturating_sub(1));
    }
    clamp_page();
    crate::bar::refresh();
    crate::panel::reload();
    log::info(&format!("已删除收纳盒 {name}"));
    repaint();
}

/// 删掉盒子之后滚动位移可能越界（内容变短了），不夹一下会滚出一片空白。
fn clamp_page() {
    let scale = display_scale();
    let count = state().lock().unwrap().draft.boxes.len();
    let max = max_page(scale, count);
    let mut s = state().lock().unwrap();
    if s.page > max {
        s.page = max;
    }
}

/// 新建：直接走菜单里那一套（命名 + 存盘 + 长条滚到末尾）
fn new_box() {
    commit_inline_edit();
    crate::menu::add_box();
    let live = app().cfg.lock().unwrap().clone();
    let mut added = None;
    {
        let mut s = state().lock().unwrap();
        if let Some(nb) = live.boxes.last() {
            if !s.draft.boxes.iter().any(|b| b.id == nb.id) {
                s.draft.boxes.push(nb.clone());
                s.orig.boxes.push(nb.clone());
                added = Some(s.draft.boxes.len() - 1);
            }
        }
        if let Some(i) = added {
            s.selected = i;
        }
    }
    if let Some(i) = added {
        scroll_into_view(i);
    }
    repaint();
}

/// 按下滚动条：摸到手柄就拖，摸到轨道空白处就翻一页（随即也能接着拖）
fn start_scroll_drag(hwnd: HWND, y: i32) {
    let scale = display_scale();
    let (count, page, tab) = {
        let s = state().lock().unwrap();
        (s.draft.boxes.len(), s.page, s.tab)
    };
    if tab != Tab::Boxes && tab != Tab::Hotkeys {
        return;
    }
    let lay = layout(scale, tab, count, page, crate::updater::has_update());
    let Some((track, thumb)) = lay.scrollbar else {
        return;
    };
    let th = thumb.bottom - thumb.top;
    let max = max_page_for(tab, scale, count);
    let view = track.bottom - track.top;
    let grab = if y >= thumb.top && y < thumb.bottom {
        y - thumb.top
    } else {
        // 点在轨道空白：先翻一页，再让手柄跟到鼠标位置
        let dir = if y < thumb.top { -1 } else { 1 };
        let next = (page + dir * view).clamp(0, max);
        state().lock().unwrap().page = next;
        th / 2
    };
    state().lock().unwrap().scroll_drag = Some(grab);
    unsafe {
        let _ = SetCapture(hwnd);
    }
    repaint();
}

/// 按鼠标横坐标设定 Dock 图标大小（按下与拖动共用）
fn set_dock_size(x: i32, scale: f32) {
    let r = |v: f32| (v * scale).round() as i32;
    let (tl, tr) = dock_slider_track(r(DSIDEBAR) + r(DPAD), r(DW) - r(DPAD), scale);
    let size = dock_px_at(x, tl, tr);
    let changed = {
        let mut s = state().lock().unwrap();
        // 不在 Dock 模式就别改：滑块是灰的（`clickable` 已经挡了一道，这里兜底）
        if !s.draft.bar.desktop {
            return;
        }
        if s.draft.bar.dock_icon == size {
            false
        } else {
            s.draft.bar.dock_icon = size;
            true
        }
    };
    if changed {
        repaint();
    }
}

/// 拖滚动条：手柄顶部跟手，换算回整页位移
fn drag_scroll_to(y: i32, scale: f32) {
    let grab = match state().lock().unwrap().scroll_drag {
        Some(g) => g,
        None => return,
    };
    let (tab, count, page) = {
        let s = state().lock().unwrap();
        (s.tab, s.draft.boxes.len(), s.page)
    };
    if tab != Tab::Boxes && tab != Tab::Hotkeys {
        return;
    }
    let max = max_page_for(tab, scale, count);
    if max <= 0 {
        return;
    }
    let lay = layout(scale, tab, count, page, crate::updater::has_update());
    let Some((track, thumb)) = lay.scrollbar else { return };
    let area_h = track.bottom - track.top;
    let th = thumb.bottom - thumb.top;
    let span = (area_h - th).max(1);
    let ty = (y - grab - track.top).clamp(0, span);
    let next = (ty as f32 * max as f32 / span as f32).round() as i32;
    let next = next.clamp(0, max);
    if next != page {
        state().lock().unwrap().page = next;
        repaint();
    }
}

/// 上移 / 下移一个盒子（只改 draft）
fn move_box(i: usize, delta: i32) {
    let count = state().lock().unwrap().draft.boxes.len();
    let j = i as i32 + delta;
    if j < 0 || j as usize >= count {
        return;
    }
    let j = j as usize;
    {
        let mut s = state().lock().unwrap();
        s.draft.boxes.swap(i, j);
        s.selected = j;
    }
    scroll_into_view(j);
    repaint();
}

/// 换盒子图标：系统文件对话框里选一个 .ico，存成 PNG data URL
fn pick_icon(i: usize) {
    let hwnd = match state().lock().unwrap().hwnd {
        Some(h) => h,
        None => return,
    };
    let Some(path) = crate::iconpick::pick_ico(hwnd, "选择收纳盒图标") else {
        return;
    };
    if !crate::iconpick::is_ico(&path) {
        warn(hwnd, "只支持 .ico 图标文件。");
        return;
    }
    let Some(url) = icons::ico_file_data_url(&path, 64) else {
        warn(hwnd, "这个图标文件读不出来，换一个试试。");
        return;
    };
    {
        let mut s = state().lock().unwrap();
        let Some(b) = s.draft.boxes.get_mut(i) else { return };
        b.icon = Some(url);
    }
    repaint();
}

/// 面板标题栏的「更新」小牌：点了直接开始后台更新，不跳设置页。
///
/// 和关于页那颗按钮共用 `begin_update()`（含一次确认），区别只有一点：
/// 正在下载时**什么都不做** —— 那颗按钮那时是「取消下载」，小牌要是也照办，
/// 用户想「再点一下催催」就把下载取消了。
pub fn update_from_badge() {
    use crate::updater::Phase;
    if !matches!(crate::updater::phase(), Phase::Idle | Phase::Failed) {
        return;
    }
    begin_update();
}

/// 关于页「下载新版 / 立即更新 / 取消下载」那个按钮。
///
/// 三种行为：取消下载、走自动更新（先确认）、退回打开下载页。
fn on_update_click() {
    use crate::updater::Phase;
    match crate::updater::phase() {
        Phase::Downloading => {
            crate::updater::cancel_update();
            repaint();
            return;
        }
        // 校验 / 换文件期间按钮本来就是灰的，双击也不会走到这儿
        Phase::Verifying | Phase::Applying => return,
        Phase::Idle | Phase::Failed => {}
    }
    begin_update();
}

/// 走自动更新（先确认一次）。清单只能手动下载时退回打开下载页。
///
/// 自动更新会重启软件，所以必须先确认 —— 用户可能刚改了一半设置。
fn begin_update() {
    if !crate::updater::updatable() {
        open_download_page();
        return;
    }
    let man = crate::updater::latest_manifest();
    let mut msg = String::from("现在下载并安装新版本？\n\n");
    msg.push_str("· 下载完成后会自动重启 LightBox\n");
    msg.push_str("· 盒子、图标与全部设置都会保留\n");
    let size = man.as_ref().map(|m| m.size).unwrap_or(0);
    if size > 0 {
        msg.push_str(&format!("· 安装包约 {:.1} MB\n", size as f64 / 1048576.0));
    }
    if crate::dialog::ask(hwnd(), &msg) {
        crate::updater::start_update();
    }
}

fn open_download_page() {
    let Some(m) = crate::updater::latest_manifest() else { return };
    let url = if m.download.is_empty() {
        m.page
    } else {
        m.download
    };
    if !url.is_empty() {
        let _ = desktop::shell_open(&url);
    }
}

fn toggle_switch(s: Setting) {
    {
        let mut st = state().lock().unwrap();
        match s {
            Setting::Acrylic => st.draft.panel_acrylic = !st.draft.panel_acrylic,
            Setting::Radius => st.draft.panel_radius = !st.draft.panel_radius,
            Setting::HideLabel => st.draft.bar_hide_label = !st.draft.bar_hide_label,
            Setting::Topmost => st.draft.bar.topmost = !st.draft.bar.topmost,
            Setting::Autostart => st.autostart = !st.autostart,
            Setting::Diagnostics => st.draft.diagnostics = !st.draft.diagnostics,
        }
    }
    repaint();
}

// —— 名字编辑 ——

fn start_edit(i: usize) {
    let scale = display_scale();
    let (id, name, hwnd, edit, count, page) = {
        let s = state().lock().unwrap();
        let Some(b) = s.draft.boxes.get(i) else { return };
        (
            b.id.clone(),
            b.name.clone(),
            s.hwnd,
            s.edit,
            s.draft.boxes.len(),
            s.page,
        )
    };
    let (Some(_hwnd), Some(edit)) = (hwnd, edit) else { return };
    let lay = layout(scale, Tab::Boxes, count, page, crate::updater::has_update());
    let Some(nr) = hit_rect(&lay, Hit::BoxName(i)) else { return };
    // 单行 EDIT 的文字是顶对齐的：把控件压到字体行高附近再垂直居中，
    // 否则名字会贴在输入框上沿。
    let fh = state().lock().unwrap().font.map(ui::font_height).unwrap_or(0);
    let inner_h = nr.bottom - nr.top;
    let edit_h = if fh > 0 {
        (fh + (4.0 * scale).round() as i32).min(inner_h)
    } else {
        inner_h
    };
    let edit_y = nr.top + (inner_h - edit_h) / 2;
    unsafe {
        let text = wide(&name);
        let _ = SendMessageW(
            edit,
            WM_SETTEXT,
            Some(WPARAM(0)),
            Some(LPARAM(text.as_ptr() as isize)),
        );
        let _ = SetWindowPos(
            edit,
            None,
            nr.left,
            edit_y,
            nr.right - nr.left,
            edit_h,
            SWP_NOZORDER,
        );
        let _ = ShowWindow(edit, SW_SHOW);
        let _ = SetFocus(Some(edit));
        let _ = SendMessageW(edit, EM_SETSEL, Some(WPARAM(0)), Some(LPARAM(-1)));
    }
    {
        let mut s = state().lock().unwrap();
        s.editing = Some(id);
        s.selected = i;
    }
}

/// 提交名字（回车 / 失焦 / 点别处）
fn commit_name() {
    let (edit, id) = {
        let mut s = state().lock().unwrap();
        (s.edit, s.editing.take())
    };
    let (Some(edit), Some(id)) = (edit, id) else { return };
    let text = unsafe {
        let n = GetWindowTextLengthW(edit);
        let mut buf = vec![0u16; (n as usize) + 1];
        let _ = GetWindowTextW(edit, &mut buf);
        crate::util::from_wide(&buf)
    };
    let v = text.trim();
    let v = if v.is_empty() { "收纳盒" } else { v };
    {
        let mut s = state().lock().unwrap();
        if let Some(b) = s.draft.boxes.iter_mut().find(|b| b.id == id) {
            b.name = v.to_string();
        }
    }
    let hwnd = state().lock().unwrap().hwnd;
    unsafe {
        let _ = ShowWindow(edit, SW_HIDE);
        if let Some(h) = hwnd {
            let _ = SetFocus(Some(h));
        }
    }
    repaint();
}

/// 点别处 = 结束改名（字体改用 ComboBox 选择，不再共用这个 EDIT）
fn commit_inline_edit() {
    commit_name();
}

/// 撤销改名（Esc）
fn cancel_edit() {
    let (edit, id) = {
        let mut s = state().lock().unwrap();
        (s.edit, s.editing.take())
    };
    if id.is_none() {
        return;
    }
    let hwnd = state().lock().unwrap().hwnd;
    unsafe {
        if let Some(e) = edit {
            let _ = ShowWindow(e, SW_HIDE);
        }
        if let Some(h) = hwnd {
            let _ = SetFocus(Some(h));
        }
    }
    repaint();
}

// —— 应用 ——

/// 把 draft 写进配置：落盘、重建长条、刷新面板
fn apply_changes() {
    stop_capture_hook();
    state().lock().unwrap().hotkey_edit = None;
    commit_inline_edit();
    let (mut next, orig, auto, auto_orig, switched_desktop) = {
        let s = state().lock().unwrap();
        (
            s.draft.clone(),
            s.orig.clone(),
            s.autostart,
            s.autostart_orig,
            s.draft.bar.desktop != s.orig.bar.desktop,
        )
    };
    // 设置窗开着时，长条上的「+」、面板里的删除/改名、拖动位置都是直接写配置的。
    // 草稿只覆盖它自己管得着的项，别把这段时间里外面的改动抹掉。
    {
        let live = app().cfg.lock().unwrap().clone();
        // 盒子集合以当前配置为准：新增的补到末尾，已删的不复活；
        // 两边都有的，顺序/名字/图标听草稿的
        let mut boxes: Vec<config::BoxConfig> = next
            .boxes
            .iter()
            .filter(|b| live.boxes.iter().any(|l| l.id == b.id))
            .cloned()
            .collect();
        for b in &live.boxes {
            if !next.boxes.iter().any(|d| d.id == b.id) {
                boxes.push(b.clone());
            }
        }
        next.boxes = boxes;
        // 草稿没动过的定位 / 滚动，保留外面拖出来的结果
        if next.bar.drag_dx == orig.bar.drag_dx {
            next.bar.drag_dx = live.bar.drag_dx;
        }
        if next.bar.x == orig.bar.x && next.bar.y == orig.bar.y {
            next.bar.x = live.bar.x;
            next.bar.y = live.bar.y;
        }
        if next.bar.scroll == orig.bar.scroll {
            next.bar.scroll = live.bar.scroll;
        }
    }
    // 刚切到 Dock 模式：清掉旧坐标，让长条落到默认位置（选中的那条边、居中）
    if switched_desktop && next.bar.desktop {
        next.bar.x = 0;
        next.bar.y = 0;
    }
    if next.bar.dock != orig.bar.dock {
        next.bar.x = 0;
        next.bar.y = 0;
    }
    // 选的边和任务栏撞了：落盘前纠正到能用的那条（设置页里那项是灰的，
    // 正常点不到，这里兜住「配置是旧版留下的 / 任务栏刚被挪走」两种情形）
    normalize_dock(&mut next.bar);
    if auto != auto_orig {
        match autostart::set(auto) {
            Ok(()) => log::info(&format!("开机自启已{}", if auto { "打开" } else { "关闭" })),
            Err(e) => {
                log::info(&format!("开机自启设置失败：{e}"));
                let hwnd = state().lock().unwrap().hwnd;
                if let Some(h) = hwnd {
                    warn(h, &format!("开机自启设置失败：{e}"));
                }
            }
        }
    }
    {
        let mut g = app().cfg.lock().unwrap();
        *g = next.clone();
        config::save(&g);
    }
    {
        let mut s = state().lock().unwrap();
        s.draft = next.clone();
        s.orig = next.clone();
        s.autostart_orig = auto;
    }
    // 弹窗字体是固定值（微软雅黑 12px），设置里已经不提供修改；
    // 这里仍写一遍，保证把渲染器里的字体清成固定值并清掉文字位图缓存。
    next.panel_font = config::default_panel_font();
    next.panel_font_size = config::FONT_SIZE_BASE;
    crate::render::set_font(&next.panel_font, next.panel_font_size);
    // 「打印诊断信息」立即生效：打开就开始写日志，关掉就彻底停（不再落盘）。
    log::set_enabled(next.diagnostics);
    crate::bar::refresh();
    // 快捷键跟着配置重新注册；被别的程序占用的组合键提示一下
    let hk_warn = crate::hotkey::refresh();
    if !hk_warn.is_empty() {
        // 先复制句柄再弹窗：弹窗期间状态锁不能还攥在手里
        let hwnd_now = state().lock().unwrap().hwnd;
        if let Some(h) = hwnd_now {
            warn(h, &hk_warn.join("\n"));
        }
    }
    crate::panel::apply_theme();
    crate::panel::reload();
    refresh_edit_brush();
    repaint();
}

// —— 快捷键录制 ——

/// 开始录制某一行的快捷键：把输入框变成「按下快捷键」，并挂上键盘钩子
fn start_hotkey_edit(i: usize) {
    let target = {
        let s = state().lock().unwrap();
        hotkey_target_at(&s.draft, i)
    };
    let Some(target) = target else { return };
    stop_capture_hook();
    // 点进来之前就已经按住的修饰键先记上：按住 Ctrl 再点输入框也能马上显示 / 识别
    let (ctrl, alt, shift, win) = crate::hotkey::current_modifiers();
    let mods =
        (ctrl as u32) | ((alt as u32) << 1) | ((shift as u32) << 2) | ((win as u32) << 3);
    // 先写状态，再挂钩子：钩子一装上就可能来按键
    let hwnd = {
        let mut s = state().lock().unwrap();
        s.hotkey_edit = Some(HotkeyEdit {
            target,
            pending: None,
            held: mods,
            err: None,
        });
        s.hover = None;
        s.hwnd
    };
    // 上面已经把 hwnd 复制出来了：这里不再持锁装钩子
    if let Some(h) = hwnd {
        CAPTURE_HWND.store(h.0 as isize, Ordering::Release);
        CAPTURE_MODS.store(mods, Ordering::Release);
        CAPTURE_ACTIVE.store(true, Ordering::Release);
        unsafe {
            let hook = SetWindowsHookExW(WH_KEYBOARD_LL, Some(hotkey_capture_hook), None, 0).ok();
            if hook.is_none() {
                CAPTURE_ACTIVE.store(false, Ordering::Release);
                crate::log::info("快捷键录制钩子安装失败");
            }
            *CAPTURE_HOOK.lock().unwrap() = hook.map(|h| h.0 as usize);
        }
    }
    repaint();
}

/// 摘掉录制钩子（幂等）：先清原子标记，再摘钩子
fn stop_capture_hook() {
    CAPTURE_ACTIVE.store(false, Ordering::Release);
    CAPTURE_HWND.store(0, Ordering::Release);
    CAPTURE_MODS.store(0, Ordering::Release);
    if let Some(p) = CAPTURE_HOOK.lock().unwrap().take() {
        unsafe {
            let _ = UnhookWindowsHookEx(HHOOK(p as *mut core::ffi::c_void));
        }
    }
}

/// 取消录制（点别处 / 切页 / Esc / 失焦 / 应用关闭都会走；不改草稿）
fn cancel_hotkey_edit() {
    stop_capture_hook();
    let had = state().lock().unwrap().hotkey_edit.take().is_some();
    if had {
        repaint();
    }
}

/// 录制钩子：录制期间截获按键。
///
/// 只读原子量（绝不碰互斥锁）。修饰键自己记按下 / 抬起并立刻通知界面，
/// 主键按下时拼出完整组合键投回界面。
unsafe extern "system" fn hotkey_capture_hook(code: i32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 && CAPTURE_ACTIVE.load(Ordering::Acquire) {
        let msg = wp.0 as u32;
        let ks = &*(lp.0 as *const KBDLLHOOKSTRUCT);
        let vk = ks.vkCode;
        let down = matches!(msg, WM_KEYDOWN | WM_SYSKEYDOWN);
        let up = matches!(msg, WM_KEYUP | WM_SYSKEYUP);
        let raw = CAPTURE_HWND.load(Ordering::Acquire);
        // 修饰键：自己记按下 / 抬起状态（不依赖系统按键状态）
        if let Some(bit) = crate::hotkey::modifier_bit(vk) {
            if down {
                CAPTURE_MODS.fetch_or(bit, Ordering::AcqRel);
            } else if up {
                CAPTURE_MODS.fetch_and(!bit, Ordering::AcqRel);
            }
            // 修饰键一有变化就通知界面：输入框里实时显示当前按下的按键
            if raw != 0 {
                let mods = CAPTURE_MODS.load(Ordering::Acquire) & 0xf;
                let _ = PostMessageW(
                    Some(HWND(raw as *mut core::ffi::c_void)),
                    WM_HOTKEY_CAPTURE,
                    WPARAM(3),
                    LPARAM(mods as isize),
                );
            }
            // 录制期间所有按键都吞掉，不漏给系统快捷键或别的窗口
            return LRESULT(1);
        }
        if down && raw != 0 {
            let mods = CAPTURE_MODS.load(Ordering::Acquire) & 0xf;
            let flag = if vk == VK_ESCAPE.0 as u32 && mods == 0 {
                0u32
            } else {
                2u32
            };
            let data = (mods << 16) | (vk & 0xffff);
            let _ = PostMessageW(
                Some(HWND(raw as *mut core::ffi::c_void)),
                WM_HOTKEY_CAPTURE,
                WPARAM(flag as usize),
                LPARAM(data as isize),
            );
        }
        // 录制期间所有按键（含抬起）都吞掉，不漏给别的窗口
        return LRESULT(1);
    }
    CallNextHookEx(None, code, wp, lp)
}

/// 把更新后的编辑状态写回（只在这一行仍在录制时生效）并重画
fn write_hotkey_edit(edit: HotkeyEdit) {
    let target = edit.target.clone();
    {
        let mut s = state().lock().unwrap();
        if s.hotkey_edit
            .as_ref()
            .is_some_and(|e| e.target == target)
        {
            s.hotkey_edit = Some(edit);
        }
    }
    repaint();
}

/// 录制结果：把组合键 / 正在按的修饰键放进输入框（还没点「确定」，先不校验冲突）
fn finish_hotkey_capture(_hwnd: HWND, flag: u32, data: u32) {
    if flag == 0 {
        cancel_hotkey_edit();
        return;
    }
    let Some(mut edit) = state().lock().unwrap().hotkey_edit.clone() else {
        stop_capture_hook();
        return;
    };
    if flag == 3 {
        // 修饰键按下 / 抬起：只更新输入框里的实时显示
        edit.held = data & 0xf;
        write_hotkey_edit(edit);
        return;
    }
    let mods = (data >> 16) & 0xf;
    let vk = data & 0xffff;
    let combo = crate::hotkey::Combo {
        ctrl: mods & 1 != 0,
        alt: mods & 2 != 0,
        shift: mods & 4 != 0,
        win: mods & 8 != 0,
        vk,
    };
    // 不管有没有修饰键，都先把按下的按键显示出来（用户要看得到自己按了什么）
    edit.held = mods;
    edit.pending = Some(combo);
    if !combo.has_modifier() {
        edit.err = Some("需要 Ctrl / Alt / Shift / Win + 一个按键".into());
    } else if combo.label().is_none() {
        edit.err = Some("这个按键不能设为快捷键，请换一个".into());
    } else {
        edit.err = None;
    }
    // 期间可能已被取消 / 切页：只在这一行还在编辑时写回
    write_hotkey_edit(edit);
}

/// 点「确定」：校验修饰键 / 内部冲突 / 系统占用，通过后写入草稿
fn confirm_hotkey_edit(i: usize) {
    let Some(mut edit) = state().lock().unwrap().hotkey_edit.clone() else {
        return;
    };
    let row_target = {
        let s = state().lock().unwrap();
        hotkey_target_at(&s.draft, i)
    };
    let Some(row_target) = row_target else {
        return;
    };
    if row_target != edit.target {
        return;
    }
    let Some(combo) = edit.pending else {
        edit.err = Some("请先按下要设置的快捷键".into());
        {
            let mut s = state().lock().unwrap();
            if s.hotkey_edit.as_ref().is_some_and(|e| e.target == edit.target) {
                s.hotkey_edit = Some(edit);
            }
        }
        repaint();
        return;
    };
    let Some(label) = combo.label() else {
        edit.err = Some("这个按键不能设为快捷键，请换一个".into());
        {
            let mut s = state().lock().unwrap();
            if s.hotkey_edit.as_ref().is_some_and(|e| e.target == edit.target) {
                s.hotkey_edit = Some(edit);
            }
        }
        repaint();
        return;
    };
    // 内部冲突：别的收纳盒 / 模式切换已经用了同一个组合键
    let conflict = {
        let s = state().lock().unwrap();
        hotkey_targets(&s.draft)
            .into_iter()
            .filter(|(id, _, _)| id != &edit.target)
            .find_map(|(_, who, hk)| {
                let c = crate::hotkey::Combo::parse(hk.as_deref()?)?;
                (c == combo).then_some(who)
            })
    };
    if let Some(who) = conflict {
        edit.err = Some(format!("快捷键 {label} 已被{who}使用，请换一个"));
        {
            let mut s = state().lock().unwrap();
            if s.hotkey_edit.as_ref().is_some_and(|e| e.target == edit.target) {
                s.hotkey_edit = Some(edit);
            }
        }
        repaint();
        return;
    }
    // 外部冲突：系统或其他程序占着（临时试注册一次，失败立刻恢复原注册）
    if let Err(e) = crate::hotkey::probe(&combo) {
        crate::log::info(&format!("快捷键 {label} 试注册失败：{e}"));
        edit.err = Some(format!("快捷键 {label} 已被系统或其他程序占用，请换一个"));
        {
            let mut s = state().lock().unwrap();
            if s.hotkey_edit.as_ref().is_some_and(|e| e.target == edit.target) {
                s.hotkey_edit = Some(edit);
            }
        }
        repaint();
        return;
    }
    stop_capture_hook();
    let what = {
        let mut s = state().lock().unwrap();
        let what = hotkey_targets(&s.draft)
            .into_iter()
            .find(|(id, _, _)| id == &edit.target)
            .map(|(_, who, _)| who)
            .unwrap_or_default();
        let target = edit.target.clone();
        set_hotkey_of(&mut s.draft, &target, label.clone());
        s.hotkey_edit = None;
        what
    };
    crate::log::info(&format!(
        "快捷键 {label} 已分配给{what}（点应用 / 确定后生效）"
    ));
    repaint();
}

/// 第三列「清除」：只清空这一项的快捷键绑定（收纳盒本身不动），先写草稿
fn clear_hotkey(i: usize) {
    let info = {
        let s = state().lock().unwrap();
        match hotkey_target_at(&s.draft, i) {
            Some(target) => {
                let what = hotkey_targets(&s.draft)
                    .into_iter()
                    .find(|(id, _, _)| id == &target)
                    .map(|(_, who, _)| who)
                    .unwrap_or_default();
                Some((
                    target.clone(),
                    what,
                    hotkey_of_target(&s.draft, &target).unwrap_or_default(),
                ))
            }
            None => None,
        }
    };
    let Some((target, what, old)) = info else { return };
    if old.trim().is_empty() {
        return;
    }
    let editing_same = {
        let s = state().lock().unwrap();
        s.hotkey_edit.as_ref().is_some_and(|e| e.target == target)
    };
    if editing_same {
        cancel_hotkey_edit();
    }
    {
        let mut s = state().lock().unwrap();
        set_hotkey_of(&mut s.draft, &target, String::new());
    }
    crate::log::info(&format!(
        "已清除{what}的快捷键 {old}（点应用 / 确定后生效）"
    ));
    repaint();
}

/// 外部（菜单 / 模式切换快捷键）改了主界面模式：设置页开着时同步草稿，
/// 免得随后点「应用」又把模式改回去。设置页没开着就是空操作。
pub fn sync_bar_mode(bar: &config::BarConfig) {
    {
        let mut s = state().lock().unwrap();
        if s.hwnd.is_some() {
            s.draft.bar = bar.clone();
            s.orig.bar = bar.clone();
        }
    }
    repaint();
}

fn warn(hwnd: HWND, msg: &str) {
    crate::dialog::tell(Some(hwnd), msg);
}

/// 二次确认：点「确定」返回 true，点「取消」/ 关掉窗口返回 false。
///
/// 解散是不可撤销的（图标会真的被搬回桌面），所以走系统弹窗让用户点一次，
/// 免得误触行尾那颗按钮就把一盒图标全撒到桌面上。
fn confirm(hwnd: HWND, msg: &str) -> bool {
    crate::dialog::ask(Some(hwnd), msg)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hit(lay: &Layout, h: Hit) -> RECT {
        hit_rect(lay, h).expect("命中区应该存在")
    }

    /// 六个导航项都在侧栏里，顺序固定：收纳盒管理 → 主界面模式 → 外观 → 功能设置 → 快捷键 → 关于
    #[test]
    fn 导航项顺序与数量() {
        assert_eq!(TABS.len(), 6);
        assert_eq!(TABS[0].label(), "收纳盒管理");
        assert_eq!(TABS[1].label(), "主界面模式");
        assert_eq!(TABS[2].label(), "外观");
        // 「快捷键」挪到「外观」下面、「功能设置」上面
        assert_eq!(TABS[3].label(), "快捷键");
        assert_eq!(TABS[4].label(), "功能设置");
        assert_eq!(TABS[5].label(), "关于");
        let lay = layout(1.0, Tab::Boxes, 1, 0, false);
        let mut last_bottom = 0;
        for t in TABS {
            let nr = hit(&lay, Hit::Nav(t));
            assert_eq!(nr.left, 10);
            assert!(nr.top >= last_bottom, "导航项重叠");
            assert!(nr.bottom < 560 - DFOOT as i32, "导航项越过页脚");
            last_bottom = nr.bottom;
        }
    }

    /// 页头标题已去掉：内容区顶上方不留标题占位，直接给内容
    #[test]
    fn 内容区顶紧贴窗口顶部留白() {
        assert!(DCONTENT_TOP <= DNAV_TOP + 20.0);
        let lay = layout(1.0, Tab::Main, 3, 0, false);
        let m = hit(&lay, Hit::Mode(false));
        assert_eq!(m.top, DCONTENT_TOP as i32 + DMAIN_MODE_CARDS as i32);
    }

    /// 内容区顶到页头副标题下面 20 —— 原来空了一大块
    #[test]
    fn 收纳盒从内容区顶开始排() {
        let lay = layout(1.0, Tab::Boxes, 3, 0, false);
        assert_eq!(lay.rows.len(), 3);
        assert_eq!(lay.rows[0].top, (DCONTENT_TOP).round() as i32);
        assert_eq!(lay.rows[1].top - lay.rows[0].top, DROW_H as i32);
    }

    /// 界面配置挪走后，列表一屏能放下的盒子数明显变多：
    /// 9 个（列表 + 新建按钮）刚好不用滚动，10 个起出现滚动条。
    #[test]
    fn 九个盒子不用滚动() {
        let lay = layout(1.0, Tab::Boxes, 9, 0, false);
        assert!(lay.scrollbar.is_none());
        let (ctop, cbot) = content_band(1.0);
        let y0 = ctop + 9 * DROW_H as i32;
        let add_bottom = y0 + DADD_BLOCK_H as i32;
        assert!(add_bottom <= cbot, "新建按钮越过了页脚线：{add_bottom} > {cbot}");
        assert!(layout(1.0, Tab::Boxes, 10, 0, false).scrollbar.is_some());
    }

    /// 6 个盒子开始整页滚动，滚动位移直接作用在行位置上
    #[test]
    fn 盒子多了出现滚动条且能滚动() {
        let lay = layout(1.0, Tab::Boxes, 12, 0, false);
        assert!(lay.scrollbar.is_some());
        let lay2 = layout(1.0, Tab::Boxes, 12, 20, false);
        assert_eq!(lay2.rows[0].top, lay.rows[0].top - 20);
        assert_eq!(max_page(1.0, 12), 12 * DROW_H as i32 + DADD_BLOCK_H as i32 - {
            let (a, b) = content_band(1.0);
            b - a
        });
        assert_eq!(max_page(1.0, 3), 0);
    }

    /// 主界面模式页：三块内容从上到下排开，同类选项横着摆三张等宽卡片
    #[test]
    fn 主界面模式页卡片横排() {
        let lay = layout(1.0, Tab::Main, 3, 0, false);
        let m1 = hit(&lay, Hit::Mode(false));
        let m2 = hit(&lay, Hit::Mode(true));
        let hide = hit(&lay, Hit::Switch(Setting::HideLabel));
        let d1 = hit(&lay, Hit::Dock(config::DockSide::Left));
        let d2 = hit(&lay, Hit::Dock(config::DockSide::Bottom));
        let d3 = hit(&lay, Hit::Dock(config::DockSide::Right));
        let size = hit(&lay, Hit::DockSize);

        // 同一行三张：左 → 中 → 右，等高、同顶，宽度一致，间隙都是 16
        for (a, b) in [(m1, m2), (m2, hide), (d1, d2), (d2, d3)] {
            assert_eq!(a.top, b.top, "同一行的卡片没对齐");
            assert_eq!(a.bottom, b.bottom);
            assert_eq!(a.right - a.left, b.right - b.left, "卡片不等宽");
            assert_eq!(b.left - a.right, DMAIN_CARD_GAP as i32);
        }
        assert!(m1.left < m2.left && m2.left < hide.left, "顺序必须是 左 → 中 → 右");
        assert_eq!(m1.left, 182);
        assert_eq!(hide.right, 658);

        // 两行卡片之间的空白 = 22 空隙 + 20 标题带 + 6
        assert_eq!(
            d1.top - m1.bottom,
            (DMAIN_BLOCK_GAP + DMAIN_TITLE_H + DMAIN_TITLE_TO_CARD) as i32
        );
        // 块间空白要明显大于卡片之间的 16
        assert!(d1.top - m1.bottom > DMAIN_CARD_GAP as i32);

        // 卡片 44 高：能塞下 12px 文字 + 18 的控件，控件上下也不顶边
        assert_eq!(m1.bottom - m1.top, DMAIN_CARD_H as i32);
        assert!(DMAIN_CARD_H >= 40.0);

        // 全都在内容区里；固定内容，不该出现滚动条
        let (ctop, cbot) = content_band(1.0);
        assert_eq!(m1.top, ctop + DMAIN_MODE_CARDS as i32);
        assert!(size.bottom <= cbot, "滑块越过了页脚线：{} > {cbot}", size.bottom);
        assert!(lay.scrollbar.is_none());

        // 高 DPI 下同样不越界（四舍五入会让每行多 1px，攒起来不能顶到页脚）
        for sc in [1.25, 1.5, 1.75, 2.0] {
            let l = layout(sc, Tab::Main, 3, 0, false);
            let (_, b) = content_band(sc);
            let last = hit(&l, Hit::DockSize);
            assert!(last.bottom <= b, "{sc} 倍屏下滑块越界：{} > {b}", last.bottom);
            // 三张卡片仍然等宽、不互相压住
            let a = hit(&l, Hit::Mode(false));
            let m = hit(&l, Hit::Mode(true));
            let e = hit(&l, Hit::Switch(Setting::HideLabel));
            assert!(a.right < m.left && m.right < e.left, "{sc} 倍屏下卡片压在一起");
            assert!((a.right - a.left) > 0);
        }
    }

    /// Dock 图标大小的滑块只在 Dock 模式下可拖：任务栏模式里图标大小由
    /// 任务栏厚度决定，滑块是灰的，拖了不该有任何反应。
    #[test]
    fn 任务栏模式下dock图标滑块点不动() {
        {
            let mut st = state().lock().unwrap();
            st.draft.bar.desktop = false;
        }
        assert!(!clickable(Hit::DockSize), "任务栏模式下滑块必须灰着");
        {
            let mut st = state().lock().unwrap();
            st.draft.bar.desktop = true;
        }
        assert!(clickable(Hit::DockSize), "Dock 模式下滑块要能拖");
        {
            let mut st = state().lock().unwrap();
            st.draft.bar.desktop = false;
        }
    }

    /// 关于页顶部卡片 / 两个按钮 / 更新说明框自上而下，互相不压
    #[test]
    fn 关于页自上而下不重叠() {
        let lay = layout(1.0, Tab::About, 3, 0, false);
        let link = hit(&lay, Hit::OpenLink);
        let upd = hit(&lay, Hit::CheckUpdate);
        let card_bottom = DABOUT_CARD_TOP as i32 + DABOUT_CARD_H as i32;
        assert!(card_bottom <= link.top, "卡片压住了「开源链接」");
        assert!(link.bottom <= upd.top, "两个按钮叠在一起");
        // 更新说明框顶要在「检查更新」下面，别顶着按钮
        assert!(
            DNOTES_TOP as i32 >= upd.bottom,
            "更新说明框顶 {} 压住了按钮底 {}",
            DNOTES_TOP,
            upd.bottom
        );
        // 说明框底不越过内容区下沿
        let (_, cbot) = content_band(1.0);
        assert!(DNOTES_BOTTOM as i32 <= cbot, "更新说明框越过了内容区下沿");
        // 说明框顶部下移后仍放得下 3 行以上内容
        assert!(notes_visible(1.0) >= 3);
    }

    /// 关于页的底座和更新说明框在纵向上是重叠的（370..448），所以两者必须互斥：
    /// 有更新说明时不画、也不登记底座的命中区
    #[test]
    fn 底座与更新说明互斥() {
        let (_, cbot) = content_band(1.0);
        let logo_top = cbot - DLOGO_LIFT as i32 - DLOGO as i32;
        assert!(
            logo_top < DNOTES_BOTTOM as i32,
            "两者已经不再重叠，互斥逻辑可以简化"
        );
        let with_update = layout(1.0, Tab::About, 3, 0, true);
        assert!(with_update.hits.iter().all(|(h, _)| *h != Hit::LogoBox));
        let without = layout(1.0, Tab::About, 3, 0, false);
        assert!(without.hits.iter().any(|(h, _)| *h == Hit::LogoBox));
    }

    /// 收纳盒管理页只剩列表和新建：不该再有主界面模式 / Dock / 弹窗那些命中区
    #[test]
    fn 收纳盒管理页只剩列表与新建() {
        let lay = layout(1.0, Tab::Boxes, 3, 0, false);
        for h in [
            Hit::Mode(false),
            Hit::Mode(true),
            Hit::Dock(config::DockSide::Left),
            Hit::DockSize,
            Hit::Switch(Setting::HideLabel),
        ] {
            assert!(hit_rect(&lay, h).is_none(), "{h:?} 不该出现在收纳盒管理页");
        }
        assert!(hit_rect(&lay, Hit::NewBox).is_some());
    }

    /// Dock 图标大小的滑块：两端就是配置给的像素范围，中间线性，越界夹住
    #[test]
    fn dock图标滑块映射() {
        let (tl, tr) = dock_slider_track(120, 600, 1.0);
        assert_eq!(dock_px_at(tl, tl, tr), config::DOCK_ICON_MIN);
        assert_eq!(dock_px_at(tr, tl, tr), config::DOCK_ICON_MAX);
        // 越界（拖到轨道外面）不会跑出范围
        assert_eq!(dock_px_at(tl - 200, tl, tr), config::DOCK_ICON_MIN);
        assert_eq!(dock_px_at(tr + 200, tl, tr), config::DOCK_ICON_MAX);
        // 反算：像素 → x → 像素，原样回来
        for px in [16, 24, 32, 40, 48, 64] {
            assert_eq!(dock_px_at(dock_px_x(px, tl, tr), tl, tr), px);
        }
        // 轨道够长时每一像素都能点到（不会几像素才挪一格）
        assert!(tr - tl > (config::DOCK_ICON_MAX - config::DOCK_ICON_MIN) as i32);
        // 默认值在范围内
        let mid = dock_px_x(config::DOCK_ICON_DEFAULT, tl, tr);
        assert!(mid > tl && mid < tr);
    }

    /// Dock 位置：三项从左到右依次是「左侧 / 底部 / 右侧」，都在内容列里
    #[test]
    fn dock三项横向顺序固定() {
        let lay = layout(1.0, Tab::Main, 3, 0, false);
        let l = hit(&lay, Hit::Dock(config::DockSide::Left));
        let b = hit(&lay, Hit::Dock(config::DockSide::Bottom));
        let r = hit(&lay, Hit::Dock(config::DockSide::Right));
        assert!(l.left < b.left && b.left < r.left, "顺序必须是 左 → 底 → 右");
        assert_eq!(l.top, r.top);
        // 都在内容列内
        assert!(l.left >= 182, "越过了内容列左边：{}", l.left);
        assert!(r.right <= 658, "越过了内容列右边：{}", r.right);
        // 和上面「隐藏盒子名称」不重叠
        let hide = hit(&lay, Hit::Switch(Setting::HideLabel));
        assert!(hide.bottom <= l.top, "Dock 行压住了隐藏名称那一行");
    }

    /// 「+」紧贴最后一行（中间只留 DADD_GAP），不再是原来那一大块空白
    #[test]
    fn 加号按钮紧跟最后一行() {        let lay = layout(1.0, Tab::Boxes, 3, 0, false);
        let last = *lay.rows.last().unwrap();
        let add = hit(&lay, Hit::NewBox);
        assert_eq!(add.top - last.bottom, 4 + DADD_GAP as i32);
        // 加宽 + 居中
        assert_eq!(add.right - add.left, DADD_W as i32);
        assert_eq!(add.bottom - add.top, DADD_H as i32);
        let center = (add.left + add.right) / 2;
        // 内容列 = DSIDEBAR + DPAD(=182) 到 DW - DPAD(=658)
        assert_eq!(center, (182 + 658) / 2);
    }

    /// 外观 / 功能页整体上移到内容区顶：首行不再悬在半空
    #[test]
    fn 外观与功能页内容贴顶() {
        assert_eq!(content_shift(Tab::Look, 1.0) + 110, DCONTENT_TOP as i32);
        // 功能页第一项是开关行，标题画在命中区上方 14
        assert_eq!(
            content_shift(Tab::Features, 1.0) + 128 - 14,
            DCONTENT_TOP as i32
        );
        assert_eq!(content_shift(Tab::Boxes, 1.0), 0);
        // 关于页整页用绝对坐标（72 起），平移到内容区顶（DCONTENT_TOP）
        assert_eq!(content_shift(Tab::About, 1.0) + 72, DCONTENT_TOP as i32);
    }

    /// 窗口固定件（侧栏 / 页脚三个按钮）不跟内容平移，也不吃内容区裁剪
    #[test]
    fn 侧栏与页脚是固定件() {
        for h in [
            Hit::Nav(Tab::Boxes),
            Hit::Nav(Tab::Look),
            Hit::Apply,
            Hit::Cancel,
            Hit::Ok,
        ] {
            assert!(pinned_hit(&h), "{h:?} 应该是固定件");
        }
        for h in [
            Hit::BoxRow(0),
            Hit::BoxDissolve(0),
            Hit::BoxDelete(0),
            Hit::NewBox,
            Hit::ResetColor,
            Hit::Mode(false),
            Hit::Switch(Setting::HideLabel),
        ] {
            assert!(!pinned_hit(&h), "{h:?} 不该当固定件");
        }
    }

    /// 页脚按钮本来就在内容区下方：不加例外就会被内容区过滤掉，点了没反应
    #[test]
    fn 页脚按钮在内容区外() {
        let (_ctop, cbot) = content_band(1.0);
        for tab in [Tab::Boxes, Tab::Look, Tab::Features, Tab::About] {
            let lay = layout(1.0, tab, 3, 0, false);
            let ok = hit(&lay, Hit::Ok);
            assert!(ok.top >= cbot, "{tab:?} 页的「确定」应在内容区下方");
        }
    }

    /// 关于页底部那枚收纳盒：离内容区下沿留出悬挂量（悬停光晕要露全）、居中，
    /// 有更新说明时让位
    #[test]
    fn 底座离内容区下沿留悬挂量() {
        let (_, cbot) = content_band(1.0);
        let lay = layout(1.0, Tab::About, 3, 0, false);
        let rect = hit(&lay, Hit::LogoBox);
        assert_eq!(rect.bottom, cbot - DLOGO_LIFT as i32, "底边没让出光晕的位置");
        // 悬停光晕外扩 10（见 paint_logo），必须还在内容区里，不能被裁掉
        assert!(
            rect.bottom + 10 <= cbot,
            "光晕下沿 {} 会被内容区下沿 {cbot} 切掉",
            rect.bottom + 10
        );
        assert_eq!(rect.right - rect.left, DLOGO as i32);
        // 有更新说明时这块让给说明框，不能再压上去
        let upd = layout(1.0, Tab::About, 3, 0, true);
        assert!(
            upd.hits.iter().all(|(h, _)| *h != Hit::LogoBox),
            "有更新时不该画底座"
        );
    }

    /// 回弹缓动：两端归位，中途允许冲过 1（字母会稍微跳过头再落回）
    #[test]
    fn 回弹缓动端点正确() {
        assert!((ease_out_back(0.0)).abs() < 1e-4);
        assert!((ease_out_back(1.0) - 1.0).abs() < 1e-4);
        assert!(ease_out_back(0.9) > 1.0, "应该有过冲");
        // 收起时倒序：过 100ms 时最后一格已经开始缩，第一个还没动
        let closing = LogoAnim {
            open: false,
            clock: Some(100.0),
            hover: 0.0,
            hover_on: false,
        };
        assert!(closing.letter_p(7) < closing.letter_p(0));
        // 静止时的两个端点
        let out = LogoAnim {
            open: true,
            clock: None,
            hover: 0.0,
            hover_on: false,
        };
        assert_eq!(out.letter_p(0), 1.0);
        let shut = LogoAnim {
            open: false,
            clock: None,
            ..out
        };
        assert_eq!(shut.letter_p(0), 0.0);
    }

    /// 侧栏吸附位置与当前页无关：切到外观 / 功能页后，鼠标位置不能偏
    #[test]
    fn 侧栏命中区不随页面平移() {
        let a = layout(1.0, Tab::Boxes, 3, 0, false);
        for tab in [Tab::Look, Tab::Features, Tab::Hotkeys, Tab::About] {
            let b = layout(1.0, tab, 3, 0, false);
            for t in TABS {
                assert_eq!(
                    hit(&a, Hit::Nav(t)),
                    hit(&b, Hit::Nav(t)),
                    "{tab:?} 页的侧栏位置变了"
                );
            }
        }
    }

    /// 快捷键页：每个盒子一行 + 末尾「模式切换」一行，三列（功能 / 按键绑定 / 清除）
    /// 横向排开、互不重叠，行高与表头一致，内容在内容区里
    #[test]
    fn 快捷键页三列布局正确() {
        let lay = layout(1.0, Tab::Hotkeys, 3, 0, false);
        // 3 个盒子 + 1 行「模式切换」
        assert_eq!(lay.rows.len(), 4);
        let (ctop, cbot) = content_band(1.0);
        assert_eq!(lay.rows[0].top, ctop + HOTKEY_HEADER_H as i32);
        assert_eq!(lay.rows[1].top - lay.rows[0].top, HOTKEY_ROW_H as i32);
        for i in 0..4 {
            let b = hit(&lay, Hit::HotkeyBind(i));
            let c = hit(&lay, Hit::HotkeyConfirm(i));
            let d = hit(&lay, Hit::HotkeyClear(i));
            assert!(b.left >= 182 && d.right <= 658, "越出内容列");
            assert!(b.right <= c.left && c.right <= d.left, "三列互相压住");
            assert_eq!(b.top, lay.rows[i].top + 7);
            assert!(b.bottom <= lay.rows[i].bottom);
            assert!(d.bottom <= lay.rows[i].bottom);
            // 「按键绑定」列往右挪过：不再贴着功能列左边（原 360）
            assert!(b.left > 380, "按键绑定列应该往右挪，实际 {}", b.left);
        }
        assert!(lay.rows[3].bottom <= cbot);
        // 3 个盒子 + 模式切换装得下，不出现滚动条；多到装不下才出现
        assert!(lay.scrollbar.is_none());
        assert!(layout(1.0, Tab::Hotkeys, 30, 0, false).scrollbar.is_some());
        let max = max_page_for(Tab::Hotkeys, 1.0, 30);
        assert!(max > 0);
        // 高 DPI 下三列仍不重叠、不越出右边界；录制时的提示也能排进右沿
        for sc in [1.25, 1.5, 2.0] {
            let l = layout(sc, Tab::Hotkeys, 3, 0, false);
            for i in 0..4 {
                let b = hit(&l, Hit::HotkeyBind(i));
                let c = hit(&l, Hit::HotkeyConfirm(i));
                let d = hit(&l, Hit::HotkeyClear(i));
                assert!(b.right <= c.left && c.right <= d.left, "{sc} 倍屏三列压住");
                assert!(d.right <= (658.0 * sc).round() as i32, "{sc} 倍屏越出右边界");
                // 输入框 + 确定 之后还要给「ESC取消」留至少 40 逻辑像素
                let hint_l = c.right + (8.0 * sc).round() as i32;
                assert!(
                    (658.0 * sc) as i32 - hint_l >= (40.0 * sc) as i32,
                    "{sc} 倍屏 ESC取消 被挤出右沿"
                );
            }
        }
    }

    /// 快捷键页的目标列表：收纳盒按顺序 + 最后一行模式切换；未设置时模式切换留空
    #[test]
    fn 快捷键页末行是模式切换() {
        let cfg = config::Config::default();
        let t = hotkey_targets(&cfg);
        assert_eq!(t.len(), 1);
        assert_eq!(t[0].0, MODE_HOTKEY_TARGET);
        assert!(t[0].2.is_none(), "模式切换默认留空，不自动分配");
        assert_eq!(hotkey_target_at(&cfg, 0).as_deref(), Some(MODE_HOTKEY_TARGET));
        assert_eq!(hotkey_target_at(&cfg, 1), None);

        // 有盒子时：盒子在前，模式切换在末尾
        let mut cfg = config::Config::default();
        config::add_box(&mut cfg, "甲");
        let id = cfg.boxes[0].id.clone();
        let t = hotkey_targets(&cfg);
        assert_eq!(t.len(), 2);
        assert_eq!(t[0].0, id);
        assert_eq!(t[1].0, MODE_HOTKEY_TARGET);

        // 写 / 读目标快捷键：盒子与模式切换互不干扰
        set_hotkey_of(&mut cfg, &id, "Ctrl+1".into());
        set_hotkey_of(&mut cfg, MODE_HOTKEY_TARGET, "Ctrl+Alt+M".into());
        assert_eq!(hotkey_of_target(&cfg, &id).as_deref(), Some("Ctrl+1"));
        assert_eq!(
            hotkey_of_target(&cfg, MODE_HOTKEY_TARGET).as_deref(),
            Some("Ctrl+Alt+M")
        );
        // 清空后是 Some("")（不再自动分配），不是 None
        set_hotkey_of(&mut cfg, MODE_HOTKEY_TARGET, String::new());
        assert_eq!(hotkey_of_target(&cfg, MODE_HOTKEY_TARGET).as_deref(), Some(""));
    }

    /// 收纳盒管理页不再有快捷键胶囊（已挪到独立页）
    #[test]
    fn 收纳盒管理页不再放快捷键() {
        let lay = layout(1.0, Tab::Boxes, 3, 0, false);
        assert!(hit_rect(&lay, Hit::HotkeyBind(0)).is_none());
        assert!(hit_rect(&lay, Hit::HotkeyConfirm(0)).is_none());
        assert!(hit_rect(&lay, Hit::HotkeyClear(0)).is_none());
    }
}


