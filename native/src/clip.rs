//! 剪贴板：面板图标的「复制 / 粘贴」，以及调色板 hex 输入框的文本复制粘贴。
//!
//! 图标那边只认**文件列表**（`CF_HDROP`）这一种格式：复制时把盒子里的 `.lnk`
//! 路径放上去（资源管理器也能直接粘），粘贴时再取回来。文本 / 图片 / HTML
//! 一概不碰 —— 盒子里装的是快捷方式，粘一段文字或一张截图进来没有任何意义。
//!
//! 文本（`CF_UNICODETEXT`）只给调色板的 hex 输入框用，见 `set_text` / `text`。

use std::path::Path;

use windows::Win32::Foundation::{GlobalFree, HANDLE, HGLOBAL};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, OpenClipboard, SetClipboardData,
};
use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GHND};
use windows::Win32::System::Ole::{CF_HDROP, CF_UNICODETEXT};

/// 把一个文件列表放进剪贴板。
///
/// 内存块交给系统之后**不能**再自己释放：`SetClipboardData` 成功就归剪贴板所有。
pub fn set_files(paths: &[String]) -> Result<(), String> {
    if paths.is_empty() {
        return Ok(());
    }
    let files: Vec<std::path::PathBuf> = paths.iter().map(std::path::PathBuf::from).collect();
    let hg = crate::dnd::make_hdrop(&files).ok_or_else(|| "分配剪贴板内存失败".to_string())?;
    unsafe {
        OpenClipboard(None).map_err(|e| format!("打开剪贴板失败：{e}"))?;
        // EmptyClipboard 失败也没关系（原本就是空的），接着写
        let _ = EmptyClipboard();
        let r = SetClipboardData(CF_HDROP.0 as u32, Some(HANDLE(hg.0)));
        let _ = CloseClipboard();
        if let Err(e) = r {
            // 写失败时这块内存还归我们，得自己还回去，不然每失败一次漏一次
            let _ = GlobalFree(Some(hg));
            return Err(format!("写入剪贴板失败：{e}"));
        }
    }
    Ok(())
}

/// 剪贴板里的文件列表（没有 `CF_HDROP` 就是空）。
///
/// 别的程序正占着剪贴板时会打开失败，这里当作「没有」处理 —— 菜单里那一项
/// 直接是灰的，点不动，不会弹出莫名其妙的错误框。
pub fn files() -> Vec<String> {
    unsafe {
        if OpenClipboard(None).is_err() {
            return Vec::new();
        }
        let out = match GetClipboardData(CF_HDROP.0 as u32) {
            Ok(h) if !h.is_invalid() => crate::dnd::parse_hdrop(HGLOBAL(h.0)),
            _ => Vec::new(),
        };
        let _ = CloseClipboard();
        out
    }
}

/// 剪贴板里**能粘贴进盒子**的条目：只要快捷方式（`.lnk` / `.url`）。
///
/// 盒子只装快捷方式（`config::is_shortcut` 同一套规则），所以别的类型即使
/// 复制进来了也不列出来 —— 粘进去也不会成为盒子里的一个图标。
pub fn pasteable() -> Vec<String> {
    files()
        .into_iter()
        .filter(|p| {
            matches!(
                Path::new(p).extension().and_then(|e| e.to_str()).map(|e| e.to_ascii_lowercase()).as_deref(),
                Some("lnk") | Some("url")
            )
        })
        .collect()
}

/// 现在有没有东西可粘（右键菜单靠它决定「粘贴」是不是灰的）
pub fn can_paste() -> bool {
    !pasteable().is_empty()
}

/// 把一段文本放进剪贴板（给调色板 hex 输入框的「复制」用）。
///
/// 和 `set_files` 一样：内存块交出去成功之后就不能再自己释放。
pub fn set_text(text: &str) -> Result<(), String> {
    let utf16: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
    unsafe {
        let hg = GlobalAlloc(GHND, utf16.len() * 2)
            .map_err(|e| format!("分配剪贴板内存失败：{e}"))?;
        let p = GlobalLock(hg);
        if p.is_null() {
            let _ = GlobalFree(Some(hg));
            return Err("锁定剪贴板内存失败".into());
        }
        std::ptr::copy_nonoverlapping(utf16.as_ptr(), p as *mut u16, utf16.len());
        let _ = GlobalUnlock(hg);
        OpenClipboard(None).map_err(|e| format!("打开剪贴板失败：{e}"))?;
        let _ = EmptyClipboard();
        let r = SetClipboardData(CF_UNICODETEXT.0 as u32, Some(HANDLE(hg.0)));
        let _ = CloseClipboard();
        if let Err(e) = r {
            let _ = GlobalFree(Some(hg));
            return Err(format!("写入剪贴板失败：{e}"));
        }
    }
    Ok(())
}

/// 剪贴板里的文本（没有文本格式就是 `None`）。
///
/// 长度封顶 64K 个 UTF-16 单元：剪贴板里的东西不可信，遇到没有结尾 0 的
/// 脏数据就别一路扫下去。
pub fn text() -> Option<String> {
    unsafe {
        if OpenClipboard(None).is_err() {
            return None;
        }
        let out = match GetClipboardData(CF_UNICODETEXT.0 as u32) {
            Ok(h) if !h.is_invalid() => {
                let hg = HGLOBAL(h.0);
                let p = GlobalLock(hg);
                if p.is_null() {
                    None
                } else {
                    let base = p as *const u16;
                    let mut len = 0usize;
                    while len < 0x1_0000 && *base.add(len) != 0 {
                        len += 1;
                    }
                    let s = String::from_utf16_lossy(std::slice::from_raw_parts(base, len));
                    let _ = GlobalUnlock(hg);
                    Some(s)
                }
            }
            _ => None,
        };
        let _ = CloseClipboard();
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 只有快捷方式算「可粘贴」，文本 / 图片 / 普通文件都不算
    #[test]
    fn 只认快捷方式() {
        let ok = |p: &str| {
            matches!(
                Path::new(p).extension().and_then(|e| e.to_str()).map(|e| e.to_ascii_lowercase()).as_deref(),
                Some("lnk") | Some("url")
            )
        };
        assert!(ok("C:/Users/x/Desktop/微信.lnk"));
        assert!(ok("C:/Users/x/Desktop/主页.URL"));
        assert!(!ok("C:/Users/x/a.txt"));
        assert!(!ok("C:/Users/x/a.png"));
        assert!(!ok("C:/Users/x/无扩展名"));
    }
}
