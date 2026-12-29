//! 长条收纳条：一个顶层分层窗口，横着排 N 个分段，每段是一个收纳盒。
//!
//! 为什么是**顶层**窗口而不是挂在桌面上（Progman/WorkerW）？
//! 阶段 0 的实测结论：Win11 上「分层子窗口」根本不渲染 —— 挂在桌面层里的
//! 窗口没有 alpha 通道，逐像素透明做不出来。顶层窗口则一切正常，
//! 代价是层级要自己管（置顶、Win+D 之后自己恢复）。
//!
//! 代价换来的好处：真·逐像素透明 + 抗锯齿圆角，而且**只有 1 个窗口**，
//! 不再是 N 个盒子各一个 webview（那是原来 800MB 内存的根源）。
//!
//! 形态是**横排胶囊**：一个盒子 = 一段（左边一个图标，右边两个汉字），
//! 整条是**一个**胶囊，嵌在任务栏里。点哪一段就弹出哪个盒子。
//! 新建收纳盒走右键菜单（长条上不再留「+」）。

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

use windows::Win32::Foundation::{CloseHandle, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, EndPaint, GetDC, GetPixel, PAINTSTRUCT, ReleaseDC, CLR_INVALID,
};
use windows::Win32::Graphics::Dwm::{
    DwmGetWindowAttribute, DwmSetWindowAttribute, DWMWA_BORDER_COLOR, DWMWA_CLOAKED,
    DWMWA_COLOR_NONE, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_DONOTROUND,
    DWM_WINDOW_CORNER_PREFERENCE,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Ole::IDropTarget;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    ReleaseCapture, SetCapture, TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, GetAncestor, GetClassNameW,
    GetCursorPos, GetDesktopWindow, GetForegroundWindow,
    GetShellWindow, GetTopWindow, GetWindow, GetWindowLongPtrW, GetWindowThreadProcessId,
    GetWindowPlacement, GetWindowRect, IsIconic, IsWindow, IsWindowVisible, KillTimer, LoadCursorW,
    PostMessageW, RegisterClassW,
    SetCursor, SetForegroundWindow, SetTimer, SetWindowLongPtrW, SetWindowPlacement, SetWindowPos,
    ShowWindow, WindowFromPoint,
    GA_ROOT, GWL_EXSTYLE, GW_HWNDNEXT, HWND_BOTTOM, HWND_NOTOPMOST, HWND_TOP,    HWND_TOPMOST,
    IDC_ARROW,
    IDC_HAND, MA_NOACTIVATE, SC_MINIMIZE, SIZE_MINIMIZED, SWP_NOACTIVATE, SWP_NOMOVE,
    SWP_NOREDRAW, SWP_NOSIZE, SWP_NOZORDER, SWP_SHOWWINDOW, SW_HIDE, SW_RESTORE,
    SW_SHOWNOACTIVATE, WINDOWPLACEMENT, WM_CONTEXTMENU, WM_ERASEBKGND, WM_LBUTTONDBLCLK,
    WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEACTIVATE, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_NCCALCSIZE,
    WM_NCHITTEST, WM_PAINT, WM_RBUTTONUP, WM_SHOWWINDOW, WM_SIZE, WM_SYSCOMMAND, WM_TIMER,
    WS_EX_LAYERED,
    WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP, WNDCLASSW, HTCLIENT,
};
use windows::Win32::System::SystemInformation::GetTickCount64;

use crate::app::app;
use crate::config::{BoxConfig, Config};
use crate::geom;
use crate::icons;
use crate::log;
use crate::render::{Canvas, IconBmp};
use crate::util::wide;

const CLASS_NAME: &str = "LightBoxBar";

/// 鼠标离开窗口（windows crate 把它放在 UI::Controls 里，这里直接用值）
const WM_MOUSELEAVE: u32 = 0x02A3;

/// 「桌面留守」看门狗的定时器 id 和周期（毫秒）
const TIMER_WATCHDOG: usize = 1;
const WATCHDOG_MS: u32 = 200;

/// 悬停切盒的定时器 id 与停留时长（毫秒）。
///
/// 指针进入某个分段后停够 `HOVER_DWELL_MS` 才展开那个盒子；快速划过沿途分段
/// 不逐个开窗（和菜单栏手感一致）。以前挂在 200ms 看门狗拍子上：落在两拍之间
/// 就要白等最多 200ms（实测时快时慢），现在由 `WM_MOUSEMOVE` 单独排一个 80ms
/// 单次计时器，看门狗只做兜底。
const TIMER_HOVER: usize = 2;
const HOVER_DWELL_MS: u32 = 80;

/// 自己给自己投递的「把长条重新摆正」消息（WM_APP + 1）
const WM_APP_REASSERT: u32 = 0x8000 + 1;

/// 切屏后自愈持续的 tick 数（on_tick 每秒一次 → 约 6 秒）。
/// 任务栏在主屏切换 / 插拔显示器时可能花几秒才稳定到最终布局，
/// 这段时间每秒强制重排 + 强制显示，确保任何一次过渡态把长条弄丢都能补回来。
const HEAL_TICKS: u32 = 6;

/// 「显示器布局变了」的标记。
///
/// `WM_DISPLAYCHANGE` 的窗口过程里只置这一个标记，**什么都不做** ——
/// 连句柄都不碰：那条消息到达时外壳正忙着重排任务栏，在它里面调任何
/// 跨进程的东西都可能互等死锁。真正的活在下一秒的 tick 里干。
static DISPLAY_DIRTY: AtomicBool = AtomicBool::new(false);

/// 上一次看到的「显示器几何」签名（只看分辨率 / 位置 / 缩放，**不看工作区**）。
///
/// 用它兜住「`WM_DISPLAYCHANGE` 没送到」的情况：远程桌面断开重连时，
/// 有的驱动组合压根不发那条消息，可分辨率明明换了一轮 —— 而第二轮修复
/// （v1.0.12 之前）全都挂在「收到了那消息」这个前提上，所以一直是死路。
/// 工作区不能算进来：任务栏自动隐藏会改工作区，那不该触发重建。
static MON_SIG: Mutex<String> = Mutex::new(String::new());

/// 显示变化后多久把长条窗口整个重建一次（毫秒）。
///
/// 定在 7 秒：前面有 6 秒过渡期（那几秒里不碰任务栏关系），
/// 等任务栏把布局定下来再重建，免得刚建好又被它重排一次。
const HEAL_REBUILD_MS: u64 = 7_000;
/// 重建后多久复查一次（毫秒）
const HEAL_RECHECK_MS: u64 = 6_000;
/// 最后一次重建后多久再记一次现场（毫秒）
const HEAL_LAST_MS: u64 = 10_000;

/// 显示器几何签名：分辨率 + 位置 + 缩放
fn monitors_sig() -> String {
    geom::monitors()
        .iter()
        .map(|m| {
            format!(
                "{},{},{},{}@{}",
                m.rect.left, m.rect.top, m.rect.right, m.rect.bottom, m.scale
            )
        })
        .collect::<Vec<_>>()
        .join("|")
}

/// 显示器变了：进入过渡期，并排上「重建长条窗口」这一手。
///
/// 为什么是重建窗口：用户已经实测过「退出软件重开」能恢复，重建窗口就是
/// 同一件事能做到的最小版本 —— 而且它**不依赖任何探测**。之前几版都卡在
/// 「先判断坏没坏，再决定修不修」，可判断在远程桌面里本来就不可靠
/// （屏幕像素采不到、`IsWindowVisible` 全程 true），于是修复代码从来没跑过。
fn begin_display_transition(reason: &str) {
    let mut s = state().lock().unwrap();
    s.settling = true;
    s.heal_ticks = HEAL_TICKS;
    s.layout_sig.clear();
    s.heal_stage = 1;
    s.heal_at = unsafe { GetTickCount64() } + HEAL_REBUILD_MS;
    log::info(&format!(
        "{reason}：进入过渡期，{} 秒后重建长条窗口",
        HEAL_REBUILD_MS / 1000
    ));
}

/// 显示变化后的「重建阶梯」，每秒走一级，到点才动。
///
/// 1 → 销毁重建长条窗口（等同于退出重开，重建时重新嵌回任务栏）
/// 2 → 复查：还看不见就再重建一次（第一次可能撞在外壳重排途中）
/// 3 → 记一次现场就收工（再修也是重复劳动，交给看门狗）
///
/// 只在**确定**看不见的时候升级；判断不了（采不到屏幕像素）就停在原地。
/// 全程保持嵌入任务栏，不再有「降级成顶层贴条」那一级。
fn heal_ladder() {
    let (stage, at, keep) = {
        let s = state().lock().unwrap();
        (s.heal_stage, s.heal_at, s.keep)
    };
    if stage == 0 || !keep {
        return;
    }
    if unsafe { GetTickCount64() } < at {
        return;
    }
    let hwnd = {
        let s = state().lock().unwrap();
        s.hwnd
    };
    let Some(hwnd) = hwnd else {
        state().lock().unwrap().heal_stage = 0;
        return;
    };
    match stage {
        1 => {
            log::info("显示变化自愈：重建长条窗口（等同于退出重开）");
            rebuild();
            let mut s = state().lock().unwrap();
            s.heal_stage = 2;
            s.heal_at = unsafe { GetTickCount64() } + HEAL_RECHECK_MS;
        }
        2 => match painted_but_invisible(hwnd) {
            Verdict::Bad(why) => {
                log::info(&format!("显示变化自愈：重建后仍{why}，再重建一次（保持嵌入任务栏）"));
                rebuild();
                let mut s = state().lock().unwrap();
                s.heal_stage = 3;
                s.heal_at = unsafe { GetTickCount64() } + HEAL_LAST_MS;
            }
            Verdict::Ok => {
                log::info("显示变化自愈：重建后长条已可见，结束");
                state().lock().unwrap().heal_stage = 0;
            }
            Verdict::Unknown => {
                log::info("显示变化自愈：屏幕像素采不到，无法判定，保持现状");
                state().lock().unwrap().heal_stage = 0;
            }
            Verdict::Locked => {
                log::info("显示变化自愈：长条被锁屏覆盖，无法判定，保持现状");
                state().lock().unwrap().heal_stage = 0;
            }
        },
        3 => {
            log::info(&format!("显示变化自愈：重建两次后现场 {}", describe(hwnd)));
            state().lock().unwrap().heal_stage = 0;
        }
        _ => state().lock().unwrap().heal_stage = 0,
    }
}

/// 长条离屏幕边缘的最小留白（浮在桌面上时）
const SCREEN_MARGIN: i32 = 24;
/// Dock 模式拖动时，离屏幕边小于这个距离就吸上去（物理像素）
const SNAP_DIST: i32 = 18;
/// 胶囊左右内边距（同时也是每个分段的内边距，段与段之间会贴得很近）
const PAD_X: i32 = 3;
/// 胶囊上下内边距
const PAD_Y: i32 = 3;
/// 图标最大边长（会再按缩放和任务栏高度收一收）
/// 参考同类软件的任务栏样式：图标略小、文字加粗，整体更清爽
const ICON_MAX: i32 = 26;
/// 图标右侧到文字的间距
const GAP: i32 = 3;
/// 隐藏名称后每段的左右内边距：PAD_X(3) 时两个图标只隔 6，挤在一起；
/// 按图标边长的四分之一给（26 → 6，两图标间 12），看着就松开了
const PAD_X_HIDDEN_DIV: i32 = 4;
/// 一个分段里文字最多几个字
const LABEL_CHARS: usize = 2;
/// 名称字号 = 任务栏厚度 × 0.30（物理像素）。
/// 这是参考软件（旧网页版 `BoxView.tsx`）的原公式：
/// `fontSize: designH * 0.3`，`designH` 就是任务栏厚度。
const TEXT_RATIO: f32 = 0.30;
/// 参考软件里图标 = 任务栏厚度 × 0.66；没有任务栏可量时，
/// 就用「文字 ÷ 图标」的同一比例反推，保持两者的相对大小不变。
const ICON_RATIO: f32 = 0.66;

/// 鼠标悬停在哪
#[derive(Clone, Copy, PartialEq)]
enum Hover {
    /// 某个盒子段
    Seg(usize),
}

#[derive(Clone)]
struct Seg {
    id: String,
    icon: Option<IconBmp>,
    /// 这个分段在长条里的左上角（相对窗口）
    x: i32,
    y: i32,
    /// 这个分段的尺寸：横排时高度 = 整条高，竖排时宽度 = 整条宽
    w: i32,
    h: i32,
    /// 分段的名字。横排时在图标右侧，竖排时在图标下方（空 = 不显示）
    label: String,
}

struct BarState {
    hwnd: Option<HWND>,
    segs: Vec<Seg>,
    /// 横向滚动：当前第一个可见分段的序号
    scroll: usize,
    /// 当前窗口里放得下几段
    visible: usize,
    /// 悬停在哪
    hover: Option<Hover>,
    /// 指针进入当前分段的时刻（毫秒，`GetTickCount64`）；0 = 没在悬停计时
    hover_since: u64,
    /// 鼠标左键是不是还按着
    pressed: bool,
    /// 按下之后有没有移动过（移动过 = 拖动，不是点击）
    drag_moved: bool,
    /// 按下时鼠标的**屏幕**坐标
    ///
    /// 拖动的位移必须按屏幕坐标算：客户端坐标会随着窗口自己移动而变，
    /// 拿它当位移就成了「窗口移动 → 鼠标坐标变 → 窗口再移动」的正反馈，
    /// 整条会来回抖（看起来就是闪烁）。
    press_screen: POINT,
    /// 按下时长条左上角（拖动时的基准，避免越拖越快）
    press_origin: POINT,
    /// 长条左上角（屏幕坐标）
    origin: POINT,
    topmost: bool,
    win_w: i32,
    win_h: i32,
    /// 图标边长
    icon: i32,
    /// 文字字号
    text_px: i32,
    /// 是否嵌在任务栏里
    in_bar: bool,
    /// 贴着哪条屏幕边（`None` = 浮在桌面中间、不靠边）
    edge: Option<geom::Edge>,
    /// Dock 模式选定的那条边（`None` = 任务栏模式）。拖动时靠它判断「只能沿边挪」。
    dock: Option<geom::Edge>,
    /// 竖排（贴左边 / 右边时）：分段上下堆叠，名字在图标下方
    vertical: bool,
    /// 第一次排布时才需要把窗口显示出来；之后的重排不许改变显隐
    /// （否则被 Win+D 最小化 / 隐藏后，一次定时重排就又自己冒出来）
    shown_once: bool,
    /// 长条是不是「应该显示」。托盘菜单「隐藏主界面」会把它置 false，
    /// 看门狗看到 false 就不再把它从桌面上拽回来。
    keep: bool,
    /// 「显示桌面」期间是不是已经把它抬到桌面窗口上面了（省得每 200ms 重复抬）
    raised_for_desktop: bool,
    /// Win11 任务栏模式：任务栏自己不可用（被最小化 / 句柄失效）时，
    /// 是不是已经把 owner 摘掉自己撑着了
    pin_detached: bool,
    // 注意：v1.0.15 曾有 force_float / reattach_tried / taskbar_wars /
    // want_repin / repin_at 五个字段，负责在「嵌入任务栏」和「顶层贴条」之间
    // 横跳。2026-12-10 实测这条备胎路会自持成死循环：贴条被任务栏按钮区压住
    // → 攒够 3 次自动嵌回 → 嵌入态画不出 → 又降级贴条，每 2 分钟一轮，用户没
    // 碰鼠标也反复消失/出现。现已全部删除：Win10 永远嵌在任务栏里，画不出就
    // 重建窗口（重建时重新 SetParent 嵌回），没有第二条渲染路径。
    /// 显示变化后的「重建阶梯」走到第几级（0 = 没在修）。
    ///
    /// 远程桌面断开重连之后，长条会变成「能点、屏幕上看不见」的空壳。
    /// 用户已经验证过「退出软件重开」能恢复 —— 那就照着做同一件事：
    /// **把长条窗口整个销毁重建**。这一步不靠任何探测（探针在那种环境下
    /// 可能采不到屏幕像素），到点就执行；修好了再谈别的。
    /// 1 = 等重建；2 = 等复查（还不行就再重建一次）；0 = 完事。
    heal_stage: u32,
    /// 阶梯下一级什么时候执行（毫秒，`GetTickCount64`）
    heal_at: u64,
    /// 上一次看门狗是不是判定「被盖住 / 被藏起来」（诊断日志只在状态翻转时记一条）
    was_lost: bool,
    /// 上一次是不是判定「长条被别人压在头上」（同样只用于日志翻转）
    was_covered: bool,
    /// 连续几 tick 判定「被压住」。要连续两三次才动手：任务栏在旁边刷新时
    /// 命中测试偶尔会有一两帧的抖动，一抖就抬 z-order，屏幕上就是一闪。
    cover_ticks: u32,
    /// 上一次为了「被压住」抬 z-order 的时刻（毫秒）。抬完给一段冷却，
    /// 免得和别的置顶窗口（录屏遮罩之类）来回抢，变成持续闪烁。
    raise_at: u64,
    /// 切屏后的「自愈倒计时」（单位：秒）。切屏瞬间任务栏还在重排，
    /// 当场按过渡态任务栏布局会把长条挂错 / 挪走 / 卡在隐藏态。
    /// 所以只标记这一个计数，让接下来几秒的 tick 每秒强制重排 + 强制显示，
    /// 覆盖任务栏从过渡态稳定的整个过程。
    heal_ticks: u32,
    /// 「显示器布局正在变」的过渡期（和 `heal_ticks` 一起起停）。
    ///
    /// 这段时间里窗口和任务栏的父子关系**一律不动**：切屏那几秒外壳线程正在
    /// 重排任务栏，`SetParent` / 改 owner 都是跨进程同步调用，一调就可能两边
    /// 互等到超时 —— 用户看到的是主界面整个卡死（连托盘菜单都点不出来）。
    /// 位置、大小、重画照常做，只是先按「现在实际挂在哪儿」算坐标。
    settling: bool,
    /// 上一次重排是否「任务栏模式下没拿到任务栏条」（诊断日志只在翻转时记）
    was_strip_missing: bool,
    layout_sig: String,
    /// 长条作为拖放目标（把桌面图标拖进某个分段）
    drop_target: Option<IDropTarget>,
    /// 上一次绘制时，屏幕坐标 + 该处「本该是什么颜色」的采样点。
    ///
    /// 用来判断长条到底有没有画到屏幕上：窗口 `IsWindowVisible`、位置、样式
    /// 全部正常，可屏幕那块地方却是别的画面 —— 远程桌面 / 外壳重排之后会出现
    /// 这种「能点、什么都不显示」的空壳。比对屏幕像素和这里记下的颜色，
    /// 是唯一能真正分辨「看不看得见」的办法。
    probe: Vec<(i32, i32, (u8, u8, u8))>,
    /// 上一次「画没画出来」体检的结论（`ok` / `unknown` / `bad:病因`）。
    /// 只在结论翻转时记一条日志 —— 每 5 秒刷一条会把日志淹掉，
    /// 可结论错了又必须留证据（上一版判定错误却一声不响，问题一直查不出来）。
    probe_key: String,
    /// 是不是因为「全屏窗口盖住了长条所在的屏幕」而故意隐藏（让位）。
    ///
    /// Win11 的任务栏模式是置顶贴条，网页视频全屏时视频窗口是普通层，
    /// 长条会一直压在视频上面挡住画面。未勾置顶时，全屏期间把长条藏起来，
    /// 退出全屏再恢复；这个标志还负责拦住看门狗「不可见就救活」的逻辑，
    /// 否则每 200ms 藏一次、救一次，反而变成闪烁。
    fs_hidden: bool,
}

static BAR: OnceLock<Mutex<BarState>> = OnceLock::new();

// 状态只在主线程里读写，HWND 只是句柄。
unsafe impl Send for BarState {}

fn state() -> &'static Mutex<BarState> {
    BAR.get_or_init(|| {
        Mutex::new(BarState {
            hwnd: None,
            segs: Vec::new(),
            scroll: 0,
            visible: 1,
            hover: None,
            hover_since: 0,
            pressed: false,
            drag_moved: false,
            press_screen: POINT::default(),
            press_origin: POINT::default(),
            origin: POINT::default(),
            topmost: false,
            win_w: 0,
            win_h: 0,
            icon: ICON_MAX,
            text_px: 0,
            in_bar: false,
            edge: None,
            dock: None,
            vertical: false,
            shown_once: false,
            keep: true,
            raised_for_desktop: false,
            pin_detached: false,
            heal_stage: 0,
            heal_at: 0,
            was_lost: false,
            was_covered: false,
            cover_ticks: 0,
            raise_at: 0,
            heal_ticks: 0,
            settling: false,
            was_strip_missing: false,
            layout_sig: String::new(),
            drop_target: None,
            probe: Vec::new(),
            probe_key: String::new(),
            fs_hidden: false,
        })
    })
}

/// 鼠标点到了第几段（绝对序号）。滚动之前的段不算。
///
/// 横排竖排共用一套：每个分段都有自己的矩形，两个轴都比一次即可。
fn seg_at(x: i32, y: i32) -> Option<usize> {
    let s = state().lock().unwrap();
    if x < 0 || x >= s.win_w || y < 0 || y >= s.win_h {
        return None;
    }
    for (i, seg) in s.segs.iter().enumerate().skip(s.scroll) {
        if x >= seg.x && x < seg.x + seg.w && y >= seg.y && y < seg.y + seg.h {
            return Some(i);
        }
    }
    None
}

unsafe extern "system" fn wnd_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_NCCALCSIZE => LRESULT(0),
        WM_ERASEBKGND => LRESULT(1),
        WM_PAINT => {
            // 分层窗口的内容是 `UpdateLayeredWindow` 推上去的，本来不吃 WM_PAINT。
            // 但父窗口（任务栏）重绘、或者外壳强制重画时会把它 invalidate，
            // 默认处理什么都不画 —— 长条就从屏幕上消失了（还能点，内容全空）。
            // 这里先把脏区验掉（不验会无限重进 WM_PAINT），再重推一次内容。
            unsafe {
                let mut ps = PAINTSTRUCT::default();
                let _ = BeginPaint(hwnd, &mut ps);
                let _ = EndPaint(hwnd, &ps);
            }
            repaint(hwnd);
            LRESULT(0)
        }
        WM_NCHITTEST => LRESULT(HTCLIENT as isize),
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        WM_MOUSEMOVE => {
            let x = (lp.0 & 0xffff) as i16 as i32;
            let y = ((lp.0 >> 16) & 0xffff) as i16 as i32;
            on_mouse_move(hwnd, x, y);
            // 登记「鼠标离开」通知：没有它，鼠标快速移出长条后收不到消息，
            // 上一次的悬停高亮就会一直留着。
            let mut tme = TRACKMOUSEEVENT {
                cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                dwFlags: TME_LEAVE,
                hwndTrack: hwnd,
                dwHoverTime: 0,
            };
            let _ = TrackMouseEvent(&mut tme);
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            on_mouse_leave(hwnd);
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            on_mouse_down();
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            on_mouse_up(x_of(lp), y_of(lp));
            LRESULT(0)
        }
        WM_LBUTTONDBLCLK => {
            // 双击不额外处理：单击已经会开面板，双击再来一次等于把它关掉
            LRESULT(0)
        }
        WM_RBUTTONUP => {
            match seg_at(x_of(lp), y_of(lp)) {
                Some(i) => crate::menu::box_menu(i),
                None => crate::menu::bar_menu(),
            }
            LRESULT(0)
        }
        WM_CONTEXTMENU => LRESULT(0),
        WM_MOUSEWHEEL => {
            let delta = ((wp.0 >> 16) & 0xffff) as i16;
            scroll_by(if delta > 0 { -1 } else { 1 });
            LRESULT(0)
        }
        WM_SYSCOMMAND => {
            // 拒绝 SC_MINIMIZE，尽量不要被「显示桌面」收走
            if (wp.0 & 0xfff0) as u32 == SC_MINIMIZE {
                return LRESULT(0);
            }
            DefWindowProcW(hwnd, msg, wp, lp)
        }
        WM_SIZE => {
            // 「显示桌面 / Win+D」会绕过 WM_SYSCOMMAND，直接把顶层窗口最小化。
            // 长条是桌面的一部分，不能跟着消失：收到最小化就立刻无激活地放回来
            // （不抢焦点、不动位置、不改变 z-order），其他窗口照常最小化。
            if wp.0 as u32 == SIZE_MINIMIZED {
                if app().running.load(Ordering::Relaxed) && state().lock().unwrap().keep {
                    log::info("长条收到最小化（Win+D / 显示桌面），无激活地放回来");
                    restore_without_activate(hwnd);
                    repaint(hwnd);
                    watchdog(hwnd);
                }
                return LRESULT(0);
            }
            DefWindowProcW(hwnd, msg, wp, lp)
        }
        WM_SHOWWINDOW => {
            // 被系统「藏」起来同样要反弹。只弹自己该显示的情况（用户点
            // 「隐藏主界面」时 keep=false，这里不能把它拽回来）。
            //
            // 不能在这个消息里直接 ShowWindow —— 会在 WM_SHOWWINDOW 里递归，
            // 投递一条自己的消息，等这一轮走完再动手。
            if wp.0 == 0 && app().running.load(Ordering::Relaxed) && state().lock().unwrap().keep {
                unsafe {
                    let _ = PostMessageW(Some(hwnd), WM_APP_REASSERT, WPARAM(0), LPARAM(0));
                }
            }
            DefWindowProcW(hwnd, msg, wp, lp)
        }
        WM_APP_REASSERT => {
            // 全屏让位期间（有意隐藏）不要把它又「断言」出来
            if !state().lock().unwrap().fs_hidden {
                reassert(hwnd);
                // 被系统藏过一次的窗口，分层内容可能已经跟丢了 —— 顺手重推一遍
                repaint(hwnd);
            }
            LRESULT(0)
        }
        crate::appbar::CALLBACK => {
            // 外壳关于「底部预留带」的通知：全屏应用开关 / 别的工具栏挪位 / 状态变化
            crate::appbar::on_notify(wp.0, lp.0);
            LRESULT(0)
        }
        WM_TIMER => {
            match wp.0 {
                TIMER_HOVER => {
                    // 80ms 悬停单次计时到点：先停掉，再按真实停留时长复核；
                    // 系统计时器偶尔提前几毫秒到，就按剩余时间补排一次
                    unsafe {
                        let _ = KillTimer(Some(hwnd), TIMER_HOVER);
                    }
                    let remain = {
                        let s = state().lock().unwrap();
                        if !crate::panel::hover_mode() || s.hover_since == 0 {
                            0
                        } else {
                            let elapsed =
                                unsafe { GetTickCount64() }.saturating_sub(s.hover_since) as u32;
                            HOVER_DWELL_MS.saturating_sub(elapsed)
                        }
                    };
                    if remain == 0 {
                        hover_trigger_check();
                    } else if crate::panel::hover_mode() {
                        unsafe {
                            SetTimer(Some(hwnd), TIMER_HOVER, remain, None);
                        }
                    }
                }
                TIMER_WATCHDOG => {
                    // 悬停切盒兜底（正常已由 TIMER_HOVER 在 80ms 时触发）
                    hover_trigger_check();
                    watchdog(hwnd);
                }
                _ => {}
            }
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

/// 窗口类名（拿不到就给空串）
fn class_of(hwnd: HWND) -> String {
    let mut buf = [0u16; 64];
    let n = unsafe { GetClassNameW(hwnd, &mut buf) };
    String::from_utf16_lossy(&buf[..n.max(0) as usize])
}

/// 窗口所属进程的可执行文件名（不带路径，如 `LockApp.exe`）。查不到返回 None。
fn process_name(hwnd: HWND) -> Option<String> {
    use windows::Win32::System::Threading::{
        OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32,
        PROCESS_QUERY_LIMITED_INFORMATION,
    };
    let mut pid = 0u32;
    unsafe {
        let _ = GetWindowThreadProcessId(hwnd, Some(&mut pid));
    }
    if pid == 0 {
        return None;
    }
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buf = [0u16; 260];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, windows::core::PWSTR(buf.as_mut_ptr()), &mut len);
        let _ = CloseHandle(h);
        if ok.is_err() || len == 0 {
            return None;
        }
        let full = String::from_utf16_lossy(&buf[..len as usize]);
        Some(full.rsplit(['\\', '/']).next().unwrap_or(&full).to_string())
    }
}

/// 窗口是不是锁屏界面（锁屏盖在长条上是正常现象，不能当故障反复恢复）。
///
/// 锁屏时屏幕命中会拿到锁屏自己的全屏窗口：
///  · `LockScreenBackstopFrame` —— 锁屏背景回退层（Win10/11 锁屏期间）；
///  · `Windows.UI.Core.CoreWindow` —— 仅限锁屏宿主 `LockApp.exe` 的窗口
///    （锁屏切换动画期间出现；别的 UWP 应用也是这个类，不能一概算锁屏）。
fn is_lock_screen_cover(hwnd: HWND) -> bool {
    if hwnd.0.is_null() {
        return false;
    }
    let cls = class_of(hwnd);
    if cls == "LockScreenBackstopFrame" {
        return true;
    }
    if cls == "Windows.UI.Core.CoreWindow" {
        return process_name(hwnd)
            .map(|n| n.eq_ignore_ascii_case("LockApp.exe"))
            .unwrap_or(false);
    }
    false
}

/// 这个窗口是不是「桌面」本身（Progman / WorkerW）。
fn is_desktop_window(hwnd: HWND) -> bool {
    if hwnd.0.is_null() {
        return false;
    }
    unsafe {
        if hwnd == GetShellWindow() || hwnd == GetDesktopWindow() {
            return true;
        }
    }
    matches!(class_of(hwnd).as_str(), "Progman" | "WorkerW")
}

/// 长条中心点现在归谁？如果归桌面（桌面图标也算），说明长条被「显示桌面」
/// 盖住了。
///
/// 只在长条**不是**置顶的时候才有意义：置顶时中心点当然归长条自己。
/// 用「点在哪」而不是「前台是谁」是有原因的：按 Win+D 之后桌面并不会
/// 拿走前台（前台还是刚才那个程序），只看前台会漏判 —— 上一版就是这么
/// 失效的。
fn covered_by_desktop(hwnd: HWND) -> bool {
    unsafe {
        let mut rc = RECT::default();
        if GetWindowRect(hwnd, &mut rc).is_err() {
            return false;
        }
        let pt = POINT {
            x: (rc.left + rc.right) / 2,
            y: (rc.top + rc.bottom) / 2,
        };
        let hit = WindowFromPoint(pt);
        if hit.0.is_null() {
            return false;
        }
        let root = GetAncestor(hit, GA_ROOT);
        is_desktop_window(if root.0.is_null() { hit } else { root })
    }
}

/// 普通窗口层最顶上那个窗口是不是桌面 —— 也就是「显示桌面 / Win+D」
/// 现在生不生效。
///
/// 桌面被抬起时它就压在普通窗口层的最上面；我们为了不被盖住已经换成
/// 置顶层，所以遍历时要把置顶窗口（含自己）和隐藏窗口跳过。
fn desktop_raised() -> bool {
    unsafe {
        let mut h = GetTopWindow(None).unwrap_or_default();
        // z-order 里可能有各种零星窗口，走 64 个还找不到就认为没抬起来
        for _ in 0..64 {
            if h.0.is_null() {
                break;
            }
            let ex = GetWindowLongPtrW(h, GWL_EXSTYLE);
            if ex & WS_EX_TOPMOST.0 as isize != 0 || !IsWindowVisible(h).as_bool() {
                h = GetWindow(h, GW_HWNDNEXT).unwrap_or_default();
                continue;
            }
            return is_desktop_window(h);
        }
        false
    }
}

/// 把长条抬到置顶层（「显示桌面」抬起来的桌面在普通层，压不到置顶层）。
fn raise_topmost(hwnd: HWND) {
    unsafe {
        let _ = SetWindowPos(
            hwnd,
            Some(HWND_TOPMOST),
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOREDRAW,
        );
    }
}

/// 抬到**置顶带的最前面**（任务栏模式用）。
///
/// 长条在任务栏里时本来就是置顶窗口，再调一次 `HWND_TOPMOST` 对 z-order 是空操作；
/// 要压过「显示桌面」抬起来的桌面，必须再补一次 `HWND_TOP` —— 对置顶窗口来说
/// 它表示「排在置顶带最前」，而不是掉回普通层。
fn raise_topmost_front(hwnd: HWND) {
    raise_topmost(hwnd);
    unsafe {
        let _ = SetWindowPos(
            hwnd,
            Some(HWND_TOP),
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOREDRAW,
        );
    }
}

/// 把被最小化 / 藏起来的长条放回来，**不抢焦点**。
///
/// 长条挂着 `WS_EX_NOACTIVATE`，`SW_RESTORE` 那种「恢复并激活」会打断用户
/// 正在打字的窗口。`ShowWindow(SW_SHOWNOACTIVATE)` 对最小化的窗口一般不生效，
/// 所以再补一次 `SetWindowPlacement`（showCmd 显式写 SW_SHOWNOACTIVATE）——
/// 这是官方推荐的「恢复但不激活」组合。
///
/// 还不行（Win11 的「显示桌面」会跟这里抢）才退回 `SW_RESTORE`：宁可短暂
/// 抢一下前台，也不能让长条一直看不见。
fn restore_without_activate(hwnd: HWND) {
    // 全屏让位期间长条是有意隐藏的：任何「救活」路径都别把它放出来
    if state().lock().unwrap().fs_hidden {
        return;
    }
    unsafe {
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        if IsIconic(hwnd).as_bool() {
            let mut wp = WINDOWPLACEMENT {
                length: std::mem::size_of::<WINDOWPLACEMENT>() as u32,
                ..Default::default()
            };
            if GetWindowPlacement(hwnd, &mut wp).is_ok() {
                wp.showCmd = SW_SHOWNOACTIVATE.0 as u32;
                let _ = SetWindowPlacement(hwnd, &wp);
            }
        }
        if IsIconic(hwnd).as_bool() {
            let _ = ShowWindow(hwnd, SW_RESTORE);
            log::info("无激活恢复没生效，退回 SW_RESTORE");
        }
    }
}

/// 长条该不该待在置顶带。
///
/// 任务栏模式必须（贴条要压住任务栏）；Dock 模式只在用户勾了「置顶」时才该进
/// —— 否则它就是个普通浮动窗口，被别的窗口盖住是正常的。
fn need_topmost(in_bar: bool, user_topmost: bool) -> bool {
    in_bar || user_topmost
}

/// 把长条从置顶带降回普通层（位置、大小、显隐都不动）。
///
/// 用在「用户没勾置顶，但窗口不知怎么成了 topmost」的兜底上。
fn lower_to_normal(hwnd: HWND) {
    unsafe {
        let _ = SetWindowPos(
            hwnd,
            Some(HWND_NOTOPMOST),
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOREDRAW,
        );
    }
}

/// 把长条重新摆正：显示 + 按当前模式摆层级 + 立刻重画。
///
/// 用在「系统刚把长条藏起来」的反弹路径上（见 `WM_SHOWWINDOW`）。
fn reassert(hwnd: HWND) {
    if !app().running.load(Ordering::Relaxed) {
        return;
    }
    {
        let s = state().lock().unwrap();
        if !s.keep || s.fs_hidden {
            return;
        }
    }
    log::info("重新断言长条的显示与层级");
    restore_without_activate(hwnd);
    // 锁的顺序统一成「先 cfg 后 state」，别和别处反着来形成死锁
    let user_topmost = app().cfg.lock().unwrap().bar.topmost;
    let in_bar = state().lock().unwrap().in_bar;
    unsafe {
        // 以前这里无条件 `HWND_TOPMOST`，任务栏模式下是对的（贴条要压住任务栏），
        // 但在 **Dock 模式**下就是 bug：长条只是浮在桌面上的普通窗口，一旦被系统
        // 藏过一次（切虚拟桌面、Win+D、锁屏恢复、显示器休眠…都会走这条反弹路径），
        // 就会被永久抬进置顶带，之后盖住所有窗口 —— 用户看到的就是
        // 「没设置置顶，主界面却总在最前面」，而且只能重启程序才恢复。
        //
        // 现在按模式来：任务栏模式或用户勾了置顶才进置顶带；Dock 模式只恢复显示，
        // 用 SWP_NOZORDER 保持它原来的层级。
        // SWP_SHOWWINDOW 还要留着：它会把 WS_VISIBLE 一起重新断言一遍 —— 有些
        // 「隐式隐藏」（owner 被藏、任务栏重排）只看 IsWindowVisible 是看不出来的。
        if need_topmost(in_bar, user_topmost) {
            let _ = SetWindowPos(
                hwnd,
                Some(HWND_TOPMOST),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOREDRAW | SWP_SHOWWINDOW,
            );
        } else {
            let _ = SetWindowPos(
                hwnd,
                None,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOREDRAW | SWP_NOZORDER
                    | SWP_SHOWWINDOW,
            );
        }
    }
    repaint(hwnd);
}

/// 任务栏模式（Win11）：任务栏自己不可用时先把 owner 摘掉。
///
/// 贴条是**被任务栏拥有**的窗口。Win11 按 Win+D 时任务栏会被最小化/收走，
/// 被拥有的窗口跟着一起不可见 —— 但 `IsWindowVisible` 仍然是 `true`、
/// `IsIconic` 也是 `false`，看门狗完全看不出来，只有用户点一下任务栏
/// （owner 重新显示）长条才回来，这正是「按了 Win+D 就再也不显示」的成因。
///
/// 所以任务栏不可用时先 `unpin`（摘掉 owner）让它自己撑着，任务栏回来再挂回去。
/// 任务栏只是**被自动隐藏**（没最小化）时不动它，否则自动隐藏任务栏的用户
/// 会看到长条浮在屏幕最下沿。
fn maintain_pin(hwnd: HWND) {
    if !crate::taskbar::is_win11() {
        return;
    }
    let Some(tb) = crate::taskbar::taskbar() else {
        return;
    };
    let detached = state().lock().unwrap().pin_detached;
    let usable = unsafe { IsWindow(Some(tb)).as_bool() && !IsIconic(tb).as_bool() };
    match (usable, detached) {
        (false, false) => {
            crate::taskbar::unpin(hwnd);
            state().lock().unwrap().pin_detached = true;
            log::info("任务栏被最小化/失效：长条先摘掉 owner 自己撑着");
        }
        (true, true) => {
            crate::taskbar::pin(hwnd);
            state().lock().unwrap().pin_detached = false;
            log::info("任务栏恢复：长条重新挂回任务栏");
        }
        _ => {}
    }
}

/// 窗口是不是被 DWM「隐身」了（cloaked）。
///
/// 「显示桌面」/ 任务栏重排时，shell 会把窗口标记成 cloaked：窗口的
/// `WS_VISIBLE` 还在、`IsWindowVisible` 也还是 true，但 DWM 根本不合成它，
/// 屏幕上就是一片空白。这条只用来写诊断日志 —— 我们自己没法取消 cloaked，
/// 但它能证明「按 Win+D 后看不见」到底是哪种情况。
fn cloaked(hwnd: HWND) -> bool {
    let mut v: u32 = 0;
    unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            &mut v as *mut u32 as *mut core::ffi::c_void,
            std::mem::size_of::<u32>() as u32,
        )
        .is_ok()
            && v != 0
    }
}

/// 分层窗口样式还在不在。
///
/// `UpdateLayeredWindow` 的前提就是 `WS_EX_LAYERED`。外壳（任务栏）重排自己的
/// 子窗口时偶尔会把 EXSTYLE 改回普通窗口：这时窗口照样能点、`IsWindowVisible`
/// 照样是 true，但**什么都没画**——逐像素通道没了，我们又没有 WM_PAINT 绘制代码，
/// 屏幕上就是凭空消失。
fn layered_ok(hwnd: HWND) -> bool {
    unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) & WS_EX_LAYERED.0 as isize != 0 }
}

/// 分层样式被改掉了就补回来（每次重画前顺手查一次，代价是一次 GetWindowLongPtr）。
fn ensure_layered(hwnd: HWND) {
    if layered_ok(hwnd) {
        return;
    }
    unsafe {
        let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
        SetWindowLongPtrW(hwnd, GWL_EXSTYLE, ex | WS_EX_LAYERED.0 as isize);
    }
    log::info("长条丢了 WS_EX_LAYERED（窗口还能点、但什么都没画），已补回");
}

/// 看门狗计数器：每 200ms 加一，满 25 次（5 秒）做一次「画没画出来」的像素采样。
static TICKS: AtomicU32 = AtomicU32::new(0);
/// 「重推画面」用的秒计数器（`on_tick` 每秒加一，满 3 次推一次）
static REPAINT_TICKS: AtomicU32 = AtomicU32::new(0);
/// 上一次因为「画面没推上去」重建的时刻：15 秒内不重复折腾。
///
/// 这个值不能太长：重建是唯一恢复手段，真坏了用户就是「点了没反应」；
/// 以前写 60 秒，等于一分钟内点了都没反应。
static LAST_ZOMBIE_REBUILD: AtomicU64 = AtomicU64::new(0);

fn zombie_rebuild_due() -> bool {
    let now = unsafe { GetTickCount64() };
    now.saturating_sub(LAST_ZOMBIE_REBUILD.load(Ordering::Relaxed)) > 15_000
}

fn mark_zombie_rebuild() {
    LAST_ZOMBIE_REBUILD.store(unsafe { GetTickCount64() }, Ordering::Relaxed);
    // 计数也归零：重建后给它完整的 5 秒再复查，别下一 tick 又判一次
    TICKS.store(0, Ordering::Relaxed);
}

/// 长条「看着还活着、其实屏幕上什么都没有」的体检，返回病因供日志用。
///
/// 用户报过的症状：远程桌面里点一下长条，界面消失；那一片区域还能点出面板，
/// 但托盘点「显示主界面」没反应 —— 因为窗口没被隐藏、也没最小化，
/// `IsWindowVisible` 一直是 true，老代码只在它 false 时才重建，永远进不去。
///
/// 这里换三个真能区分「看得见」的判据：
///  · 分层样式丢了 → `UpdateLayeredWindow` 静默失败，窗口成了空壳；
///  · 被 DWM cloak → `WS_VISIBLE` 正常但不合成；
///  · 窗口就在鼠标下面（没被别人盖住），可屏幕上的像素既不是底板色也不是图标
///    —— 那就是画面根本没推上去。
///
/// 被别的窗口正常盖住时（Dock 模式没勾置顶、显示桌面把桌面抬上来）一律返回
/// `None`：那不是故障，抢到前面反而打扰用户。
/// 「长条到底画没画出来」的结论。
///
/// 分三档是有原因的：`Unknown` 必须和 `Ok` / `Bad` 分开。远程桌面里
/// `GetPixel` 偶尔一个点都采不到，那时候既不能当成「坏了」去重建
/// （会把好好的界面拆掉重来），也不能当成「好了」继续蒙着。
enum Verdict {
    /// 看得见（或者被别的窗口正常盖住 —— 那不是故障）
    Ok,
    /// 确定看不见，附带病因
    Bad(&'static str),
    /// 判断不了：屏幕像素采样没拿到
    Unknown,
    /// 锁屏界面盖着：锁屏期间本来看不见长条，不算故障，不恢复
    Locked,
}

fn painted_but_invisible(hwnd: HWND) -> Verdict {
    let (keep, origin, w, h, probe) = {
        let s = state().lock().unwrap();
        (s.keep, s.origin, s.win_w, s.win_h, s.probe.clone())
    };
    if !keep {
        return Verdict::Ok;
    }
    if unsafe { !IsWindowVisible(hwnd).as_bool() } || unsafe { IsIconic(hwnd).as_bool() } {
        // 隐藏 / 最小化有各自的恢复路径，不算「画不出来」
        return Verdict::Ok;
    }
    if !layered_ok(hwnd) {
        return Verdict::Bad("丢了分层窗口样式");
    }
    if w <= 16 || h <= 16 {
        return Verdict::Bad("尺寸异常");
    }
    if cloaked(hwnd) {
        return Verdict::Bad("被 DWM 隐身");
    }
    let cx = origin.x + w / 2;
    let cy = origin.y + h / 2;
    let at = unsafe { WindowFromPoint(POINT { x: cx, y: cy }) };
    // 中心点不是自己：被别的窗口盖着。
    //  · 压在头上的是任务栏 → 不是「正常被盖」，那是长条掉到任务栏后面了，
    //    用户看到的就是整条消失（以前这里一律 return，于是看门狗永远
    //    不认为有问题，托盘点「显示主界面」也什么都不做）；
    //  · 任务栏模式 / 用户勾了置顶 → 长条本该压在最前面，被**任何**窗口盖住都是
    //    异常。录屏软件的全屏遮罩、抓屏工具的边框层都会盖住它，而此时
    //    `IsWindowVisible`、位置、样式全都正常 —— 旧代码在这里一律当「正常被盖」，
    //    于是用户在录屏时看到主界面消失，托盘点「显示主界面」也毫无反应，
    //    只能退出重开（重开的窗口天然在置顶带最前面，所以一开就回来）。
    //  · Dock 模式没勾置顶（显示桌面把桌面抬上来之类）才是正常的，别去抢。
    if at != hwnd {
        if is_taskbar_window(at) {
            return Verdict::Bad("掉到任务栏后面");
        }
        // 锁屏界面盖在最上面是正常状态：锁屏本来就该遮住整个桌面，
        // 当成「被别的窗口盖住」去反复抬/重画没有意义（也压不过锁屏），
        // 2026-12-19 日志里 99%（10,980 / 11,076）的恢复循环都是这么来的。
        // 解锁后命中回到长条自己，下一拍自动恢复监测。
        if is_lock_screen_cover(at) {
            return Verdict::Locked;
        }
        // 自己的面板 / 改名窗 / 提示框压着，正常
        if is_own_process(at) {
            return Verdict::Ok;
        }
        // 锁的顺序统一成「先 cfg 后 state」
        let topmost = app().cfg.lock().unwrap().bar.topmost;
        let in_bar = state().lock().unwrap().in_bar;
        if in_bar || topmost {
            return Verdict::Bad("被别的窗口盖住");
        }
        return Verdict::Ok;
    }
    // 跟「上一次画出来的颜色」逐点比对：多数点对不上，就说明屏幕上
    // 那块地方是别的画面。用画布自己的像素当参照，采样点落在图标/文字上也不会误判。
    let mut checked = 0;
    let mut bad = 0;
    unsafe {
        let hdc = GetDC(None);
        if hdc.0.is_null() {
            return Verdict::Unknown;
        }
        for (rx, ry, want) in &probe {
            let sx = origin.x + *rx;
            let sy = origin.y + *ry;
            // 这个点被别的窗口压着就不算 —— Dock 模式没勾置顶时被盖住是常态
            if WindowFromPoint(POINT { x: sx, y: sy }) != hwnd {
                continue;
            }
            let v = GetPixel(hdc, sx, sy);
            if v.0 == CLR_INVALID {
                continue;
            }
            let (r, g, b) = (
                (v.0 & 0xff) as i32,
                ((v.0 >> 8) & 0xff) as i32,
                ((v.0 >> 16) & 0xff) as i32,
            );
            checked += 1;
            if (r - want.0 as i32).abs() > 16
                || (g - want.1 as i32).abs() > 16
                || (b - want.2 as i32).abs() > 16
            {
                bad += 1;
            }
        }
        ReleaseDC(None, hdc);
    }
    if checked < 2 {
        // 一个像素都没采到（远程会话 / 屏幕 DC 被挡）：老实说不知道。
        // 这种时候千万别当成「坏了」去反复重建 —— 会把人好好的界面拆了。
        return Verdict::Unknown;
    }
    if bad * 2 > checked {
        return Verdict::Bad("画面没推上去");
    }
    Verdict::Ok
}

/// 按病因分派恢复动作（便宜的先试，实在不行才换渲染路径）。
///
/// `quiet`：同一病因连续重试时不再重复记日志（动作照旧做），
/// 真实被长期置顶窗口遮罩时不让日志每 5 秒刷两条。
fn recover(why: &str, quiet: bool) {
    match why {
        // 样式丢了：`ensure_layered` + 重推一次画面就能好，不用动别的
        "丢了分层窗口样式" => {
            if let Some(h) = state().lock().unwrap().hwnd {
                ensure_layered(h);
                repaint(h);
            }
            mark_zombie_rebuild();
        }
        // 尺寸还没排过版：重排一次即可
        "尺寸异常" => {
            layout_and_paint();
            mark_zombie_rebuild();
        }
        // 被别的窗口（录屏遮罩 / 抓屏工具 / 别的置顶工具）压在头上：画面是好的，
        // 只是层级被抢了。**不能重建窗口**（重建出来一样被盖），抬到置顶带最前即可。
        "被别的窗口盖住" => {
            // 先把句柄取出来再动 —— `if let Some(h) = state().lock()...` 的临时
            // guard 会活到整个 if let 结束，块内再锁一次就死锁。
            let hwnd = state().lock().unwrap().hwnd;
            if let Some(h) = hwnd {
                if !quiet {
                    let name = who_covers(h)
                        .map(|c| format!("{:?}（{}）", c, class_of(c)))
                        .unwrap_or_else(|| "未知窗口".into());
                    log::info(&format!("长条被 {name} 盖住：抬到置顶带最前"));
                }
                raise_topmost_front(h);
                repaint(h);
            }
            // 这里不设 `LAST_ZOMBIE_REBUILD`：抬层级很便宜，被反复抢时每两三秒
            // 抬一次都行；走那个 15 秒冷却反而不够快（用户正在录屏，看不到界面）。
            state().lock().unwrap().raise_at = unsafe { GetTickCount64() };
            TICKS.store(0, Ordering::Relaxed);
        }
        // 其余都是「分层内容没合成上去」。**唯一的办法是重建窗口**：
        // 新窗口会在 `layout_and_paint` 里重新 `SetParent` 嵌回任务栏，等于
        // 换了一张全新的重定向表面（和用户「退出软件重开」是同一件事）。
        //
        // v1.0.15 以前这里分两级 —— 先 `reattach` 重挂一次，不行就降级成顶层
        // 贴条。那条降级路会自持成死循环（贴条被任务栏按钮区压 → 自动嵌回 →
        // 画不出 → 又降级），2026-12-10 实测每 2 分钟一轮、反复消失出现。
        // 现在不再有备胎：只重建、只嵌入，重建次数由 `LAST_ZOMBIE_REBUILD` 限流。
        _ => {
            if let Some(h) = state().lock().unwrap().hwnd {
                log::info(&format!(
                    "长条{why}：重建窗口（重新嵌入任务栏），现场 {}",
                    describe(h)
                ));
            } else {
                log::info(&format!("长条{why}：窗口已失效，重建并嵌入任务栏"));
            }
            mark_zombie_rebuild();
            rebuild();
        }
    }
}

/// 长条现场快照，专门给「看不见」这类故障写日志用。
///
/// 用户的机器上没法调试，只能靠这一行把该看的都记下来：窗口样式、真实矩形、
/// 父窗口类名（是不是 `Shell_TrayWnd`）、可见/最小化/cloaked/置顶。
fn describe(hwnd: HWND) -> String {
    let mut rect = RECT::default();
    let ex = unsafe {
        let _ = GetWindowRect(hwnd, &mut rect);
        GetWindowLongPtrW(hwnd, GWL_EXSTYLE)
    };
    let root = class_of(unsafe { GetAncestor(hwnd, GA_ROOT) });
    format!(
        "exstyle=0x{:x} rect=({},{},{},{}) root={:?} visible={} iconic={} cloaked={} topmost={}",
        ex,
        rect.left,
        rect.top,
        rect.right,
        rect.bottom,
        root,
        unsafe { IsWindowVisible(hwnd).as_bool() },
        unsafe { IsIconic(hwnd).as_bool() },
        cloaked(hwnd),
        is_topmost(hwnd)
    )
}

/// 这个窗口是不是任务栏本身（或者任务栏的子窗口）。
///
/// 用于区分「长条被正常的窗口盖住」和「长条掉到任务栏后面去了」——
/// 后者是故障，得抬回来。
fn is_taskbar_window(hwnd: HWND) -> bool {
    if hwnd.0.is_null() {
        return false;
    }
    let Some(tb) = crate::taskbar::taskbar() else {
        return false;
    };
    hwnd == tb || unsafe { GetAncestor(hwnd, GA_ROOT) == tb }
}

/// 长条现在被谁压在头上？返回那个窗口的句柄。
///
/// **必须用命中测试，不能用 z-order 链**。任务栏模式下长条的 `owner` 就是任务栏
/// （见 `taskbar::pin`），Windows 会把 owner 排在 owned 的**紧前方** —— 拿
/// `GetWindow(hwnd, GW_HWNDPREV)` 往上走，几步就撞到任务栏，可它根本盖不住长条
/// （拥有关系的窗口永远显示在 owner 之上）。旧实现正是这么判的，于是用户每次
/// 跟任务栏互动（鼠标移到别的程序图标上）都会误报一次「被任务栏盖住」，接着
/// 抬一次 z-order —— 屏幕上就是「主界面必定闪一下」，日志里那串
/// 「任务栏=true，抬到置顶带最前」全是误报。
///
/// 命中测试只取**中心点**：胶囊在垂直中线上一定不透明（圆角半径最多到短边一半），
/// 而 1/4 / 3/4 处在窄条上会落到圆角外的透明像素，命中的是下层窗口，反而误判。
fn who_covers(hwnd: HWND) -> Option<HWND> {
    let (origin, w, h) = {
        let s = state().lock().unwrap();
        (s.origin, s.win_w, s.win_h)
    };
    if w <= 4 || h <= 4 {
        return None;
    }
    let pt = POINT {
        x: origin.x + w / 2,
        y: origin.y + h / 2,
    };
    let hit = unsafe { WindowFromPoint(pt) };
    if hit.0.is_null() || hit == hwnd {
        return None;
    }
    // 锁屏界面盖在最上面是正常状态：锁屏期间不要抬、也不要去抢（压不过锁屏），
    // 解锁后命中自然回到长条自己。`painted_but_invisible` 里也有同样的豁免。
    if is_lock_screen_cover(hit) {
        return None;
    }
    // 命中自己的子窗口 / 被系统套的一层壳，也算自己
    if unsafe { GetAncestor(hit, GA_ROOT) } == hwnd {
        return None;
    }
    // 自己进程的其它窗口（面板、改名窗、错误提示框）压在长条上是正常的 ——
    // 那不是「被别人抢了层级」，抬 z-order 反而会把它们盖掉。
    if is_own_process(hit) {
        return None;
    }
    Some(hit)
}

/// 这个窗口是不是本进程的（面板 / 改名窗 / 对话框都算）。
fn is_own_process(h: HWND) -> bool {
    let mut pid = 0u32;
    unsafe {
        let _ = GetWindowThreadProcessId(h, Some(&mut pid));
    }
    pid == std::process::id()
}

/// 长条现在是不是在置顶层
fn is_topmost(hwnd: HWND) -> bool {
    let ex = unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) };
    ex & WS_EX_TOPMOST.0 as isize != 0
}

/// 「长条被别的窗口压在头上」的处置：连续 3 tick（600ms）才动手，动手后
/// 2 秒内不再重复抬。
///
/// 为什么要去抖：任务栏一刷新、别的置顶窗口一动，中心点的命中结果会有几帧抖动；
/// 一抖就抬 z-order，屏幕上就是「闪一下」。真被盖住时 600ms 内照样会抬回来。
///
/// v1.0.15 曾在这里「攒任务栏遮挡次数 → 自动嵌回任务栏」。那条逻辑是给降级
/// 贴条兜底的：贴条和置顶任务栏平级抢层级才会被压。现在 Win10 永远嵌入（子窗口，
/// 任务栏压不到），攒次数嵌回已随降级路一并删除。
fn raise_if_covered(hwnd: HWND, cover: Option<HWND>) {
    // Win11 的贴条被任务栏压住时没有歧义（整条都在任务栏后面，屏幕上就是空的），
    // 当拍就抬回去，不走去抖 / 冷却。其它遮挡者仍按 600ms 去抖。
    let by_taskbar = matches!(cover, Some(c) if is_taskbar_window(c));
    let (first, due, name) = {
        let mut s = state().lock().unwrap();
        let first = !s.was_covered;
        s.was_covered = true;
        s.cover_ticks = s.cover_ticks.saturating_add(1);
        let now = unsafe { GetTickCount64() };
        let fast = by_taskbar && crate::taskbar::is_win11();
        let due = if fast {
            s.raise_at = now;
            s.cover_ticks = 0;
            true
        } else {
            let due = s.cover_ticks >= 3 && now.saturating_sub(s.raise_at) >= 2_000;
            if due {
                s.raise_at = now;
                s.cover_ticks = 0;
            }
            due
        };
        let name = cover
            .map(|h| format!("{:?}（{}）", h, class_of(h)))
            .unwrap_or_else(|| "层级掉了".to_string());
        (first, due, name)
    };
    if first {
        log::info(&format!(
            "看门狗：长条被压住（topmost={} 遮挡者={}），{}",
            is_topmost(hwnd),
            name,
            if by_taskbar {
                "是任务栏，立刻抬回最前".to_string()
            } else {
                "600ms 后抬到置顶带最前".to_string()
            }
        ));
    }
    if due {
        raise_topmost_front(hwnd);
    }
}

/// 这一 tick 没被压住：把去抖计数清掉。
fn clear_covered() {
    let mut s = state().lock().unwrap();
    s.was_covered = false;
    s.cover_ticks = 0;
}

/// 窗口矩形是否盖满了整块显示器 —— 全屏应用 / 网页视频全屏的判据。
///
/// 普通「最大化」只占工作区（扣掉任务栏那一条），全屏窗口则连任务栏区域一起盖住，
/// 所以看的是窗口矩形是否覆盖显示器整块 rect（不是 work 区域）。`tol` 给几像素
/// 容差：无边框全屏窗口有时和屏幕边差 1px。
fn rect_covers_monitor(win: &RECT, mon: &RECT, tol: i32) -> bool {
    win.left <= mon.left + tol
        && win.top <= mon.top + tol
        && win.right >= mon.right - tol
        && win.bottom >= mon.bottom - tol
}

/// 前台窗口是不是全屏应用，并且正好盖住了长条所在的那块显示器。
///
/// 多屏时只认长条所在的屏：副屏全屏看视频，主屏任务栏上的长条不受影响。
/// 排除自己进程的窗口（设置页等）、任务栏、桌面（Win+D 抬起的桌面层）和锁屏。
fn fullscreen_covers_bar() -> bool {
    let (origin, w, h) = {
        let s = state().lock().unwrap();
        (s.origin, s.win_w, s.win_h)
    };
    if w <= 0 || h <= 0 {
        return false;
    }
    let cx = origin.x + w / 2;
    let cy = origin.y + h / 2;
    let Some(mon) = geom::monitors().into_iter().find(|m| {
        cx >= m.rect.left && cx < m.rect.right && cy >= m.rect.top && cy < m.rect.bottom
    }) else {
        return false;
    };
    unsafe {
        let fg = GetForegroundWindow();
        if fg.0.is_null() {
            return false;
        }
        let root = GetAncestor(fg, GA_ROOT);
        let root = if root.0.is_null() { fg } else { root };
        if is_own_process(root)
            || is_taskbar_window(root)
            || is_desktop_window(root)
            || is_lock_screen_cover(root)
        {
            return false;
        }
        if !IsWindowVisible(root).as_bool() || IsIconic(root).as_bool() {
            return false;
        }
        let mut r = RECT::default();
        if GetWindowRect(root, &mut r).is_err() {
            return false;
        }
        rect_covers_monitor(&r, &mon.rect, 2)
    }
}

/// 全屏让位状态机：未勾置顶 + 任务栏模式 + 前台全屏盖住长条所在屏 → 隐藏长条，
/// 退出全屏后恢复。返回 true 表示「现在处于全屏让位中」，调用方别再动长条。
///
/// 为什么要藏而不是降层级：Win11 任务栏模式的贴条是 topmost（还得比任务栏本身更前），
/// 降成普通层后仍会被 watchdog 的层级维护（need_topmost）再抬回来；藏起来最干净，
/// 退出全屏再原样恢复。Win10 的嵌入式长条也走同一条：大多数全屏窗口会让任务栏
/// 自动隐藏（子窗口跟着不见），真遇到不让位的情况这里同样能兜住。
fn fullscreen_yield(hwnd: HWND) -> bool {
    let user_topmost = app().cfg.lock().unwrap().bar.topmost;
    let (in_bar, keep, laid_out) = {
        let s = state().lock().unwrap();
        (s.in_bar, s.keep, s.win_w > 0)
    };
    let fs = in_bar && !user_topmost && fullscreen_covers_bar();
    let was = state().lock().unwrap().fs_hidden;
    if fs {
        if !was {
            {
                let mut s = state().lock().unwrap();
                s.fs_hidden = true;
                s.hover_since = 0;
                s.hover = None;
                s.was_lost = false;
                s.was_covered = false;
                s.cover_ticks = 0;
            }
            crate::panel::close();
            if keep && laid_out {
                unsafe {
                    let _ = ShowWindow(hwnd, SW_HIDE);
                }
            }
            log::info("检测到全屏窗口盖住长条：暂时隐藏让位，退出全屏后恢复");
        }
        return true;
    }
    if was {
        {
            let mut s = state().lock().unwrap();
            s.fs_hidden = false;
            // 全屏期间任务栏可能被系统收走 / 自动隐藏过，退出后强制重排一次
            s.layout_sig.clear();
            s.raised_for_desktop = false;
        }
        log::info("全屏结束：恢复显示长条");
        let keep = state().lock().unwrap().keep;
        if keep && unsafe { IsWindow(Some(hwnd)).as_bool() } {
            reassert(hwnd);
        }
    }
    false
}

/// 「留守」看门狗（每 200ms 一次）。
///
/// 「显示桌面 / Win+D」在不同系统上干的事不一样：
///  · Win10 / Dock 模式：把**桌面窗口抬到普通窗口层的最上面**，把所有普通窗口盖住。
///    这时长条的 `IsWindowVisible` / `IsIconic` 全都正常，前台窗口也还是原来那个
///    程序 —— 按前后台判断会完全失效；
///  · Win11 / 任务栏模式：贴条是顶层窗口（owner = 任务栏），会被一起**最小化或藏起来**，
///    而且再按一次 Win+D 也不会自己回来（要等用户点一下任务栏）。
///
/// 所以这里分两步：先「救活」（藏了/最小化就无激活地放回来），再按模式管层级。
fn watchdog(hwnd: HWND) {
    if !app().running.load(Ordering::Relaxed) {
        return;
    }
    let user_topmost = app().cfg.lock().unwrap().bar.topmost;
    let (in_bar, keep, raised, laid_out, settling) = {
        let s = state().lock().unwrap();
        (
            s.in_bar,
            s.keep,
            s.raised_for_desktop,
            s.win_w > 0,
            s.settling,
        )
    };
    // 切屏过渡期：任务栏和长条的层级关系全在变，这里插一脚只会互相打架
    // （以前任务栏条一时取不到 → 被当成 Dock 模式 → 每 200ms 升降一次置顶）。
    // 过渡期交给每秒一次的「自愈」，它结束时会把层级和显隐一起定下来。
    if settling {
        return;
    }
    // 全屏让位（未勾置顶时）：全屏视频/游戏盖住了长条所在屏幕就藏起来，
    // 退出全屏再恢复。必须放在「不可见就救活」之前，否则藏起来立刻又被救回来。
    if fullscreen_yield(hwnd) {
        return;
    }
    // 用户点了「隐藏主界面」、或者还没排过版（窗口还是 10×10 的初始大小）时别动它
    if !keep || !laid_out {
        return;
    }

    // ① 救活：Win+D 把它藏了 / 最小化了就无激活地放回来。
    //    任务栏模式同样要救 —— 以前这里对 `in_bar` 直接 return，结果一按 Win+D
    //    长条就再也不回来了（Win11 上连按第二次 Win+D 也没用）。
    let hidden = unsafe { !IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool() };
    if hidden {
        let first = {
            let mut s = state().lock().unwrap();
            let first = !s.was_lost;
            s.was_lost = true;
            first
        };
        if first {
            log::info(&format!(
                "看门狗：长条不可见（iconic={} cloaked={}），开始无激活恢复",
                unsafe { IsIconic(hwnd).as_bool() },
                cloaked(hwnd)
            ));
        }
        restore_without_activate(hwnd);
        repaint(hwnd);
    } else {
        state().lock().unwrap().was_lost = false;
    }

    // ③ 体检：窗口「活着、还能点，但屏幕上什么都没有」。
    //
    //    远程桌面里点一下长条就消失、之后区域还能点出面板、托盘点「显示主界面」
    //    也没反应 —— 就是这一种。它既没被隐藏也没被最小化，`IsWindowVisible`
    //    全程为 true，前面两条救活路径都碰不到它，只能实际采样屏幕像素来判。
    //    每 5 秒查一次；真坏了就重建，重建后 60 秒内不再折腾（避免和外壳打架）。
    TICKS.fetch_add(1, Ordering::Relaxed);
    if TICKS.load(Ordering::Relaxed) % 25 == 0 {
        let verdict = painted_but_invisible(hwnd);
        // 只在「结论变了」的时候记日志：每 5 秒刷一条会把日志淹掉，
        // 可真出事时又必须有据可查（上一版就是判断错了还一声不响）。
        let key = match &verdict {
            Verdict::Ok => "ok".to_string(),
            Verdict::Unknown => "unknown".to_string(),
            Verdict::Locked => "locked".to_string(),
            Verdict::Bad(why) => format!("bad:{why}"),
        };
        let changed = {
            let mut s = state().lock().unwrap();
            let c = s.probe_key != key;
            s.probe_key = key;
            c
        };
        match verdict {
            Verdict::Bad(why) => {
                if changed {
                    log::info(&format!("看门狗：长条{why}，现场 {}", describe(hwnd)));
                }
                if zombie_rebuild_due() {
                    // 同一原因连续重试时只在结论翻转那次记“开始恢复”，
                    // 免得被一个长期存在的置顶遮罩把日志刷满；恢复动作照旧执行。
                    if changed || why != "被别的窗口盖住" {
                        log::info(&format!("看门狗：长条{why}，开始恢复"));
                    }
                    let quiet = !changed && why == "被别的窗口盖住";
                    recover(why, quiet);
                    return;
                }
            }
            Verdict::Unknown => {
                if changed {
                    log::info("看门狗：屏幕像素采不到，这次不判定");
                }
            }
            Verdict::Ok => {
                if changed {
                    log::info("看门狗：长条画面正常");
                }
            }
            Verdict::Locked => {
                // 锁屏期间安静等着，不抬、不重画、不写重复日志；解锁后下一拍自动回到 Ok
                if changed {
                    log::info("看门狗：长条被锁屏覆盖，锁屏期间暂停恢复");
                }
            }
        }
    }

    if in_bar {
        // ② 任务栏模式：长条压在任务栏之上，本身就是置顶层。
        //
        //    Win11 的「显示桌面」有三种坑，逐一堵：
        //    a. 任务栏被最小化 → 被拥有的贴条跟着不可见（IsWindowVisible 还是 true）；
        //       `maintain_pin` 负责摘掉 owner 让它自己撑着；
        //    b. 桌面被抬到置顶带最前面 → 中心点不再归自己；
        //    c. 别的置顶窗口（录屏遮罩、抓屏工具）抢到最前面 → 中心点不再归自己。
        //
        //    判据用**命中测试**（`who_covers`），不用 z-order 链：长条的 owner 就是
        //    任务栏，owner 在 z 序上紧邻在它前面是正常结构，不是遮挡（详见
        //    `who_covers` 的注释）。用 z-order 判会让鼠标每次跟任务栏互动都误报一次，
        //    抬 z-order 就闪一下。
        maintain_pin(hwnd);
        // Win10 的长条是任务栏的**子窗口**，z-order 由任务栏管、也压不到任务栏之上，
        // 「被压住」这条判据只在 Win11 的顶层贴条上成立。
        let win11 = crate::taskbar::is_win11();
        let cover = if win11 { who_covers(hwnd) } else { None };
        let lost = if win11 {
            !is_topmost(hwnd) || cover.is_some()
        } else {
            covered_by_desktop(hwnd)
        };
        if lost {
            raise_if_covered(hwnd, cover);
        } else {
            clear_covered();
        }
        return;
    }

    // 用户本来就选了置顶：层级交给系统，不用我们管
    if user_topmost {
        if raised {
            state().lock().unwrap().raised_for_desktop = false;
        }
        // 勾了置顶就该一直压在最前面：被别的窗口（录屏遮罩、抓屏工具）抢了层级时，
        // `IsWindowVisible` / 位置 / 样式全都正常，只有命中测试看得出来 —— 这里补回来。
        match who_covers(hwnd) {
            Some(c) => raise_if_covered(hwnd, Some(c)),
            None => clear_covered(),
        }
        return;
    }
    if !raised {
        if covered_by_desktop(hwnd) {
            raise_topmost(hwnd);
            state().lock().unwrap().raised_for_desktop = true;
        } else if is_topmost(hwnd) {
            // 兜底：用户没勾置顶，长条就不该留在置顶带。
            // 有几条路径会把它设成 topmost 却没人降回（系统把窗口藏起来后的
            // `reassert`、旧版本遗留状态、被抬升后「显示桌面」的状态没对上），
            // 表现就是「没设置置顶却盖住所有窗口」。这里每 200ms 查一次，发现就降回来。
            lower_to_normal(hwnd);
            log::info("看门狗：长条没勾置顶却成了置顶窗口，降回普通层");
        }
        return;
    }
    // 已经为了「显示桌面」置顶了。桌面还在普通层顶部就别动；
    // 顺便确认置顶没被别处（拖动重排、任务栏切换）弄丢。
    if desktop_raised() {
        if !is_topmost(hwnd) {
            raise_topmost(hwnd);
        }
        return;
    }
    // 普通层最上面已经不是桌面了：先降回普通层最底下，再用中心点复查一遍。
    // 还归桌面就说明「显示桌面」其实没结束（z-order 判断不可靠时），抬回去；
    // 不归桌面就说明真的结束了，让它留在桌面上。
    unsafe {
        let _ = SetWindowPos(
            hwnd,
            Some(HWND_BOTTOM),
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOREDRAW,
        );
    }
    if covered_by_desktop(hwnd) {
        raise_topmost(hwnd);
    } else {
        state().lock().unwrap().raised_for_desktop = false;
    }
}

/// 建长条窗口
pub fn init() -> Result<(), String> {
    unsafe {
        let hinstance = GetModuleHandleW(None).map_err(|e| e.to_string())?;
        let cls = wide(CLASS_NAME);
        let wc = WNDCLASSW {
            lpfnWndProc: Some(wnd_proc),
            hInstance: hinstance.into(),
            lpszClassName: windows::core::PCWSTR(cls.as_ptr()),
            hCursor: LoadCursorW(None, IDC_ARROW).ok().unwrap_or_default(),
            ..Default::default()
        };
        RegisterClassW(&wc);

        let hwnd = CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            windows::core::PCWSTR(cls.as_ptr()),
            windows::core::PCWSTR::null(),
            WS_POPUP,
            0,
            0,
            10,
            10,
            None,
            None,
            Some(hinstance.into()),
            None,
        )
        .map_err(|e| format!("创建长条窗口失败：{e}"))?;

        // 关掉 DWM 画的窗口边框和系统圆角。
        //
        // 长条是分层窗口，形状（圆角胶囊）是我们自己在位图里画出来的。
        // 但 DWM 还会额外给顶层窗口描 1px 边框、并且按自己的半径(16px)裁圆角，
        // 我们的胶囊半径是 20px —— DWM 那圈弧线落在胶囊外面，
        // 在透明角上就露出一根细细的白线（长条底色和任务栏一样时最明显）。
        let none = DWMWA_COLOR_NONE;
        let corner = DWMWCP_DONOTROUND;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_BORDER_COLOR,
            &none as *const u32 as *const core::ffi::c_void,
            std::mem::size_of::<u32>() as u32,
        );
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            &corner as *const DWM_WINDOW_CORNER_PREFERENCE as *const core::ffi::c_void,
            std::mem::size_of::<DWM_WINDOW_CORNER_PREFERENCE>() as u32,
        );

        state().lock().unwrap().hwnd = Some(hwnd);
        // 长条本身也是放置目标：把桌面上的图标拖到某个分段上就收进那个盒子
        let dt = crate::dnd::register_drop_target(hwnd, crate::dnd::DropMode::Bar);
        state().lock().unwrap().drop_target = dt;
        // 桌面留守看门狗：Win+D 把桌面抬到前面时把长条抬回来
        SetTimer(Some(hwnd), TIMER_WATCHDOG, WATCHDOG_MS, None);
        Ok(())
    }
}

/// 长条窗口还活着吗
fn window_alive() -> bool {
    match state().lock().unwrap().hwnd {
        Some(h) => unsafe { IsWindow(Some(h)).as_bool() },
        None => false,
    }
}

/// 把长条从「没了」的状态救回来。
///
/// 资源管理器崩溃后 Windows 会立刻重启它，新的任务栏是一个**新窗口**：
/// Win10 上长条是 `Shell_TrayWnd` 的子窗口、Win11 上长条被任务栏 own，
/// 这两种关系都会在任务栏消失时把长条一起带走 —— 窗口被系统销毁，
/// 进程却还在（只剩托盘宿主窗口空转），用户看到的就是「软件突然不见了，
/// 双击也起不来」（单实例互斥体被这个空壳进程占着）。
pub fn revive() {
    if window_alive() {
        // 窗口还在：重排一次就会重新 pin 到新任务栏上、摆好位置并重画
        layout_and_paint();
        return;
    }
    rebuild();
}

/// 重建时别死循环：连续失败 5 次就放弃，免得每秒刷一条日志
fn rebuild_with_backoff() {
    static FAILS: AtomicU32 = AtomicU32::new(0);
    if FAILS.load(Ordering::Relaxed) >= 5 {
        // 真建不出来了就别硬撑：留在后台空转只会占着单实例互斥体，
        // 用户双击 exe 也没反应。主动退出，至少能重新启动。
        log::info("长条连续重建失败，退出程序（用户可重新启动）");
        crate::app::quit();
        return;
    }
    rebuild();
    if window_alive() {
        FAILS.store(0, Ordering::Relaxed);
    } else {
        FAILS.fetch_add(1, Ordering::Relaxed);
    }
}

/// 长条窗口没了（多半是资源管理器重启 / 切屏时被外壳连带销毁）：重建一个。
///
/// 也可能是「窗口还活着，但已经成了看不见的僵尸」（DWM 不再合成它）——
/// 这种情况也要先销毁旧的再建新的，否则旧窗口会留着它的看门狗定时器，
/// 每 200ms 拿**旧句柄**去和新的 state 抢层级。
fn rebuild() {
    log::info("长条窗口已消失或失效，重新创建");
    let (keep, old) = {
        let mut s = state().lock().unwrap();
        let old = s.hwnd.take();
        s.drop_target = None;
        s.probe.clear();
        s.hover = None;
        s.pressed = false;
        s.drag_moved = false;
        // 重建后要重新显示一次，否则 SetWindowPos 不带 SWP_SHOWWINDOW，窗口是隐的
        s.shown_once = false;
        s.was_lost = false;
        s.pin_detached = false;
        s.layout_sig.clear();
        // 过渡期里重建出来的窗口是「浮着」的（这时候不碰任务栏关系），
        // 让自愈再走一轮，等任务栏稳下来把它挂回去
        if s.settling {
            s.heal_ticks = HEAL_TICKS;
        }
        (s.keep, old)
    };
    // 窗口要销毁了：先撤掉底部预留带（登记的句柄马上就失效），
    // 新窗口建好后 `layout_and_paint` 会按需重新登记
    crate::appbar::release();
    if let Some(old) = old {
        unsafe {
            if IsWindow(Some(old)).as_bool() {
                let _ = DestroyWindow(old);
            }
        }
    }
    if let Err(e) = init() {
        log::info(&format!("重建长条窗口失败：{e}"));
        return;
    }
    layout_and_paint();
    // 用户点过「隐藏主界面」的，重建后也别自己冒出来
    if !keep {
        hide();
    }
    log::info("长条窗口已重建（嵌入任务栏）");
}

/// 屏幕坐标落在哪个分段上（拖放用）
pub fn box_id_at_screen(sx: i32, sy: i32) -> Option<String> {    let (origin, segs) = {
        let s = state().lock().unwrap();
        (s.origin, s.segs.clone())
    };
    let idx = seg_at(sx - origin.x, sy - origin.y)?;
    segs.get(idx).map(|s| s.id.clone())
}

/// 这个屏幕点落在长条上吗
///
/// 面板的鼠标钩子靠它判断「这次点击算不算点了面板外面」——
/// 点在长条上不算，长条自己会处理（切盒子 / 收起面板）。
pub fn contains_screen(x: i32, y: i32) -> bool {
    let s = state().lock().unwrap();
    x >= s.origin.x
        && x < s.origin.x + s.win_w
        && y >= s.origin.y
        && y < s.origin.y + s.win_h
}

/// 桌面浮动时可以活动的区域（工作区 + 我们自己预留的那一条）。
///
/// 判「这条边是不是别人占的」用的是**缺口边沿**，不是任何状态标记：工作区在这条
/// 边上的边沿正好落在我们预留带的内沿，说明这块缺口就是自己让出来的，那条边本来
/// 就是长条的。拿状态标记去判会形成反馈环（登记 → 工作区挪 → 以为被占 → 撤销 →
/// 恢复），长条会在屏幕边和里面一格之间反复横跳。
fn float_area(mon: &geom::Monitor) -> RECT {
    let mut a = mon.work;
    let Some((edge, rc)) = crate::appbar::band_at(&mon.rect) else {
        return a;
    };
    let mine = match edge {
        geom::Edge::Bottom => (a.bottom - rc.top).abs() <= 2,
        geom::Edge::Top => (a.top - rc.bottom).abs() <= 2,
        geom::Edge::Left => (a.left - rc.right).abs() <= 2,
        geom::Edge::Right => (a.right - rc.left).abs() <= 2,
    };
    if mine {
        // 那条带本来就是留给长条的，算回可用区
        match edge {
            geom::Edge::Bottom => a.bottom = a.bottom.max(rc.bottom),
            geom::Edge::Top => a.top = a.top.min(rc.top),
            geom::Edge::Left => a.left = a.left.min(rc.left),
            geom::Edge::Right => a.right = a.right.max(rc.right),
        }
    }
    a
}

/// 长条现在贴着哪条边（够近 + 那条边是空的才停靠）。
///
/// 只看**锚点**（左上角 + 上一次的尺寸），不看最终矩形 —— 最终矩形本身依赖
/// 朝向（竖排会变宽窄），拿它当输入就成了自己推自己。
fn dock_edge(
    mon: &geom::Monitor,
    area: &RECT,
    tb_edge: Option<geom::Edge>,
    px: i32,
    py: i32,
    w: i32,
    h: i32,
) -> Option<geom::Edge> {
    // 任务栏自己占着的那条边不算空 —— 否则任务栏刚被挪到这条边上时，
    // 我们会在同一条边再登记一条，两家抢地方
    let free = |e: geom::Edge| {
        if tb_edge == Some(e) {
            return false;
        }
        match e {
            geom::Edge::Bottom => area.bottom >= mon.rect.bottom - 1,
            geom::Edge::Top => area.top <= mon.rect.top + 1,
            geom::Edge::Left => area.left <= mon.rect.left + 1,
            geom::Edge::Right => area.right >= mon.rect.right - 1,
        }
    };
    // 顺序即优先级：两边一样近时先算底边（最常用的位置）
    let cands = [
        (geom::Edge::Bottom, (mon.rect.bottom - (py + h)).abs()),
        (geom::Edge::Top, (py - mon.rect.top).abs()),
        (geom::Edge::Left, (px - mon.rect.left).abs()),
        (geom::Edge::Right, (mon.rect.right - (px + w)).abs()),
    ];
    let mut best: Option<(i32, geom::Edge)> = None;
    for (e, d) in cands {
        if d <= SNAP_DIST && free(e) && best.map(|(bd, _)| d < bd).unwrap_or(true) {
            best = Some((d, e));
        }
    }
    best.map(|(_, e)| e)
}

/// Dock 模式选的那条边
fn dock_edge_of(side: crate::config::DockSide) -> geom::Edge {
    side.edge()
}

/// 长条在任务栏里能拖到的范围（沿轴线）。
///
/// 一头不许越过开始按钮 / 固定图标，另一头不许压到托盘（时间、网络、音量）。
fn drag_limits() -> Option<(i32, i32)> {
    let st = crate::taskbar::strip()?;
    crate::taskbar::limits(st.edge)
}

/// 屏幕坐标 → 窗口坐标。
///
/// Win10 上长条是任务栏的**子窗口**，SetWindowPos 要的是相对父窗口的坐标；
/// Win11 上它是顶层窗口，直接用屏幕坐标。
fn to_window_xy(screen_x: i32, screen_y: i32) -> (i32, i32) {
    let child = state().lock().unwrap().in_bar && !crate::taskbar::is_win11();
    if child {
        let org = crate::taskbar::client_origin().unwrap_or(POINT { x: 0, y: 0 });
        (screen_x - org.x, screen_y - org.y)
    } else {
        (screen_x, screen_y)
    }
}

/// 长条窗口句柄。
///
/// 系统对话框要拿它当 owner 才能压在长条上面 —— 长条在任务栏模式 /
/// 勾了置顶时是 `WS_EX_TOPMOST`，owner 传托盘那个隐藏窗口的话，
/// 弹窗会被长条盖掉一截。
pub fn hwnd() -> Option<HWND> {
    state().lock().unwrap().hwnd
}

/// 从配置重建分段
pub fn refresh() {
    let cfg: Config = app().cfg.lock().unwrap().clone();
    {
        let mut s = state().lock().unwrap();
        s.topmost = cfg.bar.topmost;
        s.scroll = cfg.bar.scroll.max(0) as usize;
    }
    layout_and_paint();
}

/// 分段图标：自定义图标（PNG data URL）优先，没有就用「首字色块」
fn load_seg_icon(b: &BoxConfig) -> Option<IconBmp> {
    let data = b.icon.as_ref()?;
    icons::decode_png_data_url(data)
}

/// 一段的宽度：左右内边距 + 图标 + 间距 + 文字
fn seg_width(label: &str, icon: i32, text_px: i32) -> i32 {
    if label.is_empty() {
        let pad = (icon / PAD_X_HIDDEN_DIV).max(PAD_X);
        pad * 2 + icon
    } else {
        let tw = crate::render::bar_text(label, text_px)
            .map(|t| t.w)
            .unwrap_or(0);
        PAD_X * 2 + icon + GAP + tw
    }
}

/// 图标边长 + 名称字号。**横排（底/顶任务栏）、竖排（左/右任务栏）、Dock 全都走这里**，
/// 一处算完，四个方向不会各算各的、各差一两像素。
///
/// 字号为什么按图标反推而不是按任务栏厚度：
/// 竖排量到的「厚度」是任务栏**宽度**，比横排的高多一圈内边距（实测 62 vs 40），
/// 同一个 `厚度 × 0.30` 在竖排得 19px、横排得 12px —— 就是用户反馈的「左边字更大」。
/// 而图标横竖同源（都是 `ICON_MAX × 缩放`），反推出来的字号必然完全一致。
///
/// 并且这和参考软件的原公式等价：`字号 = 厚度 × 0.30`、`图标 = 厚度 × 0.66`，
/// 所以 `字号 = 图标 × 0.30 / 0.66`。只有图标被 `ICON_MAX` 封顶时才不同 ——
/// 那种情况按厚度算会得到「大字号小图标」，本来就不协调。
///
/// `dock_px` 是 Dock 模式的图标边长（像素，见设置里的滑块；竖排、横排都按它）。
fn icon_and_text(
    thick: Option<i32>,
    scale: f32,
    dock: bool,
    dock_px: u32,
) -> (i32, i32) {
    let base = match thick {
        Some(t) => (((ICON_MAX as f32) * scale).round() as i32)
            .min((t - 4).max(20) - 4)
            .max(14),
        None => (((ICON_MAX as f32) * scale).round() as i32).max(16),
    };
    // Dock 模式（贴屏幕左/右竖排、贴屏幕底部横排）都按用户设的**像素**定大小：
    // 默认 26px 太单薄，滑块拖了必须生效。字号**不**跟着变，用户要的是图标更大。
    let icon = if dock {
        (dock_px as i32).max(8)
    } else {
        base
    };
    let text = ((base as f32) * (TEXT_RATIO / ICON_RATIO)).round() as i32;
    (icon, text.max(9))
}

/// 一段在轴线上的长度：横排看宽，竖排看高
fn main_len(s: &Seg, vertical: bool) -> i32 {
    if vertical {
        s.h
    } else {
        s.w
    }
}

/// 这一批段在轴线上一共多长
fn main_len_of(segs: &[Seg], vertical: bool) -> i32 {
    segs.iter().map(|s| main_len(s, vertical)).sum()
}

/// 从第 `from` 段开始，预算内最多能放几段
fn fit_count(segs: &[Seg], from: usize, budget: i32, vertical: bool) -> usize {
    let mut used = 0;
    let mut c = 0;
    for s in segs.iter().skip(from) {
        if c > 0 && used + main_len(s, vertical) > budget {
            break;
        }
        used += main_len(s, vertical);
        c += 1;
    }
    c
}

/// 算窗口尺寸、位置并重绘
fn layout_and_paint() {
    let cfg = app().cfg.lock().unwrap().clone();
    let (hwnd, settling, keep) = {
        let s = state().lock().unwrap();
        let Some(h) = s.hwnd else { return };
        (h, s.settling, s.keep)
    };

    // —— 放在哪儿 ——
    // 首选：整条嵌进任务栏（一个胶囊）。任务栏在哪条边，长条就跟到哪条边：
    // 底部 / 顶部 → 横排（图标在左、名字在右）；左侧 / 右侧 → 竖排
    // （图标在上、名字两个汉字在下面）。
    // 基准取轴线的起点（左边 / 上边）：托盘那边的图标和时钟宽度会变，拿另一头
    // 当基准长条就会跟着挪来挪去。
    // 任务栏不可用（自动隐藏 / 取不到条），或者用户选了「Dock 模式」时，退回
    // 「贴在某条屏幕边上」——那条边会向系统登记预留带，最大化窗口让开它。
    let mut strip = if cfg.bar.desktop {
        None
    } else {
        crate::taskbar::strip()
    };
    // 排障：用户是任务栏模式却拿不到任务栏条（切屏过渡态 / 自动隐藏），
    // 长条会退回「浮在桌面」，看着就像主界面不见了。只在状态翻转时记一条，不刷屏。
    {
        let wants_bar = !cfg.bar.desktop;
        let got_bar = strip.is_some();
        let mut s = state().lock().unwrap();
        if wants_bar && !got_bar && !s.was_strip_missing {
            log::info("排障：任务栏模式下取不到任务栏条，长条退回桌面浮动（切屏过渡态常见）");
        }
        s.was_strip_missing = wants_bar && !got_bar;
    }
    // 任务栏里可排的区间 [lo, hi)（沿轴线：横排是左右，竖排是上下）
    let mut slot = (0, 0);
    if let Some(st) = strip {
        // 嵌在任务栏里就不需要预留带（任务栏自己就占着那条边）
        crate::appbar::release();
        let (lo, hi) = crate::taskbar::limits(st.edge).unwrap_or_else(|| {
            // 取不到按钮区 / 托盘（Win11 的 XAML 任务栏）就退回整条
            if st.edge.vertical() {
                (st.rect.top + 8, st.rect.bottom - 24)
            } else {
                (st.rect.left + 8, st.rect.right - 24)
            }
        });
        let span = if st.edge.vertical() {
            st.rect.bottom - st.rect.top
        } else {
            st.rect.right - st.rect.left
        };
        // 胶囊再长也不许超过任务栏的六成 —— 免得它变成一条贯通的墙
        let max_main = (span * 3 / 5).min(hi - lo);
        if hi - lo >= 120 {
            slot = (lo, lo + max_main.max(120));
        } else {
            strip = None; // 任务栏里塞不下 → 浮在桌面上
        }
    }

    let mon = match &strip {
        Some(st) => geom::work_area_at((st.rect.left + st.rect.right) / 2, (st.rect.top + st.rect.bottom) / 2),
        None => geom::work_area_at(cfg.bar.x, cfg.bar.y),
    };
    let scale = (mon.scale as f32 / 96.0).clamp(0.75, 3.0);

    // —— 朝向 / 贴哪条边 ——
    // Dock 模式（主界面浮在桌面上）：贴哪条边由设置里选定，不再「拖到哪贴哪」。
    // 选的那条边正好是 Windows 任务栏时自动让位（换一条能用的），两家不抢同一条边。
    let dock = if cfg.bar.desktop {
        Some(dock_edge_of(cfg.bar.dock).free_dock(crate::taskbar::edge()))
    } else {
        None
    };
    let home = cfg.bar.x == 0 && cfg.bar.y == 0;
    let area = float_area(&mon);
    let edge = match &strip {
        Some(st) => Some(st.edge),
        None => {
            if dock.is_some() {
                dock
            } else {
                // 任务栏模式但拿不到任务栏条（自动隐藏 / 过渡态）：退回旧的
                // 「拖到哪贴哪」判定。
                // 浮着时用「锚点 + 上一次的尺寸」试算贴边：直接拿最终矩形当输入会
                // 自己推自己（竖排会改宽窄，宽窄又改贴边判定）。
                let (pw, ph) = {
                    let s = state().lock().unwrap();
                    (s.win_w.max(1), s.win_h.max(1))
                };
                let (px, py) = if home {
                    (
                        area.left + (area.right - area.left - pw) / 2,
                        area.bottom - ph,
                    )
                } else {
                    (cfg.bar.x, cfg.bar.y)
                };
                dock_edge(
                    &mon,
                    &area,
                    crate::taskbar::strip().map(|s| s.edge),
                    px,
                    py,
                    pw,
                    ph,
                )
            }
        }
    };
    let vertical = edge.map(|e| e.vertical()).unwrap_or(false);

    // —— 尺寸 ——
    // 厚度 = 任务栏那条的厚（横排是高度、竖排是宽度）。浮着时自己算。
    let thick = strip.as_ref().map(|st| {
        if st.edge.vertical() {
            st.rect.right - st.rect.left
        } else {
            st.rect.bottom - st.rect.top
        }
    });
    // 图标边长 + 名称字号：横排、竖排、Dock 全部走这一个函数
    let (icon, text_px) = icon_and_text(
        thick,
        scale,
        dock.is_some(),
        cfg.bar.dock_icon_px(),
    );
    // 竖排一段：图标 + 间距 + 一行字 + 上下内边距
    let line_h = text_px + 3;
    let seg_h = icon + GAP + line_h + PAD_Y * 2;
    // 两个字大概多宽（竖排整条的宽度至少要放得下名字）
    let label_w = if cfg.bar_hide_label {
        0
    } else {
        text_px * LABEL_CHARS as i32 + 2
    };
    // 垂直于那条边的厚度
    let thin = match thick {
        Some(t) => (t - 4).max(20),
        // Dock 竖排的图标被放大过，内边距按图标大小给，不然会顶着两侧
        None if vertical => label_w.max(icon) + (icon / 4).max(PAD_X * 2),
        None => icon + PAD_Y * 2,
    };

    // —— 分段 ——
    let mut segs: Vec<Seg> = cfg
        .boxes
        .iter()
        .map(|b| {
            let label: String = if cfg.bar_hide_label {
                String::new()
            } else {
                b.name.chars().take(LABEL_CHARS).collect()
            };
            // 竖排时隐藏名称的分段只要图标那么高，别留一行字的位置
            let h = if !vertical {
                thin
            } else if label.is_empty() {
                icon + PAD_Y * 2
            } else {
                seg_h
            };
            Seg {
                id: b.id.clone(),
                icon: load_seg_icon(b),
                x: 0,
                y: 0,
                w: if vertical { thin } else { 0 },
                h,
                label,
            }
        })
        .collect();
    if !vertical {
        for s in &mut segs {
            s.w = seg_width(&s.label, icon, text_px);
        }
    }

    // —— 沿轴线的预算 ——
    let max_main = match &strip {
        Some(_) => (slot.1 - slot.0).max(80),
        None if vertical => (mon.work_height() - SCREEN_MARGIN * 2).max(120),
        None => (mon.work_width() - SCREEN_MARGIN * 2).max(120),
    };
    let pad_main = if vertical { PAD_Y * 2 } else { PAD_X * 2 };
    // 预算里只留两头内边距（「+」已去掉，新建收纳盒走右键菜单）
    let budget = (max_main - pad_main).max(40);

    // —— 挑出可见的那几段 ——
    let scroll0 = state().lock().unwrap().scroll.min(segs.len());
    let (sc, count) = if segs.is_empty() {
        (0, 0)
    } else if main_len_of(&segs, vertical) <= budget {
        (0, segs.len())
    } else {
        let c0 = fit_count(&segs, 0, budget, vertical);
        let mut sc = scroll0.min(segs.len().saturating_sub(1));
        let mut c = fit_count(&segs, sc, budget, vertical);
        // 滚到末尾时窗口会变空：改成停在「最后 c0 段」，只要放得下
        if c < c0 && segs.len() > c0 {
            let alt = segs.len() - c0;
            if main_len_of(&segs[alt..alt + c0], vertical) <= budget {
                sc = alt;
                c = c0;
            }
        }
        (sc, c)
    };

    // 给可见的段排位置：沿轴线依次排开，另一个方向铺满整条
    let pad_half = pad_main / 2;
    let mut m = pad_half;
    for k in 0..count {
        let i = sc + k;
        if vertical {
            segs[i].x = 0;
            segs[i].y = m;
            segs[i].w = thin;
            m += segs[i].h;
        } else {
            segs[i].x = m;
            segs[i].y = 0;
            segs[i].h = thin;
            m += segs[i].w;
        }
    }
    let used = (m - pad_half).max(0);
    let (win_w, win_h) = if vertical {
        (thin, pad_main + used)
    } else {
        (pad_main + used, thin)
    };
    let main_size = if vertical { win_h } else { win_w };

    // —— 位置 ——
    let (screen_x, screen_y) = match &strip {
        // 起点贴任务栏那一侧的起点，长度随内容伸缩。用户拖过的话按拖出来的偏移
        // 沿轴线挪，但不许越过开始按钮、也不许压到托盘上。
        Some(st) => {
            let r = st.rect;
            let (lo, hi) = crate::taskbar::limits(st.edge).unwrap_or(slot);
            let main_max = (hi - main_size).max(lo);
            let main = (slot.0 + cfg.bar.drag_dx).clamp(lo, main_max);
            if vertical {
                (r.left + 2, main)
            } else {
                (main, r.top + 2)
            }
        }
        None if dock.is_some() => {
            // Dock 模式：位置由设置里选的那条边决定，永远贴着它、沿边居中
            // （用户沿边拖过就按记下的坐标放）。这条边一直向系统登记预留带，
            // 最大化窗口会停在带的外侧，不会盖住长条。
            let e = edge.unwrap_or(geom::Edge::Bottom);
            let t = if e.vertical() { win_w } else { win_h };
            let band = if !settling && keep {
                crate::appbar::reserve(hwnd, &mon.rect, e, t)
            } else {
                crate::appbar::release();
                None
            };
            // 拿不到系统给的带子（全屏应用让位 / 切屏过渡）就按屏幕边自己算一条同尺寸的
            let b = band.unwrap_or_else(|| crate::appbar::band_rect(&mon.rect, e, t));
            let mut rect = if e.vertical() {
                let y = if home {
                    b.top + (b.bottom - b.top - win_h) / 2
                } else {
                    cfg.bar.y
                };
                let left = if e == geom::Edge::Left {
                    b.left
                } else {
                    b.right - win_w
                };
                RECT {
                    left,
                    top: y,
                    right: left + win_w,
                    bottom: y + win_h,
                }
            } else {
                let x = if home {
                    b.left + (b.right - b.left - win_w) / 2
                } else {
                    cfg.bar.x
                };
                let top = if e == geom::Edge::Bottom {
                    b.bottom - win_h
                } else {
                    b.top
                };
                RECT {
                    left: x,
                    top,
                    right: x + win_w,
                    bottom: top + win_h,
                }
            };
            geom::clamp_to_work(&mut rect, &b);
            (rect.left, rect.top)
        }
        None => {
            // 任务栏模式但任务栏条取不到（自动隐藏 / 过渡态）时的「拖到哪贴哪」：
            // 贴着边 → 登记预留带；拖离 → 撤销，不在屏幕上留空白。
            let band = match edge {
                Some(e) if !settling && keep => {
                    let t = if e.vertical() { win_w } else { win_h };
                    crate::appbar::reserve(hwnd, &mon.rect, e, t)
                }
                _ => {
                    crate::appbar::release();
                    None
                }
            };
            match band {
                // 预留成功：长条坐在预留带里，垂直于边的那一维贴死
                Some(b) => {
                    let mut rect = if vertical {
                        let y = if home {
                            b.top + (b.bottom - b.top - win_h) / 2
                        } else {
                            cfg.bar.y
                        };
                        RECT {
                            left: b.left,
                            top: y,
                            right: b.left + win_w,
                            bottom: y + win_h,
                        }
                    } else {
                        let x = if home {
                            b.left + (b.right - b.left - win_w) / 2
                        } else {
                            cfg.bar.x
                        };
                        RECT {
                            left: x,
                            top: b.top,
                            right: x + win_w,
                            bottom: b.top + win_h,
                        }
                    };
                    geom::clamp_to_work(&mut rect, &b);
                    // 停靠后的实际位置写回配置：下次布局拿它当锚点判断「还贴着
                    // 哪条边」。不写的话，右边缘一改成竖排（宽度从几百变几十），
                    // 用旧宽度算出来的左沿就离右边很远了，下一轮判定成「不贴边」，
                    // 长条立刻变回横排再贴回去 —— 横竖来回横跳。
                    if !home && (cfg.bar.x != rect.left || cfg.bar.y != rect.top) {
                        let mut g = app().cfg.lock().unwrap();
                        g.bar.x = rect.left;
                        g.bar.y = rect.top;
                        crate::config::save(&g);
                    }
                    (rect.left, rect.top)
                }
                None => {
                    let (mut px, mut py) = (cfg.bar.x, cfg.bar.y);
                    if home {
                        px = area.left + (area.right - area.left - win_w) / 2;
                        py = area.bottom - win_h;
                    }
                    let mut rect = RECT {
                        left: px,
                        top: py,
                        right: px + win_w,
                        bottom: py + win_h,
                    };
                    geom::clamp_to_work(&mut rect, &area);
                    (rect.left, rect.top)
                }
            }
        }
    };

    // 先把窗口挂进任务栏 / 摘出来，再决定坐标按哪个原点算。
    //
    // 过渡期（切屏那几秒）**一律不动**这条关系：外壳线程这时正在重排任务栏，
    // `SetParent` / 改 owner 都是跨进程同步调用，一调就可能两边互等 —— 主界面
    // 直接卡死。过渡期只按「现在实际挂在哪儿」摆位，等自愈最后一 tick 再挂回去。
    let settling_now = state().lock().unwrap().settling;
    if !settling_now {
        // 任务栏模式永远 SetParent 嵌入（Win10）/ owner 贴条（Win11）；
        // 没有 force_float 那条降级路。过渡期才跳过，避免和外壳互等。
        if strip.is_some() {
            crate::taskbar::pin(hwnd);
        } else {
            crate::taskbar::unpin(hwnd);
        }
    }
    // Win10 下长条是任务栏的**子窗口**，坐标要相对任务栏客户区；
    // Win11 是顶层窗口，屏幕坐标直接用。
    // 问的是**实际状态**而不是「刚才 pin 成功了吗」：过渡期跳过了 pin，
    // 窗口却仍挂在任务栏下面，这时候必须还按子窗口算。
    let child_of_taskbar = crate::taskbar::is_child_of_taskbar(hwnd);
    let (win_x, win_y) = if child_of_taskbar {
        let org = crate::taskbar::client_origin().unwrap_or(POINT { x: 0, y: 0 });
        (screen_x - org.x, screen_y - org.y)
    } else {
        (screen_x, screen_y)
    };

    {
        let mut s = state().lock().unwrap();
        s.segs = segs;
        s.scroll = sc;
        s.visible = count;
        s.win_w = win_w;
        s.win_h = win_h;
        s.icon = icon;
        s.text_px = text_px;
        s.in_bar = strip.is_some();
        s.edge = edge;
        s.dock = dock;
        s.vertical = vertical;
        s.origin = POINT {
            x: screen_x,
            y: screen_y,
        };
    }
    // 只有第一次排布负责把窗口显示出来；之后的重排（定时检查、设置应用等）
    // 只改大小/位置，不许改变显隐 —— 否则 Win+D 收起后会被一次重排又拉回来。
    let first_show = {
        let mut s = state().lock().unwrap();
        let f = !s.shown_once;
        s.shown_once = true;
        f
    };
    if sc as i32 != cfg.bar.scroll {
        let mut g = app().cfg.lock().unwrap();
        g.bar.scroll = sc as i32;
        crate::config::save(&g);
    }

    // 先画（UpdateLayeredWindow 会定下大小），再定位 —— 位置最后说了算
    paint(hwnd, win_w, win_h);
    // 正为了「显示桌面」置顶时，重排（拖动、定时检查）不能把置顶弄丢，
    // 否则长条会在拖动过程中瞬间掉回桌面底下
    let raised = state().lock().unwrap().raised_for_desktop;
    unsafe {
        let after = if child_of_taskbar {
            None
        } else if cfg.bar.topmost || strip.is_some() || raised {
            Some(HWND_TOPMOST)
        } else {
            Some(HWND_TOP)
        };
        let flags = if first_show {
            SWP_NOACTIVATE | SWP_SHOWWINDOW
        } else {
            SWP_NOACTIVATE
        };
        let _ = SetWindowPos(hwnd, after, win_x, win_y, win_w, win_h, flags);
    }
}

/// 把长条画到分层窗口上
fn paint(hwnd: HWND, w: i32, h: i32) {
    // 没有分层样式就画不出去（UpdateLayeredWindow 会静默失败），先补回来
    ensure_layered(hwnd);
    // 锁的顺序统一成「先 cfg 后 state」，别和别处反着来形成死锁
    let cfg = app().cfg.lock().unwrap().clone();
    let (segs, scroll, hover, icon, text_px, vertical) = {
        let s = state().lock().unwrap();
        (
            s.segs.clone(),
            s.scroll,
            s.hover,
            s.icon,
            s.text_px,
            s.vertical,
        )
    };
    let bg = crate::util::parse_hex(&cfg.box_bg).unwrap_or((0x5A, 0x60, 0x6B));
    // 文字颜色永远由背景色算出来 —— 用户把底板调深调浅都不会撞色
    let fg = crate::theme::text_on(bg);

    let mut canvas = Canvas::new(w, h);
    // 底板：整条一个胶囊（圆角半径 = 短边的一半，看起来就是个药丸）
    let radius = ((if vertical { w } else { h }) as f32 / 2.0).min(20.0);
    canvas.fill_round_rect(0, 0, w, h, radius, bg, 255);
    // 长条底板是实心的，名字可以走 ClearType 直出（和旧版一样锐）
    crate::render::set_text_mode(bg, true);

    // 悬停高亮
    if let Some(hv) = hover {
        let rect = match hv {
            Hover::Seg(i) => match segs.get(i) {
                Some(s) if i >= scroll => Some((s.x, s.y, s.w, s.h)),
                _ => None,
            },
        };
        if let Some((hx, hy, hw, hh)) = rect {
            if hw > 4 && hh > 4 {
                // 悬停底色按底板反着来：浅底压墨、深底压白。
                // 原来写死「白色 26」，浅色底板上等于没画（用户截图里浅灰长条几乎看不到悬停），
                // 深色底板上也偏淡，所以顺手把透明度提了一档。
                canvas.fill_round_rect(
                    hx + 2,
                    hy + 2,
                    hw - 4,
                    hh - 4,
                    radius.min(12.0),
                    fg,
                    40,
                );
            }
        }
    }

    // 每个分段：横排是「左图标 + 右两字」，竖排是「上图标 + 下两字」
    for seg in segs.iter().skip(scroll) {
        if seg.w <= 0 || seg.h <= 0 {
            continue; // 滚出可视区的段不画
        }
        if !vertical {
            // 横排：图标在左，隐藏名称时居中
            let icon_y = seg.y + (seg.h - icon) / 2;
            let icon_x = if seg.label.is_empty() {
                seg.x + (seg.w - icon) / 2
            } else {
                seg.x + PAD_X
            };
            draw_icon(&mut canvas, seg, icon_x, icon_y, icon);
            if !seg.label.is_empty() {
                if let Some(txt) = crate::render::bar_text(&seg.label, text_px) {
                    let tx = icon_x + icon + GAP;
                    let ty = seg.y + (seg.h - txt.h) / 2;
                    draw_label(&mut canvas, &seg.label, text_px, bg, fg, tx, ty);
                }
            }
        } else {
            // 竖排：图标在上、名字在下，两样都水平居中；没名字时图标垂直居中。
            //
            // 居中按**墨迹**算，不按 `txt.w`：GDI 对中文会多报一截尾宽
            // （12px 的「系统」量 33px、墨迹只有 26px），按 `w` 居中就整体偏左。
            let icon_x = seg.x + (seg.w - icon) / 2;
            let icon_y = if seg.label.is_empty() {
                seg.y + (seg.h - icon) / 2
            } else {
                seg.y + PAD_Y
            };
            draw_icon(&mut canvas, seg, icon_x, icon_y, icon);
            if !seg.label.is_empty() {
                if let Some(txt) = crate::render::bar_text(&seg.label, text_px) {
                    let tx = label_x_centered(seg.x, seg.w, &txt);
                    let ty = icon_y + icon + GAP;
                    draw_label(&mut canvas, &seg.label, text_px, bg, fg, tx, ty);
                }
            }
        }
    }

    crate::render::push_layered(hwnd, &canvas);
    // 顺手记下几个采样点「本该是什么颜色」，给 `painted_but_invisible` 当参照。
    // 拿画布自己的像素做参照，比拿底板色硬比靠谱：采样点正好落在图标或文字上
    // 也不会误判（我们比的是「我们画的那一笔」和「屏幕上那一笔」）。
    // 坐标存**相对窗口**的，屏幕坐标在比对时用 `s.origin` 现算 —— 拖动后
    // 窗口挪了位置，采样点跟着走，不会拿旧位置去比而误判成「没画出来」。
    //
    // **采样点必须挑「和底色差得最多」的像素**，不能按固定比例取三个点。
    // 用户把长条底色设成和任务栏一个色时（本机 box_bg=#00393B，任务栏也是它），
    // 固定点位会全部落在纯底色上：画面掉了以后屏幕那片正好也是同一个底色，
    // 逐点比对**全都对得上**，于是被判成「画出来了」——看门狗从此不管，
    // 用户看到的就是「主界面消失，只能退出重开」。按桶挑反差最大的点，
    // 画面还在时命中图标/文字，画面掉了就必然对不上。
    let mut probe = Vec::with_capacity(6);
    const BUCKETS: i32 = 6;
    let inner_w = (w - 4).max(1);
    for b in 0..BUCKETS {
        let x0 = 2 + inner_w * b / BUCKETS;
        let x1 = 2 + inner_w * (b + 1) / BUCKETS;
        let mut best: Option<(i32, i32, (u8, u8, u8), i32)> = None;
        for px in x0..(x1.max(x0 + 1)).min(w - 2) {
            for py in 2..(h - 2).max(3) {
                let i = ((py * w + px) * 4) as usize;
                if i + 3 >= canvas.px.len() {
                    continue;
                }
                // 半透明（圆角外侧、抗锯齿边缘）不算：那里窗口本来就透过去，
                // 屏幕上是底下的任务栏，拿来比对只会误判成「没画出来」。
                if canvas.px[i + 3] < 240 {
                    continue;
                }
                // 画布是 BGRA（和 DIB 同序）
                let c = (canvas.px[i + 2], canvas.px[i + 1], canvas.px[i]);
                let d = (c.0 as i32 - bg.0 as i32).abs()
                    + (c.1 as i32 - bg.1 as i32).abs()
                    + (c.2 as i32 - bg.2 as i32).abs();
                if best.map(|(_, _, _, bd)| d > bd).unwrap_or(true) {
                    best = Some((px, py, c, d));
                }
            }
        }
        // 反差太小意味着这一桶全是底色，拿它当参照等于没参照
        if let Some((px, py, c, d)) = best {
            if d >= 40 {
                probe.push((px, py, c));
            }
        }
    }
    state().lock().unwrap().probe = probe;
}

/// 画一段的图标（自定义图标优先，没有就画内置收纳盒）
fn draw_icon(canvas: &mut Canvas, seg: &Seg, x: i32, y: i32, size: i32) {
    match &seg.icon {
        Some(img) => {
            let tmp = fit_icon(img, size);
            canvas.blend_icon(x + (size - tmp.w) / 2, y + (size - tmp.h) / 2, &tmp);
        }
        None => draw_default_icon(canvas, x, y, size),
    }
}

/// 画名字：有 ClearType 直出版本就贴图，没有就普通混合
fn draw_label(canvas: &mut Canvas, label: &str, text_px: i32, bg: (u8, u8, u8), fg: (u8, u8, u8), x: i32, y: i32) {
    match crate::render::bar_text_on(label, text_px, bg, fg) {
        Some(t) => canvas.blit_text_on(x, y, &t),
        None => {
            if let Some(txt) = crate::render::bar_text(label, text_px) {
                canvas.blend_text(x, y, &txt.bmp, fg);
            }
        }
    }
}

/// 竖排名字的左上角 x：按**墨迹**居中，不按 `txt.w`。
///
/// `GetTextExtentPoint32W` 对中文会多报一截尾宽（12px 的「系统」量出 33px，
/// 实际墨迹只有 26px，多出来的全在右边），拿它居中名字会整体偏左 3~4 像素 ——
/// 用户反馈的「竖排名字不居中」就是这个。
fn label_x_centered(seg_x: i32, seg_w: i32, txt: &crate::render::Text) -> i32 {
    seg_x + (seg_w - txt.ink_w()) / 2 - txt.ink_l
}

/// 图标等比缩放到不超过 size（不放大）
fn fit_icon(src: &IconBmp, size: i32) -> IconBmp {
    if src.w <= 0 || src.h <= 0 || size <= 0 {
        return IconBmp::empty(0, 0);
    }
    let k = (size as f32 / src.w.max(src.h) as f32).min(1.0);
    let dw = ((src.w as f32) * k).round().max(1.0) as i32;
    let dh = ((src.h as f32) * k).round().max(1.0) as i32;
    if dw == src.w && dh == src.h {
        src.clone()
    } else {
        scale_bilinear(src, dw, dh)
    }
}

/// 没有自定义图标时画内置的「收纳盒」图标。
/// 用的是 v0.9.33 前端那枚 BoxGlyph（蓝盒身 + 浅蓝盒盖 + 白卡扣），
/// 不再画「首字色块」—— 色块看不出是收纳盒，而且每个盒子颜色不一样反而更乱。
fn draw_default_icon(canvas: &mut Canvas, x: i32, y: i32, size: i32) {
    canvas.blend_icon(x, y, &icons::box_glyph(size));
}

/// 双线性缩放
fn scale_bilinear(src: &IconBmp, dw: i32, dh: i32) -> IconBmp {
    let mut out = IconBmp::empty(dw.max(0), dh.max(0));
    if dw <= 0 || dh <= 0 || src.w <= 0 || src.h <= 0 {
        return out;
    }
    for y in 0..dh {
        for x in 0..dw {
            let sx = ((x as f32 + 0.5) * src.w as f32 / dw as f32 - 0.5)
                .clamp(0.0, (src.w - 1) as f32) as i32;
            let sy = ((y as f32 + 0.5) * src.h as f32 / dh as f32 - 0.5)
                .clamp(0.0, (src.h - 1) as f32) as i32;
            let i = (sy * src.w + sx) as usize * 4;
            let o = (y * dw + x) as usize * 4;
            out.px[o..o + 4].copy_from_slice(&src.px[i..i + 4]);
        }
    }
    out
}

/// 鼠标悬停在哪
fn hover_at(x: i32, y: i32) -> Option<Hover> {
    seg_at(x, y).map(Hover::Seg)
}

/// 鼠标当前所在的屏幕坐标
fn cursor_pos() -> POINT {
    let mut p = POINT::default();
    unsafe {
        let _ = GetCursorPos(&mut p);
    }
    p
}

/// 拖动时的目标位置（屏幕坐标）
///
/// `delta` 是鼠标从按下那一刻起走过的**屏幕**位移。在任务栏里只能沿轴线挪
/// （横排左右、竖排上下），另一维锁死，尽头也不许压到托盘；浮在桌面上时可以
/// 在整块可用区里挪，靠近边缘就吸过去。
fn drag_target(
    press_origin: POINT,
    delta: POINT,
    win_w: i32,
    win_h: i32,
    in_bar: bool,
    vertical: bool,
    dock: Option<geom::Edge>,
) -> POINT {
    let mut nx = press_origin.x + delta.x;
    let mut ny = if (in_bar || dock.is_some()) && !vertical {
        press_origin.y
    } else {
        press_origin.y + delta.y
    };
    if in_bar {
        if let Some((lo, hi)) = drag_limits() {
            // 长条比能放的地方还长时（lo > hi - 长度），就贴着起点放
            let mut ny = ny;
            let mut nx = nx;
            if vertical {
                ny = ny.clamp(lo, (hi - win_h).max(lo));
                nx = press_origin.x;
            } else {
                nx = nx.clamp(lo, (hi - win_w).max(lo));
                ny = press_origin.y;
            }
            return POINT { x: nx, y: ny };
        }
        return POINT { x: nx, y: ny };
    }
    // Dock 模式：位置由「贴哪条边」定死，只允许沿边挪（垂直于边的那一维锁死）
    if let Some(e) = dock {
        let mon = geom::work_area_at(nx + win_w / 2, ny + win_h / 2);
        let work = float_area(&mon);
        return if e.vertical() {
            POINT {
                x: press_origin.x,
                y: ny.clamp(work.top, (work.bottom - win_h).max(work.top)),
            }
        } else {
            POINT {
                x: nx.clamp(work.left, (work.right - win_w).max(work.left)),
                y: press_origin.y,
            }
        };
    }
    // 桌面浮动：先把长条夹进光标所在屏的可用区，再看边缘要不要吸。
    // 可用区四条边就是屏幕边（或别人占掉的边），一套坐标同时覆盖
    // 「屏幕边缘」和「停靠边缘」两种吸附。夹紧已经覆盖了拖过头的情况，
    // 吸合只负责「还差一点点」的近距离。
    let mon = geom::work_area_at(nx + win_w / 2, ny + win_h / 2);
    let work = float_area(&mon);
    let max_x = (work.right - win_w).max(work.left);
    let max_y = (work.bottom - win_h).max(work.top);
    nx = nx.clamp(work.left, max_x);
    ny = ny.clamp(work.top, max_y);
    if (nx - work.left).abs() <= SNAP_DIST {
        nx = work.left;
    } else if (max_x - nx).abs() <= SNAP_DIST {
        nx = max_x;
    }
    if (ny - work.top).abs() <= SNAP_DIST {
        ny = work.top;
    } else if (max_y - ny).abs() <= SNAP_DIST {
        ny = max_y;
    }
    POINT { x: nx, y: ny }
}

/// 把长条挪到指定位置（屏幕坐标）
fn move_to(hwnd: HWND, p: POINT) {
    unsafe {
        let (wx, wy) = to_window_xy(p.x, p.y);
        // SWP_NOREDRAW：分层窗口的内容是 UpdateLayeredWindow 画上去的，
        // 挪位置时没必要让系统再来一次重绘（重绘就是闪烁的来源之一）。
        let _ = SetWindowPos(
            hwnd,
            None,
            wx,
            wy,
            0,
            0,
            SWP_NOACTIVATE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOREDRAW,
        );
    }
}

fn on_mouse_move(hwnd: HWND, x: i32, y: i32) {
    let (pressed, press_screen, press_origin, in_bar, vertical, win_w, win_h, dock) = {
        let s = state().lock().unwrap();
        (
            s.pressed,
            s.press_screen,
            s.press_origin,
            s.in_bar,
            s.vertical,
            s.win_w,
            s.win_h,
            s.dock,
        )
    };
    if pressed {
        let cur = cursor_pos();
        let delta = POINT {
            x: cur.x - press_screen.x,
            y: cur.y - press_screen.y,
        };
        let mut s = state().lock().unwrap();
        if delta.x.abs() > 3 || delta.y.abs() > 3 {
            s.drag_moved = true;
        }
        if !s.drag_moved {
            // 还没越过拖动阈值：先别动窗口，否则点一下也会把长条挪走两像素
            return;
        }
        let target = drag_target(press_origin, delta, win_w, win_h, in_bar, vertical, dock);
        // 位置没变就别再挪窗口 —— 贴着边界拖的时候每挪一次都是白折腾
        let changed = s.origin.x != target.x || s.origin.y != target.y;
        s.origin = target;
        drop(s);
        if changed {
            move_to(hwnd, target);
        }
        return;
    }
    let rel = hover_at(x, y);
    let now = unsafe { GetTickCount64() };
    let (changed, due) = {
        let mut s = state().lock().unwrap();
        let c = s.hover != rel;
        if c {
            s.hover = rel;
            s.hover_since = if rel.is_some() { now } else { 0 };
        }
        let due = rel.is_some()
            && s.hover_since != 0
            && now.saturating_sub(s.hover_since) >= HOVER_DWELL_MS as u64;
        (c, due)
    };
    if changed {
        unsafe {
            let _ = SetCursor(
                LoadCursorW(None, if rel.is_some() { IDC_HAND } else { IDC_ARROW }).ok(),
            );
        }
        repaint(hwnd);
        // 悬停触发模式：进入新分段后 80ms 还在就展开它，离开分段立刻取消计时
        unsafe {
            if rel.is_some() && crate::panel::hover_mode() {
                SetTimer(Some(hwnd), TIMER_HOVER, HOVER_DWELL_MS, None);
            } else {
                let _ = KillTimer(Some(hwnd), TIMER_HOVER);
            }
        }
    }
    // 连续鼠标移动可能把 WM_TIMER 挤后：停够时长就直接判一次（幂等，已开着会直接返回）
    if due && crate::panel::hover_mode() {
        hover_trigger_check();
    }
}

/// 菜单栏式的悬停切盒：面板开着（悬停触发模式）时，鼠标停在长条上的某个
/// 分段满 `HOVER_DWELL_MS` 就自动展开那个盒子。
///
/// `WM_MOUSEMOVE` 排 `TIMER_HOVER` 单次计时器，看门狗每 200ms 也调一次兜底。
/// 内部按 `hover_since` 复核停留时长，重复调用是幂等的；展开后（或发现该盒
/// 已开着）把 `hover_since` 清 0，后续 mousemove 不再反复判定。
/// 面板自己关掉（点外部 / ESC / 再点同一盒 / 启动图标 / ✕）会退出这个模式。
fn hover_trigger_check() {
    if !crate::panel::hover_mode() {
        return;
    }
    // 菜单 / 系统弹窗 / 改名窗开着，或者面板里正在拖动图标：先不切
    // （设置页不拦：设置页与任务栏长条互不遮挡，开着时照样能悬停切盒）
    if crate::menu::is_open()
        || crate::dialog::is_open()
        || crate::rename::is_open()
        || crate::panel::drag_active()
    {
        return;
    }
    let (since, hwnd, pressed, keep) = {
        let s = state().lock().unwrap();
        (s.hover_since, s.hwnd, s.pressed, s.keep)
    };
    let Some(h) = hwnd else { return };
    if pressed || !keep || since == 0 {
        return;
    }
    let now = unsafe { GetTickCount64() };
    if now.saturating_sub(since) < HOVER_DWELL_MS as u64 {
        return;
    }
    let cur = cursor_pos();
    let (x, y) = {
        let s = state().lock().unwrap();
        (cur.x - s.origin.x, cur.y - s.origin.y)
    };
    // 鼠标得真的停在长条上（Dock 模式没勾置顶时可能被别的窗口盖住）
    if unsafe { WindowFromPoint(cur) } != h {
        return;
    }
    let Some(i) = seg_at(x, y) else { return };
    // 以 mousemove 记下的悬停分段为准：指针刚挪到新分段、对应消息还没来得及
    // 处理时，别拿旧分段的计时时刻把新分段提前展开（那条消息会重新起算）。
    // 同时看这个盒子是不是已经开着：开着就不动（再调 open_panel 会被当成
    // 「再点一次」关掉）。
    let (tracked, same) = {
        let s = state().lock().unwrap();
        let same = match s.segs.get(i) {
            Some(g) => crate::panel::is_open_for(&g.id),
            None => true,
        };
        (s.hover == Some(Hover::Seg(i)), same)
    };
    if !tracked {
        return;
    }
    if same {
        state().lock().unwrap().hover_since = 0;
        return;
    }
    log::info(&format!("悬停展开：长条分段 {i}"));
    open_panel(i);
    // 这次悬停已处理完；换分段时 on_mouse_move 会重新记时刻
    state().lock().unwrap().hover_since = 0;
}

/// 鼠标离开长条：把悬停高亮清掉，并取消待触发的悬停计时
fn on_mouse_leave(hwnd: HWND) {
    unsafe {
        let _ = KillTimer(Some(hwnd), TIMER_HOVER);
    }
    let changed = {
        let mut s = state().lock().unwrap();
        s.hover_since = 0;
        s.hover.take().is_some()
    };
    if changed {
        repaint(hwnd);
    }
}

fn repaint(hwnd: HWND) {
    let (w, h) = {
        let s = state().lock().unwrap();
        (s.win_w, s.win_h)
    };
    if w > 0 && h > 0 {
        paint(hwnd, w, h);
    }
}

fn on_mouse_down() {
    let cur = cursor_pos();
    let mut s = state().lock().unwrap();
    s.pressed = true;
    s.drag_moved = false;
    s.press_screen = cur;
    s.press_origin = s.origin;
    // 按下期间不做悬停切盒
    s.hover_since = 0;
    let h = s.hwnd;
    drop(s);
    // 抓住鼠标：拖到长条外面去也能收到松手；顺手取消循环计时
    if let Some(h) = h {
        unsafe {
            let _ = SetCapture(h);
            let _ = KillTimer(Some(h), TIMER_HOVER);
        }
    }
}

fn on_mouse_up(x: i32, y: i32) {
    unsafe {
        let _ = ReleaseCapture();
    }
    let (was_pressed, moved) = {
        let mut s = state().lock().unwrap();
        let p = s.pressed;
        s.pressed = false;
        (p, s.drag_moved)
    };
    if !was_pressed {
        return;
    }
    if moved {
        // 松手时按当前指针位置再收一次尾，别让最后几像素留在后面
        let (press_origin, press_screen, in_bar, vertical, win_w, win_h, hwnd, dock) = {
            let s = state().lock().unwrap();
            (
                s.press_origin,
                s.press_screen,
                s.in_bar,
                s.vertical,
                s.win_w,
                s.win_h,
                s.hwnd,
                s.dock,
            )
        };
        let cur = cursor_pos();
        let delta = POINT {
            x: cur.x - press_screen.x,
            y: cur.y - press_screen.y,
        };
        let target = drag_target(press_origin, delta, win_w, win_h, in_bar, vertical, dock);
        {
            let mut s = state().lock().unwrap();
            s.origin = target;
        }
        if let Some(h) = hwnd {
            move_to(h, target);
        }
        // 拖动结束：把新位置写回配置
        let origin = target;
        if in_bar {
            // 记的是「相对任务栏轴线起点的偏移」（横排是往右，竖排是往下）——
            // 基准取起点，托盘宽度变了（时钟字体、通知图标增减）位置才不会跑偏
            let d = drag_limits()
                .map(|(lo, _hi)| {
                    if vertical {
                        origin.y - lo
                    } else {
                        origin.x - lo
                    }
                })
                .unwrap_or(0)
                .max(0);
            let mut g = app().cfg.lock().unwrap();
            g.bar.drag_dx = d;
            crate::config::save(&g);
        } else {
            let mut g = app().cfg.lock().unwrap();
            g.bar.x = origin.x;
            g.bar.y = origin.y;
            crate::config::save(&g);
        }
        layout_and_paint();
        return;
    }
    // 点击：看落在哪个分段上
    if let Some(i) = seg_at(x, y) {
        open_panel(i);
        return;
    }
    // 长条空白处：面板开着就收起来
    crate::panel::close();
}

/// 打开某个分段的弹出面板（只有鼠标点击这一种入口）
/// 全局快捷键触发：按盒子 id 打开它的面板（同盒开着时再按一次 = 收起）。
///
/// 主界面被「隐藏主界面」藏起来或全屏让位时不响应；盒子滚出长条可视区时
/// 先把它滚进来（与滚轮滚动一样写回配置），再按分段位置弹出。
pub fn open_box_by_id(id: &str) -> bool {
    let (idx, keep, fs_hidden, laid) = {
        let s = state().lock().unwrap();
        (
            s.segs.iter().position(|g| g.id == id),
            s.keep,
            s.fs_hidden,
            s.win_w > 0 && s.win_h > 0,
        )
    };
    let Some(idx) = idx else { return false };
    if !keep || fs_hidden || !laid {
        return false;
    }
    if crate::panel::is_open_for(id) {
        crate::panel::close();
        return true;
    }
    let (sc, target) = {
        let s = state().lock().unwrap();
        let vis = s.visible.max(1);
        let target = if idx < s.scroll {
            idx
        } else if idx >= s.scroll + vis {
            (idx + 1).saturating_sub(vis)
        } else {
            s.scroll
        };
        (s.scroll, target)
    };
    if target != sc {
        {
            let mut s = state().lock().unwrap();
            s.scroll = target;
        }
        {
            let mut g = app().cfg.lock().unwrap();
            g.bar.scroll = target as i32;
            crate::config::save(&g);
        }
        layout_and_paint();
    }
    open_panel_from(idx);
    true
}

pub fn open_panel(idx: usize) {
    open_panel_from(idx)
}

fn open_panel_from(idx: usize) {
    let (id, seg, bar, edge) = {
        let s = state().lock().unwrap();
        if idx >= s.segs.len() {
            log::info(&format!("open_panel: 越界 idx={idx}"));
            return;
        }
        let g = &s.segs[idx];
        (
            g.id.clone(),
            RECT {
                left: g.x,
                top: g.y,
                right: g.x + g.w,
                bottom: g.y + g.h,
            },
            RECT {
                left: s.origin.x,
                top: s.origin.y,
                right: s.origin.x + s.win_w,
                bottom: s.origin.y + s.win_h,
            },
            s.edge,
        )
    };
    // 面板已经开着这个盒子 → 再点一次就是收起来
    if crate::panel::is_open_for(&id) {
        crate::panel::close();
        return;
    }
    crate::panel::open(&id, &seg, &bar, edge);
}

/// 滚轮沿轴线滚动（横排是左右，竖排是上下）
fn scroll_by(delta: i32) {
    let next = {
        let mut s = state().lock().unwrap();
        let n = s.segs.len();
        if n == 0 {
            return;
        }
        let max_scroll = n.saturating_sub(s.visible.max(1));
        let next = (s.scroll as i32 + delta).clamp(0, max_scroll as i32);
        if next as usize == s.scroll {
            return;
        }
        s.scroll = next as usize;
        next
    };
    {
        let mut g = app().cfg.lock().unwrap();
        g.bar.scroll = next;
        crate::config::save(&g);
    }
    // 可见段数变了，宽度也要重排
    layout_and_paint();
}

/// 滚到最后一段（新建盒子后调用，让新盒子露出来）
pub fn scroll_to_end() {
    {
        let mut s = state().lock().unwrap();
        let n = s.segs.len();
        if n == 0 {
            return;
        }
        s.scroll = n - 1;
    }
    layout_and_paint();
}

/// 显示长条（托盘图标单击 / 双击、菜单「显示主界面」都只调它）。
///
/// 只负责「显示」，**不会隐藏**（隐藏走 [`hide`]）。不能因为
/// `IsWindowVisible` 已经是 true 就提前返回：被「显示桌面」盖住的窗口
/// 这两个标志完全正常，可它其实看不见。
pub fn show() {
    {
        let mut s = state().lock().unwrap();
        s.keep = true;
        // 这次抬升是用户点名要的，不算「显示桌面」留下的置顶；
        // 若桌面此刻还盖着，等下面的看门狗重新判定并抬到置顶层
        s.raised_for_desktop = false;
    }
    // 全屏让位中（全屏窗口还盖着屏幕）：先只记下「要显示」，等退出全屏由看门狗恢复。
    // 这里硬显示会在下一拍被看门狗重新藏起来，反而闪一下。
    if state().lock().unwrap().fs_hidden {
        return;
    }
    // 用户点名要显示：句柄要是已经被系统销毁了（任务栏重建 / 切屏），
    // 必须先重建一个真窗口。上一版只按 state 里存的旧句柄做一堆 SetWindowPos，
    // 作用在失效句柄上全部静默失败 —— 用户看到的就是「托盘点了没反应」。
    if !window_alive() {
        log::info("托盘显示：长条窗口已失效，先重建再显示");
        rebuild();
    }
    let Some(hwnd) = state().lock().unwrap().hwnd else {
        log::info("托盘显示：重建后仍没有窗口句柄，本次显示无法执行");
        return;
    };
    // 先重排一次：拿回正确的大小/位置，顺带把长条抬到普通窗口最上层
    // （「显示桌面」把桌面抬上去了，光这一步还不够，靠看门狗补到置顶层）
    layout_and_paint();

    unsafe {
        // 只有真的被藏起来 / 最小化了才需要抢前台（结束「显示桌面」状态）：
        // 分层窗口平时挂着 WS_EX_NOACTIVATE 永远进不了前台，必须先摘掉，
        // 拿到前台后立刻还回去。只是被桌面盖住时别去偷焦点。
        let restore = !IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool();
        let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
        let noact = WS_EX_NOACTIVATE.0 as isize;
        let had_noact = ex & noact != 0;
        if restore && had_noact {
            SetWindowLongPtrW(hwnd, GWL_EXSTYLE, ex & !noact);
        }
        if IsIconic(hwnd).as_bool() {
            let _ = ShowWindow(hwnd, SW_RESTORE);
        } else {
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        }
        if restore {
            let _ = SetForegroundWindow(hwnd);
        }
        if restore && had_noact {
            SetWindowLongPtrW(hwnd, GWL_EXSTYLE, ex);
        }
    }
    // 还被「显示桌面」盖着的话，看门狗会立刻把它补到置顶层
    watchdog(hwnd);
    // 用户点名要显示，就无条件把 WS_VISIBLE 和层级再断言一次。
    // 以前只按 IsWindowVisible 判断要不要恢复，可切屏 / 任务栏重建后
    // 有「窗口其实被 owner 藏了、IsWindowVisible 还是 true」的情况，
    // 于是点托盘菜单什么都不会发生。
    reassert(hwnd);
    // 用户点名要显示：置顶模式下再把它压到**置顶带最前**。
    //
    // `reassert` 只负责把窗口归进置顶带（`HWND_TOPMOST`），在带里排第几它不管。
    // 录屏工具的全屏遮罩、抓屏工具的边框层这类窗口抢到最前面时，长条就被盖住了，
    // 而「被别的窗口盖住」在 `IsWindowVisible` / 位置 / 样式里完全看不出来 ——
    // 托盘点「显示主界面」于是像没反应，用户只能退出重开（新窗口天然在最前，
    // 这正好解释了「重启就好了」）。这一步保证这个菜单项永远有用。
    {
        let topmost = app().cfg.lock().unwrap().bar.topmost;
        let in_bar = state().lock().unwrap().in_bar;
        if need_topmost(in_bar, topmost) {
            raise_topmost_front(hwnd);
        }
    }
    repaint(hwnd);
    // 断言完还是看不见，就别再自欺欺人了：过渡态里外壳可能把这个窗口弄成
    // 「活着、但 DWM 永远不合成」的僵尸 —— 重建一个新的（重新嵌入任务栏，
    // 等于换了张重定向表面）就会回来，和用户「退出软件重开」是同一件事。
    // 这一步保证托盘里的「显示主界面」**永远**有用，不会点了没反应。
    if unsafe { !IsWindowVisible(hwnd).as_bool() } {
        log::info("托盘显示后长条仍不可见，重建窗口");
        mark_zombie_rebuild();
        rebuild();
    } else if let Verdict::Bad(why) = painted_but_invisible(hwnd) {
        // 窗口本身「可见」，只是画面没推上去（远程桌面 / 外壳重排之后常见）。
        // 光看重不看得见永远进不来这个分支，于是点「显示主界面」像没反应。
        log::info(&format!("托盘显示后长条{why}，开始恢复"));
        // 用户点名要看见它：直接重建窗口（重新嵌入任务栏）——
        // 那和用户「退出重开」做的是同一件事，是新开一个窗口，画面必然是真画上去的。
        // 光调 `HWND_TOPMOST` / 重推 `UpdateLayeredWindow` 对这种「窗口活着但
        // 永远不合成」的僵尸无效（实测：ULW 返回成功，屏幕上一个像素都不变）。
        recover(why, false);
    }
}

/// 现在是不是「显示器布局正在变」的过渡期。
///
/// 别的模块（任务栏重启检查）也要看这个标记：过渡期里别去碰任务栏。
pub fn settling() -> bool {
    state().lock().unwrap().settling
}

/// 显示器布局变化（插拔 / 单屏↔双屏 / 主屏切换 / 改分辨率或缩放）。
///
/// Windows 只把 `WM_DISPLAYCHANGE` 发给顶层窗口，宿主窗口收到后调这里。
///
/// **这里什么都不做，只置一个标记。**
///
/// 这条消息是在窗口过程里同步处理的，而同一时刻外壳（explorer / 任务栏）正在
/// 重新排布任务栏：`Shell_TrayWnd` 可能刚被重建、任务栏条一时量不出来。
/// 在这儿往下做任何一件事都是坑：
///  · 当场重排 → 用过渡态的矩形把长条摆到旧屏幕或屏幕外（「主界面不见了」）；
///  · 当场 `SetParent` / 改 owner → 跨进程同步调用，两边互等（「主界面卡死」）。
///
/// 所以真正的排在下一秒的 tick 里做，而且头几秒只摆位、不碰父子关系，
/// 等任务栏稳下来再一次性挂回去（见 `on_tick` / `finish_heal`）。
pub fn on_display_change() {
    DISPLAY_DIRTY.store(true, Ordering::Relaxed);
}

/// 托盘菜单「隐藏主界面」：收起长条，并告诉看门狗别再把它拽回来。
pub fn hide() {
    let Some(hwnd) = state().lock().unwrap().hwnd else {
        return;
    };
    {
        let mut s = state().lock().unwrap();
        s.keep = false;
        s.raised_for_desktop = false;
    }
    // 主界面收起来了，底部那条预留带也要还回去，不然屏幕上留一条空不出来
    crate::appbar::release();
    unsafe {
        let _ = ShowWindow(hwnd, SW_HIDE);
    }
}

/// 让下一次 tick 无条件重排。
///
/// 外壳关于预留带的回调（全屏应用开关、别的工具栏挪位）在窗口过程里同步进来，
/// 不适合在那儿直接重排，标一下让下一秒的 tick 干。
pub fn request_relayout() {
    state().lock().unwrap().layout_sig.clear();
}

/// 每秒滴答：显示器布局或任务栏变了就重新排一次
pub fn on_tick() {
    // 全屏让位中：长条有意隐藏，屏幕上的布局 / 自愈 / 重建一律暂停 ——
    // 全屏时任务栏会被系统收走或自动隐藏，照常布局会把长条当成「取不到任务栏条」
    // 挪去桌面甚至取消嵌入。退出全屏由看门狗恢复并强制重排（layout_sig 已清空）。
    let fs_now = {
        let s = state().lock().unwrap();
        (s.hwnd, s.fs_hidden)
    };
    match fs_now {
        (Some(h), _) => {
            if fullscreen_yield(h) {
                return;
            }
        }
        (None, true) => return,
        (None, false) => {}
    }
    // 长条窗口被系统销毁了就重建 —— 资源管理器重启会把它一起带走，
    // 这也兜住了「句柄数值被复用、看门狗看不出来」的情况。
    if !window_alive() {
        rebuild_with_backoff();
        return;
    }
    // 「显示器变了」有两个来源：
    //   ① 宿主窗口收到的 `WM_DISPLAYCHANGE`；
    //   ② 自己比对显示器布局（兜底）。
    // 第 ② 条是必需的：远程桌面断开重连时，有的系统/驱动组合根本不发那条消息，
    // 可分辨率、DPI 明明换了一轮。用户遇到的就是这种「什么都没收到，界面没了」。
    let mon_sig = monitors_sig();
    let mon_changed = match MON_SIG.lock() {
        Ok(mut g) => {
            let c = !g.is_empty() && *g != mon_sig;
            *g = mon_sig;
            c
        }
        Err(_) => false,
    };
    if DISPLAY_DIRTY.swap(false, Ordering::Relaxed) {
        begin_display_transition("收到 WM_DISPLAYCHANGE");
    } else if mon_changed {
        begin_display_transition("比对显示器布局发现变化");
    }
    // 自愈倒计时：这几秒里不管签名变没变都强制重排，
    // 覆盖任务栏从过渡态稳定下来的整个过程
    let (healing, last) = {
        let mut s = state().lock().unwrap();
        if s.heal_ticks > 0 {
            s.heal_ticks -= 1;
            (true, s.heal_ticks == 0)
        } else {
            (false, false)
        }
    };
    let mut sig = geom::monitors()
        .iter()
        .map(|m| {
            format!(
                "{},{},{},{}@{}",
                m.work.left,
                m.work.top,
                m.work_width(),
                m.work_height(),
                m.scale
            )
        })
        .collect::<Vec<_>>()
        .join("|");
    // 任务栏在哪条边、那条有多厚、两头让到哪儿，都是重排的依据 ——
    // 任务栏被用户拖到另一条边时全靠这段差异触发重排
    if let Some(st) = crate::taskbar::strip() {
        let (lo, hi) = crate::taskbar::limits(st.edge).unwrap_or((-1, -1));
        sig.push_str(&format!(
            "|tb:{:?}:{},{},{},{}:{}:{}",
            st.edge,
            st.rect.left,
            st.rect.top,
            st.rect.right,
            st.rect.bottom,
            lo,
            hi
        ));
    }
    let changed = {
        let mut s = state().lock().unwrap();
        let c = s.layout_sig != sig;
        s.layout_sig = sig;
        c
    };
    if changed || healing {
        layout_and_paint();
    }
    if healing {
        let alive = state().lock().unwrap().hwnd;
        match alive {
            Some(hwnd) => {
                // 过渡态里任务栏经常把被它 own 的窗口顺手藏掉 / 最小化，
                // 而「owner 被藏」这种情况 `IsWindowVisible` 看不出来 ——
                // 所以最后一轮无条件断言一次，中途只在一眼看去真没了的时候补。
                let hidden =
                    unsafe { !IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool() };
                if hidden || last {
                    log::info("切屏自愈：重新断言显示与层级");
                    reassert(hwnd);
                }
                if last {
                    finish_heal(hwnd);
                }
            }
            // 窗口没了（下一 tick 顶部会重建）：过渡期标记也得清掉，
            // 否则会永远卡在「正在过渡」里，之后所有重排都不再碰任务栏
            None if last => state().lock().unwrap().settling = false,
            None => {}
        }
    }

    // 兜底保险：Win10 下长条是任务栏的**子窗口**（`SetParent` 进 `Shell_TrayWnd`），
    // 外壳重排自己那一条时可能把我们的分层内容整块丢掉 —— 窗口还在、还能点，
    // 可屏幕上什么都没有（用户报的「点一下主界面就消失」）。每 3 秒重推一次画面，
    // 代价只是一次几百 KB 的内存拷贝，比让用户关掉重开划算得多。
    let (hwnd, keep, settling) = {
        let s = state().lock().unwrap();
        (s.hwnd, s.keep, s.settling)
    };
    if keep && !settling {
        if let Some(h) = hwnd {
            if crate::taskbar::is_child_of_taskbar(h) {
                REPAINT_TICKS.fetch_add(1, Ordering::Relaxed);
                if REPAINT_TICKS.load(Ordering::Relaxed) % 3 == 0 {
                    repaint(h);
                }
            }
        }
    }

    // 显示变化后的重建阶梯：到点就该动手，不靠探针（见 `heal_ladder`）。
    heal_ladder();
}

/// 过渡期结束：把父子关系挂回去，并确认长条真的回到屏幕上了。
///
/// 这一步才是「重新贴到任务栏」的时机 —— 前面几秒都刻意没碰它。
fn finish_heal(hwnd: HWND) {
    let keep = {
        let mut s = state().lock().unwrap();
        s.settling = false;
        // 下一轮按稳定后的任务栏重算一次（过渡期的签名可能记错）
        s.layout_sig.clear();
        s.keep
    };
    if !keep {
        // 用户自己把主界面收起来了，别借这个机会把它拽出来
        return;
    }
    if !window_alive() {
        rebuild_with_backoff();
        return;
    }
    // 过渡期只摆位、不碰任务栏关系；过渡结束这一次重排会真正 pin 嵌回任务栏。
    layout_and_paint();
    reassert(hwnd);
    // **真的重挂一次**。v1.0.8 是每轮重排都无条件 `SetParent`，v1.0.9 之后
    // 「已经挂好就别再动」把这一步省掉了 —— 而它正是切屏 / 远程桌面里救回
    // 分层内容的那个副作用（外壳会重建子窗口的重定向表面）。过渡期已经过去，
    // 任务栏稳了，这时候重挂一次不会再和外壳互等。
    if crate::taskbar::is_child_of_taskbar(hwnd) {
        crate::taskbar::reattach(hwnd);
        layout_and_paint();
    }
    if !on_screen(hwnd) {
        // 还看不见 / 位置落在所有屏幕之外：这个窗口多半已经被外壳弄成了
        // 「活着但永远不合成」的僵尸，重建一个最省事
        log::info("切屏自愈结束仍看不见长条，重建窗口");
        rebuild();
        return;
    }
    log::info("切屏自愈结束：长条已回到屏幕");
    repaint(hwnd);
}

/// 长条是不是真的落在某块屏幕上、并且可见
fn on_screen(hwnd: HWND) -> bool {
    if unsafe { !IsWindowVisible(hwnd).as_bool() } {
        return false;
    }
    let mut rc = RECT::default();
    if unsafe { GetWindowRect(hwnd, &mut rc) }.is_err() {
        return false;
    }
    geom::monitors().iter().any(|m| {
        rc.right > m.rect.left
            && rc.left < m.rect.right
            && rc.bottom > m.rect.top
            && rc.top < m.rect.bottom
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mon(work: RECT) -> geom::Monitor {
        geom::Monitor {
            rect: RECT {
                left: 0,
                top: 0,
                right: 1920,
                bottom: 1080,
            },
            work,
            scale: 100,
            primary: true,
        }
    }

    /// Dock 模式下没勾「置顶」时不该进置顶带 —— 以前 `reassert` 无条件
    /// `HWND_TOPMOST`，被系统藏过一次（切虚拟桌面 / Win+D / 锁屏恢复）
    /// 就永久置顶，盖住所有窗口。
    #[test]
    fn dock模式没勾置顶不进置顶带() {
        assert!(!need_topmost(false, false));
        assert!(need_topmost(false, true));
        assert!(need_topmost(true, false));
        assert!(need_topmost(true, true));
    }

    /// 四条边都能停靠：贴着哪条边就返回哪条
    #[test]
    fn 四条边都能停靠() {
        let m = mon(RECT {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        });
        let a = m.work;
        // 底：窗口下沿贴屏幕底
        assert_eq!(
            dock_edge(&m, &a, None, 300, 1020, 400, 60),
            Some(geom::Edge::Bottom)
        );
        // 顶：上沿贴屏幕顶
        assert_eq!(
            dock_edge(&m, &a, None, 300, 4, 400, 60),
            Some(geom::Edge::Top)
        );
        // 左：左沿贴屏幕左
        assert_eq!(
            dock_edge(&m, &a, None, 3, 400, 32, 300),
            Some(geom::Edge::Left)
        );
        // 右：右沿贴屏幕右
        assert_eq!(
            dock_edge(&m, &a, None, 1885, 400, 32, 300),
            Some(geom::Edge::Right)
        );
        // 中间：哪条都不贴
        assert_eq!(dock_edge(&m, &a, None, 600, 400, 400, 60), None);
    }

    /// 那条边被别人占了（任务栏在工作区里留了缺口）就不能停靠，
    /// 否则会在同一条边上跟任务栏抢地方
    #[test]
    fn 被占的边不停靠() {
        // 底部任务栏占了 48px：工作区下沿变成 1032
        let m = mon(RECT {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1032,
        });
        let a = m.work;
        assert_eq!(dock_edge(&m, &a, Some(geom::Edge::Bottom), 300, 1020, 400, 60), None);
        // 左边不关它的事，照样能停
        assert_eq!(
            dock_edge(&m, &a, Some(geom::Edge::Bottom), 3, 400, 32, 300),
            Some(geom::Edge::Left)
        );
    }

    /// 竖排的预算按「高」算，横排按「宽」算 —— 竖条里放不下的盒子要能滚动
    fn seg(w: i32, h: i32) -> Seg {
        Seg {
            id: String::new(),
            icon: None,
            x: 0,
            y: 0,
            w,
            h,
            label: String::new(),
        }
    }

    #[test]
    fn 竖排按高度算预算() {
        let segs = [seg(60, 50), seg(60, 50), seg(60, 50)];
        assert_eq!(main_len_of(&segs, true), 150);
        assert_eq!(main_len_of(&segs, false), 180);
        // 120 的预算里竖排放得下 2 个（50+50，第 3 个超了）
        assert_eq!(fit_count(&segs, 0, 120, true), 2);
        // 横排同样的预算能放 2 个（60+60）
        assert_eq!(fit_count(&segs, 0, 120, false), 2);
        assert_eq!(fit_count(&segs, 0, 100, true), 2);
        assert_eq!(fit_count(&segs, 0, 100, false), 1);
    }

    /// 任务栏在左/右时，名字字号必须和底部一模一样。
    ///
    /// 用户实测过：底部（任务栏高 40）12px，左侧（任务栏宽 62）14px，一眼就看出大。
    /// 竖排的「厚度」比横排多一圈内边距，所以两者不能各自乘同一个系数。
    #[test]
    fn 竖排字号和横排一致() {
        for (h, w) in [(40, 62), (40, 44), (48, 70), (60, 82)] {
            let (hi, ht) = icon_and_text(Some(h), 1.0, false, 200);
            let (vi, vt) = icon_and_text(Some(w), 1.0, false, 200);
            assert_eq!(hi, vi, "任务栏高 {h} / 宽 {w}：图标 {hi} vs {vi}");
            assert_eq!(ht, vt, "任务栏高 {h} / 宽 {w}：字号 {ht}px vs {vt}px");
        }
    }

    /// 竖排名字必须**看起来**居中：量宽比墨迹宽，按量宽居中会偏左
    ///
    /// 用户截图实测：38px 宽的 Dock 条里，「系统」墨迹落在 2..28，左边 2px、右边 9px。
    #[test]
    fn 竖排名字按墨迹居中() {
        for px in [12, 14] {
            let txt = crate::render::bar_text("系统", px).expect("GDI 能画出中文");
            // 前提：量宽确实比墨迹宽（否则这条测试就没意义了）
            assert!(txt.w > txt.ink_w(), "px={px}: 量宽 {} 应当大于墨迹 {}", txt.w, txt.ink_w());
            for w in [px * 2 + 2, 38, 61] {
                let x = label_x_centered(0, w, &txt);
                let ink_center = x + txt.ink_l + txt.ink_w() / 2;
                assert!(
                    (ink_center - w / 2).abs() <= 1,
                    "px={px} 宽 {w}: 墨迹中心 {ink_center} 应当压在 {0}",
                    w / 2
                );
                // 墨迹不许被两边裁掉
                assert!(x + txt.ink_l >= 0, "px={px} 宽 {w}: 左边裁了");
                assert!(x + txt.ink_r < w, "px={px} 宽 {w}: 右边裁了");
            }
        }
    }

    /// Dock 模式四边都按滑块给的**像素**走图标大小，字号保持不变（用户只要求放大图标）
    #[test]
    fn dock图标按像素定大小四边一致() {
        let (icon0, text0) = icon_and_text(None, 1.0, false, 200);
        assert_eq!(icon0, 26);
        assert_eq!(text0, 12);
        // Dock 模式贴左/右（竖排）和贴屏幕底部（横排）都按滑块给的像素走，
        // 不再按基准倍数算
        for px in [crate::config::DOCK_ICON_MIN, 24, 40, crate::config::DOCK_ICON_MAX] {
            let (i, t) = icon_and_text(None, 1.0, true, px);
            assert_eq!(i, px as i32, "px={px}");
            assert_eq!(t, text0, "字号不跟着图标变");
        }
        // 高 DPI 屏上也还是这个像素数：用户是按像素调的，不该再乘一次屏缩放
        assert_eq!(icon_and_text(None, 1.5, true, 40).0, 40);
        // 任务栏模式（横排、竖排、有无任务栏厚度）不受影响
        assert_eq!(icon_and_text(None, 1.0, false, 40).0, icon0);
        assert_eq!(icon_and_text(Some(40), 1.0, false, 40).0, 26);
        assert_eq!(icon_and_text(Some(40), 1.0, false, 40).0, 26);
    }

    /// 只有盖满整块显示器的窗口才算全屏；最大化窗口只盖工作区，不算
    #[test]
    fn 全屏窗口盖满整块屏才算全屏() {
        let mon = RECT { left: 0, top: 0, right: 1920, bottom: 1080 };
        // 整块覆盖 = 全屏（网页视频全屏/游戏）
        let full = RECT { left: 0, top: 0, right: 1920, bottom: 1080 };
        assert!(rect_covers_monitor(&full, &mon, 2));
        // 无边框全屏差 1px 也算
        let off1 = RECT { left: -1, top: -1, right: 1921, bottom: 1081 };
        assert!(rect_covers_monitor(&off1, &mon, 2));
        // 普通最大化只占工作区（底部任务栏 48px），不算全屏
        let maxi = RECT { left: 0, top: 0, right: 1920, bottom: 1032 };
        assert!(!rect_covers_monitor(&maxi, &mon, 2));
        // 任务栏在顶部时，最大化窗口上沿从 48 开始 → 不算全屏
        let maxi_top = RECT { left: 0, top: 48, right: 1920, bottom: 1080 };
        assert!(!rect_covers_monitor(&maxi_top, &mon, 2));
        // 副屏位置非零：只认自己那块屏
        let mon2 = RECT { left: 1920, top: 0, right: 3840, bottom: 1080 };
        let full2 = RECT { left: 1920, top: 0, right: 3840, bottom: 1080 };
        assert!(rect_covers_monitor(&full2, &mon2, 2));
        assert!(!rect_covers_monitor(&full, &mon2, 2));
    }
}
