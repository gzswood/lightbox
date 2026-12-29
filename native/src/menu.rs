//! 右键菜单。
//!
//! 菜单项都带一个动作标签（`Act`），弹出之后按动作派发 —— 不用记「第几项是
//! 哪个功能」，加一项菜单也不会把后面的下标全带偏。

use std::sync::atomic::{AtomicBool, Ordering};

use windows::Win32::Foundation::{HWND, POINT};
use windows::Win32::Graphics::Gdi::{GetSysColor, COLOR_MENU};
use windows::Win32::UI::Input::KeyboardAndMouse::{keybd_event, KEYBD_EVENT_FLAGS, VK_MENU};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, DestroyMenu, GetCursorPos, GetForegroundWindow, GetSystemMetrics,
    SetForegroundWindow, SetMenuItemBitmaps, TrackPopupMenuEx, HMENU, MF_BYPOSITION, MF_CHECKED,
    MF_DISABLED, MF_GRAYED, MF_POPUP, MF_SEPARATOR, MF_STRING, SM_CXMENUCHECK, TPM_NONOTIFY,
    TPM_RETURNCMD, TPM_RIGHTBUTTON,
};

use crate::app::app;
use crate::config::{self, Item};
use crate::icons::MenuGlyph;
use crate::{autostart, desktop, log};

const ID_BASE: usize = 1000;

/// 菜单正开着。菜单是独立窗口，鼠标钩子看到菜单上的点击会以为
/// 「点了面板外面」把面板关了 —— 用这个标记挡一下。
static MENU_OPEN: AtomicBool = AtomicBool::new(false);

/// 菜单是不是正开着
pub fn is_open() -> bool {
    MENU_OPEN.load(Ordering::Relaxed)
}

/// 菜单项触发的动作
#[derive(Clone, Copy, PartialEq, Debug)]
enum Act {
    // 长条
    BoxSettings,
    ToggleTopmost,
    /// 主界面模式 → Dock 模式
    ModeDesktop,
    /// 主界面模式 → 任务栏模式
    ModeTaskbar,
    Autostart,
    DeleteBox,
    NewBox,
    GlobalSettings,
    OpenDataDir,
    SetBoxIcon,
    ResetBoxIcon,
    /// 退出程序
    Exit,
    // 面板头部
    SortByName,
    DissolveBox,
    // 面板里的图标
    OpenItems,
    RevealItem,
    RestoreToDesktop,
    RemoveFromBox,
    Properties,
    /// 重命名（只有一个图标时才有）
    RenameItem,
    /// 复制到剪贴板
    CopyItems,
    /// 从剪贴板粘贴进来
    PasteItems,
    /// 手动刷新图标：丢掉缓存重新向 shell / 目标程序提取
    RefreshIcons,
}

/// 菜单项。`disabled` 的项（比如「盒子名 / 共 N 个图标」这种抬头）画成灰的，
/// 键盘上下键会跳过它们 —— 免得用户按两下箭头才走到真正的操作项。
struct MenuItem {
    text: String,
    checked: bool,
    disabled: bool,
    /// 左侧的小图标（`None` = 不画，但菜单仍会为图标留出位置）
    icon: Option<MenuGlyph>,
    /// 非空就是个二级菜单，点它展开这些子项
    children: Vec<MenuItem>,
    act: Option<Act>,
}

fn item(text: impl Into<String>, act: Act) -> MenuItem {
    MenuItem {
        text: text.into(),
        checked: false,
        disabled: false,
        icon: None,
        children: Vec::new(),
        act: Some(act),
    }
}

/// 二级菜单。子项各自带动作，父项自己不触发任何事。
fn submenu(text: impl Into<String>, children: Vec<MenuItem>) -> MenuItem {
    MenuItem {
        text: text.into(),
        checked: false,
        disabled: false,
        icon: None,
        children,
        act: None,
    }
}

/// 「主界面模式」二级菜单。
///
/// `bar.desktop == true` 就是 Dock 模式（主界面浮在桌面上、贴屏幕边）。
/// 这层映射单独抽出来是因为之前写反过（勾打在了另一项上），
/// 表现是「看着当前模式是任务栏，点 Dock 模式却没反应」。
fn mode_submenu(desktop: bool) -> MenuItem {
    submenu(
        "主界面模式",
        vec![
            item("Dock模式", Act::ModeDesktop).checked(desktop),
            item("任务栏模式", Act::ModeTaskbar).checked(!desktop),
        ],
    )
    .icon(MenuGlyph::Mode)
}

fn header(text: impl Into<String>) -> MenuItem {
    MenuItem {
        text: text.into(),
        checked: false,
        disabled: true,
        icon: None,
        children: Vec::new(),
        act: None,
    }
}

/// 分隔线（文字为空即视为分隔线）
fn sep() -> MenuItem {
    MenuItem {
        text: String::new(),
        checked: false,
        disabled: false,
        icon: None,
        children: Vec::new(),
        act: None,
    }
}

impl MenuItem {
    fn checked(mut self, on: bool) -> Self {
        self.checked = on;
        self
    }

    fn icon(mut self, g: MenuGlyph) -> Self {
        self.icon = Some(g);
        self
    }

    /// 置灰（不点不动）。「粘贴」在没有可粘贴的内容时就是这么显示的：
    /// 留着这一项，用户才知道这里有粘贴，只是当下没东西可粘。
    fn disabled(mut self, on: bool) -> Self {
        self.disabled = on;
        self
    }
}

/// 把本进程提到前台。
///
/// 长条是 WS_EX_NOACTIVATE 的：点它**不会**激活本进程，所以直接
/// SetForegroundWindow 会被系统拒绝，菜单也就拿不到键盘焦点（方向键选不了项）。
/// 「按一下假 ALT」是系统认可的通行办法 —— 系统看到 ALT 键事件就放开前台权限。
pub fn grab_foreground(hwnd: HWND) {
    unsafe {
        let _ = SetForegroundWindow(hwnd);
        if GetForegroundWindow() != hwnd {
            let _ = keybd_event(VK_MENU.0 as u8, 0, KEYBD_EVENT_FLAGS(0), 0);
            let _ = keybd_event(VK_MENU.0 as u8, 0, KEYBD_EVENT_FLAGS(0x0002), 0);
            let _ = SetForegroundWindow(hwnd);
        }
    }
}

/// 系统菜单的底色和图标该用的颜色。
///
/// 菜单是系统画的，颜色只能问系统：`COLOR_MENU` 在浅色主题是浅灰、深色主题是深灰。
/// 图标蓝色跟着底色的明暗走（`accent_on`），深底用亮蓝、浅底用深蓝。
fn menu_colors() -> ((u8, u8, u8), (u8, u8, u8)) {
    let c = unsafe { GetSysColor(COLOR_MENU) };
    let bg = (
        (c & 0xff) as u8,
        ((c >> 8) & 0xff) as u8,
        ((c >> 16) & 0xff) as u8,
    );
    (bg, crate::theme::accent_on(bg))
}

/// 菜单左侧图标位的边长（跟系统的勾选标记同宽，正好塞进去不被裁）
fn menu_icon_size() -> i32 {
    unsafe { GetSystemMetrics(SM_CXMENUCHECK) }.clamp(12, 40)
}

/// 给第 `pos` 项贴上图标位图
fn set_image(menu: HMENU, pos: usize, g: MenuGlyph, bg: (u8, u8, u8), fg: (u8, u8, u8)) {
    let Some(hb) = crate::icons::menu_bitmap(g, menu_icon_size(), bg, fg) else {
        return;
    };
    unsafe {
        // 两个槽位给同一张：这些项都不打勾，省得「勾选状态换一张图」
        let _ = SetMenuItemBitmaps(menu, pos as u32, MF_BYPOSITION, Some(hb), Some(hb));
    }
}

/// 递归建菜单。叶子项按出现顺序拿 id（`ID_BASE + n`），
/// 返回值里这张表就能把 cmd 反查回动作 —— 二级菜单的项也在其中。
fn build_menu(items: &[MenuItem], acts: &mut Vec<Option<Act>>) -> Option<HMENU> {
    unsafe {
        let menu = CreatePopupMenu().ok()?;
        let (bg, fg) = menu_colors();
        let mut pos = 0usize;
        for it in items {
            if it.text.is_empty() {
                let _ = AppendMenuW(menu, MF_SEPARATOR, 0, &windows::core::HSTRING::from(""));
                pos += 1;
                continue;
            }
            if !it.children.is_empty() {
                let sub = build_menu(&it.children, acts)?;
                let mut flags = MF_POPUP;
                if it.disabled {
                    flags |= MF_GRAYED | MF_DISABLED;
                }
                // MF_POPUP 时第三个参数是**子菜单句柄**，不是 id
                let _ = AppendMenuW(
                    menu,
                    flags,
                    sub.0 as usize,
                    &windows::core::HSTRING::from(it.text.as_str()),
                );
                if let Some(g) = it.icon {
                    set_image(menu, pos, g, bg, fg);
                }
                pos += 1;
                continue;
            }
            let mut flags = MF_STRING;
            if it.checked {
                flags |= MF_CHECKED;
            }
            if it.disabled {
                flags |= MF_GRAYED | MF_DISABLED;
            }
            let id = ID_BASE + acts.len();
            acts.push(it.act);
            let _ = AppendMenuW(
                menu,
                flags,
                id,
                &windows::core::HSTRING::from(it.text.as_str()),
            );
            if let Some(g) = it.icon {
                set_image(menu, pos, g, bg, fg);
            }
            pos += 1;
        }
        Some(menu)
    }
}

/// 给别处自己建的菜单项贴图标（托盘菜单就是这么用的，按位置第几项）
pub fn attach_icon(menu: HMENU, position: usize, g: MenuGlyph) {
    let (bg, fg) = menu_colors();
    set_image(menu, position, g, bg, fg);
}

/// 在光标处弹一个菜单，返回被选中的动作（None = 用户取消）
fn popup(items: &[MenuItem]) -> Option<Act> {
    unsafe {
        let mut acts: Vec<Option<Act>> = Vec::new();
        let menu = build_menu(items, &mut acts)?;
        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        // 用隐藏的宿主窗口当菜单 owner：长条是 WS_EX_NOACTIVATE 的，
        // 拿它当 owner 菜单拿不到键盘焦点。
        let owner = app().hwnd.lock().unwrap().unwrap_or_default();
        grab_foreground(owner);
        MENU_OPEN.store(true, Ordering::Relaxed);
        let cmd = TrackPopupMenuEx(
            menu,
            (TPM_RIGHTBUTTON | TPM_RETURNCMD | TPM_NONOTIFY).0,
            pt.x,
            pt.y,
            owner,
            None,
        );
        MENU_OPEN.store(false, Ordering::Relaxed);
        // DestroyMenu 会连子菜单一起销毁
        let _ = DestroyMenu(menu);
        if cmd.0 == 0 {
            return None;
        }
        acts.get(cmd.0 as usize - ID_BASE).copied().flatten()
    }
}

/// 长条上某个分段的右键菜单
pub fn box_menu(idx: usize) {
    let cfg = app().cfg.lock().unwrap().clone();
    let Some(b) = cfg.boxes.get(idx) else { return };
    let name = b.name.clone();
    let id = b.id.clone();
    let topmost = app().cfg.lock().unwrap().bar.topmost;
    let desktop = app().cfg.lock().unwrap().bar.desktop;
    let count = config::count_items(&id);

    let picked = popup(&[
        header(name.clone()),
        header(format!("共 {count} 个图标")),
        sep(),
        item("设置图标…", Act::SetBoxIcon),
        item("恢复默认图标", Act::ResetBoxIcon),
        sep(),
        item("置顶", Act::ToggleTopmost).checked(topmost),
        item("开机自启", Act::Autostart).checked(autostart::enabled()),
        mode_submenu(desktop),
        item("设置…", Act::BoxSettings).icon(MenuGlyph::Settings),
        sep(),
        item("新建收纳盒", Act::NewBox).icon(MenuGlyph::NewBox),
        item("解散收纳盒（图标放回桌面）", Act::DissolveBox).icon(MenuGlyph::Dissolve),
        item("删除收纳盒", Act::DeleteBox).icon(MenuGlyph::Delete),
        sep(),
        item("退出", Act::Exit),
    ]);
    match picked {
        Some(Act::BoxSettings) => {
            crate::settings::open(Some(&id));
        }
        Some(Act::ToggleTopmost) => {
            let mut g = app().cfg.lock().unwrap();
            g.bar.topmost = !g.bar.topmost;
            config::save(&g);
            drop(g);
            crate::bar::refresh();
        }
        Some(Act::ModeDesktop) => set_desktop_mode(true),
        Some(Act::ModeTaskbar) => set_desktop_mode(false),
        Some(Act::Autostart) => toggle_autostart(),
        Some(Act::SetBoxIcon) => {
            set_box_icon(&id);
        }
        Some(Act::ResetBoxIcon) => {
            let mut g = app().cfg.lock().unwrap();
            let Some(b) = g.boxes.iter_mut().find(|b| b.id == id) else {
                return;
            };
            if b.icon.is_none() {
                return;
            }
            b.icon = None;
            config::save(&g);
            drop(g);
            crate::bar::refresh();
            crate::panel::reload();
        }
        Some(Act::NewBox) => add_box(),
        Some(Act::DissolveBox) => {
            if count == 0 {
                return;
            }
            if !confirm(&format!(
                "「{name}」里的 {count} 个图标会被放回桌面，盒子保留为空。\n\n确定要解散吗？"
            )) {
                return;
            }
            let (n, bad) = config::restore_all(&id);
            crate::bar::refresh();
            crate::panel::reload();
            log::info(&format!("解散收纳盒：{n} 个图标已放回桌面（失败 {bad}）"));
            if bad > 0 {
                warn(&format!(
                    "有 {bad} 个图标没能放回桌面（文件可能正被其他程序占用）。\n盒子里的图标保持原样，稍后再试一次即可。"
                ));
            }
        }
        Some(Act::DeleteBox) => {
            if count > 0 {
                warn(&format!(
                    "这个收纳盒里还有 {count} 个图标。\n请先「解散收纳盒」把图标放回桌面，再删除。"
                ));
                return;
            }
            let mut g = app().cfg.lock().unwrap();
            config::remove_box(&mut g, &id);
            drop(g);
            crate::bar::refresh();
            crate::hotkey::refresh();
        }
        Some(Act::Exit) => {
            crate::app::quit();
        }
        _ => {}
    }
}

/// 切换主界面模式（`true` = Dock 模式，`false` = 任务栏模式）。
/// 已经是目标模式就什么都不做 —— 菜单里两项是互斥的，点到当前项不该再刷一次。
pub fn set_desktop_mode(desktop: bool) {
    let mut g = app().cfg.lock().unwrap();
    if g.bar.desktop == desktop {
        return;
    }
    g.bar.desktop = desktop;
    if desktop {
        // 刚切到 Dock 模式：清掉旧坐标，让长条落到默认位置（选中的那条边、居中）。
        // 选的那条边如果正被任务栏占着，换一条能用的（设置页里那项是灰的，
        // 但菜单里没有选边的入口，这里替他兜住）。
        g.bar.x = 0;
        g.bar.y = 0;
        let e = g.bar.dock.edge().free_dock(crate::taskbar::edge());
        if let Some(side) = config::DockSide::of(e) {
            g.bar.dock = side;
        }
    }
    config::save(&g);
    let bar = g.bar.clone();
    drop(g);
    crate::bar::refresh();
    // 设置页开着的话，把草稿里的模式同步过来，免得随后点「应用」又把模式改回去
    crate::settings::sync_bar_mode(&bar);
    log::info(if desktop {
        "已切换到 Dock 模式"
    } else {
        "已切换到任务栏模式"
    });
}

/// 模式切换（菜单 / 快捷键共用）：任务栏模式 ⇄ Dock 模式
pub fn toggle_desktop_mode() {
    let cur = app().cfg.lock().unwrap().bar.desktop;
    set_desktop_mode(!cur);
}

/// 切换开机自启（盒子和托盘菜单共用）
fn toggle_autostart() {
    let want = !autostart::enabled();
    match autostart::set(want) {
        Ok(()) => log::info(&format!("开机自启已{}", if want { "打开" } else { "关闭" })),
        Err(e) => {
            log::info(&format!("开机自启设置失败：{e}"));
            warn(&format!("开机自启设置失败：{e}"));
        }
    }
}

/// 给收纳盒挑一个自定义图标（只接受 .ico）。
///
/// 流程：系统文件对话框（主线程、模态）→ 校验扩展名 → 用 `LoadImageW` 把 .ico
/// 转成 64×64 的 PNG data URL 存进配置。存 data URL 而不是存路径，是因为渲染
/// 层要的是可以直接贴到画布上的位图，存路径就得多一层「读文件 + 失败兜底」。
fn set_box_icon(id: &str) {
    // 盒子可能已经被删了 —— 先探一下，没这个盒子就别弹对话框
    {
        let cfg = app().cfg.lock().unwrap();
        if !cfg.boxes.iter().any(|b| b.id == id) {
            return;
        }
    }
    let owner = app().hwnd.lock().unwrap().unwrap_or_default();
    let Some(path) = crate::iconpick::pick_ico(owner, "选择收纳盒图标（.ico）") else {
        return; // 用户取消
    };
    // 第二道过滤：用户可以在对话框里手打文件名绕过过滤器
    if !path.is_file() {
        warn("文件不存在");
        return;
    }
    if !crate::iconpick::is_ico(&path) {
        warn("只支持 .ico 图标文件");
        return;
    }
    let Some(url) = crate::icons::ico_file_data_url(&path, 64) else {
        warn("这个 .ico 文件读不出图标（可能已损坏）");
        return;
    };
    {
        let mut g = app().cfg.lock().unwrap();
        let Some(b) = g.boxes.iter_mut().find(|b| b.id == id) else {
            return;
        };
        b.icon = Some(url);
        config::save(&g);
    }
    crate::bar::refresh();
    crate::panel::reload();
}

/// 一个简短的提示框（菜单已经收起来了，只能靠系统提示框告知用户）。
/// 走 `dialog` 统一入口：owner 自动挑置顶的面板，弹窗才不会被面板压住。
fn warn(text: &str) {
    crate::dialog::tell(None, text);
}

/// 二次确认：点「确定」返回 true，「取消」/ 关掉窗口返回 false。
/// 解散会把图标真的搬回桌面，不可撤销，所以每个入口都先问一句。
fn confirm(text: &str) -> bool {
    crate::dialog::ask(None, text)
}

/// 长条空白处（非分段）的右键菜单
pub fn bar_menu() {
    let picked = popup(&[
        item("新建收纳盒", Act::NewBox).icon(MenuGlyph::NewBox),
        sep(),
        item("设置…", Act::GlobalSettings).icon(MenuGlyph::Settings),
        sep(),
        item("打开数据目录", Act::OpenDataDir),
        sep(),
        item("退出", Act::Exit),
    ]);
    match picked {
        Some(Act::NewBox) => add_box(),
        Some(Act::GlobalSettings) => {
            crate::settings::open(None);
        }
        Some(Act::OpenDataDir) => {
            let dir = config::root_dir();
            let _ = desktop::shell_open(&dir.to_string_lossy());
        }
        Some(Act::Exit) => {
            crate::app::quit();
        }
        _ => {}
    }
}

/// 新建一个收纳盒，长条随之多一个分段
pub fn add_box() {
    let mut g = app().cfg.lock().unwrap();
    let n = g.boxes.len() + 1;
    let name = format!("收纳盒 {n}");
    config::add_box(&mut g, &name);
    drop(g);
    crate::bar::refresh();
    crate::hotkey::refresh();
    // 新盒子在长条末尾，滚过去让它露出来
    crate::bar::scroll_to_end();
}

/// 面板头部的「⋯」菜单：只放和「这一盒的内容」有关的动作。
/// 盒子本身的增删改在长条分段的右键菜单里。
///
/// `with_paste` 只有**面板空白处右键**才传 true —— 空盒子没有图标可点，
/// 那是唯一能把复制好的快捷方式粘进来的入口。「⋯」按钮上不出现「粘贴」。
pub fn panel_header_menu(box_id: &str, with_paste: bool) {
    let count = config::count_items(box_id);
    let mut menu: Vec<MenuItem> = Vec::new();
    if with_paste {
        menu.push(
            item("粘贴", Act::PasteItems)
                .icon(MenuGlyph::Paste)
                .disabled(!crate::clip::can_paste()),
        );
        menu.push(sep());
    }
    menu.push(item("刷新图标", Act::RefreshIcons));
    menu.push(item("按名称排序", Act::SortByName));
    menu.push(item("解散收纳盒", Act::DissolveBox));
    let picked = popup(&menu);
    match picked {
        Some(Act::PasteItems) => paste_into(box_id),
        Some(Act::SortByName) => {
            let mut g = app().cfg.lock().unwrap();
            config::sort_by_name(&mut g, box_id);
            drop(g);
            crate::panel::reload();
            log::info(&format!("盒子 {box_id} 已按名称排序"));
        }
        Some(Act::RefreshIcons) => refresh_box_icons(box_id),
        Some(Act::DissolveBox) => {
            if count == 0 {
                return;
            }
            if !confirm(&format!(
                "这个收纳盒里的 {count} 个图标会被放回桌面，盒子保留为空。\n\n确定要解散吗？"
            )) {
                return;
            }
            let (n, bad) = config::restore_all(box_id);
            crate::bar::refresh();
            crate::panel::reload();
            log::info(&format!("解散收纳盒：{n} 个图标已放回桌面（失败 {bad}）"));
            if bad > 0 {
                warn(&format!(
                    "有 {bad} 个图标没能放回桌面（文件可能正被其他程序占用）。\n盒子里的图标保持原样，稍后再试一次即可。"
                ));
            }
        }
        _ => {}
    }
}

/// 面板里图标的右键菜单：对选中集生效（单选一个、多选一批，同一套菜单）
///
/// `box_id` 是面板所属的盒子 —— 粘贴要把剪贴板里的快捷方式拷进这个盒子。
pub fn items_menu(box_id: &str, items: &[Item]) {
    let n = items.len();
    if n == 0 {
        return;
    }
    let mut menu: Vec<MenuItem> = Vec::new();
    if n == 1 {
        menu.push(item(format!("打开 {}", items[0].name), Act::OpenItems));
        menu.push(sep());
        menu.push(item("打开文件所在位置", Act::RevealItem));
    } else {
        menu.push(item(format!("打开全部（{n}）"), Act::OpenItems));
    }
    menu.push(sep());
    // 重命名 / 复制：和资源管理器一样排在「放回桌面」上面。
    // 「粘贴」不在这里 —— 图标上的粘贴和「复制的那个图标怎么办」容易混淆，
    // 粘进盒子统一走面板空白处右键 / 长条分段菜单。
    if n == 1 {
        menu.push(item("重命名", Act::RenameItem).icon(MenuGlyph::Rename));
    }
    menu.push(item("复制", Act::CopyItems).icon(MenuGlyph::Copy));
    menu.push(item("刷新图标", Act::RefreshIcons));
    menu.push(sep());
    if n > 1 {
        menu.push(item(format!("放回桌面（{n}）"), Act::RestoreToDesktop));
        menu.push(item(format!("从盒子移除（{n}）"), Act::RemoveFromBox));
    } else {
        menu.push(item("放回桌面", Act::RestoreToDesktop));
        menu.push(item("从盒子移除", Act::RemoveFromBox));
    }
    if n == 1 {
        menu.push(sep());
        menu.push(item("属性", Act::Properties));
    }

    let picked = popup(&menu);
    match picked {
        Some(Act::OpenItems) => {
            // 一次开一堆程序要先问一句：机器不够快时这一下就把 CPU / 内存
            // 顶满了（尤其是会自己弹浏览器、更新检查的那些），而图标上右键
            // 本来就容易点错行。单个打开不打扰。
            if n > 1
                && !confirm(&format!(
                    "一次打开这 {n} 个程序？\n\n同时启动多个程序会占用大量内存和 CPU，\
                     机器慢的话可能卡上一阵子。\n\n确定全部打开吗？"
                ))
            {
                return;
            }
            // 和面板单击同一套：启动可能被 shell 层同步阻塞（UWP / 提权 / SmartScreen），
            // 全部丢到后台线程，UI 线程立刻收起面板返回。
            // 失败要弹出提示（目标被卸载 / 移走时，只写日志等于毫无反应）。
            let paths: Vec<(String, String)> = items
                .iter()
                .map(|it| (it.path.clone(), it.name.clone()))
                .collect();
            crate::panel::close();
            std::thread::spawn(move || {
                for (p, n) in paths {
                    if let Err(e) = crate::shortcut::open(&p) {
                        log::info(&format!("启动失败：{p}（{e}）"));
                        crate::dialog::tell_launch_error(&n, &e);
                    }
                }
            });
        }
        Some(Act::RevealItem) => {
            // 连点几下会开出好几个资源管理器窗口，1.2 秒内只认第一次
            if !crate::dialog::throttle(
                &format!("reveal:{}", items[0].path),
                std::time::Duration::from_millis(1200),
            ) {
                return;
            }
            // 面板是置顶窗，资源管理器会被压在下面 —— 先让它退一档，
            // 鼠标回到面板时 panel 自己会重新置顶
            crate::dialog::yield_topmost();
            if let Err(e) = crate::shortcut::reveal(&items[0].path) {
                log::info(&format!("打开资源管理器失败：{e}"));
            }
        }
        Some(Act::RestoreToDesktop) => {
            // 先问一句再动手。菜单是右键弹出来的，选错一行图标就没了 ——
            // 放回桌面虽然还能再拖回来，但也是把用户正看着的东西挪走了。
            let msg = if n == 1 {
                format!(
                    "把「{}」放回桌面？\n\n图标会从盒子里移出、重新摆到桌面上。",
                    items[0].name
                )
            } else {
                format!("把这 {n} 个图标放回桌面？\n\n它们都会从盒子里移出、重新摆到桌面上。")
            };
            if !confirm(&msg) {
                return;
            }
            let Some(id) = items.iter().find_map(|it| find_box_id(&it.path)) else {
                return;
            };
            let mut done = 0;
            for it in items {
                match config::restore_to_desktop(&id, &it.file) {
                    Ok(()) => done += 1,
                    Err(e) => log::info(&format!("放回桌面失败：{e}")),
                }
            }
            crate::bar::refresh();
            crate::panel::reload();
            log::info(&format!("已放回 {done} 个图标到桌面"));
        }
        Some(Act::RemoveFromBox) => {
            // 这一项是**真删**（删掉盒子里的快捷方式，程序本身不动），
            // 误点一下就得重新去桌面/开始菜单找回来，所以必须确认。
            let msg = if n == 1 {
                format!(
                    "把「{}」从盒子里移除？\n\n只会删掉盒子里的这个快捷方式：桌面不会再出现它，\
                     程序本身不受影响。\n这个操作无法撤销。",
                    items[0].name
                )
            } else {
                format!(
                    "把这 {n} 个图标从盒子里移除？\n\n只会删掉盒子里的这些快捷方式：桌面不会再出现它们，\
                     程序本身不受影响。\n这个操作无法撤销。"
                )
            };
            if !confirm(&msg) {
                return;
            }
            let Some(id) = items.iter().find_map(|it| find_box_id(&it.path)) else {
                return;
            };
            let mut done = 0;
            for it in items {
                match config::remove_from_box(&id, &it.file) {
                    Ok(()) => done += 1,
                    Err(e) => log::info(&format!("删除失败：{e}")),
                }
            }
            crate::panel::reload();
            log::info(&format!("已从盒子移除 {done} 个图标"));
        }
        Some(Act::Properties) => {
            // 属性框同理：连点会叠出好几个，短时间内只认第一次
            if !crate::dialog::throttle(
                &format!("props:{}", items[0].path),
                std::time::Duration::from_millis(1200),
            ) {
                return;
            }
            crate::dialog::yield_topmost();
            if let Err(e) = crate::shortcut::properties(&items[0].path) {
                log::info(&format!("打开属性失败：{e}"));
            }
            // 这里**不能**立刻 restore：不管 ShellExecute 是同步还是异步返回，
            // 一抬回置顶就可能盖住刚弹出的属性框。让面板保持让位，
            // 等用户点回面板（`panel::restore_topmost`）再恢复。
        }
        Some(Act::RenameItem) => {
            let Some(it) = items.first() else { return };
            // 面板没开着就没地方改名（菜单是从面板弹出来的，正常不会走到这儿）
            let Some(panel) = crate::panel::hwnd() else { return };
            // 输入框摆在**图标名字**那一行（Windows 桌面的样子），不是压在图标上
            let at = crate::panel::item_label_rect(&it.file)
                .or_else(|| crate::panel::item_rect(&it.file))
                .unwrap_or_default();
            crate::rename::open(
                crate::rename::Target::Item {
                    box_id: box_id.to_string(),
                    file: it.file.clone(),
                },
                &it.name,
                at,
                crate::panel::ui_scale(),
                panel,
            );
        }
        Some(Act::CopyItems) => {
            let paths: Vec<String> = items.iter().map(|it| it.path.clone()).collect();
            match crate::clip::set_files(&paths) {
                Ok(()) => log::info(&format!("已复制 {n} 个图标到剪贴板")),
                Err(e) => log::info(&format!("复制失败：{e}")),
            }
        }
        Some(Act::RefreshIcons) => {
            // 只刷新右键选中的这几个图标（用户改了哪个快捷方式的图标就点哪个）
            let paths: Vec<std::path::PathBuf> = items
                .iter()
                .map(|it| std::path::PathBuf::from(&it.path))
                .collect();
            let cleared = crate::icons::invalidate_paths(&paths);
            crate::panel::reload();
            log::info(&format!(
                "刷新图标：清掉 {cleared} 条缓存，重新提取 {n} 个图标"
            ));
        }
        // 图标菜单里已经没有「粘贴」了，留着这个分支只是为了让 match 覆盖整个枚举
        Some(Act::PasteItems) => {}
        _ => {}
    }
}

/// 重新提取某个盒子里全部图标的缓存（面板「更多」按钮 / 空白处右键 → 刷新图标）
fn refresh_box_icons(box_id: &str) {
    let dir = config::box_dir(box_id);
    let cleared = crate::icons::invalidate_under(&dir);
    crate::panel::reload();
    log::info(&format!(
        "刷新盒子 {box_id} 全部图标：清掉 {cleared} 条缓存，重新提取"
    ));
}

/// 把剪贴板里的快捷方式粘贴进盒子（图标右键菜单和面板空白处菜单共用）。
///
/// 只认 `.lnk` / `.url`：盒子里装的就是快捷方式，粘别的东西进来也成不了图标。
/// 粘贴是**复制**，源文件留在原地 —— 从别的盒子里拷一个过来，两个盒子都得有。
fn paste_into(box_id: &str) {
    let files = crate::clip::pasteable();
    if files.is_empty() {
        log::info("粘贴：剪贴板里没有快捷方式");
        return;
    }
    let (added, skipped) = config::import_copy(box_id, &files);
    for s in skipped {
        log::info(&format!("粘贴跳过：{s}"));
    }
    if added > 0 {
        crate::panel::reload();
        log::info(&format!("粘贴：{added} 个图标已加入盒子 {box_id}"));
    }
}

/// 这个路径属于哪个盒子
fn find_box_id(path: &str) -> Option<String> {
    let cfg = app().cfg.lock().unwrap().clone();
    let p = std::path::Path::new(path);
    cfg.boxes
        .iter()
        .find(|b| p.starts_with(config::box_dir(&b.id)))
        .map(|b| b.id.clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 主界面模式子菜单的勾必须落在**当前**那一项上
    #[test]
    fn 模式子菜单勾在当前模式上() {
        for desktop in [false, true] {
            let m = mode_submenu(desktop);
            assert_eq!(m.text, "主界面模式");
            assert_eq!(m.children.len(), 2, "子菜单应该只有两项");
            let checked: Vec<&str> = m
                .children
                .iter()
                .filter(|c| c.checked)
                .map(|c| c.text.as_str())
                .collect();
            let want = if desktop { "Dock模式" } else { "任务栏模式" };
            assert_eq!(checked, vec![want], "desktop={desktop} 时勾错了项");

            // 点下去的动作要和文字对得上
            for c in &m.children {
                match c.text.as_str() {
                    "Dock模式" => assert_eq!(c.act, Some(Act::ModeDesktop)),
                    "任务栏模式" => assert_eq!(c.act, Some(Act::ModeTaskbar)),
                    other => panic!("多出来的子项：{other}"),
                }
            }
        }
    }
}
