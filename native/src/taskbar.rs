//! 任务栏：找到它、量出它、把长条贴进去。
//!
//! 「嵌入任务栏」在两个系统上是两件完全不同的事：
//!  · Win10：`Shell_TrayWnd` 是普通窗口容器，子窗口挂上去既能画出来也能收到鼠标消息；
//!  · Win11：任务栏交给 XAML / DirectComposition 岛屿渲染，`Shell_TrayWnd` 只剩个壳。
//!    子窗口挂得上去、画得出来，**但鼠标消息全被任务栏的合成层吃掉**：
//!    点不动、拖不动、右键也弹不出来，只能删配置才救回来（老版本实测复现）。
//!
//! 所以 Win11 走「置顶贴条」：不 SetParent，做顶层窗口贴在任务栏那一条里，
//! 并把任务栏设成贴条的 **owner**（不是 parent）—— 被拥有的窗口永远压在 owner 之上，
//! 而且仍然是顶层窗口、鼠标点击正常。只置顶是不够的：任务栏自己也是 topmost，
//! 点一下任务栏系统就把它提到置顶带最前面，贴条会被盖住。

use std::sync::OnceLock;

use windows::Win32::Foundation::{HWND, POINT, RECT};
use windows::Win32::Graphics::Gdi::ClientToScreen;
use windows::Win32::System::Registry::{
    RegCloseKey, RegOpenKeyExW, RegQueryValueExW, HKEY, HKEY_LOCAL_MACHINE, KEY_QUERY_VALUE,
    REG_VALUE_TYPE,
};
use windows::Win32::UI::WindowsAndMessaging::{
    FindWindowExW, FindWindowW, GetAncestor, GetWindow, GetWindowRect, SetParent, SetWindowLongPtrW,
    GA_PARENT, GWLP_HWNDPARENT, GW_OWNER,
};

use crate::geom::Edge;
use crate::util::wide;

/// 是不是 Windows 11（build >= 22000）。结果缓存，进程内只查一次。
///
/// 用注册表里的 `CurrentBuildNumber` 判断，比 `GetVersionEx` 可靠：
/// 后者在有兼容性清单的进程里会被「谎报」成旧版本。
pub fn is_win11() -> bool {
    static CACHE: OnceLock<bool> = OnceLock::new();
    *CACHE.get_or_init(|| build_number() >= 22000)
}

/// Windows 构建号（读不到就当 0）
fn build_number() -> u32 {
    unsafe {
        let path = wide(r"SOFTWARE\Microsoft\Windows NT\CurrentVersion");
        let mut hkey = HKEY::default();
        let rc = RegOpenKeyExW(
            HKEY_LOCAL_MACHINE,
            windows::core::PCWSTR(path.as_ptr()),
            None,
            KEY_QUERY_VALUE,
            &mut hkey,
        );
        if rc != windows::Win32::Foundation::ERROR_SUCCESS {
            return 0;
        }
        let name = wide("CurrentBuildNumber");
        let mut buf = [0u16; 32];
        let mut cb: u32 = (buf.len() * 2) as u32;
        let mut ty = REG_VALUE_TYPE::default();
        let rc = RegQueryValueExW(
            hkey,
            windows::core::PCWSTR(name.as_ptr()),
            None,
            Some(&mut ty),
            Some(buf.as_mut_ptr() as *mut u8),
            Some(&mut cb),
        );
        let _ = RegCloseKey(hkey);
        if rc != windows::Win32::Foundation::ERROR_SUCCESS {
            return 0;
        }
        let len = (cb as usize / 2).min(buf.len());
        let end = buf[..len].iter().position(|c| *c == 0).unwrap_or(len);
        String::from_utf16_lossy(&buf[..end]).trim().parse().unwrap_or(0)
    }
}

/// 主任务栏窗口（`Shell_TrayWnd`）
pub fn taskbar() -> Option<HWND> {
    unsafe {
        let cls = wide("Shell_TrayWnd");
        FindWindowW(
            windows::core::PCWSTR(cls.as_ptr()),
            windows::core::PCWSTR::null(),
        )
        .ok()
    }
}

/// 任务栏托盘区（`TrayNotifyWnd`）的矩形
///
/// 那条边上的排位一律不许越过它，否则就是把用户正在看的时间/通知盖住了。
/// 取不到（Win11 任务栏交给 XAML 岛渲染、自动隐藏、语言版本差异）就返回 `None`，
/// 调用方退回「整条任务栏」，至少不会算出更差的结果。
fn tray_rect() -> Option<RECT> {
    unsafe {
        let tb = taskbar()?;
        let cls = wide("TrayNotifyWnd");
        let h = FindWindowExW(
            Some(tb),
            None,
            windows::core::PCWSTR(cls.as_ptr()),
            windows::core::PCWSTR::null(),
        )
        .ok()?;
        if !windows::Win32::UI::WindowsAndMessaging::IsWindowVisible(h).as_bool() {
            return None;
        }
        let mut r = RECT::default();
        GetWindowRect(h, &mut r).ok()?;
        Some(r)
    }
}

/// 托盘的左边界（底部 / 顶部任务栏用）
pub fn tray_left() -> Option<i32> {
    tray_rect().map(|r| r.left)
}

/// 托盘的上边界（左侧 / 右侧任务栏用：竖着排时托盘在最下头）
pub fn tray_top() -> Option<i32> {
    tray_rect().map(|r| r.top)
}

/// 任务栏里「任务按钮区」的矩形（固定图标 + 正在运行的程序按钮）。
///
/// Win10：任务按钮都在 `Shell_TrayWnd` → `ReBarWindow32` → `MSTaskSwWClass` 里。
/// Win11 的 XAML 任务栏没有这套子窗口，取不到就返回 `None`。
fn task_buttons_rect() -> Option<RECT> {
    unsafe {
        let tb = taskbar()?;
        let cls_bar = wide("ReBarWindow32");
        let rebar = FindWindowExW(
            Some(tb),
            None,
            windows::core::PCWSTR(cls_bar.as_ptr()),
            windows::core::PCWSTR::null(),
        )
        .ok()?;
        let cls_task = wide("MSTaskSwWClass");
        let h = FindWindowExW(
            Some(rebar),
            None,
            windows::core::PCWSTR(cls_task.as_ptr()),
            windows::core::PCWSTR::null(),
        )
        .ok()?;
        if !windows::Win32::UI::WindowsAndMessaging::IsWindowVisible(h).as_bool() {
            return None;
        }
        let mut r = RECT::default();
        GetWindowRect(h, &mut r).ok()?;
        Some(r)
    }
}

/// 任务栏里「胶囊能贴的最左边界」（避开左侧的开始按钮 / 固定图标）。
///
/// Win10：任务按钮区（`MSTaskSwWClass`）的左沿正好是「开始按钮 + 固定图标」的右边界。
/// 胶囊排到它左边就会盖住开始菜单。Win11 的 XAML 任务栏没有这套子窗口，
/// 拿不到就返回 `None`（调用方退回任务栏左沿 —— Win11 开始按钮居中，
/// 左侧基本没有固定图标，贴到那里是安全的）。
pub fn left_limit() -> Option<i32> {
    task_buttons_rect().map(|r| r.left)
}

/// 任务栏那一条：矩形 + 贴着哪条屏幕边。
///
/// 有了 `edge`，长条就知道该横排还是竖排、该往哪个方向让位。
#[derive(Clone, Copy, Debug)]
pub struct Strip {
    /// 可用带矩形（物理像素；Win11 已扣掉任务栏自己那 1px 描边）
    pub rect: RECT,
    /// 贴着的屏幕边
    pub edge: Edge,
}

/// 任务栏占的那一条（物理像素）。
///
/// 四条边都认，但必须是「真的贴着屏幕边、横跨/纵跨整屏」的那一条 ——
/// 自动隐藏（被推到屏幕外）的任务栏不成立，这时长条不能往里嵌。
pub fn strip() -> Option<Strip> {
    let tb = taskbar()?;
    let mut r = RECT::default();
    unsafe {
        GetWindowRect(tb, &mut r).ok()?;
    }
    let mon = crate::geom::monitors()
        .into_iter()
        .find(|m| {
            r.left >= m.rect.left && r.right <= m.rect.right && r.bottom <= m.rect.bottom
        })
        .or_else(|| {
            crate::geom::monitors()
                .into_iter()
                .find(|m| r.left < m.rect.right && r.right > m.rect.left)
        })?;
    let sw = mon.rect.right - mon.rect.left;
    let sh = mon.rect.bottom - mon.rect.top;
    let w = r.right - r.left;
    let h = r.bottom - r.top;
    // Win11：`Shell_TrayWnd` 的窗口矩形比它**画出来的那条**高 1px —— 顶上那一行是
    // 任务栏自己的描边（实测：任务栏 71..118，其中 71 是 1px 灰描边，72..118 才是底）。
    // 贴条压到描边行上，就会在任务栏上沿露出一条、看着「比任务栏高一点点」。
    // 所以把可用带往里收 1px。Win10 没有这行描边。
    let d = if is_win11() { 1 } else { 0 };

    // ① 底部：底边贴屏幕底、上沿正好是工作区下沿、横跨整屏
    if (r.bottom - mon.rect.bottom).abs() <= 1
        && (r.top - mon.work.bottom).abs() <= 1
        && w * 10 >= sw * 9
    {
        return Some(Strip {
            rect: RECT {
                left: r.left,
                top: r.top + d,
                right: r.right,
                bottom: r.bottom,
            },
            edge: Edge::Bottom,
        });
    }
    // ② 顶部：顶边贴屏幕顶、下沿正好是工作区上沿、横跨整屏
    if (r.top - mon.rect.top).abs() <= 1
        && (r.bottom - mon.work.top).abs() <= 1
        && w * 10 >= sw * 9
    {
        return Some(Strip {
            rect: RECT {
                left: r.left,
                top: r.top + d,
                right: r.right,
                bottom: r.bottom,
            },
            edge: Edge::Top,
        });
    }
    // ③ 左侧：左边贴屏幕左、右边正好是工作区左沿、纵跨整屏
    if (r.left - mon.rect.left).abs() <= 1
        && (r.right - mon.work.left).abs() <= 1
        && h * 10 >= sh * 9
    {
        return Some(Strip {
            rect: RECT {
                left: r.left + d,
                top: r.top,
                right: r.right,
                bottom: r.bottom,
            },
            edge: Edge::Left,
        });
    }
    // ④ 右侧
    if (r.right - mon.rect.right).abs() <= 1
        && (r.left - mon.work.right).abs() <= 1
        && h * 10 >= sh * 9
    {
        return Some(Strip {
            rect: RECT {
                left: r.left,
                top: r.top,
                right: r.right - d,
                bottom: r.bottom,
            },
            edge: Edge::Right,
        });
    }
    None
}

/// 桌面任务栏现在贴在哪条屏幕边（**只看形状**，不要求它正好卡在工作区边上）。
///
/// 和 `strip()` 的区别：`strip()` 是「长条能不能嵌进去」的判据，任务栏被自动隐藏、
/// 或者被别人的工具栏（我们自己的预留带）挤开时它会返回 `None`；这里只回答
/// 「Windows 任务栏在左边 / 底部 / 右边还是顶部」，用于 Dock 模式选边时的冲突判断。
pub fn edge() -> Option<Edge> {
    let tb = taskbar()?;
    let mut r = RECT::default();
    unsafe {
        GetWindowRect(tb, &mut r).ok()?;
    }
    let (cx, cy) = ((r.left + r.right) / 2, (r.top + r.bottom) / 2);
    let mon = crate::geom::monitors()
        .into_iter()
        .find(|m| {
            cx >= m.rect.left
                && cx < m.rect.right
                && cy >= m.rect.top
                && cy < m.rect.bottom
        })
        .or_else(|| crate::geom::monitors().into_iter().next())?;
    let (w, h) = (r.right - r.left, r.bottom - r.top);
    let (sw, sh) = (
        mon.rect.right - mon.rect.left,
        mon.rect.bottom - mon.rect.top,
    );
    // 横条（宽 ≥ 高）只可能在上 / 下两条边：比谁更近。
    // 不要求距离为 0 —— 任务栏被别的工具栏挤开、或者自动隐藏被推到屏幕外时，
    // 它仍然是「底部任务栏」，这里要照实给出来。
    if w >= h {
        if w * 2 < sw {
            return None; // 又短又粗，不像一条任务栏
        }
        Some(if (mon.rect.bottom - r.bottom).abs() <= (r.top - mon.rect.top).abs() {
            Edge::Bottom
        } else {
            Edge::Top
        })
    } else {
        if h * 2 < sh {
            return None;
        }
        Some(if (r.left - mon.rect.left).abs() <= (mon.rect.right - r.right).abs() {
            Edge::Left
        } else {
            Edge::Right
        })
    }
}

/// 长条在任务栏里能排布的那段区间（沿轴线，物理像素）。
///
/// 底部 / 顶部任务是横着的，区间是左右向；左侧 / 右侧是竖着的，区间是上下向。
/// 两头都要避开：一头是开始按钮和固定图标，另一头是托盘（时间、网络、音量）。
pub fn limits(edge: Edge) -> Option<(i32, i32)> {
    let r = strip()?.rect;
    if edge.vertical() {
        let lo = task_buttons_rect()
            .map(|b| b.top)
            .unwrap_or(r.top + 8)
            .max(r.top + 8);
        let hi = tray_top().unwrap_or(r.bottom - 24) - 4;
        Some((lo, hi))
    } else {
        let lo = left_limit().unwrap_or(r.left + 8).max(r.left + 8);
        let hi = tray_left().unwrap_or(r.right - 24) - 4;
        Some((lo, hi))
    }
}

/// 任务栏客户区原点的屏幕坐标
///
/// Win10 下长条是任务栏的**子窗口**，坐标是相对客户区的；
/// 换算成屏幕坐标要知道客户区 (0,0) 在屏幕的哪儿。
pub fn client_origin() -> Option<POINT> {
    let tb = taskbar()?;
    let mut p = POINT::default();
    unsafe {
        if !ClientToScreen(tb, &mut p).as_bool() {
            return None;
        }
    }
    Some(p)
}

/// 长条现在是不是任务栏的**子窗口**（Win10 的挂法）。
///
/// 定位要用它决定坐标系：子窗口的 `SetWindowPos` 是相对任务栏客户区的。
/// 不能拿「刚才 pin 返回了什么」代替 —— 过渡期里 pin 会被跳过，窗口却还是
/// 老老实实挂在任务栏下面，两者不是一回事。
pub fn is_child_of_taskbar(hwnd: HWND) -> bool {
    let Some(tb) = taskbar() else {
        return false;
    };
    unsafe { GetAncestor(hwnd, GA_PARENT) == tb }
}

/// 把窗口挂进任务栏。
///
/// Win10：真嵌入（`SetParent` 成 `Shell_TrayWnd` 的子窗口）。
/// Win11：贴条 —— 顶层窗口 + 任务栏当 owner + 置顶。
///
/// 返回 false 表示这条路走不通（调用方该退回「浮在桌面上」）。
///
/// **已经挂好就直接返回，不再动手**。这两个动作都是跨进程的同步调用
/// （`SetParent` 要外壳那条线程配合，改 owner 也一样），而长条每秒都在重排 ——
/// 之前每次重排都无条件调一遍，等于每秒朝任务栏线程戳一下。切屏 / 插拔显示器
/// 那几秒外壳正忙着重新排布任务栏，这一戳就成了两边互等，表现是**主界面卡死**
/// （鼠标点不动、托盘菜单也弹不出来）。所以先查现状，只有真的挂错了才改。
pub fn pin(hwnd: HWND) -> bool {
    let Some(tb) = taskbar() else {
        return false;
    };
    unsafe {
        if is_win11() {
            // Win11：**绝对不能**挂成任务栏的子窗口（挂上去就点不动、拖不动）。
            if GetAncestor(hwnd, GA_PARENT) == tb {
                let _ = SetParent(hwnd, None);
            }
            // 已经是任务栏的 owned 窗口了 → 什么都不用做
            if is_owned_by(hwnd, tb) {
                return true;
            }
            // 关键一步：把任务栏设成贴条的 **owner**（不是 parent）。
            SetWindowLongPtrW(hwnd, GWLP_HWNDPARENT, tb.0 as isize);
            is_owned_by(hwnd, tb)
        } else {
            if GetAncestor(hwnd, GA_PARENT) == tb {
                return true;
            }
            if SetParent(hwnd, Some(tb)).is_err() {
                return false;
            }
            GetAncestor(hwnd, GA_PARENT) == tb
        }
    }
}

/// 强制把长条**重新挂一次**（Win10：`SetParent(None)` 再 `SetParent(任务栏)`）。
///
/// 这是 v1.0.8 的行为：那时候每轮重排都无条件 `SetParent`，看着很浪费，但它
/// 有个救命副作用 —— 重新挂一次会让外壳**重建子窗口的重定向表面**，长条的分层
/// 内容被丢掉之后正是靠这一下重新合成上来的。v1.0.9 为了避开切屏时跨进程互等，
/// 改成「已经挂好就别再动」，副作用没了，于是从 v1.0.9 起出现了「远程桌面里
/// 点一下主界面就消失、再也回不来」。
///
/// 所以这里把它留成一个**显式**动作：只在判定「画不出来」时修一次，平时不碰。
pub fn reattach(hwnd: HWND) -> bool {
    let Some(tb) = taskbar() else {
        return false;
    };
    unsafe {
        if is_win11() {
            SetWindowLongPtrW(hwnd, GWLP_HWNDPARENT, tb.0 as isize);
            is_owned_by(hwnd, tb)
        } else {
            let _ = SetParent(hwnd, None);
            let _ = SetParent(hwnd, Some(tb));
            GetAncestor(hwnd, GA_PARENT) == tb
        }
    }
}

/// 窗口的 owner 是不是这个窗口
fn is_owned_by(hwnd: HWND, owner: HWND) -> bool {
    unsafe { GetWindow(hwnd, GW_OWNER).map(|h| h == owner).unwrap_or(false) }
}

/// 把窗口从任务栏里摘出来（变回普通顶层窗口）
///
/// 同上：本来就没挂上去就别调 —— `SetParent` 是跨进程同步调用，能不碰就不碰。
pub fn unpin(hwnd: HWND) {
    unsafe {
        if is_win11() {
            let tb = taskbar().unwrap_or_default();
            let owned = GetWindow(hwnd, GW_OWNER)
                .map(|h| !h.0.is_null())
                .unwrap_or(false);
            // owner 已经失效（任务栏被重启过）时也清一下，但别动别人的 owner
            if owned && (tb.0.is_null() || is_owned_by(hwnd, tb)) {
                SetWindowLongPtrW(hwnd, GWLP_HWNDPARENT, 0);
            }
        } else if GetAncestor(hwnd, GA_PARENT) == taskbar().unwrap_or_default() {
            let _ = SetParent(hwnd, None);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 构建号读得到() {
        // 读不到也别 panic —— 只是拿不到 Win11 判断
        let _ = build_number();
    }

    #[test]
    fn 任务栏能定位() {
        // 本机必然有任务栏
        assert!(taskbar().is_some());
    }
}
