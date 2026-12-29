//! LightBox（原生版）入口。
//!
//! 整个程序只有一个进程、一个消息循环：托盘图标 + 长条窗口 + 弹出面板
//! 全是同一进程里的顶层窗口。没有 WebView2，也没有 Node。

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod appbar;
mod autostart;
mod bar;
mod clip;
mod collate;
mod config;
mod desktop;
mod dialog;
mod dnd;
mod geom;
mod glass;
mod hotkey;
mod http;
mod iconpick;
mod icons;
mod log;
mod menu;
mod panel;
mod picker;
mod rename;
mod render;
mod settings;
mod sha256;
mod shortcut;
mod taskbar;
mod theme;
mod tray;
mod ui;
mod updater;
mod util;

use windows::core::PCWSTR;
use windows::Win32::Foundation::{
    GetLastError, SetLastError, ERROR_ALREADY_EXISTS, HANDLE, WIN32_ERROR,
};
use windows::Win32::System::Ole::OleInitialize;
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::HiDpi::{
    SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};

use crate::app::app;

/// 单实例用的命名互斥体。`.v1` 必须和 0.9.x 保持一致 —— 覆盖升级时
/// 旧实例还没退出，新 exe 才能被正确拦住，不会两套长条同时跑。
const INSTANCE_MUTEX: &str = "Local\\LightBox.SingleInstance.v1";
/// 早期原生试验版用的是没有后缀的名字，一并占住，避免新旧原生实例并存。
const INSTANCE_MUTEX_LEGACY: &str = "Local\\LightBox.SingleInstance";

/// 本次构建的排障标记，启动时写进日志。
///
/// 版本号没升的「测试版」光看 `--version` 分不出来，用户说「问题依旧」时
/// 第一件事就是确认日志里是不是这一版（不是这一版的话，先换 exe 再谈别的）。
const BUILD_TAG: &str = "";

/// 这一版是否**强制**打开诊断日志（正常版本是设置页里那个开关说了算）。
///
/// 远程桌面那轮排障期间它是 true，日志直接写到 exe 同目录的 `lightbox.log`
/// （2 MB 自动轮转）。问题定稿后关掉，免得在日常使用中白白往硬盘写日志；
/// 需要时在设置页勾上「诊断」即可，或用 `--log` / `--debug` 启动临时打开。
const FORCE_DIAG: bool = false;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();

    // `--version`：只打印版本号就退出（排障 / 脚本读取用）。
    // 必须放在单实例判断之前 —— 已经开着 LightBox 时也要能查版本。
    if args.iter().any(|a| a == "--version" || a == "-v") {
        println!("{}", env!("CARGO_PKG_VERSION"));
        return;
    }
    // `--paths`：打印实际使用的目录（配置、收纳、日志）
    if args.iter().any(|a| a == "--paths") {
        let root = config::root_dir();
        println!("数据目录：{}", root.display());
        println!("配置文件：{}", root.join("config.json").display());
        println!("收纳目录：{}", root.join("boxes").display());
        println!("日志文件：{}", root.join("lightbox.log").display());
        // 桌面目录用 Debug 打（带引号）：排障时要看清有没有尾随空格 ——
        // 注册表里的「桌面」值末尾带个空格，目标路径就会变成一个不存在的目录，
        // 「解散收纳盒」把图标搬回桌面就会全部失败且没有任何提示。
        println!("桌面目录：{:?}", crate::desktop::desktop_dir());
        return;
    }
    // `--dump-config`：把读到的配置原样打出来（排障用：看迁移有没有出错）
    // 只读不迁移 —— 排障要看到「文件里现在是什么」，不是「迁移后是什么」
    if args.iter().any(|a| a == "--dump-config") {
        let cfg = config::load_raw();
        match serde_json::to_string_pretty(&cfg) {
            Ok(t) => println!("{t}"),
            Err(e) => println!("序列化失败：{e}"),
        }
        return;
    }
    // `--dissolve <盒名|id>`：逐个探测盒子里的快捷方式能不能搬回桌面（只探测、不动文件）
    if let Some(pos) = args.iter().position(|a| a == "--dissolve") {
        let key = args.get(pos + 1).cloned().unwrap_or_default();
        if key.is_empty() {
            println!("用法：lightbox.exe --dissolve <盒名或盒子 id>");
        } else {
            config::dissolve_probe(&key);
        }
        return;
    }
    // `--check-update`：立刻拉一次版本清单并打印（不连 GUI、不落盘）
    if args.iter().any(|a| a == "--check-update") {
        match updater::probe() {
            Ok(t) => println!("{t}"),
            Err(e) => println!("检查更新失败：{e}"),
        }
        return;
    }
    // `--fetch-update`：把安装包下载到内存里校验一遍（不落盘、不安装），
    // 用来判断「更新失败」卡在哪一步
    if args.iter().any(|a| a == "--fetch-update") {
        match updater::probe_download() {
            Ok(t) => println!("{t}"),
            Err(e) => println!("下载安装包失败：{e}"),
        }
        return;
    }
    // `--apply-update <旧exe> <新文件> <旧PID>`：更新助手。
    //
    // 这是主程序的一份临时副本（在 %TEMP% 里跑），只做「等旧进程退出 → 改名 →
    // 覆盖 → 启动新版」。必须在单实例判断之前返回：旧实例这时可能还没退干净，
    // 抢它的互斥体会让助手自己先退出。
    if let Some(pos) = args.iter().position(|a| a == "--apply-update") {
        let target = args.get(pos + 1).cloned().unwrap_or_default();
        let new_file = args.get(pos + 2).cloned().unwrap_or_default();
        let pid = args
            .get(pos + 3)
            .and_then(|s| s.parse::<u32>().ok())
            .unwrap_or(0);
        if target.is_empty() || new_file.is_empty() {
            println!("用法：lightbox.exe --apply-update <旧exe> <新文件> <旧PID>");
            return;
        }
        std::process::exit(updater::run_helper(&target, &new_file, pid));
    }
    // `--updated`：这是刚被自动更新换上来的新版，第一次启动。
    // 只做清理（删 lightbox.old.exe 等），之后照常启动。
    let just_updated = args.iter().any(|a| a == "--updated");

    // per-monitor aware：所有坐标都是物理像素，多屏各屏缩放不同也不会错位
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        // OLE 初始化：拖放（DoDragDrop / RegisterDragDrop）必须先做这一步，
        // 否则注册放置目标会直接失败（CO_E_NOTINITIALIZED）
        let _ = OleInitialize(None);
    }

    // 诊断日志：默认完全关闭（设置页「功能设置 → 打印诊断信息」）。
    // 这里只**只读**地看一眼开关，好让「已有实例在运行」这种启动期故障也留得下痕迹；
    // 真正的加载（可能触发迁移）在单实例判断之后。
    log::init(
        &config::root_dir().join("lightbox.log"),
        config::load_raw().diagnostics || FORCE_DIAG,
    );
    // panic 现场单独落盘：GUI 程序没有控制台，panic 信息写 stderr 等于写虚空。
    // 日志开关关着也装（文件只在真 panic 时才创建，平时零残留）。
    log::install_panic_hook(&config::root_dir().join("lightbox.log"));

    // 单实例：拿不到命名互斥体说明已经有一个在跑
    let _instance = match acquire_instance() {
        Ok(h) => h,
        Err(e) => {
            log::info(&format!("已有实例在运行，退出（{e}）"));
            return;
        }
    };

    config::snapshot();
    let cfg = config::load();
    // 迁移不该改这一项，保险起见再同步一次（同值直接返回）
    // `--log`：本次运行强制开诊断日志（不用先去设置页勾选）。
    // 远程机器上「主界面消失」这种问题必须靠日志定位，而设置页点起来又麻烦。
    let force_log = args.iter().any(|a| a == "--log" || a == "--debug");
    log::set_enabled(cfg.diagnostics || force_log || FORCE_DIAG);
    log::info(&format!(
        "LightBox {} [{}] 配置载入完成：{} 个收纳盒，长条降级位置 ({},{})",
        env!("CARGO_PKG_VERSION"),
        BUILD_TAG,
        cfg.boxes.len(),
        cfg.bar.x,
        cfg.bar.y
    ));
    // 弹窗字体已固定（微软雅黑 12px），不再从 config.json 读用户选择；
    // 这里初始化一次，设置页「应用 / 确定」也会再调（清文字缓存）。
    render::set_font(&config::default_panel_font(), config::FONT_SIZE_BASE);
    *app().cfg.lock().unwrap() = cfg;

    if let Err(e) = bar::init() {
        log::info(&format!("{e}"));
        return;
    }
    bar::refresh();

    // 刚被自动更新换上来的新版：眼睛看见长条起来了，才删上一版的
    // `lightbox.old.exe` —— 新版起不来就把它留着，用户还能手动改回去。
    // 顺手报一句「已更新到 vX.Y.Z / 文件位置 / 包多大」：不提示的话，
    // 用户只看到软件重新打开，分不清是更新完成还是还在后台更新。
    if just_updated {
        if let Some(note) = updater::cleanup_after_update() {
            // 稍等一下、在后台线程里弹：`MessageBox` 是模态的，放在 `app::run()`
            // 之前会把长条冻在那一帧（画面在、但鼠标没反应），看着像卡死。
            // 等主循环起来再问，用户看到的就是「软件已经好了，顺便告诉我结果」。
            std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(700));
                dialog::inform("更新完成", &note);
            });
        }
    }

    // 后台检查更新：每天一次，查到新版本只在设置页点个红点
    updater::start();

    // 后台预热面板图标缓存：首次展开收纳盒不用在 UI 线程现抽 15~21 个图标，
    // 避免第一次点击/悬停明显延迟、鼠标短暂冻结
    panel::preload_icons();

    app::run();
}

/// 拿单实例锁。已经有实例在跑时返回 Err。
///
/// `windows` crate 的 `CreateMutexW` 在「名字已存在」时仍然返回 `Ok(HANDLE)`
/// （只有句柄无效才走 `Err`），`ERROR_ALREADY_EXISTS` 只留在线程 last-error 里。
/// 所以必须调用前清零、成功后立刻读 `GetLastError()`，只看 `Result` 会漏判。
fn acquire_instance() -> Result<Vec<HANDLE>, String> {
    unsafe {
        let mut handles = Vec::with_capacity(2);
        for name in [INSTANCE_MUTEX, INSTANCE_MUTEX_LEGACY] {
            let wide = util::wide(name);
            SetLastError(WIN32_ERROR(0));
            let h = CreateMutexW(None, true, PCWSTR(wide.as_ptr()))
                .map_err(|e| e.to_string())?;
            if GetLastError() == ERROR_ALREADY_EXISTS {
                return Err("已经有一个 LightBox 在运行".into());
            }
            handles.push(h);
        }
        Ok(handles)
    }
}
