//! 系统提示框 / 确认框的统一入口。
//!
//! 两个坑都出在「直接调 `MessageBoxW`」上，散在各处写就一定会翻车：
//!
//! 1. **必须压在置顶窗口之上**。面板、任务栏模式下的长条都是 `WS_EX_TOPMOST`
//!    的分层窗口，而 `MessageBoxW` 默认造出来的是普通窗口 —— 一开面板就被盖住，
//!    用户只能看到露在外面的一条白边。所以所有弹窗一律带 `MB_TOPMOST`：
//!    先定层级，再靠 owner 定「归谁管」（模态范围、居中位置）。
//!    以前是靠 owner 继承置顶 + 临时把面板降一档，那套在「设置页置顶」时仍然
//!    会漏（对话框归长条所有，比后激活的设置页低）；`MB_TOPMOST` 一步到位。
//!
//! 2. **一次只允许一个**。MessageBox 的模态只禁用它自己的 owner，用户换个
//!    入口（长条右键 / 面板右键 / 设置页按钮）还能再叠一个，连点能叠出四五个。
//!    这里用一个 `AtomicBool` 闸门，弹窗还开着时后到的请求直接丢掉
//!    （确认框按「取消」处理，也就是什么都不做）。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::HWND;
use windows::Win32::UI::WindowsAndMessaging::{
    GetWindowLongPtrW, MessageBoxW, GWL_EXSTYLE, IDOK, MB_ICONINFORMATION, MB_ICONWARNING, MB_OK,
    MB_OKCANCEL, MB_TOPMOST, WS_EX_TOPMOST,
};

/// 已经有一个系统弹窗开着
static OPEN: AtomicBool = AtomicBool::new(false);

/// 闸门的守卫：无论正常返回还是提前 return，离开作用域都会重新打开
struct Guard;

impl Drop for Guard {
    fn drop(&mut self) {
        OPEN.store(false, Ordering::Release);
    }
}

fn acquire() -> Option<Guard> {
    if OPEN.swap(true, Ordering::AcqRel) {
        None
    } else {
        Some(Guard)
    }
}

/// 系统弹窗正开着。
///
/// 面板的鼠标 / 键盘钩子必须靠它让路：弹窗是**面板的附属窗口**（owner = 面板），
/// 用户点弹窗上的「确定」时，钩子看到的是「在面板外面松开了左键」，
/// 于是给面板发 `WM_CLICK_OUTSIDE` —— 面板一销毁，挂在它下面的 MessageBox
/// 跟着被销毁，`MessageBoxW` 直接返回 0（不是 IDOK）。表现就是
/// 「确认框点确定以后毫无反应」，而且只有从面板进来的入口会这样
/// （设置页进来时面板早就关了，钩子根本不存在）。
pub fn is_open() -> bool {
    OPEN.load(Ordering::Acquire)
}

/// owner 的优先级：面板 > 调用方指定 > 长条 > 托盘宿主窗口。
///
/// 面板排第一是有意为之：它一直是 `WS_EX_TOPMOST`，弹窗归它所有才保证画在
/// 它上面 —— 从设置页点「解散收纳盒」时面板通常正开着并压着设置页，
/// 这时若拿设置页当 owner，对话框就会被面板盖掉（原来就是这个毛病）。
fn pick_owner(owner: Option<HWND>) -> Option<HWND> {
    if let Some(p) = crate::panel::hwnd() {
        if is_topmost(p) {
            return Some(p);
        }
    }
    if owner.is_some() {
        return owner;
    }
    if let Some(b) = crate::bar::hwnd() {
        return Some(b);
    }
    *crate::app::app().hwnd.lock().unwrap()
}

fn is_topmost(h: HWND) -> bool {
    unsafe { (GetWindowLongPtrW(h, GWL_EXSTYLE) as u32) & WS_EX_TOPMOST.0 != 0 }
}

/// 只报「事情办成了」的告知框：一个「确定」，信息图标。
///
/// **不挂 owner**（居中在屏幕中央，而不是贴在某条长条上），也不进
/// `pick_owner` 那套优先级 —— 自动更新完成时窗口刚建好、用户还没动过鼠标，
/// 这时候弹在屏幕中间最像「系统给了个结果」，而不是某个窗口的附属动作。
pub fn inform(title: &str, msg: &str) {
    let Some(_guard) = acquire() else { return };
    unsafe {
        MessageBoxW(
            None,
            &windows::core::HSTRING::from(msg),
            &windows::core::HSTRING::from(title),
            MB_OK | MB_ICONINFORMATION | MB_TOPMOST,
        );
    }
}

/// 提示框：只有一个「确定」。已经有弹窗开着时直接忽略（不排队、不叠窗）。
pub fn tell(owner: Option<HWND>, msg: &str) {
    let Some(_guard) = acquire() else { return };
    let owner = pick_owner(owner);
    unsafe {
        MessageBoxW(
            owner,
            &windows::core::HSTRING::from(msg),
            &windows::core::HSTRING::from("LightBox"),
            MB_OK | MB_ICONWARNING | MB_TOPMOST,
        );
    }
}

/// 启动失败的提示框。
///
/// 面板 / 右键菜单以前只把失败写进日志，用户看到的就是「点了一下，
/// 什么都没发生」。这里按系统那套说法给个明确提示：目标程序不在了
/// （卸载 / 移动 / 删除）和非「不存在」类失败分开措辞。
pub fn tell_launch_error(name: &str, err: &str) {
    let msg = if err.contains("不存在") {
        format!(
            "找不到 \"{name}\"。\n\n\
             快捷方式指向的程序可能已被卸载、移动或删除。\n\
             可以右键这个图标选择「删除」把它清理掉。"
        )
    } else {
        format!("无法启动 \"{name}\"。\n\n{err}")
    };
    tell(None, &msg);
}

/// 确认框：点「确定」返回 true；点「取消」、直接关窗、或者已有弹窗开着
/// （说明用户连点了两下）都返回 false —— 一律当作「不动手」。
pub fn ask(owner: Option<HWND>, msg: &str) -> bool {
    let Some(_guard) = acquire() else { return false };
    let owner = pick_owner(owner);
    unsafe {
        MessageBoxW(
            owner,
            &windows::core::HSTRING::from(msg),
            &windows::core::HSTRING::from("LightBox"),
            MB_OKCANCEL | MB_ICONWARNING | MB_TOPMOST,
        ) == IDOK
    }
}

/// 同一个动作在 `window` 内只放行一次。
///
/// 打开资源管理器 / 属性框这类「交给别的进程」的动作不做模态，连点就会开
/// 出好几个窗口，靠这个闸门挡住重复的那几下。
pub fn throttle(action: &str, window: Duration) -> bool {
    static LAST: OnceLock<Mutex<Option<(String, Instant)>>> = OnceLock::new();
    let m = LAST.get_or_init(|| Mutex::new(None));
    let now = Instant::now();
    let mut g = m.lock().unwrap();
    if let Some((key, at)) = g.as_ref() {
        if key == action && now.duration_since(*at) < window {
            return false;
        }
    }
    *g = Some((action.to_string(), now));
    true
}

/// 让面板暂时退出置顶，给系统属性框 / 资源管理器让路。
///
/// 条件是**面板下次被鼠标碰到时自动回到置顶**（见 `panel::restore_topmost`）：
/// 属性框是同步的、关掉就回来；资源管理器是异步的，只能等用户回面板再抬。
pub fn yield_topmost() {
    crate::panel::lower_topmost();
}
