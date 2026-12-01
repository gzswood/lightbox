//! 把屏幕边上一条「让给系统」（AppBar / 桌面工具栏）。
//!
//! 场景：长条贴着屏幕某条边（任务栏不在那条边上），最大化窗口会压住它。
//! 这里用任务栏自己那套接口（`SHAppBarMessage`）在那条边登记一条预留带，
//! 系统会把它从该屏工作区里扣掉，最大化窗口的边自然停在长条外侧。
//!
//! 四条边都支持（底部 / 顶部 / 左侧 / 右侧），由 `geom::Edge` 指定。
//!
//! 三条必须守住的规矩：
//! 1. **只在「长条确实贴在屏幕边上」时预留**，一拖离立刻 `ABM_REMOVE`，
//!    否则屏幕边上会留一条点不到、也看不见的空白（用户会以为系统坏了）。
//! 2. 全屏应用（游戏 / 视频）运行时必须释放（`ABN_FULLSCREENAPP`），
//!    不然全屏画面边上会被压出一条黑边。
//! 3. 资源管理器重启后外壳会把所有登记忘掉，得重新 `ABM_NEW` + `ABM_SETPOS`
//!    （见 `invalidate`）。
//!
//! 预留是**整条边**：Windows 的工作区永远是矩形，没法只挖一个缺口。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

use windows::Win32::Foundation::{HWND, LPARAM, RECT};
use windows::Win32::UI::Shell::{
    SHAppBarMessage, ABE_BOTTOM, ABE_LEFT, ABE_RIGHT, ABE_TOP, ABM_NEW, ABM_QUERYPOS, ABM_REMOVE,
    ABM_SETPOS, ABN_FULLSCREENAPP, ABN_POSCHANGED, ABN_STATECHANGE, APPBARDATA,
};
use windows::Win32::UI::WindowsAndMessaging::WM_APP;

use crate::geom::Edge;
use crate::log;

/// 外壳往回发通知用的消息号（wParam = `ABN_*`）。长条的窗口过程里认这个号。
///
/// 别和已有的撞号：长条自己用 `WM_APP+1`（重新摆正），宿主窗口用 `WM_APP+2`
/// （检查更新完成），这里是 `WM_APP+3`，而且只发给长条窗口。
pub const CALLBACK: u32 = WM_APP + 3;

/// 当前登记着的预留带。
///
/// 注意这里**没有**「脏了就当作不存在」这个状态：`band_at()` 只看「这条边是不是
/// 我们占的」，与「要不要重新登记」是两件事。混在一起的后果很严重 ——
/// 自己 `ABM_SETPOS` 会让外壳给我们自己发 `ABN_POSCHANGED`，标记一脏，
/// 布局就会以为那边被别人占了而去 `ABM_REMOVE`，工作区恢复，下一秒又登记，
/// 长条跟着上下跳（v1.0.10 后的实测现象）。
struct Band {
    /// 登记的窗口句柄（存成整数值：`HWND` 里有裸指针，不能直接放进 `static`）
    hwnd: isize,
    /// 系统最终给的矩形（物理像素）
    rc: RECT,
    /// 占的是哪条边
    edge: Edge,
    /// 外壳可能已经忘掉这条登记（资源管理器重启过）：下次必须重走
    /// `ABM_NEW` + `ABM_QUERYPOS` + `ABM_SETPOS`，不能直接拿缓存糊过去
    stale: bool,
}

static BAND: Mutex<Option<Band>> = Mutex::new(None);
/// 全屏应用正在运行：不预留
static SUSPENDED: AtomicBool = AtomicBool::new(false);

fn abe(edge: Edge) -> u32 {
    match edge {
        Edge::Top => ABE_TOP,
        Edge::Bottom => ABE_BOTTOM,
        Edge::Left => ABE_LEFT,
        Edge::Right => ABE_RIGHT,
    }
}

fn data(hwnd: HWND, edge: Edge) -> APPBARDATA {
    APPBARDATA {
        cbSize: std::mem::size_of::<APPBARDATA>() as u32,
        hWnd: hwnd,
        uCallbackMessage: CALLBACK,
        uEdge: abe(edge),
        rc: RECT::default(),
        lParam: LPARAM(0),
    }
}

/// 贴着 `edge`、厚度 `t` 的那条（整条边的全长）
///
/// 也用于「预留没登记成功」时的兜底摆位：全屏应用让位、切屏过渡期拿不到带子时，
/// 长条仍然要贴在自己那条边上，不能凭空飘走。
pub fn band_rect(screen: &RECT, edge: Edge, t: i32) -> RECT {
    match edge {
        Edge::Bottom => RECT {
            left: screen.left,
            top: screen.bottom - t,
            right: screen.right,
            bottom: screen.bottom,
        },
        Edge::Top => RECT {
            left: screen.left,
            top: screen.top,
            right: screen.right,
            bottom: screen.top + t,
        },
        Edge::Left => RECT {
            left: screen.left,
            top: screen.top,
            right: screen.left + t,
            bottom: screen.bottom,
        },
        Edge::Right => RECT {
            left: screen.right - t,
            top: screen.top,
            right: screen.right,
            bottom: screen.bottom,
        },
    }
}

/// 缓存的登记还能直接用吗（窗口没换、外壳没忘、边和厚度都没变）
fn cached_ok(cur: &Option<Band>, hwnd: HWND, edge: Edge, want: &RECT) -> bool {
    match cur {
        Some(c) => c.hwnd == hwnd.0 as isize && !c.stale && c.edge == edge && c.rc == *want,
        None => false,
    }
}

/// 在 `screen`（整块屏幕，物理像素）的 `edge` 边上预留 `thickness` 像素。
///
/// 返回系统给的预留带矩形（长条应该贴进这条带里）；没预留成功就是 `None`。
/// 已经预留过且参数没变时直接返回，**不会**每秒重新 `ABM_SETPOS` 一次 ——
/// 每次 `SETPOS` 外壳都会再发一轮 `ABN_POSCHANGED`，重复调用等于自己吵自己。
pub fn reserve(hwnd: HWND, screen: &RECT, edge: Edge, thickness: i32) -> Option<RECT> {
    if thickness <= 0 || SUSPENDED.load(Ordering::Relaxed) {
        return None;
    }
    // 厚度不能超过屏幕在这条方向上的长度，否则工作区会被吃成负数
    let span = match edge {
        Edge::Top | Edge::Bottom => screen.bottom - screen.top,
        Edge::Left | Edge::Right => screen.right - screen.left,
    };
    if span < thickness {
        return None;
    }
    let want = band_rect(screen, edge, thickness);
    {
        let band = BAND.lock().unwrap();
        if cached_ok(&band, hwnd, edge, &want) {
            return band.as_ref().map(|b| b.rc);
        }
    }
    unsafe {
        // 重复 ABM_NEW 是安全的（已登记过会返回 FALSE），窗口重建 / 外壳重启后
        // 必须再调一次才会重新拿到登记
        let mut d = data(hwnd, edge);
        SHAppBarMessage(ABM_NEW, &mut d);

        let mut q = data(hwnd, edge);
        q.rc = want;
        SHAppBarMessage(ABM_QUERYPOS, &mut q);
        // 尽量按我们要的位置来：外边贴屏幕边、沿边占满、厚度就是长条厚。
        // （那条边如果还有别的工具栏，调用方根本不会走到这里 —— 见 `float_area`）
        q.rc = want;
        SHAppBarMessage(ABM_SETPOS, &mut q);

        let rc = q.rc;
        *BAND.lock().unwrap() = Some(Band {
            hwnd: hwnd.0 as isize,
            rc,
            edge,
            stale: false,
        });
        log::info(&format!(
            "预留带已登记（{edge:?}）：{},{}-{},{}",
            rc.left, rc.top, rc.right, rc.bottom
        ));
        Some(rc)
    }
}

/// 撤销预留（那条边立刻还给系统）
pub fn release() {
    let taken = BAND.lock().unwrap().take();
    if let Some(b) = taken {
        unsafe {
            let mut d = data(HWND(b.hwnd as *mut core::ffi::c_void), b.edge);
            SHAppBarMessage(ABM_REMOVE, &mut d);
        }
        log::info("预留带已撤销");
    }
}

/// 标记「下次必须重新登记」：资源管理器重启过，外壳把登记忘了。
///
/// 不在这里直接 `ABM_SETPOS` —— 这条路径来自外壳线程的 tick，
/// 这时候外壳正在重排，多调一次只会添乱，交给下一秒的 tick。
///
/// **只有「外壳确实忘了」才该调这里**（`ABN_POSCHANGED` 不算 —— 那条
/// 有一半是我们自己 `SETPOS` 引起的，见 `on_notify`）。
pub fn invalidate() {
    if let Some(b) = BAND.lock().unwrap().as_mut() {
        b.stale = true;
    }
}

/// 这块屏幕上有我们登记的预留带吗：返回（哪条边，矩形）。
///
/// `stale` 不影响答案：过时只代表「要重新登记」，不代表「这条边不是我们占的」。
/// 布局靠它判断「这边这个缺口是不是自己让出来的」，判错就会来回跳。
pub fn band_at(screen: &RECT) -> Option<(Edge, RECT)> {
    let band = BAND.lock().unwrap();
    band.as_ref()
        .filter(|b| {
            // 预留带必须整个落在这块屏幕里（多屏时别把隔壁屏的带算进来）
            b.rc.left >= screen.left
                && b.rc.top >= screen.top
                && b.rc.right <= screen.right
                && b.rc.bottom <= screen.bottom
                && b.rc.right > screen.left
                && b.rc.bottom > screen.top
        })
        .map(|b| (b.edge, b.rc))
}

/// 外壳现在记着的布局，跟我们登记的那条对得上吗。
///
/// 对得上 = 工作区在这条边上的边沿，正好是我们预留带的内沿，说明这次
/// `ABN_POSCHANGED` 就是我们自己 `ABM_SETPOS` 的回声，无视它即可；
/// 对不上才是别人动了工具栏/任务栏，需要重新摆一次。
fn self_consistent() -> bool {
    let info = { BAND.lock().unwrap().as_ref().map(|b| (b.edge, b.rc)) };
    let Some((edge, rc)) = info else {
        return true;
    };
    let cheap = crate::geom::work_area_at((rc.left + rc.right) / 2, (rc.top + rc.bottom) / 2);
    let inner = match edge {
        Edge::Bottom => (cheap.work.bottom, rc.top),
        Edge::Top => (cheap.work.top, rc.bottom),
        Edge::Left => (cheap.work.left, rc.right),
        Edge::Right => (cheap.work.right, rc.left),
    };
    (inner.0 - inner.1).abs() <= 2
}

/// 外壳发来的 `ABN_*` 通知（wParam = 通知码，lParam 只在全屏那条有意义）
pub fn on_notify(wparam: usize, lparam: isize) {
    let code = wparam as u32;
    if code == ABN_FULLSCREENAPP {
        let full = lparam != 0;
        if SUSPENDED.swap(full, Ordering::Relaxed) != full {
            if full {
                log::info("有全屏应用在跑：撤销底部预留，免得全屏画面被压出黑边");
                release();
            } else {
                log::info("全屏应用结束：恢复底部预留");
            }
            crate::bar::request_relayout();
        }
    } else if code == ABN_POSCHANGED || code == ABN_STATECHANGE {
        // 这条通知有一半是**我们自己**引起的：`ABM_SETPOS` / `ABM_REMOVE` 都会
        // 改变工作区，外壳随即广播给所有 appbar（包括发起的那个）。
        // 一律当「别人动了」处理会形成死循环：标脏 → 布局以为底部被占 → 撤销 →
        // 工作区恢复 → 再登记 → 再收到通知 …… 长条每秒上下跳一次。
        // 所以先核对工作区：跟我们登记的对得上就无视。
        if !self_consistent() {
            invalidate();
            crate::bar::request_relayout();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `BAND` 是全局的，几个用例并行跑会互相踩，串一下
    static GATE: Mutex<()> = Mutex::new(());

    fn screen() -> RECT {
        RECT {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        }
    }

    /// 没登记时不能谎报「有预留带」，否则长条会以为自己贴着屏幕边
    #[test]
    fn 没登记就没有预留带() {
        let _g = GATE.lock().unwrap();
        release();
        assert!(band_at(&screen()).is_none());
    }

    /// 厚度不合法（<=0 / 比屏幕还长）时不该去登记 —— 那样会把工作区吃成负数
    #[test]
    fn 厚度不合法就不预留() {
        let _g = GATE.lock().unwrap();
        release();
        let hwnd = HWND(std::ptr::null_mut());
        assert!(reserve(hwnd, &screen(), Edge::Bottom, 0).is_none());
        assert!(reserve(hwnd, &screen(), Edge::Bottom, 2000).is_none());
        assert!(reserve(hwnd, &screen(), Edge::Left, 4000).is_none());
    }

    /// 四条边的预留带都要贴在自己那条边上、沿边占满
    #[test]
    fn 四条边的预留带位置() {
        let s = screen();
        let b = band_rect(&s, Edge::Bottom, 60);
        assert_eq!((b.left, b.top, b.right, b.bottom), (0, 1020, 1920, 1080));
        let t = band_rect(&s, Edge::Top, 60);
        assert_eq!((t.left, t.top, t.right, t.bottom), (0, 0, 1920, 60));
        let l = band_rect(&s, Edge::Left, 70);
        assert_eq!((l.left, l.top, l.right, l.bottom), (0, 0, 70, 1080));
        let r = band_rect(&s, Edge::Right, 70);
        assert_eq!((r.left, r.top, r.right, r.bottom), (1850, 0, 1920, 1080));
    }

    /// 标记「外壳忘了登记」只影响要不要重新 `ABM_SETPOS`，
    /// **不能**影响「这条边是不是我们占的」。否则布局会以为那边被别人占了，
    /// 撤销 → 工作区恢复 → 再登记，长条每秒来回跳一次（实测过的回归）。
    #[test]
    fn 登记过时也照样算自己的() {
        let _g = GATE.lock().unwrap();
        release();
        *BAND.lock().unwrap() = Some(Band {
            hwnd: 1,
            rc: RECT {
                left: 0,
                top: 1020,
                right: 1920,
                bottom: 1080,
            },
            edge: Edge::Bottom,
            stale: true,
        });
        assert!(band_at(&screen()).is_some());
        release();
    }

    /// 位置没变、窗口没换、外壳没忘、边没换 → 直接用缓存，不再碰外壳
    #[test]
    fn 参数没变就复用缓存() {
        let _g = GATE.lock().unwrap();
        let hwnd = HWND(1 as *mut core::ffi::c_void);
        let want = band_rect(&screen(), Edge::Bottom, 60);
        assert!(!cached_ok(&None, hwnd, Edge::Bottom, &want));
        let ok = Some(Band {
            hwnd: 1,
            rc: want,
            edge: Edge::Bottom,
            stale: false,
        });
        assert!(cached_ok(&ok, hwnd, Edge::Bottom, &want));
        // 换了窗口
        assert!(!cached_ok(&ok, HWND(2 as *mut core::ffi::c_void), Edge::Bottom, &want));
        // 换了边（同样的矩形不可能，但状态机不能靠矩形碰巧不同来兜底）
        assert!(!cached_ok(&ok, hwnd, Edge::Top, &want));
        // 外壳忘过登记
        let stale = Some(Band {
            hwnd: 1,
            rc: want,
            edge: Edge::Bottom,
            stale: true,
        });
        assert!(!cached_ok(&stale, hwnd, Edge::Bottom, &want));
    }
}
