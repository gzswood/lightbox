//! 弹出面板：点长条上的分段，弹出这个收纳盒里的图标网格。
//!
//! 也是一个顶层分层窗口（逐像素透明 + 圆角）。面板不激活（WS_EX_NOACTIVATE），
//! 所以点它不会把当前窗口切走；「点面板外面关闭」用一个低级鼠标钩子实现 ——
//! 钩子只观察不拦截，点击照样穿透到下面的窗口。
//!
//! 面板里的三种手势（和旧版一致）：
//! - **单击**：打开图标
//! - **Ctrl + 单击**：多选；**空白处框选**：批量选
//! - **拖动**：在面板里挪动 = 重新排序；拖出面板 = 把这批图标拖回桌面

use std::sync::atomic::{AtomicBool, AtomicI32, AtomicIsize, AtomicU32, Ordering};
use std::sync::mpsc::{self, SyncSender};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Ole::{DROPEFFECT_MOVE, IDropTarget};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, ReleaseCapture, SetCapture, VK_A, VK_CONTROL, VK_ESCAPE,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetCursorPos,
    GetMessageW, LoadCursorW, PeekMessageW, PostMessageW, PostThreadMessageW, RegisterClassW,
    SetWindowsHookExW, SetWindowPos, ShowWindow, TranslateMessage, UnhookWindowsHookEx,
    HC_ACTION, HHOOK, HTCLIENT, IDC_ARROW, IDC_HAND, KBDLLHOOKSTRUCT, MA_NOACTIVATE,
    MSLLHOOKSTRUCT, MSG, PM_NOREMOVE, SW_HIDE, SW_SHOW, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE,
    SWP_NOZORDER, SWP_SHOWWINDOW, WH_KEYBOARD_LL, WH_MOUSE_LL, WM_DESTROY, WM_KEYDOWN,
    WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEACTIVATE, WM_MOUSEMOVE, WM_NCCALCSIZE,
    WM_NCHITTEST, WM_RBUTTONUP, WM_SYSKEYDOWN, WS_EX_LAYERED, WS_EX_NOACTIVATE,
    WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP, WNDCLASSW, HWND_NOTOPMOST, HWND_TOPMOST,
};

use crate::app::app;
use crate::config::{self, Item};
use crate::geom;
use crate::log;
use crate::render::{Canvas, IconBmp};
use crate::util::wide;

const CLASS_NAME: &str = "LightBoxPanel";

/// 面板收到「用户点了外面」的通知
const WM_CLICK_OUTSIDE: u32 = 0x8100;
/// 后台图标补载完成：把新到的图标补进当前面板并重画
const WM_APP_ICONS: u32 = 0x8000 + 3;
/// 钩子线程代按键：关面板 / 全选（钩子线程不直接碰窗口和状态）
const WM_APP_CLOSE: u32 = 0x8000 + 4;
const WM_APP_SELECT_ALL: u32 = 0x8000 + 5;
/// 发消息给钩子线程的私有消息
const WM_APP_HOOK_CMD: u32 = 0x8F01;

/// 钩子线程使用的面板几何快照（原子量，钩子回调不做任何加锁读取）。
/// 钩子必须留在独立线程的 message loop 上：如果和 UI 线程共用一个线程，
/// 每次状态栏悬停重绘都会把系统下发的低级鼠标钩子回调卡住，
/// 指针就会出现「卡一下、跳帧」。
static PANEL_HWND: AtomicIsize = AtomicIsize::new(0);
static PANEL_X: AtomicI32 = AtomicI32::new(0);
static PANEL_Y: AtomicI32 = AtomicI32::new(0);
static PANEL_W: AtomicI32 = AtomicI32::new(0);
static PANEL_H: AtomicI32 = AtomicI32::new(0);

fn publish_panel_rect(hwnd: Option<HWND>, x: i32, y: i32, w: i32, h: i32) {
    PANEL_HWND.store(hwnd.map_or(0, |h| h.0 as isize), Ordering::Release);
    PANEL_X.store(x, Ordering::Relaxed);
    PANEL_Y.store(y, Ordering::Relaxed);
    PANEL_W.store(w, Ordering::Relaxed);
    PANEL_H.store(h, Ordering::Relaxed);
}

/// 面板自己发起的拖出（拖回桌面）正在进行。
/// 这期间用户是在面板外松手的，不能当成「点了面板外面」。
static OUT_DRAG: AtomicBool = AtomicBool::new(false);

/// 悬停触发模式（菜单栏式的切盒）：
/// 点开某个盒子后面板开着，这时鼠标悬停到长条上别的分段就直接展开那个盒子。
/// 面板一关（点外部 / ESC / 再点同一个盒子 / 启动图标 / ✕）就退出，回到
/// 「必须点击才展开」的状态。由 `open` / `close` 维护，和面板是否开着同生命周期。
static HOVER_MODE: AtomicBool = AtomicBool::new(false);

/// 悬停触发模式开着吗（面板开着时由长条调用）
pub fn hover_mode() -> bool {
    HOVER_MODE.load(Ordering::Relaxed)
}

/// 面板里正在拖动（排序 / 拖出）——悬停切盒先让路，别在半路换面板
pub fn drag_active() -> bool {
    state().lock().unwrap().drag_mode != DragMode::Idle
}

// —— 尺寸（设计单位 = 96 DPI 下的逻辑像素，实际按显示器缩放）——
//
// 尺寸照着**原版（带 WebView2 那版）的样式**来：图标 36、名字 12px、
// 一列 100、一格 84、格缝 4、标题栏 46。用户拿原版截图逐个量过，
// 这样换成原生版之后两边看着一样。
/// 网格四周留白
const D_PAD: f32 = 10.0;
/// 一列的宽（图标在这条里居中）
const D_CELL_W: f32 = 100.0;
/// 一格（图标 + 名字）的高
const D_CELL_H: f32 = 84.0;
/// 格与格之间的缝
const D_GAP: f32 = 4.0;
/// 图标边长
const D_ICON: f32 = 36.0;
/// 图标名的字号
const D_LABEL: f32 = 12.0;
/// 图标名的行距：旧版 CSS 是 `line-height: 1.25`，12px × 1.25 = 15px。
/// 名字最多折两行（旧版 `-webkit-line-clamp: 2`），第二行超出就用省略号收掉。
const D_LABEL_LINE: f32 = 15.0;
/// 一行放几个图标
const MAX_COLS: usize = 4;
/// 图标太多、面板放不下时允许加宽到几列
const MAX_COLS_WIDE: usize = 8;
/// 网格下面留的一条空白带。框选（拉框选一批图标）得从这块空白起手 ——
/// 旧版面板的网格是 `align-content: start`，最后一行下面天然有空地。
const D_GUTTER: f32 = 30.0;
/// 面板头部的高度：盒子名 + 图标个数 + 「⋯」+「✕」
const D_HEAD_H: f32 = 46.0;
/// 头部下面的分隔线
const D_HEAD_LINE: f32 = 1.0;
/// 头部按钮（⋯ / ✕）的边长
const D_HEAD_BTN: f32 = 28.0;
/// 头部左右留白（左边比网格多 4，标题才不顶格）
const D_HEAD_PAD_L: f32 = 14.0;
/// 两个头部按钮之间的缝
const D_HEAD_BTN_GAP: f32 = 8.0;
/// 头部「更新」小牌的宽（设计单位）。两个字 + 左右各约 13 的留白
const D_UPD_BTN_W: f32 = 46.0;
/// 格子里图标上面的留白
const D_CELL_PAD: f32 = 6.0;
/// 图标和名字之间的缝
const D_CELL_GAP: f32 = 5.0;
/// 面板和长条（任务栏上沿）之间的间隙：别贴着，显得挤
const D_BAR_GAP: f32 = 6.0;
/// 面板圆角（设计单位）。旧版 WebView2 的 `PANEL_RADIUS` 就是这个值 —— 形状照抄，
/// 换成原生版之后圆角才不会看着「比原来方」。
const D_PANEL_RADIUS: f32 = 20.0;

/// 指针移动超过这么多像素才算「拖动」
const DRAG_THRESHOLD: i32 = 6;
/// 指针跑出面板这么多像素就算「拖到桌面」
const OUT_MARGIN: i32 = 14;
/// 选中高亮的颜色
const SEL_COLOR: (u8, u8, u8) = (86, 148, 255);

/// 当前弹出窗口的缩放系数（乘 100 存成整数，用原子量存，省得每次都去问显示器）
static SCALE_100: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(100);

/// 记下这次的缩放系数（面板打开时按长条所在显示器算）
fn set_scale(s: f32) {
    let v = (s.clamp(0.75, 3.0) * 100.0).round() as u32;
    SCALE_100.store(v, std::sync::atomic::Ordering::Relaxed);
}

/// 当前缩放系数
fn scale() -> f32 {
    SCALE_100.load(std::sync::atomic::Ordering::Relaxed) as f32 / 100.0
}

/// 设计单位 → 物理像素
fn px(v: f32) -> i32 {
    (v * scale()).round() as i32
}

/// 面板四周留白
fn pad() -> i32 {
    px(D_PAD)
}
/// 一个格子的宽
fn cell_w() -> i32 {
    px(D_CELL_W)
}
/// 格与格之间的缝
fn gap() -> i32 {
    px(D_GAP)
}
/// 一个格子的高
fn cell_h() -> i32 {
    px(D_CELL_H)
}
/// 图标边长
fn icon_size() -> i32 {
    px(D_ICON)
}
/// 图标名的字号
fn label_px() -> i32 {
    px(D_LABEL)
}
/// 网格下面那条空白带
fn gutter() -> i32 {
    px(D_GUTTER)
}
/// 头部高度
fn head_h() -> i32 {
    px(D_HEAD_H)
}
/// 头部按钮边长
fn head_btn() -> i32 {
    px(D_HEAD_BTN)
}
/// 网格从 y=多少开始（头部下面：分隔线 + 网格留白）
fn grid_top() -> i32 {
    head_h() + px(D_HEAD_LINE) + pad()
}

/// 拖动到了哪一步
#[derive(Clone, Copy, PartialEq)]
enum DragMode {
    /// 还没超过阈值
    Idle,
    /// 在面板里挪动（重新排序）
    Reflow,
    /// 已经拖出去了（交给 OLE）
    Out,
}

/// 头部可点的三个区域
#[derive(Clone, Copy, PartialEq, Debug)]
enum HeadHit {
    /// 盒子名（点了改名）
    Title,
    /// 「⋯」：更多菜单
    More,
    /// 「✕」：关掉面板
    Close,
    /// 「更新」：点了直接开始后台更新（只在后台检查到新版本时出现）
    Update,
}

/// 右侧两个方按钮（更多 / 关闭）。
/// 单独抽出来：「更新」小牌要挨着「⋯」排，但不能反过来调 head_hits。
fn right_buttons(w: i32) -> (RECT, RECT) {
    let btn_y = (head_h() - head_btn()) / 2;
    let close = RECT {
        left: w - pad() - head_btn(),
        top: btn_y,
        right: w - pad(),
        bottom: btn_y + head_btn(),
    };
    let more = RECT {
        left: close.left - px(D_HEAD_BTN_GAP) - head_btn(),
        top: btn_y,
        right: close.left - px(D_HEAD_BTN_GAP),
        bottom: btn_y + head_btn(),
    };
    (more, close)
}

/// 「更新」小牌：紧挨「⋯」左边。没有新版本时它不存在，
/// 标题也就不用给它让位置。
fn update_hit(w: i32) -> Option<RECT> {
    if !crate::updater::has_update() {
        return None;
    }
    let (more, _) = right_buttons(w);
    let bw = px(D_UPD_BTN_W);
    Some(RECT {
        left: more.left - px(D_HEAD_BTN_GAP) - bw,
        top: more.top,
        right: more.left - px(D_HEAD_BTN_GAP),
        bottom: more.bottom,
    })
}

/// 头部可点区域（相对面板左上角）：标题、更多、关闭
fn head_hits(w: i32) -> (RECT, RECT, RECT) {
    let (more, close) = right_buttons(w);
    // 有更新时把标题的可用宽度让出小牌，长盒子名不会压到按钮上
    let reserve = update_hit(w)
        .map(|u| u.right - u.left + px(D_HEAD_BTN_GAP))
        .unwrap_or(0);
    let title = RECT {
        left: px(D_HEAD_PAD_L),
        top: 0,
        right: more.left - 8 - reserve,
        bottom: head_h(),
    };
    (title, more, close)
}

/// 点在头部的哪个区域
fn head_hit_at(x: i32, y: i32, w: i32, title_w: i32) -> Option<HeadHit> {
    let (_, more, close) = head_hits(w);
    let title = title_text_rect(w, title_w);
    let inside = |r: &RECT| x >= r.left && x < r.right && y >= r.top && y < r.bottom;
    if inside(&close) {
        Some(HeadHit::Close)
    } else if inside(&more) {
        Some(HeadHit::More)
    } else if update_hit(w).map_or(false, |r| inside(&r)) {
        Some(HeadHit::Update)
    } else if inside(&title) {
        Some(HeadHit::Title)
    } else {
        None
    }
}

/// 盒子名文字那块（只有点到名字本身才算「点标题」）
///
/// 头部还有「⋯」「✕」和一大片空白，它们都不能触发改名 ——
/// 用户点空白就改名太容易误触了。
fn title_text_rect(w: i32, title_w: i32) -> RECT {
    let (title, more, _) = head_hits(w);
    RECT {
        left: title.left,
        top: title.top,
        right: (title.left + title_w.max(0)).min(more.left - 8),
        bottom: title.bottom,
    }
}

/// 排序预览的状态
#[derive(Clone)]
struct Sort {
    /// 落点下标。已经扣掉了被拖走的图标，所以是「剩下的图标」里的序号
    to: usize,
    /// 指针相对被拖图标原位的偏移
    dx: i32,
    dy: i32,
}

/// 面板的静态图层缓存。
///
/// 拆成两层：
/// - `base`：圆角底板（毛玻璃底图 + 底色 + 分隔线 + 防撞色描边），完全不透明；
/// - `content`：透明的预乘内容层（标题、个数牌、图标与全部文字）。
///
/// 悬停换格时只改哪一格被高亮，不需要重画底板、重缩毛玻璃、重建文字位图：
/// 拷一份 base → 画两块高亮 → 叠一次 content 就能推屏。这样鼠标划过一排图标
/// 时每帧耗时从十几毫秒降到 1~2 毫秒，界面不再发涩跳帧。
struct Layers {
    key: String,
    base: Canvas,
    content: Canvas,
    text_bg: (u8, u8, u8),
}

struct PanelState {
    hwnd: Option<HWND>,
    box_id: String,
    items: Vec<Item>,
    /// 网格列数
    cols: usize,
    /// 网格行数
    rows: usize,
    /// 打开面板时长条所在的屏幕矩形（图标增减后要重新排版）
    bar_rect: RECT,
    /// 打开面板那个分段在长条里的矩形（面板要对准它，从它旁边展开）
    seg_rect: RECT,
    /// 长条当时贴着哪条屏幕边（决定面板往哪个方向弹）
    edge: Option<crate::geom::Edge>,
    origin: POINT,
    win_w: i32,
    win_h: i32,
    hover: Option<usize>,
    /// 指针停在头部的哪个按钮上
    head_hover: Option<HeadHit>,
    /// 盒子名文字的宽度（像素）：改名热区只包住这几个字
    title_w: i32,
    /// 按下左键时压在头部哪个按钮上
    head_press: Option<HeadHit>,
    /// 按下左键时压在第几个图标上
    press_idx: Option<usize>,
    /// 按下时的位置（用来判断是不是拖动）
    press_xy: POINT,
    /// 按下时 Ctrl 是不是按着
    ctrl_at_press: bool,
    drag_mode: DragMode,
    /// 这次拖动带走的图标下标
    batch: Vec<usize>,
    /// 排序预览
    sort: Option<Sort>,
    /// 框选矩形
    marquee: Option<RECT>,
    /// 选中的图标下标
    sel: Vec<usize>,
    /// 面板作为拖放目标
    drop_target: Option<IDropTarget>,
    /// 毛玻璃底图（屏幕快照，糊过的）
    backdrop: Option<IconBmp>,
    /// 按当前显示尺寸预先缩好的图标（和 `items` 一一对应）。
    /// 以前每次重绘都在 `draw_cell` 里现做面积平均缩放，悬停/切换时整块面板
    /// 要反复缩放 15~21 个图标，容易发涩；缓存后只在开面板或尺寸变化时算一次。
    scaled_icons: Vec<Option<IconBmp>>,
    /// `scaled_icons` 对应的目标边长（0 = 还没算/需重算）
    scaled_size: i32,
    /// 静态图层缓存（内容没变时跨帧复用）
    layers: Option<Layers>,
}

static PANEL: OnceLock<Mutex<PanelState>> = OnceLock::new();

// 状态只在主线程里读写，HWND 只是句柄。
unsafe impl Send for PanelState {}

fn state() -> &'static Mutex<PanelState> {
    PANEL.get_or_init(|| {
        Mutex::new(PanelState {
            hwnd: None,
            box_id: String::new(),
            items: Vec::new(),
            cols: 1,
            rows: 1,
            bar_rect: RECT::default(),
            seg_rect: RECT::default(),
            edge: None,
            origin: POINT::default(),
            win_w: 0,
            win_h: 0,
            hover: None,
            head_hover: None,
            title_w: 0,
            head_press: None,
            press_idx: None,
            press_xy: POINT::default(),
            ctrl_at_press: false,
            drag_mode: DragMode::Idle,
            batch: Vec::new(),
            sort: None,
            marquee: None,
            sel: Vec::new(),
            drop_target: None,
            backdrop: None,
            scaled_icons: Vec::new(),
            scaled_size: 0,
            layers: None,
        })
    })
}

fn x_of(lp: LPARAM) -> i32 {
    (lp.0 & 0xffff) as i16 as i32
}

fn y_of(lp: LPARAM) -> i32 {
    ((lp.0 >> 16) & 0xffff) as i16 as i32
}

/// 第几个格子的左上角
fn cell_origin(idx: usize, cols: usize) -> (i32, i32) {
    let col = idx % cols.max(1);
    let row = idx / cols.max(1);
    (
        pad() + col as i32 * (cell_w() + gap()),
        grid_top() + row as i32 * (cell_h() + gap()),
    )
}

/// 某个图标的**名字那一行**在屏幕上的位置（图标名改名的输入框就摆这儿）。
///
/// 只取名字占的那一行：左右各留 4px（格子左右各 4px 的空白），高度就是一行
/// 名字的行高。改名窗按这个矩形的中心定位，输入框正好落在图标下面、名字的位置上，
/// 和 Windows 桌面上重命名图标的样子一致。
pub fn item_label_rect(file: &str) -> Option<RECT> {
    let s = state().lock().unwrap();
    let (i, _) = s.items.iter().enumerate().find(|(_, it)| it.file == file)?;
    let (cx, cy) = cell_origin(i, s.cols);
    let inset = px(4.0);
    let top = cy + px(D_CELL_PAD) + icon_size() + px(D_CELL_GAP);
    Some(RECT {
        left: s.origin.x + cx + inset,
        top: s.origin.y + top,
        right: s.origin.x + cx + cell_w() - inset,
        bottom: s.origin.y + top + px(D_LABEL_LINE),
    })
}

/// 点到了第几个图标
fn item_at(x: i32, y: i32) -> Option<usize> {
    let s = state().lock().unwrap();
    if x < pad() || y < grid_top() {
        return None;
    }
    // 网格下面那条空白带不是图标 —— 在那儿按下是「框选」
    if y >= grid_top() + s.rows as i32 * (cell_h() + gap()) {
        return None;
    }
    let col = (x - pad()) / (cell_w() + gap());
    let row = (y - grid_top()) / (cell_h() + gap());
    if col >= s.cols as i32 {
        return None;
    }
    let idx = row as usize * s.cols + col as usize;
    if idx < s.items.len() {
        Some(idx)
    } else {
        None
    }
}

/// 指针位置对应的格子下标（越界就夹到最后一个）
fn index_at(x: i32, y: i32, n: usize, cols: usize) -> usize {
    if n == 0 {
        return 0;
    }
    let cols = cols.max(1) as i32;
    let col = ((x - pad()) / (cell_w() + gap())).clamp(0, cols - 1);
    let row = ((y - grid_top()) / (cell_h() + gap())).max(0);
    let idx = row as usize * cols as usize + col as usize;
    idx.min(n - 1)
}

/// 落点下标。单选时用原表序号 —— 和旧版一致，图标正好落在指针指着的那一格。
/// 多选时换成「抽掉被拖图标之后」的序号，不然整批会整体差一格。
fn drop_at(x: i32, y: i32, n: usize, cols: usize, batch: &[usize]) -> usize {
    let full = index_at(x, y, n, cols);
    if batch.len() <= 1 {
        return full;
    }
    let before = batch.iter().filter(|&&b| b < full).count();
    full.saturating_sub(before)
}

/// 按图标数算列数、行数和面板大小。
/// 行数太多、塞不进工作区时就加宽（宁可宽一点也别让面板高到出屏）。
fn grid_size(n: usize, avail_h: i32) -> (usize, usize, i32, i32) {
    // 宽度一律按一排 4 格算 —— 空盒子、只有一两个图标时也不缩窄，
    // 否则面板会随图标数忽宽忽窄，看着像抽风。高度仍随行数自适应。
    let mut cols = MAX_COLS;
    let mut rows = if n == 0 { 1 } else { n.div_ceil(cols) };
    // 面板总高 = 头部 + 分隔线 + 网格 + 网格下面的空白带 + 底边留白
    let height = |rows: usize| {
        grid_top() + rows as i32 * cell_h() + (rows as i32 - 1).max(0) * gap() + gutter() + pad()
    };
    while height(rows) > avail_h && cols < MAX_COLS_WIDE {
        cols += 1;
        rows = n.div_ceil(cols);
    }
    let w = pad() * 2 + cols as i32 * cell_w() + (cols as i32 - 1).max(0) * gap();
    let h = height(rows);
    (cols, rows, w, h)
}

/// 面板摆哪：水平对准分段中心；垂直优先在长条**正上方**，留一个小间隙，
/// 上面放不下才翻到下方，两边都不许盖住长条本身。
/// 面板该摆在哪儿：贴着长条、对准被点的那个分段。
///
/// - 长条在底部 / 浮在桌面：优先摆在长条**上面**（下面是任务栏），放不下再放下边；
/// - 长条在顶部：摆在下边；
/// - 长条在左侧 / 右侧（竖条）：从侧面弹出去，纵向对准那个分段。
fn place(
    seg: &RECT,
    bar: &RECT,
    win_w: i32,
    win_h: i32,
    work: &RECT,
    edge: Option<crate::geom::Edge>,
) -> (i32, i32) {
    use crate::geom::Edge;
    let g = px(D_BAR_GAP);
    let seg_cy = bar.top + seg.top + seg.bottom / 2;
    let seg_cx = bar.left + seg.left + seg.right / 2;
    let clamp_y = |y: i32| y.clamp(work.top, (work.bottom - win_h).max(work.top));
    let clamp_x = |x: i32| x.clamp(work.left, (work.right - win_w).max(work.left));

    match edge {
        Some(Edge::Left) => (clamp_x(bar.right + g), clamp_y(seg_cy - win_h / 2)),
        Some(Edge::Right) => (clamp_x(bar.left - g - win_w), clamp_y(seg_cy - win_h / 2)),
        Some(Edge::Top) => (
            clamp_x(seg_cx - win_w / 2),
            clamp_y(bar.bottom + g),
        ),
        // 底部 / 浮在桌面：上面的老逻辑（上面优先，其次下面）
        _ => {
            let mut x = clamp_x(seg_cx - win_w / 2);
            let above = bar.top - g - win_h;
            let below = bar.bottom + g;
            let mut y = if above >= work.top {
                above
            } else if below + win_h <= work.bottom {
                below
            } else {
                (work.bottom - win_h).max(work.top)
            };
            if y + win_h > work.bottom {
                y = (work.bottom - win_h).max(work.top);
            }
            x = x.max(work.left);
            (x, y)
        }
    }
}

/// Ctrl 键按着吗（`GetAsyncKeyState` 跨线程也可靠，钩子线程和 UI 线程共用）
fn ctrl_down() -> bool {
    unsafe { (GetAsyncKeyState(VK_CONTROL.0 as i32) as u16 & 0x8000) != 0 }
}

/// 这次拖动要带走的图标：多选状态里拖其中一个 = 整批
fn batch_for(s: &PanelState, from: usize) -> Vec<usize> {
    if s.sel.len() > 1 && s.sel.contains(&from) {
        s.sel.clone()
    } else {
        vec![from]
    }
}

/// 把 `batch` 挪到第 `to` 个位置
fn apply_reorder(items: &mut Vec<Item>, batch: &[usize], to: usize) {
    if batch.is_empty() {
        return;
    }
    let moved: Vec<Item> = batch
        .iter()
        .filter_map(|&i| items.get(i).cloned())
        .collect();
    if moved.is_empty() {
        return;
    }
    let mut rest: Vec<Item> = items
        .iter()
        .enumerate()
        .filter(|(i, _)| !batch.contains(i))
        .map(|(_, it)| it.clone())
        .collect();
    let at = to.min(rest.len());
    rest.splice(at..at, moved);
    *items = rest;
}

/// 框选矩形盖住了哪些图标
fn items_in_rect(items: &[Item], cols: usize, r: &RECT) -> Vec<usize> {
    let mut out = Vec::new();
    for i in 0..items.len() {
        let (cx, cy) = cell_origin(i, cols);
        let cell = RECT {
            left: cx,
            top: cy,
            right: cx + cell_w(),
            bottom: cy + cell_h(),
        };
        if cell.left < r.right && cell.right > r.left && cell.top < r.bottom && cell.bottom > r.top {
            out.push(i);
        }
    }
    out
}

/// 低级鼠标钩子（跑在独立钩子线程上）：面板开着的时候盯着左键，在面板外松手就通知关闭。
///
/// 判定用「松手」而不是「按下」：从桌面往面板里拖图标时，按下发生在桌面
/// （面板外），如果按下就关，面板会在拖到一半时消失，放下就落空了。
/// 改成松手判定后，落在面板里的松手不会关面板，OLE 放下才能正常生效。
///
/// 这个回调**不能**留在 UI 线程：低级钩子由系统串行回调，UI 线程在 WM_MOUSEMOVE
/// 里重绘慢一点，整个系统的鼠标输入就得排队等它，表现为指针卡顿跳帧。
/// 这里只读原子量和 `is_open_fast`，不碰面板/设置/改名/对话框的互斥锁。
unsafe extern "system" fn mouse_hook(code: i32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 && (wp.0 as u32) == WM_LBUTTONUP {
        // 自己发起的拖出（面板 → 桌面）松手在面板外，不算「点了外面」
        if OUT_DRAG.load(Ordering::Relaxed) {
            return CallNextHookEx(None, code, wp, lp);
        }
        // 菜单开着的时候，菜单上的点击不算「点了外面」
        if crate::menu::is_open() {
            return CallNextHookEx(None, code, wp, lp);
        }
        // 系统弹窗（确认框 / 提示框）开着的时候也不算：它们是**面板的附属窗口**，
        // 点「确定」那一下若被当成「点了面板外面」，面板会被销毁，
        // 挂在它下面的 MessageBox 跟着没了，`MessageBoxW` 返回的不是 IDOK —— 
        // 调用方看到的就是「确认了但什么也没发生」。
        if crate::dialog::is_open() {
            return CallNextHookEx(None, code, wp, lp);
        }
        // 改名窗开着的时候，键盘和鼠标都归它 —— 点输入框不算「点了外面」
        if crate::rename::is_open_fast() {
            return CallNextHookEx(None, code, wp, lp);
        }
        let ms = &*(lp.0 as *const MSLLHOOKSTRUCT);
        let h = PANEL_HWND.load(Ordering::Acquire);
        if h != 0 {
            let left = PANEL_X.load(Ordering::Relaxed);
            let top = PANEL_Y.load(Ordering::Relaxed);
            let w = PANEL_W.load(Ordering::Relaxed);
            let hh = PANEL_H.load(Ordering::Relaxed);
            let p = ms.pt;
            let inside = p.x >= left && p.x < left + w && p.y >= top && p.y < top + hh;
            // 点在长条上也不算「点了外面」—— 长条自己会处理（切盒子 / 收起面板）
            let on_bar = crate::bar::contains_screen(p.x, p.y);
            if !inside && !on_bar {
                let _ = PostMessageW(
                    Some(HWND(h as *mut core::ffi::c_void)),
                    WM_CLICK_OUTSIDE,
                    WPARAM(0),
                    LPARAM(0),
                );
            }
        }
    }
    CallNextHookEx(None, code, wp, lp)
}

/// 鼠标指针是不是停在面板上（只读原子几何，钩子线程也能调）
fn cursor_in_panel() -> bool {
    let mut pt = POINT::default();
    unsafe {
        let _ = GetCursorPos(&mut pt);
    }
    let w = PANEL_W.load(Ordering::Relaxed);
    let h = PANEL_H.load(Ordering::Relaxed);
    if w <= 0 || h <= 0 {
        return false;
    }
    let x = PANEL_X.load(Ordering::Relaxed);
    let y = PANEL_Y.load(Ordering::Relaxed);
    pt.x >= x && pt.x < x + w && pt.y >= y && pt.y < y + h
}

/// 选中全部图标
fn select_all() {
    let hwnd = {
        let mut s = state().lock().unwrap();
        s.sel = (0..s.items.len()).collect();
        s.hwnd
    };
    if let Some(h) = hwnd {
        repaint(h);
    }
}

/// 低级键盘钩子（同样跑在钩子线程上）：接 Ctrl+A（全选）和 Esc（关面板）。
///
/// 面板是 WS_EX_NOACTIVATE 的，永远拿不到键盘焦点，WM_KEYDOWN 里收不到这些键
/// （旧版是 WebView，窗口有焦点才收得到）。改用全局钩子。
///
/// ESC 不要求鼠标停在面板上：点长条展开盒子时鼠标还在长条上，以前那个
/// `cursor_in_panel` 判断让 ESC 看起来完全没反应。只要面板开着，按 ESC
/// 就把面板收起（同时退出悬停触发模式）。改名窗 / 系统弹窗 / 菜单 / 设置页开着时
/// 键盘归它们处理，这里放行。
///
/// 钩子线程里不直接关窗/改状态，只 PostMessage 给面板窗口由 UI 线程处理。
unsafe extern "system" fn keyboard_hook(code: i32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 && (wp.0 as u32) == WM_KEYDOWN {
        // 改名窗开着的时候键盘归它：Esc 是「撤销改名」，不是「关面板」
        // 系统弹窗 / 菜单 / 设置页开着同理（Esc 是取消它们的）
        if crate::rename::is_open_fast()
            || crate::dialog::is_open()
            || crate::menu::is_open()
            || crate::settings::is_open_fast()
        {
            return CallNextHookEx(None, code, wp, lp);
        }
        let h = PANEL_HWND.load(Ordering::Acquire);
        if h == 0 {
            return CallNextHookEx(None, code, wp, lp);
        }
        let hwnd = HWND(h as *mut core::ffi::c_void);
        let ks = &*(lp.0 as *const KBDLLHOOKSTRUCT);
        if ks.vkCode == VK_ESCAPE.0 as u32 {
            // 收掉全部盒子弹窗（当前只存在一个面板窗口），并随之退出悬停模式
            let _ = PostMessageW(Some(hwnd), WM_APP_CLOSE, WPARAM(0), LPARAM(0));
            // 吃掉这个键：不然前台程序也会收到，在那边也按一次 ESC
            return LRESULT(1);
        }
        // Ctrl+A 只在鼠标停在面板上时接管 —— 否则用户在别的程序里按 Ctrl+A
        // 会被我们抢走，那比没有这个功能还糟。
        if cursor_in_panel() && ks.vkCode == VK_A.0 as u32 && ctrl_down() {
            let _ = PostMessageW(Some(hwnd), WM_APP_SELECT_ALL, WPARAM(0), LPARAM(0));
            return LRESULT(1);
        }
    }
    CallNextHookEx(None, code, wp, lp)
}

/// 发给钩子线程的命令
enum HookCmd {
    Install(SyncSender<Result<(), String>>),
    Uninstall(SyncSender<()>),
}

static HOOK_CMDS: Mutex<Vec<HookCmd>> = Mutex::new(Vec::new());
static HOOK_TID: AtomicU32 = AtomicU32::new(0);

/// 钩子线程：常驻一个带消息循环的线程，按命令装/卸低级钩子。
fn hook_thread_main(ready: impl FnOnce()) {
    unsafe {
        let mut msg = MSG::default();
        // 先建好线程消息队列，PostThreadMessage 才能投递到本线程
        let _ = PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE);
        HOOK_TID.store(GetCurrentThreadId(), Ordering::Release);
        ready();
        let mut mouse: Option<HHOOK> = None;
        let mut kb: Option<HHOOK> = None;
        loop {
            let r = GetMessageW(&mut msg, None, 0, 0);
            if r.0 <= 0 {
                break;
            }
            if msg.message == WM_APP_HOOK_CMD {
                let cmds: Vec<HookCmd> = {
                    let mut q = HOOK_CMDS.lock().unwrap();
                    q.drain(..).collect()
                };
                for cmd in cmds {
                    match cmd {
                        HookCmd::Install(ack) => {
                            let mut err: Option<String> = None;
                            if mouse.is_none() {
                                match SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_hook), None, 0) {
                                    Ok(h) => mouse = Some(h),
                                    Err(e) => {
                                        if err.is_none() {
                                            err = Some(e.to_string());
                                        }
                                    }
                                }
                            }
                            if kb.is_none() {
                                match SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_hook), None, 0)
                                {
                                    Ok(h) => kb = Some(h),
                                    Err(e) => {
                                        if err.is_none() {
                                            err = Some(e.to_string());
                                        }
                                    }
                                }
                            }
                            let _ = ack.send(match err {
                                Some(e) => Err(e),
                                None => Ok(()),
                            });
                        }
                        HookCmd::Uninstall(ack) => {
                            if let Some(h) = mouse.take() {
                                let _ = UnhookWindowsHookEx(h);
                            }
                            if let Some(h) = kb.take() {
                                let _ = UnhookWindowsHookEx(h);
                            }
                            let _ = ack.send(());
                        }
                    }
                }
            } else {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        if let Some(h) = mouse.take() {
            let _ = UnhookWindowsHookEx(h);
        }
        if let Some(h) = kb.take() {
            let _ = UnhookWindowsHookEx(h);
        }
    }
}

/// 装上鼠标 + 键盘钩子（在钩子线程上执行，等它确认）
fn hooks_install() -> Result<(), String> {
    if HOOK_TID.load(Ordering::Acquire) == 0 {
        let (rtx, rrx) = mpsc::sync_channel::<()>(1);
        std::thread::Builder::new()
            .name("lightbox-panel-hooks".into())
            .spawn(move || {
                hook_thread_main(move || {
                    let _ = rtx.send(());
                })
            })
            .map_err(|e| format!("创建钩子线程失败：{e}"))?;
        rrx.recv_timeout(Duration::from_secs(2))
            .map_err(|_| "钩子线程启动超时".to_string())?;
    }
    let tid = HOOK_TID.load(Ordering::Acquire);
    if tid == 0 {
        return Err("钩子线程未就绪".into());
    }
    let (tx, rx) = mpsc::sync_channel::<Result<(), String>>(1);
    HOOK_CMDS.lock().unwrap().push(HookCmd::Install(tx));
    unsafe {
        let _ = PostThreadMessageW(tid, WM_APP_HOOK_CMD, WPARAM(0), LPARAM(0));
    }
    match rx.recv_timeout(Duration::from_secs(2)) {
        Ok(r) => r,
        Err(_) => Err("钩子线程无响应".into()),
    }
}

/// 卸掉钩子并等钩子线程确认（必须在 DestroyWindow 之前，免得钩子还拿着旧句柄）
fn hooks_uninstall() {
    if HOOK_TID.load(Ordering::Acquire) == 0 {
        return;
    }
    let (tx, rx) = mpsc::sync_channel::<()>(1);
    HOOK_CMDS.lock().unwrap().push(HookCmd::Uninstall(tx));
    unsafe {
        let _ = PostThreadMessageW(
            HOOK_TID.load(Ordering::Acquire),
            WM_APP_HOOK_CMD,
            WPARAM(0),
            LPARAM(0),
        );
    }
    let _ = rx.recv_timeout(Duration::from_secs(2));
}

unsafe extern "system" fn wnd_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_NCCALCSIZE => LRESULT(0),
        WM_NCHITTEST => LRESULT(HTCLIENT as isize),
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        WM_CLICK_OUTSIDE => {
            close();
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            on_mouse_move(hwnd, x_of(lp), y_of(lp));
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            // 给属性框 / 资源管理器让过路的面板，用户回来点它时重新置顶。
            // 注意**不能**在 WM_MOUSEMOVE 里恢复：属性框是别进程的模态窗口，
            // 弹出来后鼠标还停在面板上，一抖就恢复置顶，面板立刻又盖住属性框。
            restore_topmost();
            on_mouse_down(hwnd, x_of(lp), y_of(lp));
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            on_mouse_up(hwnd, x_of(lp), y_of(lp));
            LRESULT(0)
        }
        WM_RBUTTONUP => {
            on_right_click(x_of(lp), y_of(lp));
            LRESULT(0)
        }
        WM_KEYDOWN | WM_SYSKEYDOWN => {
            if wp.0 == 0x1b {
                close();
            }
            LRESULT(0)
        }
        WM_APP_ICONS => {
            refresh_item_icons(hwnd);
            LRESULT(0)
        }
        WM_APP_CLOSE => {
            // 钩子线程转过来的 ESC：由 UI 线程真正关窗
            close();
            LRESULT(0)
        }
        WM_APP_SELECT_ALL => {
            select_all();
            LRESULT(0)
        }
        WM_DESTROY => LRESULT(0),
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

/// 按下左键
fn on_mouse_down(hwnd: HWND, x: i32, y: i32) {
    // 改名窗是独立小窗，而面板是 WS_EX_NOACTIVATE —— 点面板不会让改名窗
    // 收到 WM_ACTIVATE，编辑状态就一直不收。这里主动提交并吞掉这一下：
    // 第一次点击只用来收起编辑，免得顺手误开程序 / 误触菜单。
    // （点改名窗自己不会走到这里；点到别的程序由 WM_ACTIVATE 负责提交。）
    if crate::rename::is_open() {
        // 点的是标题 = 正在改的就是盒子名：把改名窗重新提到最前，编辑状态留着。
        // 面板自己也是 TOPMOST，抢焦点时会把改名窗压到下面 —— 用户看不见输入框，
        // 再点名字就以为「点了没反应」。
        let on_title = {
            let s = state().lock().unwrap();
            head_hit_at(x, y, s.win_w, s.title_w) == Some(HeadHit::Title)
        };
        if on_title && crate::rename::raise() {
            crate::log::info("面板左键：点在标题上，把改名窗重新提到最前");
            return;
        }
        crate::log::info("面板左键：改名窗还开着，这一下只用来提交名字");
        crate::rename::commit();
        return;
    }
    let idx = item_at(x, y);
    let ctrl = ctrl_down();
    {
        let mut s = state().lock().unwrap();
        s.ctrl_at_press = ctrl;
        s.press_xy = POINT { x, y };
        s.drag_mode = DragMode::Idle;
        s.sort = None;
        s.batch.clear();
        // 头部按钮：先记下按在哪个上，松手时还在同一个按钮上才生效
        s.head_press = head_hit_at(x, y, s.win_w, s.title_w);
        if s.head_press.is_some() || y < head_h() {
            // 头部（标题 / 按钮 / 空白）不参与框选
            s.press_idx = None;
            s.marquee = None;
        } else {
            match idx {
                Some(i) => {
                    s.press_idx = Some(i);
                    s.marquee = None;
                }
                None => {
                    // 空白处：框选
                    s.press_idx = None;
                    s.marquee = Some(RECT {
                        left: x,
                        top: y,
                        right: x,
                        bottom: y,
                    });
                }
            }
        }
    }
    unsafe {
        let _ = SetCapture(hwnd);
    }
}

/// 移动：既管悬停高亮，也管拖动（排序 / 拖出）
fn on_mouse_move(hwnd: HWND, x: i32, y: i32) {
    let mut start_out: Option<Vec<usize>> = None;
    let mut dirty = false;
    // item_at 自己也要拿锁，所以必须在下面这个大锁之前算好（锁不可重入）
    let hover_idx = item_at(x, y);
    let (win_w, title_w) = {
        let s = state().lock().unwrap();
        (s.win_w, s.title_w)
    };
    let hover_head = head_hit_at(x, y, win_w, title_w);
    {
        let mut s = state().lock().unwrap();
        // 「指针跑出面板」这个判断必须每次移动都做 —— 旧版 React 也是这么写的。
        // 否则第一次跨过阈值时（指针还在面板里）就切成排序态，之后再也没机会
        // 转成「拖出」，拖回桌面就永远触发不了。
        let outside = x < -OUT_MARGIN
            || y < -OUT_MARGIN
            || x > s.win_w + OUT_MARGIN
            || y > s.win_h + OUT_MARGIN;
        if s.press_idx.is_some() && outside && s.drag_mode != DragMode::Out {
            // 拖出面板 = 拖回桌面
            s.drag_mode = DragMode::Out;
            s.sort = None;
            s.batch = batch_for(&s, s.press_idx.unwrap());
            start_out = Some(s.batch.clone());
            dirty = true;
        } else {
            match s.drag_mode {
                DragMode::Idle => {
                    if let Some(i) = s.press_idx {
                        let dx = x - s.press_xy.x;
                        let dy = y - s.press_xy.y;
                        if dx.abs() > DRAG_THRESHOLD || dy.abs() > DRAG_THRESHOLD {
                            // 还在面板里 = 重新排序
                            s.drag_mode = DragMode::Reflow;
                            s.batch = batch_for(&s, i);
                            let rest = s.items.len().saturating_sub(s.batch.len());
                            let to = drop_at(x, y, s.items.len(), s.cols, &s.batch).min(rest);
                            s.sort = Some(Sort { to, dx, dy });
                            dirty = true;
                        }
                    } else if let Some(m) = s.marquee {
                        s.marquee = Some(RECT {
                            left: m.left.min(x),
                            top: m.top.min(y),
                            right: m.right.max(x),
                            bottom: m.bottom.max(y),
                        });
                        dirty = true;
                    }
                }
                DragMode::Reflow => {
                    let dx = x - s.press_xy.x;
                    let dy = y - s.press_xy.y;
                    let rest = s.items.len().saturating_sub(s.batch.len());
                    let to = drop_at(x, y, s.items.len(), s.cols, &s.batch).min(rest);
                    let changed = match &s.sort {
                        Some(t) => t.to != to || t.dx != dx || t.dy != dy,
                        None => true,
                    };
                    if changed {
                        s.sort = Some(Sort { to, dx, dy });
                        dirty = true;
                    }
                }
                DragMode::Out => {}
            }
        }

        // 悬停高亮（拖动中就不管了）
        if s.drag_mode == DragMode::Idle {
            if s.head_hover != hover_head {
                s.head_hover = hover_head;
                dirty = true;
            }
            if s.hover != hover_idx {
                s.hover = hover_idx;
                dirty = true;
                let on_button = hover_head.is_some();
                unsafe {
                    let _ = windows::Win32::UI::WindowsAndMessaging::SetCursor(
                        LoadCursorW(
                            None,
                            if hover_idx.is_some() || on_button {
                                IDC_HAND
                            } else {
                                IDC_ARROW
                            },
                        )
                        .ok(),
                    );
                }
            }
        }
    }

    if let Some(batch) = start_out {
        begin_drag_out(hwnd, batch);
    }
    if dirty {
        repaint(hwnd);
    }
}

/// 松开左键
fn on_mouse_up(hwnd: HWND, x: i32, y: i32) {
    unsafe {
        let _ = ReleaseCapture();
    }
    // 头部按钮：按下和松手都在同一个按钮上才生效
    let head = {
        let mut s = state().lock().unwrap();
        let pressed = s.head_press.take();
        s.head_hover = None;
        match pressed {
            Some(h) if head_hit_at(x, y, s.win_w, s.title_w) == Some(h) => Some(h),
            _ => None,
        }
    };
    if let Some(h) = head {
        match h {
            HeadHit::Close => {
                close();
                // 窗口已经销毁，不能再重画
                return;
            }
            HeadHit::More => {
                let id = state().lock().unwrap().box_id.clone();
                // 「⋯」上不放粘贴 —— 粘进盒子走空白右键
                crate::menu::panel_header_menu(&id, false);
            }
            // 「更新」：直接开始后台更新（等同于关于页的「立即更新」），
            // 不跳设置页 —— 下载和替换都在后台，完事自己重启
            HeadHit::Update => crate::settings::update_from_badge(),
            HeadHit::Title => {
                // 就地改名：弹一个带真 EDIT 的小窗（分层窗口里放不了输入框，
                // 而且真控件才支持中文输入法）
                let (id, origin, w) = {
                    let s = state().lock().unwrap();
                    (s.box_id.clone(), s.origin, s.win_w)
                };
                let name = {
                    let cfg = app().cfg.lock().unwrap().clone();
                    cfg.boxes
                        .iter()
                        .find(|b| b.id == id)
                        .map(|b| b.name.clone())
                        .unwrap_or_default()
                };
                let (title, _, _) = head_hits(w);
                let at = RECT {
                    left: origin.x + title.left,
                    top: origin.y + title.top,
                    right: origin.x + title.right,
                    bottom: origin.y + title.bottom,
                };
                crate::log::info(&format!(
                    "点标题要改名：win_w={w} title_w={} at=({},{},{},{})",
                    state().lock().unwrap().title_w,
                    at.left,
                    at.top,
                    at.right,
                    at.bottom
                ));
                crate::rename::open(
                    crate::rename::Target::Box(id),
                    &name,
                    at,
                    scale(),
                    hwnd,
                );
            }
        }
        repaint(hwnd);
        return;
    }
    let mut launch: Option<usize> = None;
    let mut persist: Option<(String, Vec<String>)> = None;
    {
        let mut s = state().lock().unwrap();
        match s.drag_mode {
            DragMode::Reflow => {
                if let Some(sort) = s.sort.take() {
                    let batch = s.batch.clone();
                    apply_reorder(&mut s.items, &batch, sort.to);
                    persist = Some((
                        s.box_id.clone(),
                        s.items.iter().map(|it| it.file.clone()).collect(),
                    ));
                    // items 下标变了：缩放图标按下标对应，得跟着作废
                    s.scaled_icons.clear();
                    s.scaled_size = 0;
                }
                s.drag_mode = DragMode::Idle;
                s.press_idx = None;
                s.batch.clear();
            }
            DragMode::Out => {
                s.drag_mode = DragMode::Idle;
                s.press_idx = None;
                s.batch.clear();
            }
            DragMode::Idle => {
                if let Some(m) = s.marquee.take() {
                    let hit = items_in_rect(&s.items, s.cols, &m);
                    if s.ctrl_at_press {
                        for i in hit {
                            if !s.sel.contains(&i) {
                                s.sel.push(i);
                            }
                        }
                    } else {
                        s.sel = hit;
                    }
                } else if let Some(i) = s.press_idx {
                    if s.ctrl_at_press {
                        // Ctrl + 点击：切选中
                        if let Some(p) = s.sel.iter().position(|&x| x == i) {
                            s.sel.remove(p);
                        } else {
                            s.sel.push(i);
                        }
                    } else {
                        s.sel = vec![i];
                        launch = Some(i);
                    }
                }
                s.press_idx = None;
            }
        }
    }
    if let Some((id, files)) = persist {
        let mut g = app().cfg.lock().unwrap();
        config::save_order(&mut g, &id, &files);
    }
    if let Some(i) = launch {
        // 启动成功时面板会被关掉，这时候再往那个窗口上重绘就是往已销毁的句柄上画
        launch_item(i);
        return;
    }
    repaint(hwnd);
}

/// 右键：头部和空白处都出「⋯」那个菜单；图标上对选中集生效
fn on_right_click(x: i32, y: i32) {
    let head_or_blank = y < head_h() || item_at(x, y).is_none();
    if head_or_blank {
        // 空白处（图标网格的空位）和标题栏走同一套动作：排序 / 解散，
        // 免得用户在面板里点右键什么都没有。只有**图标网格的空白处**多一项
        // 「粘贴」—— 空盒子没有图标可右键，不从这儿进就永远粘不进去；
        // 标题栏右键跟「⋯」按钮保持一致，不出粘贴。
        let id = state().lock().unwrap().box_id.clone();
        let blank = y >= head_h() && item_at(x, y).is_none();
        crate::menu::panel_header_menu(&id, blank);
        return;
    }
    let Some(i) = item_at(x, y) else { return };
    let (batch, box_id): (Vec<Item>, String) = {
        let mut s = state().lock().unwrap();
        // 和资源管理器一致：右键点到未选中的图标上 = 只选中它；
        // 点到已选中的图标上 = 保持整个选中集，菜单对整批生效
        let idxs: Vec<usize> = if s.sel.len() > 1 && s.sel.contains(&i) {
            s.sel.clone()
        } else {
            vec![i]
        };
        s.sel = idxs.clone();
        let items: Vec<Item> = idxs.iter().filter_map(|&b| s.items.get(b).cloned()).collect();
        (items, s.box_id.clone())
    };
    if !batch.is_empty() {
        crate::menu::items_menu(&box_id, &batch);
    }
}

/// 打开某个盒子的面板。`seg` 是被点分段在长条里的矩形，`edge` 是长条贴着的
/// 屏幕边 —— 面板以它为中心展开，并优先出现在长条**外侧**（横条朝上、竖条朝侧），
/// 那里放不下才翻到另一边，两边都不许盖住长条本身。
pub fn open(box_id: &str, seg: &RECT, bar: &RECT, edge: Option<crate::geom::Edge>) {
    let t0 = unsafe { windows::Win32::System::SystemInformation::GetTickCount64() };
    let cfg = app().cfg.lock().unwrap().clone();
    let Some(b) = cfg.boxes.iter().find(|b| b.id == box_id) else {
        log::info(&format!("panel::open: 找不到盒子 id={box_id}"));
        return;
    };
    let items = config::list_items(&b.id, &b.order);
    let missing = items.iter().filter(|it| it.icon.is_none()).count();

    // 已经开着同一个盒子 → 收起来（走公开 close：顺带退出悬停触发模式）
    {
        let s = state().lock().unwrap();
        if s.hwnd.is_some() && s.box_id == box_id {
            drop(s);
            close();
            return;
        }
    }
    // 切换到另一个盒子：只换面板窗口，**不**清悬停触发模式 ——
    // 悬停切盒 / 点别的盒子连续切换都靠它保持开着；真正关闭走公开 close()。
    close_inner();

    let n = items.len();
    let anchor = POINT {
        x: bar.left + seg.left + seg.right / 2,
        y: bar.top + seg.top + seg.bottom / 2,
    };
    let mon = geom::work_area_at(anchor.x, anchor.y);
    // 面板的尺寸跟着长条所在显示器的缩放走
    set_scale(mon.scale as f32 / 96.0);
    let (cols, rows, win_w, win_h) = grid_size(n, mon.work_height() - 40);
    let (x, y) = place(seg, bar, win_w, win_h, &mon.work, edge);

    let hwnd = match create_window() {
        Ok(h) => h,
        Err(e) => {
            HOVER_MODE.store(false, Ordering::Relaxed);
            log::info(&format!("创建面板窗口失败：{e}"));
            return;
        }
    };
    // 毛玻璃底图必须在窗口挪到新位置**之前**截：此刻面板还挂在旧位置（或者还没露脸），
    // 目标那块是干净的桌面；等挪过去了再截，截到的就是面板自己。
    let acrylic = app().cfg.lock().unwrap().panel_acrylic;
    let backdrop = if acrylic {
        crate::glass::backdrop(x, y, win_w, win_h)
    } else {
        None
    };
    {
        let mut s = state().lock().unwrap();
        s.hwnd = Some(hwnd);
        s.box_id = box_id.to_string();
        s.items = items;
        s.cols = cols;
        s.rows = rows;
        s.bar_rect = *bar;
        s.seg_rect = *seg;
        s.edge = edge;
        s.origin = POINT { x, y };
        s.win_w = win_w;
        s.win_h = win_h;
        s.hover = None;
        s.head_hover = None;
        s.head_press = None;
        s.press_idx = None;
        s.sel.clear();
        s.sort = None;
        s.marquee = None;
        s.drag_mode = DragMode::Idle;
        s.batch.clear();
        s.backdrop = backdrop;
        // 换了盒子/重算尺寸：缩放图标缓存与静态图层作废
        s.scaled_icons.clear();
        s.scaled_size = 0;
        s.layers = None;
    }
    publish_panel_rect(Some(hwnd), x, y, win_w, win_h);
    // 低级钩子装在独立线程上（不能和 UI 线程抢消息循环，否则悬停重绘会卡鼠标）
    if let Err(e) = hooks_install() {
        log::info(&format!("安装面板钩子失败：{e}"));
    }
    unsafe {
        let _ = SetWindowPos(
            hwnd,
            Some(windows::Win32::UI::WindowsAndMessaging::HWND_TOP),
            x,
            y,
            win_w,
            win_h,
            SWP_NOACTIVATE | SWP_SHOWWINDOW,
        );
    }
    // 面板也是放置目标：把桌面上的图标拖进来就收进这个盒子
    let dt = crate::dnd::register_drop_target(hwnd, crate::dnd::DropMode::Panel);
    state().lock().unwrap().drop_target = dt;
    // 面板就绪 → 进入悬停触发模式：此后鼠标在长条上悬停到别的分段就直接展开它
    HOVER_MODE.store(true, Ordering::Relaxed);
    repaint(hwnd);
    let ms = unsafe {
        windows::Win32::System::SystemInformation::GetTickCount64().saturating_sub(t0)
    };
    log::info(&format!(
        "面板就绪：{win_w}x{win_h} @ ({x},{y})，{n} 个图标（打开 {ms}ms，缺图 {missing}）"
    ));
}

fn create_window() -> Result<HWND, String> {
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
        CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TOPMOST,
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
        .map_err(|e| e.to_string())
    }
}

/// 关掉面板（并退出悬停触发模式）
pub fn close() {
    HOVER_MODE.store(false, Ordering::Relaxed);
    close_inner();
}

/// 只换/关面板窗口，不动悬停触发模式（`open` 切换盒子时用）
fn close_inner() {
    let (hwnd, dt) = {
        let mut s = state().lock().unwrap();
        let h = s.hwnd.take();
        let d = s.drop_target.take();
        s.head_hover = None;
        s.head_press = None;
        s.layers = None;
        (h, d)
    };
    // 先摘几何快照再卸钩子：钩子线程看到窗口已无，就不会再往旧句柄投消息
    publish_panel_rect(None, 0, 0, 0, 0);
    hooks_uninstall();
    unsafe {
        if let Some(h) = hwnd {
            // 窗口销毁前必须先撤销放置目标
            crate::dnd::unregister_drop_target(h);
            let _ = DestroyWindow(h);
        }
    }
    drop(dt);
    // 改名窗是面板的附属窗口，面板没了它也该收掉
    crate::rename::close();
}

/// 启动某个图标
fn launch_item(idx: usize) {
    let s = state().lock().unwrap();
    let Some(it) = s.items.get(idx) else { return };
    let path = it.path.clone();
    let name = it.name.clone();
    drop(s);

    // 文件本身都不在了就先收手，面板留着，让用户能改/删这个图标
    if !std::path::Path::new(&path).exists() {
        log::info(&format!("启动失败：{path}（文件已不存在）"));
        crate::dialog::tell_launch_error(&name, "文件已不存在");
        return;
    }

    // 先收起面板，启动本身交给后台线程。
    //
    // 为什么不在 UI 线程里直接启动：走 shortcut 模块时，普通 .lnk（解析出
    // exe）是 CreateProcess，很快；但 **UWP / Store 应用**、`.url`、
    // 指向已卸载程序的 .lnk、以及需要提权的程序会落到 ShellExecuteW ——
    // 它要过 shell 的 AppInfo 服务、SmartScreen 信誉查询，必要时还要弹 UAC，
    // 同步阻塞几百毫秒到一秒多。这个阻塞压在 UI 线程上，表现就是
    // 「点了以后鼠标卡死一下、界面整个不响应」，因为主线程的消息循环停了。
    //
    // 面板本身就是分层窗口 + topmost，主线程一停，重绘、看门狗、光标都跟着停，
    // 用户的体感比普通窗口卡一下更明显。挪到后台线程后，UI 线程立刻返回。
    //
    // 失败在原来也是写日志（不弹窗），异步化不损失任何提示。
    // 现在失败要**说出来**：目标程序被卸载 / 移走后 `ShellExecute` 只会
    // 返回一个错误码，不提示就等于「点了一下什么都没发生」。提示框跑在
    // 后台线程上（MessageBox 自带模态循环），不会卡住 UI 线程。
    close();

    std::thread::spawn(move || match crate::shortcut::open(&path) {
        Ok(()) => {}
        Err(e) => {
            log::info(&format!("启动失败：{path}（{e}）"));
            crate::dialog::tell_launch_error(&name, &e);
        }
    });
}

/// 把面板里的图标往外拖（OLE 拖放）。拖到桌面上放手，桌面会把它移回去。
fn begin_drag_out(hwnd: HWND, batch: Vec<usize>) {
    let paths: Vec<std::path::PathBuf> = {
        let s = state().lock().unwrap();
        batch
            .iter()
            .filter_map(|&i| s.items.get(i).map(|it| std::path::PathBuf::from(&it.path)))
            .collect()
    };
    if paths.is_empty() {
        return;
    }
    // 鼠标要交给 OLE 自己管
    unsafe {
        let _ = ReleaseCapture();
    }
    OUT_DRAG.store(true, Ordering::Relaxed);
    let effect = crate::dnd::start_drag_out(paths);
    OUT_DRAG.store(false, Ordering::Relaxed);
    {
        let mut s = state().lock().unwrap();
        s.drag_mode = DragMode::Idle;
        s.press_idx = None;
        s.batch.clear();
        s.sort = None;
    }
    if effect == DROPEFFECT_MOVE {
        crate::bar::refresh();
        reload();
    }
    let _ = hwnd;
}

/// 面板当前打开的是哪个盒子（拖放目标要靠它决定收进哪儿）
pub fn current_box_id() -> Option<String> {
    let s = state().lock().unwrap();
    if s.box_id.is_empty() {
        None
    } else {
        Some(s.box_id.clone())
    }
}

/// 面板现在开着这个盒子吗（长条上再点一次同一个盒子 = 收起来）
pub fn is_open_for(box_id: &str) -> bool {
    let s = state().lock().unwrap();
    s.hwnd.is_some() && s.box_id == box_id
}

/// 重画面板（改名窗开了又关，标题旁边那个数字牌要跟着回来）
pub fn refresh_head() {
    // 锁得先放开再重画：`if let` 的临时守卫会活到整个语句结束，
    // 那样 repaint() 里再锁同一把锁就是自己等自己 —— 面板当场卡死。
    let h = { state().lock().unwrap().hwnd };
    if let Some(h) = h {
        repaint(h);
    }
}

/// 按当前显示尺寸缩好图标（缓存；items / 尺寸 / 图标变化时重算）
fn ensure_scaled_icons(s: &mut PanelState) {
    let size = icon_size();
    if s.scaled_size != size || s.scaled_icons.len() != s.items.len() {
        s.scaled_icons = s
            .items
            .iter()
            .map(|it| it.icon.as_ref().map(|img| fit(img, size)))
            .collect();
        s.scaled_size = size;
    }
}

/// 静态图层的缓存签名：这些输入任一变化都重建 base/content 两层。
fn layers_key(
    s: &PanelState,
    title: &str,
    bg: (u8, u8, u8),
    acrylic: bool,
    radius_on: bool,
) -> String {
    use std::fmt::Write as _;
    let mut k = String::with_capacity(200 + s.items.len() * 64);
    let _ = write!(
        k,
        "{}x{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|",
        s.win_w,
        s.win_h,
        s.box_id,
        title,
        bg.0,
        bg.1,
        bg.2,
        acrylic as u8,
        radius_on as u8,
        crate::render::font_generation(),
        SCALE_100.load(Ordering::Relaxed),
        s.cols,
        crate::rename::renaming_box() as u8
    );
    for it in &s.items {
        k.push_str(&it.name);
        k.push('\x1f');
        k.push_str(&it.file);
        k.push('\x1f');
        k.push(if it.icon.is_some() { '1' } else { '0' });
        k.push('\x1e');
    }
    k
}

/// 构建静态图层：是完全不透明的底板（毛玻璃 + 底色 + 分隔线 + 描边）和透明的
/// 预乘内容层（标题/图标/文字）。只在内容或配置变化时重建一次。
fn build_layers(
    s: &PanelState,
    key: String,
    w: i32,
    h: i32,
    bg: (u8, u8, u8),
    fg: (u8, u8, u8),
    muted: (u8, u8, u8),
    alpha: u8,
    radius: f32,
    acrylic: bool,
    title: &str,
) -> Layers {
    let mut base = Canvas::new(w, h);
    // 毛玻璃：先把面板底下那块屏幕截下来糊掉当底，再压一层带透明度的底色。
    if acrylic {
        if let Some(b) = s.backdrop.as_ref() {
            let scaled = crate::glass::scale_up(b, w, h);
            base.blend_bitmap_round(0, 0, &scaled, radius);
        }
    }
    base.fill_round_rect(0, 0, w, h, radius, bg, alpha);

    // 文字走 ClearType 直出（灰度抗锯齿在 12px 中文上会糊成一团灰）。
    // 直出必须知道字底下真正的颜色，直接取画布上真正的颜色（三点平均）当底色。
    let text_bg = {
        let sample = |fx: f32| -> Option<(u8, u8, u8)> {
            let sx = ((w as f32 * fx) as i32).clamp(0, w - 1);
            let sy = (h / 2).clamp(0, h - 1);
            let o = (sy * w + sx) as usize * 4;
            match base.px.get(o + 3) {
                Some(255) => Some((base.px[o + 2], base.px[o + 1], base.px[o])),
                _ => None,
            }
        };
        let picks: Vec<(u8, u8, u8)> = [0.5, 0.3, 0.7].iter().filter_map(|f| sample(*f)).collect();
        if picks.len() < 3 {
            bg
        } else {
            let n = picks.len() as u32;
            let avg = |k: usize| -> u8 {
                (picks.iter().map(|p| [p.0, p.1, p.2][k] as u32).sum::<u32>() / n) as u8
            };
            (avg(0), avg(1), avg(2))
        }
    };
    crate::render::set_text_mode(text_bg, true);

    // 头部和网格之间的分隔线
    base.fill_round_rect(0, head_h(), w, px(D_HEAD_LINE), 0.0, fg, 26);
    // 防撞色描边（画在底板最上层，不会被内容盖掉）
    let edge = crate::theme::mix(bg, fg, 0.32);
    if radius > 0.0 {
        base.stroke_round_rect(1, 1, w - 2, h - 2, radius - 1.0, edge, alpha);
    } else {
        base.stroke_round_rect(0, 0, w, h, 0.0, edge, alpha);
    }

    let mut content = Canvas::new(w, h);
    draw_head_ex(
        &mut content,
        w,
        title,
        s.items.len(),
        fg,
        muted,
        None,
        true,
        false,
    );
    for (i, it) in s.items.iter().enumerate() {
        let (cx, cy) = cell_origin(i, s.cols);
        draw_cell_ex(
            &mut content,
            it,
            s.scaled_icons.get(i).and_then(|o| o.as_ref()),
            cx,
            cy,
            false,
            false,
            fg,
            true,
        );
    }
    if s.items.is_empty() {
        draw_empty_hint_ex(&mut content, w, h, muted, true);
    }
    Layers {
        key,
        base,
        content,
        text_bg,
    }
}

fn repaint(hwnd: HWND) {
    // 先取配色和标题（锁顺序：先 cfg 后 state）
    let bg = {
        let cfg = app().cfg.lock().unwrap();
        (
            crate::util::parse_hex(&cfg.panel_bg).unwrap_or((0x5A, 0x60, 0x6B)),
            cfg.panel_acrylic,
            cfg.panel_radius,
            {
                let s = state().lock().unwrap();
                let id = &s.box_id;
                cfg.boxes
                    .iter()
                    .find(|b| b.id == *id)
                    .map(|b| b.name.clone())
                    .unwrap_or_else(|| "LightBox".into())
            },
        )
    };
    let (bg, acrylic, radius_on, title) = bg;
    // 文字颜色永远由背景色算出来（theme 的硬规则）：用户把面板调成浅色，
    // 标题和图标名就得跟着变深，不然看不清。
    let fg = crate::theme::text_on(bg);
    let muted = crate::theme::muted_on(bg);
    // 底板固定完全不透明；只有开毛玻璃时底板本身留一点透明度让模糊底图透出来。
    let alpha = if acrylic { 163 } else { 255 };
    let radius = if radius_on {
        (D_PANEL_RADIUS * scale()).round()
    } else {
        0.0
    };

    let mut s = state().lock().unwrap();
    let (w, h) = (s.win_w, s.win_h);
    if w <= 0 || h <= 0 {
        return;
    }
    ensure_scaled_icons(&mut s);
    let key = layers_key(&s, &title, bg, acrylic, radius_on);
    let stale = match &s.layers {
        Some(l) => l.key != key || l.base.w != w || l.base.h != h,
        None => true,
    };
    if stale {
        let layers = build_layers(&s, key, w, h, bg, fg, muted, alpha, radius, acrylic, &title);
        s.layers = Some(layers);
    }
    // 改名热区只包住名字这几个字 —— 记下文字墨迹宽度，命中判定要用
    let (_, title_ink) = title_text(&title);
    s.title_w = title_ink.2;

    let layers = s.layers.as_ref().unwrap();
    crate::render::set_text_mode(layers.text_bg, true);
    // 底板整块拷出来（1MB 级 memcpy），后续只往上叠变化的部分
    let mut canvas = Canvas {
        w,
        h,
        px: layers.base.px.clone(),
    };

    if s.sort.is_some() || s.marquee.is_some() {
        // 拖动 / 框选：格子位置或框选矩形在动，走完整绘制（较少发生）
        let head_hover = s.head_hover;
        draw_head_ex(
            &mut canvas,
            w,
            &title,
            s.items.len(),
            fg,
            muted,
            head_hover,
            false,
            true,
        );
        let sort = s.sort.clone();
        let batch: Vec<usize> = if sort.is_some() {
            s.batch.clone()
        } else {
            Vec::new()
        };
        let at = sort.as_ref().map(|t| t.to).unwrap_or(0);
        let batch_len = batch.len();
        // 拖动中的那批图标：先从原位「抽掉」，剩下的按落点重排
        let mut slot = 0usize;
        for (i, it) in s.items.iter().enumerate() {
            if batch.contains(&i) {
                continue; // 被拖的那批最后单独画
            }
            let final_slot = if slot < at { slot } else { slot + batch_len };
            let (cx, cy) = cell_origin(final_slot, s.cols);
            let selected = s.sel.contains(&i);
            let hovered = s.hover == Some(i) && sort.is_none();
            draw_cell_ex(
                &mut canvas,
                it,
                s.scaled_icons.get(i).and_then(|o| o.as_ref()),
                cx,
                cy,
                selected,
                hovered,
                fg,
                false,
            );
            slot += 1;
        }
        if let Some(t) = &sort {
            for &b in &batch {
                if let Some(it) = s.items.get(b) {
                    let (cx, cy) = cell_origin(b, s.cols);
                    draw_cell_ex(
                        &mut canvas,
                        it,
                        s.scaled_icons.get(b).and_then(|o| o.as_ref()),
                        cx + t.dx,
                        cy + t.dy,
                        true,
                        false,
                        fg,
                        false,
                    );
                }
            }
            for k in 0..batch_len {
                let (tx, ty) = cell_origin(at + k, s.cols);
                canvas.fill_round_rect(tx, ty, cell_w(), cell_h(), 12.0, fg, 44);
            }
        }
        if let Some(m) = &s.marquee {
            let mw = (m.right - m.left).max(1);
            let mh = (m.bottom - m.top).max(1);
            canvas.fill_round_rect(m.left, m.top, mw, mh, 0.0, SEL_COLOR, 34);
            stroke_rect(&mut canvas, m, SEL_COLOR, 180);
        }
        if s.items.is_empty() {
            draw_empty_hint_ex(&mut canvas, w, h, muted, false);
        }
    } else {
        // 悬停快路径：底板已在画布里，只需补格子高亮 / 头部按钮悬停底 / 更新小牌，
        // 再把静态内容层叠上去 —— 不用重画背景、重缩毛玻璃、重建文字位图。
        let hover = s.hover;
        let head_hover = s.head_hover;
        for i in 0..s.items.len() {
            let (cx, cy) = cell_origin(i, s.cols);
            if s.sel.contains(&i) {
                canvas.fill_round_rect(cx, cy, cell_w(), cell_h(), 12.0, SEL_COLOR, 80);
            } else if hover == Some(i) {
                canvas.fill_round_rect(cx, cy, cell_w(), cell_h(), 12.0, fg, 30);
            }
        }
        if let Some(hh) = head_hover {
            let (mr, cr) = right_buttons(w);
            let rect = match hh {
                HeadHit::More => Some(mr),
                HeadHit::Close => Some(cr),
                _ => None,
            };
            if let Some(r) = rect {
                canvas.fill_round_rect(
                    r.left,
                    r.top,
                    r.right - r.left,
                    r.bottom - r.top,
                    8.0,
                    fg,
                    34,
                );
            }
        }
        // 「更新」小牌底座颜色随悬停变化，不在静态内容层里，单独画
        draw_update_chip(&mut canvas, w, head_hover);
        canvas.blend_layer(&layers.content);
    }

    crate::render::push_layered(hwnd, &canvas);
}

/// 头部「更新」小牌（蓝底白字，悬停变亮）。放在动态绘制里，静态层不含它。
fn draw_update_chip(canvas: &mut Canvas, w: i32, hover: Option<HeadHit>) {
    let Some(ur) = update_hit(w) else {
        return;
    };
    let bw = ur.right - ur.left;
    let bh = ur.bottom - ur.top;
    let base = if hover == Some(HeadHit::Update) {
        (66, 133, 244)
    } else {
        (47, 111, 235)
    };
    canvas.fill_round_rect(ur.left, ur.top, bw, bh, 6.0 * scale(), base, 255);
    if let Some(txt) = crate::render::text("更新", px(10.0), true) {
        let (ix, iy, iw, ih) = ink_rect(&txt.bmp).unwrap_or((0, 0, txt.bmp.w, txt.bmp.h));
        // 这块是实心蓝底，直出要按蓝底算，不然白字边缘会发灰
        let saved = crate::render::text_mode();
        if saved.1 {
            crate::render::set_text_mode(base, true);
        }
        put_text_mode(
            canvas,
            ur.left + bw / 2 - (ix + iw / 2),
            ur.top + bh / 2 - (iy + ih / 2),
            "更新",
            px(10.0),
            true,
            (255, 255, 255),
            &txt,
            false,
        );
        crate::render::set_text_mode(saved.0, saved.1);
    }
}

/// 文字位图里真正有墨迹的范围，返回 **(x, y, 宽, 高)**（都是位图内坐标）。
/// GDI 位图带 ascent 空白，四周还留了抗锯齿余量；按 measure 的宽高或整张
/// 位图去居中，图标看着就会偏下 / 偏右。按墨迹框居中才真正落在按钮正中。
///
/// 注意别返回 (left, top, right, bottom)：调用方要算的是「墨迹中心」=
/// `(x + w/2, y + h/2)`，用右边界当宽会多算一个 `left/2` / `top/2`，
/// 图标就会整体偏左偏上（右上角 ⋯ / ✕ 曾经落在按钮中上部就是这个原因）。
fn ink_rect(bmp: &crate::render::TextBitmap) -> Option<(i32, i32, i32, i32)> {
    let (mut x0, mut y0, mut x1, mut y1) = (bmp.w, bmp.h, -1, -1);
    for y in 0..bmp.h {
        for x in 0..bmp.w {
            if bmp.coverage[(y * bmp.w + x) as usize] > 8 {
                x0 = x0.min(x);
                y0 = y0.min(y);
                x1 = x1.max(x);
                y1 = y1.max(y);
            }
        }
    }
    (x1 >= 0).then_some((x0, y0, x1 + 1 - x0, y1 + 1 - y0))
}

/// 画一段文字。
///
/// 弹窗**完全不透明**时走 ClearType 直出 —— 亚像素抗锯齿保留了笔画落在半像素时
/// 的位置信息，12px 中文才立得住（旧版 WebView2 的清晰度就是这么来的）。
/// 半透明 / 毛玻璃时底色不可知，退回灰度覆盖率 + alpha 合成。
///
/// `fallback` 是调用方为了排版（墨迹居中、宽度判断）已经渲染好的灰度位图，
/// 两种位图尺寸一致，位置可以直接共用。
fn put_text_mode(
    canvas: &mut Canvas,
    x: i32,
    y: i32,
    s: &str,
    size: i32,
    bold: bool,
    color: (u8, u8, u8),
    fallback: &crate::render::Text,
    layer: bool,
) {
    let (bg, opaque) = crate::render::text_mode();
    if opaque {
        if let Some(t) = crate::render::text_on(s, size, bold, bg, color) {
            if layer {
                canvas.blit_text_on_layer(x, y, &t);
            } else {
                canvas.blit_text_on(x, y, &t);
            }
            return;
        }
    }
    canvas.blend_text(x, y, &fallback.bmp, color);
}

/// 标题文字的位图 + 它的墨迹框 `(x, y, w, h)`（位图内坐标）。
///
/// 「改名」热区宽度、图标个数小牌的位置、垂直居中都用它。用**墨迹**而不是
/// `GetTextExtentPoint32W` 量出来的宽高 —— 后者对中文会多算几像素、上方还带
/// ascent 空白，小牌会离名字远出小半个字，字也会整体偏下。
fn title_text(title: &str) -> (Option<crate::render::Text>, (i32, i32, i32, i32)) {
    match crate::render::text(title, px(13.0), true) {
        Some(t) => {
            let ink = ink_rect(&t.bmp).unwrap_or((0, 0, t.bmp.w, t.bmp.h));
            (Some(t), ink)
        }
        None => (None, (0, 0, 0, 0)),
    }
}

fn draw_head_ex(
    canvas: &mut Canvas,
    w: i32,
    title: &str,
    count: usize,
    fg: (u8, u8, u8),
    muted: (u8, u8, u8),
    hover: Option<HeadHit>,
    layer: bool,
    include_update: bool,
) {
    let (tr, mr, cr) = head_hits(w);

    // 盒子名：Bold（用户要求标题加粗、更好认）。
    let (title_txt, (ix, iy, iw, ih)) = title_text(title);
    if let Some(txt) = &title_txt {
        // 墨迹左边贴 tr.left、墨迹中线贴头部中线 —— 不同名字、不同字数的标题
        // 起笔位置和视觉重心都一致，看着才「规矩」
        put_text_mode(
            canvas,
            tr.left - ix,
            (head_h() - ih) / 2 - iy,
            title,
            px(13.0),
            true,
            fg,
            txt,
            layer,
        );
    }

    // 图标个数：标题右边一个圆角小牌（改名时藏起来 —— 改名窗正好盖在那儿）
    if !crate::rename::renaming_box() {
        let cx = tr.left + iw + px(8.0);
        // 和标题一样用粗体，两者视觉重量才一致
        if let Some(txt) = crate::render::text(&count.to_string(), px(11.0), true) {
            let (ix, iy, iw, ih) = ink_rect(&txt.bmp).unwrap_or((0, 0, txt.bmp.w, txt.bmp.h));
            let bw = iw + px(14.0);
            let bh = px(17.0);
            let by = (head_h() - bh) / 2;
            canvas.fill_round_rect(cx, by, bw, bh, bh as f32 / 2.0, fg, 30);
            put_text_mode(
                canvas,
                cx + (bw - iw) / 2 - ix,
                by + (bh - ih) / 2 - iy,
                &count.to_string(),
                px(11.0),
                true,
                muted,
                &txt,
                layer,
            );
        }
    }

    if include_update {
        draw_update_chip(canvas, w, hover);
    }

    // 「⋯」和「✕」：悬停时给个底。字号比原来放大一档，
    // 并按「墨迹框」居中 —— 之前用 measure 的宽高去摆整张位图，图标会偏下偏右。
    let buttons = [
        (mr, "···", px(16.0), HeadHit::More),
        (cr, "×", px(18.0), HeadHit::Close),
    ];
    for (r, glyph, size, id) in buttons {
        let bw = r.right - r.left;
        let bh = r.bottom - r.top;
        if !layer && hover == Some(id) {
            canvas.fill_round_rect(r.left, r.top, bw, bh, 8.0, fg, 34);
        }
        if let Some(txt) = crate::render::text(glyph, size, false) {
            let (ix, iy, iw, ih) =
                ink_rect(&txt.bmp).unwrap_or((0, 0, txt.bmp.w, txt.bmp.h));
            // 让墨迹框中心落在按钮中心，而不是让位图左上角对齐
            put_text_mode(
                canvas,
                r.left + bw / 2 - (ix + iw / 2),
                r.top + bh / 2 - (iy + ih / 2),
                glyph,
                size,
                false,
                muted,
                &txt,
                layer,
            );
        }
    }
}

/// 空盒子的提示文字
fn draw_empty_hint_ex(
    canvas: &mut Canvas,
    w: i32,
    h: i32,
    muted: (u8, u8, u8),
    layer: bool,
) {
    let lines = ["把桌面上的快捷方式", "拖到这个盒子里"];
    let top = grid_top() + px(24.0);
    for (i, line) in lines.iter().enumerate() {
        if let Some(txt) = crate::render::text(line, px(12.0), false) {
            let (ix, _, iw, _) = ink_rect(&txt.bmp).unwrap_or((0, 0, txt.bmp.w, txt.bmp.h));
            put_text_mode(
                canvas,
                (w - iw) / 2 - ix,
                top + i as i32 * (txt.h + px(4.0)),
                line,
                px(12.0),
                false,
                muted,
                &txt,
                layer,
            );
        }
    }
    let _ = h;
}

/// 画一个格子（图标 + 名字）；`icon` 是已按面板尺寸缩好的位图
#[allow(clippy::too_many_arguments)]
fn draw_cell_ex(
    canvas: &mut Canvas,
    it: &Item,
    icon: Option<&IconBmp>,
    cx: i32,
    cy: i32,
    selected: bool,
    hovered: bool,
    fg: (u8, u8, u8),
    layer: bool,
) {
    if selected {
        canvas.fill_round_rect(cx, cy, cell_w(), cell_h(), 12.0, SEL_COLOR, 80);
    } else if hovered {
        // 悬停底色借文字色当叠加色：浅底用墨、深底用白，永远和底板反着来。
        // 早先写死「白色 28」，浅灰面板上叠一层白等于没画，悬停看着像没反应。
        canvas.fill_round_rect(cx, cy, cell_w(), cell_h(), 12.0, fg, 30);
    }
    let size = icon_size();
    let icon_x = cx + (cell_w() - size) / 2;
    let icon_y = cy + px(D_CELL_PAD);
    if let Some(img) = icon {
        canvas.blend_icon(icon_x + (size - img.w) / 2, icon_y, img);
    }
    // 名字：最多折两行，第三行开始用省略号收掉。
    // 行高和字距都按旧版 CSS 来，图标那一行的 y 不动 —— 只占一行的名字和
    // 占两行的名字，图标始终在同一个高度上，一屏看过去才是齐的。
    let max_w = cell_w() - px(8.0);
    let top = icon_y + size + px(D_CELL_GAP);
    let step = px(D_LABEL_LINE);
    for (i, line) in label_lines(&it.name, max_w).iter().enumerate() {
        if let Some(txt) = crate::render::text(line, label_px(), false) {
            // 按墨迹居中：`txt.w` 多算的那几像素会让名字整体偏左
            let (ix, _, iw, _) = ink_rect(&txt.bmp).unwrap_or((0, 0, txt.bmp.w, txt.bmp.h));
            put_text_mode(
                canvas,
                cx + (cell_w() - iw) / 2 - ix,
                top + i as i32 * step,
                line,
                label_px(),
                false,
                fg,
                &txt,
                layer,
            );
        }
    }
}

/// 图标名折行：最多两行，放不下就用省略号收掉。
///
/// 规则照旧版 CSS（`-webkit-line-clamp: 2` + `overflow-wrap: anywhere`）：
/// 有空格就在空格处断（英文名别把单词劈两半），没空格就逐字断（中文本来就能
/// 在任意字间断行）。宽度一律用**真实进位**（`render::char_widths`）判断。
fn label_lines(name: &str, max_w: i32) -> Vec<String> {
    let chars: Vec<char> = name.chars().collect();
    if chars.is_empty() || max_w <= 0 {
        return Vec::new();
    }
    let widths = crate::render::char_widths(name, label_px(), false);
    let mut out: Vec<String> = Vec::new();
    let mut start = 0usize;
    while start < chars.len() && out.len() < 2 {
        // 这一行最多能塞几个字
        let mut w = 0;
        let mut end = start;
        let mut space_at = None;
        while end < chars.len() {
            if w + widths[end] > max_w && end > start {
                break;
            }
            w += widths[end];
            end += 1;
            if chars[end - 1] == ' ' {
                space_at = Some(end - 1);
            }
        }
        // 还有下文时，英文名优先断在空格处（汉字没有空格，自然走逐字断）
        let mut cut = match space_at {
            Some(k) if k > start && end < chars.len() => k,
            _ => end,
        };
        if cut <= start {
            cut = start + 1;
        }
        if cut < chars.len() && out.len() == 1 {
            // 只剩这一行了，还得塞下省略号
            let ell = crate::render::measure_exact("…", label_px(), false);
            let mut w2 = 0;
            let mut e = start;
            while e < chars.len() && w2 + widths[e] + ell <= max_w {
                w2 += widths[e];
                e += 1;
            }
            if e == start {
                e = start + 1;
            }
            let mut s: String = chars[start..e].iter().collect();
            s.push('…');
            out.push(s);
            return out;
        }
        let line: String = chars[start..cut].iter().collect();
        out.push(line.trim_end().to_string());
        start = cut;
        while start < chars.len() && chars[start] == ' ' {
            start += 1;
        }
    }
    out
}


/// 画一个 1 像素的边框
fn stroke_rect(canvas: &mut Canvas, r: &RECT, color: (u8, u8, u8), alpha: u8) {
    let w = (r.right - r.left).max(1);
    let h = (r.bottom - r.top).max(1);
    canvas.fill_round_rect(r.left, r.top, w, 1, 0.0, color, alpha);
    canvas.fill_round_rect(r.left, r.bottom - 1, w, 1, 0.0, color, alpha);
    canvas.fill_round_rect(r.left, r.top, 1, h, 0.0, color, alpha);
    canvas.fill_round_rect(r.right - 1, r.top, 1, h, 0.0, color, alpha);
}

/// 等比缩放到 size×size
fn fit(src: &IconBmp, size: i32) -> IconBmp {
    if src.w == size && src.h == size {
        return src.clone();
    }
    let scale = size as f32 / src.w.max(src.h) as f32;
    let dw = ((src.w as f32 * scale).round() as i32).max(1);
    let dh = ((src.h as f32 * scale).round() as i32).max(1);
    // 面积平均缩放：64px 的原图缩到 36px（125% 下 45px）时，圆角和细线才不会
    // 被点采样啃成锯齿
    crate::render::resample(src, dw, dh)
}

/// 面板窗口句柄（右键菜单里开改名窗要拿它当 owner）
pub fn hwnd() -> Option<HWND> {
    state().lock().unwrap().hwnd
}

/// 后台图标补载完成：通知当前面板把缓存里的新图标补进 items 并重画
/// （面板没开着就什么都不做，图标已在缓存里，下次打开直接命中）
pub fn notify_icons_loaded() {
    let h = state().lock().unwrap().hwnd;
    if let Some(h) = h {
        unsafe {
            let _ = PostMessageW(Some(h), WM_APP_ICONS, WPARAM(0), LPARAM(0));
        }
    }
}

/// 收到后台通知：把面板里仍然缺的图标从缓存补上（还缺 = 没加载完或提取失败）
fn refresh_item_icons(hwnd: HWND) {
    let changed = {
        let mut s = state().lock().unwrap();
        let mut changed = false;
        for it in s.items.iter_mut() {
            if it.icon.is_none() {
                if let Some(ic) = crate::icons::cached_bmp(std::path::Path::new(&it.path), 64) {
                    it.icon = Some(ic);
                    changed = true;
                }
            }
        }
        if changed {
            // 图标变了：按显示尺寸缩好的缓存与静态内容层作废，重画时重算
            s.scaled_icons.clear();
            s.scaled_size = 0;
            s.layers = None;
        }
        changed
    };
    if changed {
        repaint(hwnd);
    }
}

/// 启动后后台预热所有收纳盒的图标缓存（64px）。
///
/// 首次展开某个盒子时原本要在 UI 线程上同步抽 15~21 个 .lnk 的图标
/// （解析快捷方式 → 映射目标 exe → 读图标资源 → 解码 PNG → 缩放），冷启动
/// 一次能卡几百毫秒、鼠标都冻住。这里提前在后台线程逐个盒子预扫描，
/// 真正点开时基本都命中缓存；还没好的由 `list_items` 的异步补载兜底。
pub fn preload_icons() {
    let jobs: Vec<(String, Vec<String>)> = {
        let g = app().cfg.lock().unwrap();
        g.boxes.iter().map(|b| (b.id.clone(), b.order.clone())).collect()
    };
    if jobs.is_empty() {
        return;
    }
    std::thread::spawn(move || {
        for (id, order) in jobs {
            // list_items 条目只查缓存，缺的自动排进后台补载
            let _ = config::list_items(&id, &order);
        }
    });
}

/// 面板临时退出置顶后，等一个「用户回到面板」的时机再抬回去
static TOP_RESTORE_PENDING: AtomicBool = AtomicBool::new(false);

/// 让面板暂时退出置顶。
///
/// 面板一直是 `WS_EX_TOPMOST`，打开资源管理器、文件属性框这类**别的进程**
/// 的窗口会被它压住（那些窗口没有 owner 关系，系统不会替我们排 z 序）。
/// 先退出置顶，等用户**回来点面板**（`restore_topmost`）再抬回来 ——
/// 用户去看属性框时面板不挡路，回来操作时它又回到最前。
pub fn lower_topmost() {
    let Some(h) = hwnd() else { return };
    TOP_RESTORE_PENDING.store(true, Ordering::Release);
    unsafe {
        let _ = SetWindowPos(
            h,
            Some(HWND_NOTOPMOST),
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
        );
    }
}

/// 回到置顶（只有 `lower_topmost` 之后第一次调用才真的动窗口）
pub fn restore_topmost() {
    if !TOP_RESTORE_PENDING.swap(false, Ordering::AcqRel) {
        return;
    }
    let Some(h) = hwnd() else { return };
    unsafe {
        let _ = SetWindowPos(
            h,
            Some(HWND_TOPMOST),
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
        );
    }
    // 面板抬回置顶组最前面之后，正在编辑的改名窗要跟着回到面板上面
    crate::rename::raise();
}

/// 面板当前的界面缩放（右键菜单里新建的改名窗要跟着同一个系数）
pub fn ui_scale() -> f32 {
    scale()
}

/// 某个图标（按盒子里的文件名找）在屏幕上的格子矩形。
///
/// 右键「重命名」时把输入框摆到这一格上 —— 用户眼睛还停在那个图标上，
/// 输入框跑别处去就找不着了。
pub fn item_rect(file: &str) -> Option<RECT> {
    let s = state().lock().unwrap();
    let (i, _) = s.items.iter().enumerate().find(|(_, it)| it.file == file)?;
    let (cx, cy) = cell_origin(i, s.cols);
    Some(RECT {
        left: s.origin.x + cx,
        top: s.origin.y + cy,
        right: s.origin.x + cx + cell_w(),
        bottom: s.origin.y + cy + cell_h(),
    })
}

/// 外观变了（底色 / 透明度 / 毛玻璃 / 圆角）：把开着的面板重画一遍
pub fn apply_theme() {
    let (hwnd, x, y, win_w, win_h) = {
        let s = state().lock().unwrap();
        (s.hwnd, s.origin.x, s.origin.y, s.win_w, s.win_h)
    };
    let Some(h) = hwnd else { return };
    let cfg = app().cfg.lock().unwrap().clone();
    if cfg.panel_acrylic {
        // 面板正亮着，直接截会把它自己截进去（还带自己的半透明），
        // 所以先藏起来截一张，再放回来。ShowWindow 在本线程是同步的，
        // 中间那一帧用户看不见。
        unsafe {
            let _ = ShowWindow(h, SW_HIDE);
        }
        let shot = crate::glass::backdrop(x, y, win_w, win_h);
        unsafe {
            let _ = ShowWindow(h, SW_SHOW);
        }
        state().lock().unwrap().backdrop = shot;
    } else {
        state().lock().unwrap().backdrop = None;
    }
    // 底图 / 配色 / 圆角变了：静态图层整体作废
    state().lock().unwrap().layers = None;
    repaint(h);
}

/// 面板开着的时候，刷新内容（收纳/删除后调用）
pub fn reload() {
    // 锁的顺序统一成「先 cfg 后 state」
    let order = {
        let cfg = app().cfg.lock().unwrap();
        let id = state().lock().unwrap().box_id.clone();
        cfg.boxes
            .iter()
            .find(|b| b.id == id)
            .map(|b| b.order.clone())
            .unwrap_or_default()
    };
    let (hwnd, id, bar, seg, edge) = {
        let s = state().lock().unwrap();
        (
            s.hwnd,
            s.box_id.clone(),
            s.bar_rect,
            s.seg_rect,
            s.edge,
        )
    };
    let Some(h) = hwnd else { return };
    if id.is_empty() {
        return;
    }
    let items = config::list_items(&id, &order);
    // 文件被拖走/删掉后，顺序表里对应的条目要跟着清掉
    {
        let mut g = app().cfg.lock().unwrap();
        if config::prune_order(&mut g, &id) {
            config::save(&g);
        }
    }
    // 图标增减之后列数/行数会变，面板要重新排一遍
    let mon = geom::work_area_at(
        bar.left + seg.left + seg.right / 2,
        bar.top + seg.top + seg.bottom / 2,
    );
    let (cols, rows, win_w, win_h) = grid_size(items.len(), mon.work_height() - 40);
    let (x, y) = place(&seg, &bar, win_w, win_h, &mon.work, edge);
    {
        let mut s = state().lock().unwrap();
        s.items = items;
        s.cols = cols;
        s.rows = rows;
        s.origin = POINT { x, y };
        s.win_w = win_w;
        s.win_h = win_h;
        s.sel.clear();
        s.sort = None;
        s.marquee = None;
        s.hover = None;
        s.scaled_icons.clear();
        s.scaled_size = 0;
        s.layers = None;
    }
    publish_panel_rect(Some(h), x, y, win_w, win_h);
    unsafe {
        let _ = SetWindowPos(
            h,
            None,
            x,
            y,
            win_w,
            win_h,
            SWP_NOACTIVATE | SWP_NOZORDER | SWP_SHOWWINDOW,
        );
    }
    repaint(h);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn items(n: usize) -> Vec<Item> {
        (0..n)
            .map(|i| Item {
                name: format!("图标{i}"),
                file: format!("f{i}"),
                path: format!("C:\\f{i}"),
                icon: None,
            })
            .collect()
    }

    fn names(v: &[Item]) -> Vec<&str> {
        v.iter().map(|i| i.name.as_str()).collect()
    }

    /// 宽度固定一排 4 格：1 个图标和 4 个图标的面板必须一样宽，只有高度能变。
    /// 曾经 1 个图标时按 1 列收窄，面板窄成一条，右侧留白全没了。
    #[test]
    fn 图标少于四个也按四列宽() {
        let (_, _, w1, _) = grid_size(1, 10000);
        let (_, _, w4, _) = grid_size(4, 10000);
        let (_, _, w0, _) = grid_size(0, 10000);
        assert_eq!(w1, w4);
        assert_eq!(w0, w4);
        // 5 个图标进第二行，宽度不变、高度长一行
        let (_, rows5, w5, h5) = grid_size(5, 10000);
        assert_eq!(w5, w4);
        assert_eq!(rows5, 2);
        let (_, _, _, h4) = grid_size(4, 10000);
        assert_eq!(h5 - h4, cell_h() + gap());
    }

    /// 墨迹框必须返回 (x, y, 宽, 高)。曾经错返回 (left, top, right, bottom)，
    /// 调用方拿 right/bottom 当宽高算中心，⋯ / ✕ 就整体偏到按钮中上部。
    #[test]
    fn 墨迹框返回宽高而不是右下边界() {
        let mut bmp = crate::render::TextBitmap {
            w: 8,
            h: 7,
            coverage: vec![0u8; 8 * 7],
        };
        // 墨迹落在位图内部偏右下的地方，最能暴露「边界 vs 宽高」的区别
        bmp.coverage[3 * 8 + 4] = 255;
        bmp.coverage[3 * 8 + 5] = 255;
        bmp.coverage[4 * 8 + 4] = 255;
        assert_eq!(ink_rect(&bmp), Some((4, 3, 2, 2)));
    }

    #[test]
    fn 单个图标往后拖() {
        let mut v = items(4);
        apply_reorder(&mut v, &[1], 3);
        assert_eq!(names(&v), ["图标0", "图标2", "图标3", "图标1"]);
    }

    #[test]
    fn 第一个图标拖到最后一格() {
        // 旧版是 splice(from,1) 之后 splice(to,0,moved)：结果和这里一致
        let mut v = items(4);
        apply_reorder(&mut v, &[0], 3);
        assert_eq!(names(&v), ["图标1", "图标2", "图标3", "图标0"]);
    }

    #[test]
    fn 单个图标往前拖() {
        let mut v = items(4);
        apply_reorder(&mut v, &[3], 0);
        assert_eq!(names(&v), ["图标3", "图标0", "图标1", "图标2"]);
    }

    #[test]
    fn 原地不动() {
        let mut v = items(4);
        apply_reorder(&mut v, &[2], 2);
        assert_eq!(names(&v), ["图标0", "图标1", "图标2", "图标3"]);
    }

    #[test]
    fn 多个一起拖保持相对顺序() {
        let mut v = items(5);
        apply_reorder(&mut v, &[0, 2], 2);
        // 抽走 0、2 后剩下 [1,3,4]，把 [0,2] 插到第 2 位 -> [1,3,0,2,4]
        assert_eq!(names(&v), ["图标1", "图标3", "图标0", "图标2", "图标4"]);
    }

    #[test]
    fn 落点超出范围就贴到最后() {
        let mut v = items(3);
        apply_reorder(&mut v, &[0], 99);
        assert_eq!(names(&v), ["图标1", "图标2", "图标0"]);
    }

    #[test]
    fn 落点用的是原表序号() {
        // 单选：落点就是指针那一格（和旧版一致）
        assert_eq!(drop_at(pad(), grid_top(), 4, 4, &[0]), 0);
        let x = pad() + 3 * (cell_w() + gap());
        assert_eq!(drop_at(x, grid_top(), 4, 4, &[0]), 3);
    }

    #[test]
    fn 多选落点换算成抽掉之后的序号() {
        // 拖走 0 和 2，原第 4 格(下标 3)上的图标在剩下的列表里是第 1 位
        let x = pad() + 3 * (cell_w() + gap());
        assert_eq!(drop_at(x, grid_top(), 6, 6, &[0, 2]), 1);
    }

    #[test]
    fn 格子坐标() {
        // 格子之间留了缝，所以第 n 列 / 第 n 行都要把缝算进去
        assert_eq!(cell_origin(0, 4), (pad(), grid_top()));
        assert_eq!(
            cell_origin(3, 4),
            (pad() + 3 * (cell_w() + gap()), grid_top())
        );
        assert_eq!(
            cell_origin(4, 4),
            (pad(), grid_top() + cell_h() + gap())
        );
    }

    #[test]
    fn 框选能圈到跨排的图标() {
        let v = items(6);
        // 3 列 2 行；矩形右边界正好压在第 3 列的边上，所以第 3 列不算命中
        let r = RECT {
            left: pad(),
            top: grid_top(),
            right: pad() + cell_w() * 2,
            bottom: grid_top() + cell_h() * 2,
        };
        let hit = items_in_rect(&v, 3, &r);
        assert_eq!(hit, vec![0, 1, 3, 4]);
    }

    #[test]
    fn 框选空白处选不到() {
        let v = items(4);
        let r = RECT {
            left: pad() + cell_w() * 4,
            top: grid_top() + cell_h() * 3,
            right: pad() + cell_w() * 5,
            bottom: grid_top() + cell_h() * 4,
        };
        assert!(items_in_rect(&v, 4, &r).is_empty());
    }

    #[test]
    fn 头部三个区域不重叠() {
        let (title, more, close) = head_hits(300);
        assert!(title.right <= more.left);
        assert!(more.right <= close.left);
        // 都在头部高度内
        assert!(close.bottom <= head_h());
    }

    #[test]
    fn 头部命中判定() {
        let w = 300;
        let (title, more, close) = head_hits(w);
        let mid = |r: &RECT| ((r.left + r.right) / 2, (r.top + r.bottom) / 2);
        assert_eq!(head_hit_at(mid(&close).0, mid(&close).1, w, 0), Some(HeadHit::Close));
        assert_eq!(head_hit_at(mid(&more).0, mid(&more).1, w, 0), Some(HeadHit::More));
        // 网格区域不算头部
        assert_eq!(head_hit_at(mid(&title).0, grid_top() + 4, w, 0), None);
    }

    #[test]
    fn 改名热区只包住名字文字() {
        let w = 300;
        let (title, _, _) = head_hits(w);
        let name_w = 60;
        let tr = title_text_rect(w, name_w);
        // 热区就是名字那几个字
        assert_eq!(tr.left, title.left);
        assert_eq!(tr.right, title.left + name_w);
        // 点在名字上才算点标题
        assert_eq!(
            head_hit_at(tr.left + 2, (tr.top + tr.bottom) / 2, w, name_w),
            Some(HeadHit::Title)
        );
        // 名字右边的空白点了没反应
        assert_eq!(
            head_hit_at(tr.right + 20, (tr.top + tr.bottom) / 2, w, name_w),
            None
        );
    }

    #[test]
    fn 图标名最多折两行() {
        let max_w = cell_w() - px(8.0);
        // 短名字一行放得下
        let one = label_lines("系统工具", max_w);
        assert_eq!(one.len(), 1);
        assert_eq!(one[0], "系统工具");
        // 中文长名：折两行，不丢字
        let two = label_lines("嘉立创EDA(专业版)", max_w);
        assert!(two.len() >= 1 && two.len() <= 2, "{two:?}");
        if two.len() == 2 {
            assert_eq!(format!("{}{}", two[0], two[1]).replace(' ', ""), "嘉立创EDA(专业版)");
        }
        // 超长的：第二行必须带省略号收尾
        let mut long = String::new();
        for _ in 0..8 {
            long.push_str("很长的图标名字");
        }
        let cut = label_lines(&long, max_w);
        assert_eq!(cut.len(), 2);
        assert!(cut[1].ends_with('…'), "{cut:?}");
        // 每一行的真实宽度都不能超出格子
        for line in &cut {
            assert!(
                crate::render::measure_exact(line, label_px(), false) <= max_w + 2,
                "行宽超了：{line}"
            );
        }
    }

    #[test]
    fn 图标名行高不会顶到下一格() {
        // 图标 + 名字两行必须落在格子高度里，否则行与行会叠在一起
        let two_lines = px(D_CELL_PAD) + icon_size() + px(D_CELL_GAP)
            + px(D_LABEL_LINE)
            + crate::render::measure_text("图标名", label_px(), false).1;
        assert!(two_lines <= cell_h(), "{two_lines} > {}", cell_h());
    }
}
