//! 版本更新检查与自动更新。
//!
//! 每天拉一次 `version.json`（Gitee 上的静态文件），拿里面的 `latest` 和本机
//! 版本比。**有新版本也不主动弹窗** —— 只在设置窗口左下角的版本号那里点一个
//! 红点，用户自己想更新再点；托盘「检查更新…」是手动入口。
//!
//! 三条设计约束（都是「别烦到用户」）：
//! 1. **每天最多连一次**：联网结果记在 `update.json` 的 `last_check` 里，
//!    24 小时内不再请求；失败时按 30 分钟重试，不因为断网就一天不检查。
//! 2. **不主动弹窗、不主动抢焦点**：检查跑在后台线程里，结果只更新设置窗口
//!    那个红点；没打开设置窗口的用户完全感觉不到后台在检查。
//! 3. **手动入口照旧**：托盘「检查更新…」和设置页的版本号都能主动查。
//!
//! 自动更新（v1.0.14 起）分四步：下载到程序目录 → 按清单里的 sha256 校验 →
//! 由一个临时副本进程（`--apply-update`）换掉 exe 并重启 → 新版启动时
//! （`--updated`）清掉旧文件和临时文件。运行中的 exe 不能被覆盖，但可以被
//! 改名，所以「换文件」必须由**另一个进程**在旧进程退出后做。
//! 清单里没有 exe 直链或 sha256 时，一律退回「打开下载页」，不做半自动升级。
//!
//! 为什么不用 `.cmd` 批处理去换文件：会闪一下黑框，也最容易被杀软当成
//! 「脚本篡改 exe」拦下来（这台机器上火绒已经拦过写 `.lnk`）。

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use windows::Win32::Foundation::{CloseHandle, HWND, LPARAM, WPARAM};
use windows::Win32::System::Threading::{OpenProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE};
use windows::Win32::UI::WindowsAndMessaging::{
    MessageBoxW, PostMessageW, IDYES, MB_ICONERROR, MB_ICONINFORMATION, MB_OK, MB_YESNO, WM_APP,
};

use crate::app::app;
use crate::config;
use crate::{desktop, http, log, sha256};

/// 版本清单地址。编译期从 `native/update-url.txt` 读进来 ——
/// 想换地址就改那个文件再重新编译（发新版本来就要重编译，多这一步不亏）。
const DEFAULT_URL: &str = include_str!("../update-url.txt");

/// 自动检查间隔：24 小时。
const CHECK_EVERY: u64 = 24 * 60 * 60 * 1000;
/// 检查失败后的重试间隔：30 分钟（断网半小时后恢复，不用等到明天）。
const RETRY_EVERY: u64 = 30 * 60 * 1000;
/// 网络超时（毫秒）。一次检查可能要发两三个请求（跳转 / 真正取数据），
/// 每个请求都重新计时，所以这个值不用乘。
const TIMEOUT_MS: u32 = 8000;
/// 自动检查失败后的重试节奏（秒）。开机自启时网络常常要十几秒到一两分钟后才
/// 真正可用（Wi-Fi 关联、DHCP 拿地址、拨号），一次失败不代表没网，
/// 所以在记失败之前按这个节奏多试几轮，光等待累计约两分半，加上请求超时约三分钟。
const RETRY_STEPS: [u64; 6] = [3, 6, 12, 24, 48, 60];
/// 探测「网络通不通」时，单次 TCP 连接的超时（毫秒）
const PROBE_TIMEOUT_MS: u64 = 2000;
/// 清单最大字节数
const MAX_BYTES: usize = 256 * 1024;

/// 检查完了，主线程收到这条消息后弹结果框。
/// 注意别和 `tray::WM_TRAY`（0x8001）撞号 —— 撞了会被托盘那条分支吃掉。
pub const WM_UPDATE_DONE: u32 = WM_APP + 2;

/// 下载安装包的超时（毫秒）。一兆出头的文件，30 秒足够；断了会自动重试。
const DL_TIMEOUT_MS: u32 = 30_000;
/// 安装包体积上限。正常 1.3 MB，给到 64 MB 已经很宽松，同时也挡住
/// 「对端返回一个无穷流」把内存吃光。
const DL_MAX_BYTES: usize = 64 * 1024 * 1024;

/// 自动更新走到哪一步
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Phase {
    /// 没在更新
    Idle,
    /// 正在下载安装包
    Downloading,
    /// 下载完了，正在校验 sha256
    Verifying,
    /// 正在换文件并重启
    Applying,
    /// 失败了（原因在 `stage` 里）
    Failed,
}

/// 服务器上的 version.json 解析结果
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct Manifest {
    /// 最新版本号，如 "1.0.1"
    pub latest: String,
    /// 发布日期，随便什么格式，只用于显示
    pub date: String,
    /// 更新说明（一行一条）
    pub notes: Vec<String>,
    /// 安装包直链（`.exe` 才算能自动更新，写发行版页面就只当「下载页」）
    pub download: String,
    /// 更新说明网页
    pub page: String,
    /// 安装包的 SHA-256（小写十六进制，64 字符）。缺了就不做自动更新。
    #[serde(default)]
    pub sha256: String,
    /// 安装包字节数（0 = 清单没说，跳过大小校验）
    #[serde(default)]
    pub size: u64,
}

/// 内存里的最近一次检查结果（进程生命周期内有效）
struct Mem {
    latest: Option<Manifest>,
    checked_at: u64,
    error: String,
    busy: bool,
    /// 手动检查：结果要弹框告诉用户
    manual: bool,
    /// 自动更新进度
    phase: Phase,
    got: u64,
    total: u64,
    /// 失败原因 / 正在做什么（给关于页那行状态字用）
    stage: String,
    /// 取消标志：换一次下载就换一个新的
    cancel: Option<Arc<AtomicBool>>,
}

static MEM: Mutex<Mem> = Mutex::new(Mem {
    latest: None,
    checked_at: 0,
    error: String::new(),
    busy: false,
    manual: false,
    phase: Phase::Idle,
    got: 0,
    total: 0,
    stage: String::new(),
    cancel: None,
});

/// 落盘的检查状态
#[derive(Default, Serialize, Deserialize, Clone)]
struct Disk {
    /// 上次**成功**检查的时间
    last_check: u64,
    /// 上次尝试检查的时间（含失败，用于失败重试节流）
    last_try: u64,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub fn current_version() -> String {
    env!("CARGO_PKG_VERSION").to_string()
}

fn state_path() -> std::path::PathBuf {
    config::root_dir().join("update.json")
}

fn load_disk() -> Disk {
    std::fs::read_to_string(state_path())
        .ok()
        .and_then(|t| serde_json::from_str::<Disk>(&t).ok())
        .unwrap_or_default()
}

fn save_disk(d: &Disk) {
    if let Ok(text) = serde_json::to_string_pretty(d) {
        let p = state_path();
        let tmp = p.with_extension("json.tmp");
        if std::fs::write(&tmp, text).is_ok() {
            let _ = std::fs::rename(&tmp, &p);
        }
    }
}

/// 清单地址列表（按顺序尝试，第一个成功的就用）。
///
/// - exe 同级的 `update_url.txt` 优先（自测时改成 `http://127.0.0.1:8788/version.json`
///   之类，重启即生效；也可以写多行做备用地址）
/// - 否则用编译期从 `native/update-url.txt` 读进来的那个
///
/// 支持多个地址是有原因的：主站偶尔抽风时，可以用另一个镜像地址兜底。
pub fn update_urls() -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let collect = |text: &str, out: &mut Vec<String>| {
        for line in text.lines() {
            let l = line.trim();
            if l.starts_with("http://") || l.starts_with("https://") {
                out.push(l.to_string());
            }
        }
    };
    if let Ok(s) = std::fs::read_to_string(config::root_dir().join("update_url.txt")) {
        collect(&s, &mut out);
    }
    let default_local = DEFAULT_URL.trim().to_string();
    if !out.contains(&default_local) {
        collect(&default_local, &mut out);
    }
    out
}

/// 把 "v0.9.20" / "0.9.20-beta" 拆成数字段
fn parts(v: &str) -> Vec<u64> {
    v.trim()
        .trim_start_matches(['v', 'V'])
        .split(|c: char| !c.is_ascii_digit())
        .filter(|s| !s.is_empty())
        .map(|s| s.parse::<u64>().unwrap_or(0))
        .collect()
}

/// a 比 b 新？（逐段比较，缺的段按 0，所以 0.9.20 > 0.9.9）
pub fn is_newer(a: &str, b: &str) -> bool {
    let (pa, pb) = (parts(a), parts(b));
    for i in 0..pa.len().max(pb.len()) {
        let x = *pa.get(i).unwrap_or(&0);
        let y = *pb.get(i).unwrap_or(&0);
        if x != y {
            return x > y;
        }
    }
    false
}

/// 解析 version.json。容错处理：`notes` 写成数组或整段多行文本都认。
fn parse_manifest(text: &str) -> Result<Manifest, String> {
    let v: Value = serde_json::from_str(text.trim_start_matches('\u{feff}'))
        .map_err(|e| format!("版本清单格式不对：{e}"))?;
    let latest = v
        .get("latest")
        .or_else(|| v.get("version"))
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .trim()
        .trim_start_matches(['v', 'V'])
        .to_string();
    if latest.is_empty() {
        return Err("版本清单里没有 latest 字段".into());
    }
    let notes = match v.get("notes").or_else(|| v.get("changelog")) {
        Some(Value::Array(a)) => a
            .iter()
            .filter_map(|x| x.as_str())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect(),
        Some(Value::String(s)) => s
            .lines()
            .map(|l| l.trim().trim_start_matches(['-', '*', '•']).trim().to_string())
            .filter(|l| !l.is_empty())
            .collect(),
        _ => Vec::new(),
    };
    let s = |k: &str| {
        v.get(k)
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .trim()
            .to_string()
    };
    Ok(Manifest {
        latest,
        date: s("date"),
        notes,
        download: s("download"),
        page: s("page"),
        sha256: s("sha256").to_ascii_lowercase(),
        size: v.get("size").and_then(|x| x.as_u64()).unwrap_or(0),
    })
}

/// 有新版本吗（只认已经拉到过清单的情况）
pub fn has_update() -> bool {
    let m = MEM.lock().unwrap();
    match &m.latest {
        Some(x) => !x.latest.is_empty() && is_newer(&x.latest, &current_version()),
        None => false,
    }
}

/// 正在检查吗
pub fn is_busy() -> bool {
    MEM.lock().unwrap().busy
}

/// 最近一次检查的错误（空 = 没出错）
pub fn last_error() -> String {
    MEM.lock().unwrap().error.clone()
}

/// 最近一次拿到的清单（给「打开下载页」用）
pub fn latest_manifest() -> Option<Manifest> {
    MEM.lock().unwrap().latest.clone()
}

// —— 自动更新 ——

/// 这份清单能不能走自动更新：必须有 `.exe` 直链 + 合法的 sha256。
///
/// 老清单的 `download` 写的是发行版**页面**（`releases` 或 `releases/tag/vX`），
/// 那种一律退回「打开下载页」—— 绝不能把网页当成 exe 存下去。
pub fn can_auto_update(man: &Manifest) -> bool {
    let path = man
        .download
        .trim()
        .split(['?', '#'])
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    path.ends_with(".exe")
        && man.sha256.len() == 64
        && man.sha256.chars().all(|c| c.is_ascii_hexdigit())
}

/// 当前清单能不能自动更新（且确实有新版本）
pub fn updatable() -> bool {
    match latest_manifest() {
        Some(m) => can_auto_update(&m) && is_newer(&m.latest, &current_version()),
        None => false,
    }
}

/// 现在走到哪一步
pub fn phase() -> Phase {
    MEM.lock().unwrap().phase
}

/// 下载进度：(已下载字节, 总字节)。总字节取不到时是 0。
pub fn progress() -> (u64, u64) {
    let m = MEM.lock().unwrap();
    (m.got, m.total)
}

/// 失败原因 / 当前动作（关于页那行状态字用）
pub fn stage_text() -> String {
    MEM.lock().unwrap().stage.clone()
}

/// 正在自动更新吗（下载 / 校验 / 换文件，三个阶段都不许重复进）
pub fn is_working() -> bool {
    matches!(
        phase(),
        Phase::Downloading | Phase::Verifying | Phase::Applying
    )
}

/// 取消正在进行的下载。只在下载阶段有效（校验和换文件都是一瞬间的事）。
pub fn cancel_update() {
    let mut m = MEM.lock().unwrap();
    if let Some(c) = m.cancel.as_ref() {
        c.store(true, Ordering::Relaxed);
    }
    if m.phase == Phase::Downloading {
        m.stage = "正在取消…".into();
    }
}

fn exe_path() -> Option<PathBuf> {
    std::env::current_exe().ok()
}

fn exe_dir() -> Option<PathBuf> {
    exe_path().and_then(|p| p.parent().map(|d| d.to_path_buf()))
}

/// 这个目录能不能写文件（装到 `Program Files` 下时不能）
fn writable(dir: &Path) -> bool {
    let probe = dir.join(".lightbox-update-test");
    let ok = std::fs::write(&probe, b"1").is_ok();
    let _ = std::fs::remove_file(&probe);
    ok
}

fn set_phase(p: Phase) {
    {
        let mut m = MEM.lock().unwrap();
        m.phase = p;
        if p != Phase::Downloading {
            m.cancel = None;
        }
    }
    crate::settings::repaint();
}

/// 更新失败：写日志、记原因，设置窗没开着就弹一个框（开着时在关于页那行显示）。
fn fail(reason: String) {
    log::info(&format!("自动更新失败：{reason}"));
    {
        let mut m = MEM.lock().unwrap();
        m.phase = Phase::Failed;
        m.stage = reason.clone();
        m.cancel = None;
    }
    crate::settings::repaint();
    if !crate::settings::is_open() {
        crate::dialog::tell(
            crate::settings::hwnd(),
            &format!(
                "自动更新没能完成。\n\n{reason}\n\n\
                 还可以手动升级：打开「设置 → 关于」，点状态行右边的「手动下载」，\
                 下载一份 lightbox.exe，退出本程序后覆盖旧文件即可。"
            ),
        );
    }
}

/// 开始自动更新（用户已经确认过了：这个函数不再弹确认框）。
///
/// 清单不能自动更新时退回「打开下载页」，所以按钮不管哪种情况点了都有反应。
pub fn start_update() {
    let Some(man) = latest_manifest() else { return };
    if !can_auto_update(&man) || !is_newer(&man.latest, &current_version()) {
        open_page(&man);
        return;
    }
    let cancel = Arc::new(AtomicBool::new(false));
    {
        let mut m = MEM.lock().unwrap();
        if matches!(
            m.phase,
            Phase::Downloading | Phase::Verifying | Phase::Applying
        ) {
            return;
        }
        m.phase = Phase::Downloading;
        m.got = 0;
        m.total = man.size;
        m.stage.clear();
        m.cancel = Some(cancel.clone());
    }
    crate::settings::repaint();
    log::info(&format!("开始下载 v{} 安装包", man.latest));
    std::thread::spawn(move || run_update(man, cancel));
}

/// 打开清单里给的页面（发行版列表 / 更新说明）
fn open_page(man: &Manifest) {
    let url = if man.page.is_empty() {
        man.download.clone()
    } else {
        man.page.clone()
    };
    if !url.is_empty() {
        let _ = desktop::shell_open(&url);
    }
}

fn run_update(man: Manifest, cancel: Arc<AtomicBool>) {
    let Some(dir) = exe_dir() else {
        return fail("找不到程序所在目录".into());
    };
    if !writable(&dir) {
        return fail(format!(
            "程序所在目录不可写，无法自动替换：\n{}",
            dir.display()
        ));
    }
    let part = dir.join("lightbox-new.exe.part");
    let dest = dir.join("lightbox-new.exe");
    let _ = std::fs::remove_file(&part);

    // 下载：最多试三次（第一次失败常见于刚开机网络还没就绪）
    let mut last_err = String::new();
    let mut bytes: Option<Vec<u8>> = None;
    for attempt in 1..=3u32 {
        if cancel.load(Ordering::Relaxed) {
            return aborted(&part);
        }
        let mut last_paint = Instant::now() - Duration::from_secs(1);
        let r = http::get_bytes(
            &man.download,
            DL_TIMEOUT_MS,
            DL_MAX_BYTES,
            &mut |got, total| {
                if cancel.load(Ordering::Relaxed) {
                    return false;
                }
                {
                    let mut m = MEM.lock().unwrap();
                    m.got = got;
                    if total > 0 {
                        m.total = total;
                    }
                }
                // 每 80ms 重画一次就够顺了，太密反而把主线程刷满
                if last_paint.elapsed() >= Duration::from_millis(80) {
                    last_paint = Instant::now();
                    crate::settings::repaint();
                }
                true
            },
        );
        match r {
            Ok(b) => {
                bytes = Some(b);
                break;
            }
            Err(e) if e == "已取消" => return aborted(&part),
            Err(e) => {
                last_err = e;
                log::info(&format!("下载安装包失败（第 {attempt} 次）：{last_err}"));
                if attempt < 3 {
                    std::thread::sleep(Duration::from_millis(800));
                }
            }
        }
    }
    let Some(bytes) = bytes else {
        return fail(format!("下载失败：{last_err}"));
    };

    // 校验：大小 + sha256。装错文件比更新失败严重得多，这里不能含糊
    set_phase(Phase::Verifying);
    if man.size > 0 && bytes.len() as u64 != man.size {
        return fail(format!(
            "下载的文件大小不对（{} 字节，应该 {} 字节），可能没下完",
            bytes.len(),
            man.size
        ));
    }
    let actual = sha256::hex(&bytes);
    if !actual.eq_ignore_ascii_case(&man.sha256) {
        return fail(format!(
            "下载的文件校验不通过，已放弃安装。\n\n期望：{}\n实际：{}",
            man.sha256, actual
        ));
    }
    if let Err(e) = std::fs::write(&part, &bytes) {
        return fail(format!("写临时文件失败：{e}"));
    }
    // 先写 .part 再改名：中途失败也不会留下一个看起来能用的半截 exe。
    // 目标是上次失败留下的同名文件时，rename 在 Windows 上会失败，先清掉。
    let _ = std::fs::remove_file(&dest);
    if let Err(e) = std::fs::rename(&part, &dest) {
        let _ = std::fs::remove_file(&part);
        return fail(format!("保存安装包失败：{e}"));
    }

    // 换文件：把自己复制到临时目录当帮手，交给它「等旧进程退出 → 改名 → 覆盖 → 启动新版」
    set_phase(Phase::Applying);
    let Some(exe) = exe_path() else {
        return fail("找不到当前程序路径".into());
    };
    let helper = std::env::temp_dir().join(format!("lightbox-update-{}.exe", std::process::id()));
    if let Err(e) = std::fs::copy(&exe, &helper) {
        return fail(format!("准备更新程序失败：{e}"));
    }
    let mut cmd = std::process::Command::new(&helper);
    cmd.arg("--apply-update")
        .arg(&exe)
        .arg(&dest)
        .arg(std::process::id().to_string());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    match cmd.spawn() {
        Ok(_) => {
            log::info("安装包已就绪，交给更新助手替换并重启");
            // 留一点时间让「正在重启」那一帧画出去，然后立刻退出：
            // 旧 exe 必须放开，帮手才能改名覆盖
            std::thread::sleep(Duration::from_millis(250));
            // `process::exit` 不跑析构：托盘图标的 `NIM_DELETE` 和预留带撤销
            // 都在析构里，不先手动收尾的话，新版本起来后托盘会多一个旧图标。
            crate::app::release_shell();
            std::process::exit(0);
        }
        Err(e) => fail(format!("启动更新程序失败：{e}")),
    }
}

fn aborted(part: &Path) {
    let _ = std::fs::remove_file(part);
    log::info("自动更新已取消");
    {
        let mut m = MEM.lock().unwrap();
        m.phase = Phase::Idle;
        m.got = 0;
        m.stage.clear();
        m.cancel = None;
    }
    crate::settings::repaint();
}

/// 更新助手（`lightbox.exe --apply-update <旧exe> <新文件> <旧PID>`）。
///
/// 它是主程序的一份临时副本，唯一职责就是换文件：运行中的 exe 删不掉、盖不掉，
/// 但可以改名。所以顺序是「旧进程退出 → 旧 exe 改名成 lightbox.old.exe →
/// 新文件改名成 lightbox.exe → 启动新版」。
///
/// 任何一步失败都回滚并把旧版重新拉起来，绝不把用户丢在「程序没了」的状态。
pub fn run_helper(target: &str, new_file: &str, old_pid: u32) -> i32 {
    let target = PathBuf::from(target);
    let new_file = PathBuf::from(new_file);
    let Some(dir) = target.parent().map(|p| p.to_path_buf()) else {
        return 1;
    };
    // 助手跑在临时目录，`config::root_dir()` 会算到临时目录去，绝对不能用它。
    // 日志直接写在目标 exe 旁边，和后面对得上。
    log::init(&dir.join("lightbox.log"), true);
    log::info(&format!(
        "更新助手启动：pid={} 目标={} 新文件={}",
        std::process::id(),
        target.display(),
        new_file.display()
    ));

    if !new_file.is_file() {
        return helper_fail(&target, "新版本文件不见了，更新取消");
    }

    // ① 等旧进程退出（最多 30 秒；超时也继续，改名那步会自己重试）
    wait_pid(old_pid, 30_000);

    // ② 旧 exe 改名（先清掉上次可能留下的 lightbox.old.exe）
    let old = dir.join("lightbox.old.exe");
    let _ = std::fs::remove_file(&old);
    if let Err(e) = retry_move(&target, &old, 40) {
        log::info(&format!("改名旧程序失败：{e}"));
        return helper_fail(
            &target,
            &format!("无法替换程序文件（{e}）。\n\n可能被杀毒软件占用或拦截了。"),
        );
    }

    // ③ 新文件改名成正式文件名
    if let Err(e) = retry_move(&new_file, &target, 40) {
        log::info(&format!("覆盖程序失败：{e}"));
        // 回滚：把旧程序改回去，保证用户还能用
        let _ = retry_move(&old, &target, 20);
        return helper_fail(
            &target,
            &format!("替换 lightbox.exe 失败（{e}）。\n\n已恢复原来的版本。"),
        );
    }

    // ④ 启动新版。旧文件先留着：新版第一次启动（`--updated`）确认能起来才删，
    //    万一新版起不来，用户手里还有一份 lightbox.old.exe 可以改名回去。
    relaunch(&target, true);
    log::info("更新助手完成，新版本已启动");
    0
}

/// 助手失败：先把还能用的程序拉起来（用户不至于「桌面上的软件没了」），再提示原因。
fn helper_fail(target: &Path, why: &str) -> i32 {
    log::info(&format!("更新助手失败：{why}"));
    if target.is_file() {
        relaunch(target, false);
    }
    let dir = target
        .parent()
        .map(|p| p.display().to_string())
        .unwrap_or_default();
    let backup = target.with_file_name("lightbox.old.exe");
    let hint = if target.is_file() {
        String::new()
    } else if backup.is_file() {
        format!("\n\n原来的程序还在：{}\\lightbox.old.exe\n把它改名成 lightbox.exe 就能恢复。", dir)
    } else {
        format!("\n\n程序目录：{dir}")
    };
    let msg = format!("自动更新没能完成。\n\n{why}{hint}");
    crate::dialog::tell(None, &msg);
    1
}

/// 等某个进程退出（拿不到句柄说明它已经没了，直接返回）
fn wait_pid(pid: u32, timeout_ms: u32) {
    if pid == 0 {
        return;
    }
    unsafe {
        if let Ok(h) = OpenProcess(PROCESS_SYNCHRONIZE, false, pid) {
            let _ = WaitForSingleObject(h, timeout_ms);
            let _ = CloseHandle(h);
        }
    }
}

/// 改名（同一分区内的 MoveFileEx，目标存在就覆盖）。失败重试若干次，
/// 每次 100ms —— 旧进程刚退出那一瞬间文件可能还被系统攥着。
fn retry_move(from: &Path, to: &Path, tries: u32) -> Result<(), String> {
    let mut last = String::new();
    for i in 0..tries {
        match std::fs::rename(from, to) {
            Ok(()) => return Ok(()),
            Err(e) => {
                last = e.to_string();
                // 文件不在就没什么好等的
                if !from.exists() {
                    return Err(format!("找不到 {}（{last}）", from.display()));
                }
                if i + 1 < tries {
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
        }
    }
    Err(last)
}

/// 用命令行把某个 exe 拉起来（不动工作目录，不给窗口）
///
/// `updated` 决定要不要带 `--updated`：成功换完文件才带（新版启动后清理旧文件），
/// 回滚时拉起旧版**不带** —— 旧版不该在日志里写「已更新到」。
fn relaunch(exe: &Path, updated: bool) {
    let mut cmd = std::process::Command::new(exe);
    if updated {
        cmd.arg("--updated");
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    if let Err(e) = cmd.spawn() {
        log::info(&format!("启动 {} 失败：{e}", exe.display()));
    }
}

/// 新版第一次启动（`--updated`）：清掉上一版留下的 exe 和下载残留。
///
/// 放在这里而不是助手进程里，是因为「新版能起来」本身就是更新成功的判据；
/// 起来了才删备份，起不来就留着让用户手动改回去。
///
/// 返回一句给用户看的「更新完成」说明（版本、文件位置、软件包大小）；
/// 拿不到程序路径时返回 `None`，调用方就不弹框。
pub fn cleanup_after_update() -> Option<String> {
    let dir = exe_dir()?;
    let old = dir.join("lightbox.old.exe");
    if old.exists() {
        match std::fs::remove_file(&old) {
            Ok(()) => log::info("更新完成：已删除上一版 lightbox.old.exe"),
            Err(e) => log::info(&format!("删旧版失败（下次启动再试）：{e}")),
        }
    }
    let _ = std::fs::remove_file(dir.join("lightbox-new.exe"));
    let _ = std::fs::remove_file(dir.join("lightbox-new.exe.part"));
    log::info(&format!("已更新到 v{}", current_version()));

    // 给用户一句踏实话：装到哪儿、包多大。新版起来后界面不会自己说话，
    // 没这句提示，用户分不清「更新好了」和「还在后台更新」。
    let mut note = format!("LightBox 已更新到 v{}。", current_version());
    if let Some(exe) = exe_path() {
        note.push_str(&format!("\n\n文件位置：{}", exe.display()));
        if let Ok(meta) = std::fs::metadata(&exe) {
            note.push_str(&format!("\n软件包大小：{:.1} MB", meta.len() as f64 / 1048576.0));
        }
    }

    // 助手自己的临时副本：它可能刚退出、文件还被锁着，隔一秒再删一次
    std::thread::spawn(|| {
        let tmp = std::env::temp_dir();
        for _ in 0..5 {
            std::thread::sleep(Duration::from_millis(600));
            let Ok(rd) = std::fs::read_dir(&tmp) else { return };
            let mut left = 0;
            for e in rd.flatten() {
                let name = e.file_name().to_string_lossy().to_ascii_lowercase();
                if name.starts_with("lightbox-update-") && name.ends_with(".exe") {
                    if std::fs::remove_file(e.path()).is_err() {
                        left += 1;
                    }
                }
            }
            if left == 0 {
                return;
            }
        }
    });
    Some(note)
}

/// 并发问所有地址，谁先拿到合格清单就用谁。
///
/// 为什么要并发：主地址偶尔要二十几秒才能通，串行等会让用户以为
/// 「点了没反应」。两个地址指向同一个 `version.json`，先到先得没有副作用。
fn fetch_first(urls: &[String]) -> Result<Manifest, String> {
    use std::sync::mpsc;

    if urls.len() == 1 {
        return http::get_text(&urls[0], TIMEOUT_MS, MAX_BYTES).and_then(|t| parse_manifest(&t));
    }

    let (tx, rx) = mpsc::channel::<Result<Manifest, String>>();
    for u in urls {
        let (tx, u) = (tx.clone(), u.clone());
        std::thread::spawn(move || {
            let r = http::get_text(&u, TIMEOUT_MS, MAX_BYTES).and_then(|t| parse_manifest(&t));
            let _ = tx.send(r);
        });
    }
    drop(tx);

    let mut errs: Vec<String> = Vec::new();
    while let Ok(r) = rx.recv() {
        match r {
            Ok(m) => return Ok(m),
            Err(e) => errs.push(e),
        }
    }
    Err(if errs.is_empty() {
        "拿不到版本清单".to_string()
    } else {
        errs.join("；")
    })
}

fn do_check() -> Result<bool, String> {
    let urls = update_urls();
    if urls.is_empty() {
        return Err("还没有配置更新地址".into());
    }
    let man = fetch_first(&urls)?;
    let newer = is_newer(&man.latest, &current_version());

    {
        let mut m = MEM.lock().unwrap();
        m.latest = Some(man);
        m.error.clear();
        // 上次更新失败了，这次重新查到清单就回到「没在更新」，
        // 否则关于页会一直挂着那句失败原因
        if m.phase == Phase::Failed {
            m.phase = Phase::Idle;
            m.stage.clear();
        }
    }

    let mut d = load_disk();
    d.last_check = now_ms();
    d.last_try = d.last_check;
    save_disk(&d);
    Ok(newer)
}

/// 检查一次，失败就按 `RETRY_STEPS` 再试几轮。
///
/// 为什么不在检查前先「探一下网络」再决定查不查：公司代理 / 加速器环境下
/// 直连 443 常常不通，但 WinHTTP 走代理是能取到清单的，用探测结果当门槛会把
/// 这类用户误判成「没网」，反而查不了。所以以真实请求的结果为准，失败只当
/// 「可能还没就绪」，多试几轮再说 —— 结果一样，但不会误伤代理环境。
///
/// 成功后 `do_check` 会自己写 `last_check`；这几轮的失败**不落盘**，
/// 所以在「记失败 + 30 分钟节流」之前，设置页不会先闪一下失败状态。
fn do_check_patient() -> Result<bool, String> {
    let mut last = match do_check() {
        Ok(v) => return Ok(v),
        Err(e) => e,
    };
    for (i, secs) in RETRY_STEPS.iter().enumerate() {
        log::info(&format!(
            "检查更新失败：{last}；{secs} 秒后重试（第 {}/{} 次）",
            i + 1,
            RETRY_STEPS.len()
        ));
        std::thread::sleep(Duration::from_secs(*secs));
        match do_check() {
            Ok(v) => return Ok(v),
            Err(e) => last = e,
        }
    }
    Err(last)
}

/// 网络到底通不通：只做「解析主机 + TCP 连端口」，不发 HTTP。
///
/// 唯一用途是**给错误信息定性** —— 检查已经失败了，再看一眼是「根本没网」
/// 还是「网通但服务器/证书有问题」，提示才写得准。它不参与「是否发起检查」的
/// 决策（原因见 `do_check_patient`）。
fn net_reachable() -> bool {
    use std::net::{TcpStream, ToSocketAddrs};

    let Some((host, port)) = update_urls().iter().find_map(|u| http::host_port_of(u)) else {
        return true;
    };
    let Ok(addrs) = (host.as_str(), port).to_socket_addrs() else {
        return false;
    };
    addrs.take(4).any(|a| {
        TcpStream::connect_timeout(&a, Duration::from_millis(PROBE_TIMEOUT_MS)).is_ok()
    })
}

/// 检查一次（异步）。`manual` 只决定要不要给用户弹结果框 ——
/// **无论自动还是手动，都不会主动抢焦点弹窗**，自动检查只点红点。
///
/// 界面入口（托盘、设置页）走这条：一次请求就给结果，失败时补一句网络定性，
/// 不让用户干等。
pub fn check(manual: bool) {
    start_check(manual, false);
}

/// 后台入口（启动首查 + 定时轮询）：失败后会在内部多试几轮，
/// 专门对付「开机时网络还没起来」。
pub fn check_auto() {
    start_check(false, true);
}

fn start_check(manual: bool, patient: bool) {
    {
        let mut m = MEM.lock().unwrap();
        if m.busy {
            return;
        }
        m.busy = true;
        m.error.clear();
        if manual {
            m.manual = true;
        }
    }
    std::thread::spawn(move || {
        let mut err = match if patient {
            do_check_patient()
        } else {
            do_check()
        } {
            Ok(_) => String::new(),
            Err(e) => e,
        };
        // 查完还是失败：先确认是不是根本没网，提示写准一点
        if !err.is_empty() && !net_reachable() {
            err.push_str("\n\n当前网络尚未连接，请连上网络后重试。");
        }
        {
            let mut m = MEM.lock().unwrap();
            m.busy = false;
            m.checked_at = now_ms();
            if !err.is_empty() {
                m.error = err.clone();
            }
        }
        if !err.is_empty() {
            log::info(&format!("检查更新失败：{err}"));
        }
        notify_main();
    });
}

/// 通知主线程：检查完了，来更新界面 / 弹结果框
fn notify_main() {
    let hwnd = app().hwnd.lock().unwrap();
    if let Some(h) = *hwnd {
        unsafe {
            let _ = PostMessageW(Some(h), WM_UPDATE_DONE, WPARAM(0), LPARAM(0));
        }
    }
}

/// 主线程收到 `WM_UPDATE_DONE`：红点刷新 + 手动检查时弹结果框
pub fn on_done(hwnd: HWND) {
    let manual = {
        let mut m = MEM.lock().unwrap();
        std::mem::take(&mut m.manual)
    };
    crate::settings::repaint();
    // 面板标题栏的「有更新」小牌也跟着出现/消失（检查可能是在面板开着时跑完的）
    crate::panel::refresh_head();
    if manual {
        show_result(hwnd);
    }
}

/// 把最近一次检查结果告诉用户
fn show_result(hwnd: HWND) {
    let err = last_error();
    if !err.is_empty() {
        unsafe {
            MessageBoxW(
                Some(hwnd),
                &windows::core::HSTRING::from(format!("检查更新失败：{err}")),
                &windows::core::HSTRING::from("检查更新"),
                MB_OK | MB_ICONERROR,
            );
        }
        return;
    }
    let Some(man) = latest_manifest() else { return };
    if !is_newer(&man.latest, &current_version()) {
        unsafe {
            MessageBoxW(
                Some(hwnd),
                &windows::core::HSTRING::from(format!(
                    "当前已是最新版本（v{}）。",
                    current_version()
                )),
                &windows::core::HSTRING::from("检查更新"),
                MB_OK | MB_ICONINFORMATION,
            );
        }
        return;
    }

    let mut text = format!("发现新版本 v{}", man.latest);
    if !man.date.is_empty() {
        text.push_str(&format!("（{}）", man.date));
    }
    if !man.notes.is_empty() {
        text.push_str("\n\n");
        for n in &man.notes {
            text.push_str(&format!("· {n}\n"));
        }
    }
    // 清单里给了 exe 直链和 sha256 才提供「一键更新」，否则照旧去下载页
    let auto = can_auto_update(&man);
    if auto {
        text.push_str("\n现在下载并自动更新吗？\n（下载完会自动重启软件，盒子与设置都保留）");
    } else {
        text.push_str("\n是否打开下载页面？");
    }
    unsafe {
        let r = MessageBoxW(
            Some(hwnd),
            &windows::core::HSTRING::from(text),
            &windows::core::HSTRING::from("有新版本"),
            MB_YESNO | MB_ICONINFORMATION,
        );
        if r == IDYES {
            if auto {
                start_update();
            } else {
                open_page(&man);
            }
        }
    }
}

/// 命令行诊断：`lightbox.exe --fetch-update` —— 把清单里的安装包下载到内存里
/// 校验一遍，**不落盘、不安装**。
///
/// 用来分离「更新失败」到底是哪一步：清单解析（`--check-update`）没问题、
/// 这一步也没问题，那剩下的就只可能是替换文件那一环（杀软 / 权限）。
pub fn probe_download() -> Result<String, String> {
    let urls = update_urls();
    if urls.is_empty() {
        return Err("还没有配置更新地址".into());
    }
    let man = fetch_first(&urls)?;
    if !can_auto_update(&man) {
        return Err("清单里没有 exe 直链或 sha256，当前只能手动下载".into());
    }
    let t0 = Instant::now();
    let bytes = http::get_bytes(&man.download, DL_TIMEOUT_MS, DL_MAX_BYTES, &mut |_, _| true)?;
    let ms = t0.elapsed().as_millis();
    let actual = sha256::hex(&bytes);
    let ok = actual.eq_ignore_ascii_case(&man.sha256);
    let mut out = String::new();
    out.push_str(&format!("地址    : {}\n", man.download));
    out.push_str(&format!("版本    : {}\n", man.latest));
    out.push_str(&format!("下载    : {} 字节，用时 {} ms\n", bytes.len(), ms));
    out.push_str(&format!("清单大小: {}\n", man.size));
    out.push_str(&format!("清单摘要: {}\n", man.sha256));
    out.push_str(&format!("实际摘要: {}\n", actual));
    out.push_str(&format!("校验    : {}\n", if ok { "通过" } else { "不通过" }));
    Ok(out)
}

/// 命令行诊断：`lightbox.exe --check-update` —— 立刻拉一次清单并打印结果。
///
/// 不连 GUI、不落盘、不改 `update.json`，所以随时可以跑，也不影响当天的
/// 自动检查节奏。用来快速回答「到底是网络不通、地址不对，还是清单格式错了」。
pub fn probe() -> Result<String, String> {
    let urls = update_urls();
    if urls.is_empty() {
        return Err("还没有配置更新地址".into());
    }
    let man = fetch_first(&urls)?;
    let mut out = String::new();
    out.push_str(&format!("地址    : {}\n", urls.join(" / ")));
    out.push_str(&format!("本机    : {}\n", current_version()));
    out.push_str(&format!("最新    : {}\n", man.latest));
    out.push_str(&format!("日期    : {}\n", man.date));
    out.push_str(&format!(
        "有新版本: {}\n",
        if is_newer(&man.latest, &current_version()) {
            "是"
        } else {
            "否"
        }
    ));
    out.push_str(&format!("网页    : {}\n", man.page));
    out.push_str(&format!("安装包  : {}\n", man.download));
    out.push_str(&format!(
        "自动更新: {}\n",
        if can_auto_update(&man) {
            "可以（有 exe 直链 + sha256）"
        } else {
            "不行（清单缺 exe 直链或 sha256，只能打开下载页）"
        }
    ));
    out.push_str("更新说明:\n");
    for n in &man.notes {
        out.push_str(&format!("  - {n}\n"));
    }
    Ok(out)
}

/// 后台定时检查线程：启动后等 8 秒（先让盒子和托盘起来）**无条件查一次**，
/// 之后每 30 分钟醒一次，24 小时内不再重复请求。
///
/// 首轮为什么不受「一天一次」限制：`update.json` 里的 `last_check` 记的是
/// 「上次成功检查」，如果用户上午手动查过一次，下午重开软件时按 24 小时节流
/// 就会直接跳过 —— 结果设置页永远不亮红点，看起来像「根本不检查更新」。
/// 开了软件就该知道自己是不是旧版，所以每次启动都问一次。
///
/// 首轮走 `check_auto`（失败后在内部多试几轮）：开机自启时网络往往还没起来，
/// 一次性失败会让设置页一直挂着「检查失败」，要等下一个 30 分钟周期才恢复。
pub fn start() {
    std::thread::spawn(|| {
        std::thread::sleep(Duration::from_secs(8));
        let mut first_round = true;
        loop {
            let d = load_disk();
            let now = now_ms();
            let never = d.last_check == 0;
            let due = first_round || never || now.saturating_sub(d.last_check) >= CHECK_EVERY;
            // 失败后 30 分钟内不再试（避免断网时一直狂刷）；首轮例外
            let throttled =
                !first_round && !never && now.saturating_sub(d.last_try) < RETRY_EVERY;
            if due && !throttled {
                let mut d2 = load_disk();
                d2.last_try = now_ms();
                save_disk(&d2);
                check_auto();
            }
            first_round = false;
            std::thread::sleep(Duration::from_secs(30 * 60));
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    const EXE_URL: &str =
        "https://gitee.com/gathon/lightbox/releases/download/v1.0.14/lightbox-1.0.14.exe";

    /// 自动更新的门槛：exe 直链 + 64 位 sha256，缺一个就只能走下载页
    #[test]
    fn 清单带直链和摘要才能自动更新() {
        let sha = "0".repeat(64);
        let ok = parse_manifest(&format!(
            r#"{{"latest":"1.0.14","download":"{EXE_URL}","sha256":"{sha}","size":1337344}}"#
        ))
        .unwrap();
        assert!(can_auto_update(&ok));
        assert_eq!(ok.size, 1_337_344);

        // 老清单写的是发行版页面，不是 exe
        let page = parse_manifest(
            r#"{"latest":"1.0.14","download":"https://gitee.com/gathon/lightbox/releases"}"#,
        )
        .unwrap();
        assert!(!can_auto_update(&page));

        // 有直链但没摘要：不敢装
        let no_sha =
            parse_manifest(&format!(r#"{{"latest":"1.0.14","download":"{EXE_URL}"}}"#)).unwrap();
        assert!(!can_auto_update(&no_sha));

        // 带查询串的直链也认（Gitee 的 302 可能带 token）
        let q = parse_manifest(&format!(
            r#"{{"latest":"1.0.14","download":"{EXE_URL}?t=1","sha256":"{sha}"}}"#
        ))
        .unwrap();
        assert!(can_auto_update(&q));
    }

    #[test]
    fn 版本号逐段比较() {
        assert!(is_newer("1.0.14", "1.0.13"));
        assert!(is_newer("v1.1.0", "1.0.99"));
        assert!(!is_newer("1.0.13", "1.0.13"));
        assert!(!is_newer("1.0.9", "1.0.13"));
    }
}
