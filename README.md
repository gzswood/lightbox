<div align="center">

# LightBox 桌面收纳盒

**把散在桌面上的快捷方式收进收纳盒 —— Windows 轻量桌面整理工具**

单文件 exe，绿色免安装，约 **1.0 MB**。所有收纳盒嵌入任务栏或以Dock模式贴于屏幕边缘。

[![版本](https://img.shields.io/badge/version-1.0.13-4C8BF5?style=flat-square)](https://gitee.com/gathon/lightbox/releases)
[![平台](https://img.shields.io/badge/platform-Windows%2010%20%2F%2011-0078D6?style=flat-square&logo=windows&logoColor=white)](#系统要求)
[![协议](https://img.shields.io/badge/license-AGPL--3.0-blue?style=flat-square)](./LICENSE)
[![Rust](https://img.shields.io/badge/Rust-1.77%2B-000000?style=flat-square&logo=rust&logoColor=white)](https://www.rust-lang.org/)

[下载最新版](https://gitee.com/gathon/lightbox/releases) · [功能](#功能) · [使用](#使用) · [构建](#构建) · [常见问题](#常见问题) · [更新记录](docs/version_list.md) · [GitHub 镜像](https://github.com/gzswood/lightbox)

</div>

***

> **v1.0.0 是彻底重写的一版**： **纯 Rust + Win32**，
> exe **约 1.0 MB**，进程树专用内存 **约 13 MB（1 个进程）**。
>
> **下载与自动更新都以 Gitee 为准。** 

***

> **完全免费，绿色**，没有广告、没有捆绑、没有常驻后台服务，不收集任何使用数据。

## 简介

LightBox 解决一个很小的问题：

把桌面上的图标归类整理到**收纳盒**，像一排书签，点开书签，单击启动程序。

支持 **Windows 10 与 Windows 11**（含 Win11 任务栏）。

| Windows 10 | Windows 11 |
| :---: | :---: |
| <img src="docs/images/win10.jpg" width="470" alt="LightBox 在 Windows 10 上运行：嵌在任务栏，弹出面板与设置页"> | <img src="docs/images/win11.jpg" width="490" alt="LightBox 在 Windows 11 上运行：嵌在任务栏，弹出面板与设置页"> |

<sub>实际运行效果：任务栏模式，收纳盒弹窗和设置页面。</sub>

## 使用

1. 从 [Releases](https://gitee.com/gathon/lightbox/releases) 下载 `lightbox.exe`，放到一个**固定的文件夹**里
   （比如 `D:\LightBox`），不要放在「下载」目录里，清理下载文件夹会把它一起删掉
2. 双击运行，**任务栏里出现一条收纳盒**（默认创建「系统工具」「办公工具」两个盒子）
3. 拖动桌面上的图标到收纳盒上，松开鼠标 —— 图标会**移动**进盒子里，可以框选或分类选择摆放
4. 点主界面上的收纳盒，弹出面板，单击图标启动程序
5. 收纳盒里的图标，可以自由拖放，移动位置，重命名等。

## 系统要求

| 项 | 要求 |
| --- | --- |
| 系统 | Windows 10 64 位 / Windows 11 64 位 |
| 运行时 | **不需要额外运行时**（不依赖 WebView2 / .NET / Node） |
| 权限 | 不需要管理员权限 |
| 磁盘 | 约 1 MB，加你自己的快捷方式 |

## 数据与备份

程序读写的文件都在 **exe 同一个目录**（exe 放在没有写权限的位置时，自动退回 `%LOCALAPPDATA%\LightBox`，
设置页的「存储位置」显示的就是实际在用的那个目录）。**第一次启动**（目录里只有 `lightbox.exe`）时，
会自动建好 `config.json`、`boxes\`（里面是「系统工具」「办公工具」两个默认盒的目录）、
`lightbox.log`、`update.json`：

| 文件 | 内容 | 要备份吗 |
| --- | --- | :---: |
| `config.json` | 盒子列表、顺序、外观设置 | **要** |
| `boxes\{盒子id}\*.lnk` | 盒子里实际收纳的快捷方式文件 | **要** |
| `config.backup.json` | 每次启动时的配置快照，误操作后可以拿回来 | 可选 |
| `config.before-v5.json` | 升级到长条模型之前的旧配置备份 | 可选 |
| `lightbox.log` | 运行日志，排障用 | 不用 |

**换机器或重装**：把 `config.json` 和 `boxes` 目录一起拷过去即可，盒子布局和里面的图标都在。
只拷 `config.json` 会得到一堆空盒子。

**升级版本**：程序不会自动安装，需**手动下载 `lightbox.exe` 覆盖旧文件**。
覆盖前请先退出托盘里的 LightBox，并**备份 `config.json` + `boxes\` 目录** ——
从 0.9.x 升到 1.0.0 时配置文件会在首次启动时迁移且不可回退，详见下方「常见问题」。

## 卸载

- **解散收纳盒** 逐个点击收纳盒右键，点击解散收纳盒，将图标全部放回桌面，取消软件开机自启。

## 构建

要求：Windows 10/11 x64、**Rust 1.77+（MSVC 工具链）**。不需要 Node，不需要 WebView2。

```bash
git clone https://gitee.com/gathon/lightbox.git          # 国内访问更快
# 镜像：git clone https://github.com/gzswood/lightbox.git
cd lightbox

cd native
cargo build --release
```

产物：`native/target/release/lightbox.exe`（单文件，约 1.0 MB，直接可用）。

开发模式（带调试输出）：

```bash
cd native
cargo run
```

跑测试：

```bash
cd native
cargo test
```

## 常见问题

<details>
<summary><b>点长条没反应？</b></summary>

先确认长条真的在任务栏里 —— 任务栏内容多的时候长条会被挤走，
可以点托盘菜单「显示 / 隐藏长条」切换一次，或者用滚轮横向滚动找它。

长条是任务栏的子窗口，Windows 任务栏本身被占用（比如任务栏正在弹出搜索框）时会暂时不响应，
属于正常现象。

</details>

<details>
<summary><b>长条的位置不对 / 跑到屏幕中间了？</b></summary>

长条跟着任务栏走。如果任务栏被改成了竖着放或浮动，长条会降级成桌面上的普通窗口，
右键长条可以拖动。

改回底部横条任务栏后，长条会自动回到任务栏里。

</details>

<details>
<summary><b>升级新版本会不会丢我的盒子配置？</b></summary>

**盒子和图标不会丢**：`config.json` 和 `boxes\` 目录跟 exe 是分开的，覆盖 exe 不动它们
（实测 5 个盒子 / 74 个 `.lnk` 完整保留）。

但 **v1.0.0 是配置模型变更，且不可回退**：把「N 个盒子各自摆放」换成「一条长条」，
首次启动会把 `config.json` 从 v3 迁到 v5 —— 丢弃 `group` / `group_pos`、
各盒 `x/y` 统一、`in_bar` 归 false，并写入 `bar`。**升上去以后不能再退回 0.9.x 使用**。

所以覆盖前请把整个 exe 目录（`config.json` + `boxes\`）复制一份。
程序自己会留 `config.before-v5.json` 和 `config.backup.json`，但前者存的是 v4 阶段、
后者每次启动都会被覆盖，**都不能代替完整备份**。想回到 0.9.x，请用你自己的备份还原。

</details>

<details>
<summary><b>杀毒软件报警 / 提示未知发布者？</b></summary>

exe 没有买代码签名证书（个人项目，证书一年几千块），所以 Windows 会显示「未知发布者」，
部分杀软对不认识的单文件 exe 也会先拦一下。加信任即可。

想彻底放心可以自己编译：源码全在仓库里，`cargo build --release` 出来的就是同一个东西。

</details>

<details>
<summary><b>点了图标没反应？</b></summary>

如果弹了「快捷方式指向的程序已不存在」，说明那个软件被卸载或换了位置 —— 把快捷方式删掉重新建一个。

如果什么提示都没有，检查一下：快捷方式本身在资源管理器里双击能不能打开。
LightBox 是解析 `.lnk` 拿到真实目标再启动的，比直接双击更严格。

</details>

<details>
<summary><b>支持多个显示器吗？两个屏缩放比例不一样呢？</b></summary>

支持。所有坐标都是**物理像素**，按所在显示器的实际缩放算，125% + 150% 混插也不会跑到错误的屏上。
切换显示模式（笔记本 ↔ 外接、双屏 ↔ 单屏、更换主屏）后会自动换算到新屏。

</details>

<details>
<summary><b>会不会自己弹窗催我更新？</b></summary>

不会。检查更新全程静默，有新版本只在**设置窗口的版本号**那里显示更新提示，
你自己决定点不点。托盘菜单里有「检查更新…」可以手动查。

</details>

## 技术栈

| 分类 | 选型 |
| --- | --- |
| 语言 | **Rust**（全栈，无前端） |
| 应用框架 | **无** —— 直接 Win32 窗口 + 一个消息循环 |
| 依赖 | `windows` 0.62（Win32 FFI）、`serde` / `serde_json`、`image`、`base64`、`uuid` |
| 窗口 | 分层窗口（`WS_EX_LAYERED` + `UpdateLayeredWindow`），自绘全部 UI |
| 任务栏 | Win11 走 owner 挂载，Win10 走 `SetParent`，长条成为任务栏真子窗口 |
| DPI | `DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2`，坐标一律物理像素 |
| 网络 | 手写 WinHTTP FFI（`http.rs`），**零第三方网络依赖** |
| 持久化 | `serde_json` → `config.json` |
| 图标提取 | `SHGetFileInfoW` + `HICON` → BGRA 位图 |
| 构建 | `cargo build --release`（`opt-level=s` + LTO + strip） |

**为什么不用现成框架？** 旧版用 Tauri v2 + React，运行时要拉起一组 WebView2 进程，
整棵进程树的专用内存合计约 464 MB（15 个进程），Win11 上还会偶发卡顿、点击无响应。
纯 Win32 重写后是**单进程、单消息循环**，没有第二个进程要调度，
专用内存约 13 MB，exe 也从 3.9 MB 缩到约 1.0 MB。

## 目录结构

```
native/               原生实现（Rust）
  src/main.rs         入口：单实例锁、DPI 初始化、启动长条
  src/app.rs          主窗口与消息循环、托盘菜单
  src/bar.rs          长条（任务栏胶囊）：分段布局、滚动、绘制
  src/taskbar.rs      任务栏探测、挂载/卸载、托盘区边界
  src/panel.rs        弹出面板：格子布局、框选多选、拖动排序
  src/dnd.rs          OLE 拖放：拖入收纳 / 拖出到桌面
  src/config.rs       config.json 读写、盒子目录、版本迁移
  src/settings.rs     设置窗口（名称 / 颜色 / 透明度 / 开关）
  src/picker.rs       自绘取色器 + 吸管
  src/theme.rs        主题：由背景色推导字色、分隔线、强调色
  src/render.rs       画布：位图绘制、圆角、文本
  src/glass.rs        毛玻璃（DWM Acrylic）
  src/icons.rs        图标提取与缓存
  src/shortcut.rs     .lnk 解析与进程启动
  src/desktop.rs      桌面目录、桌面图标刷新
  src/menu.rs         右键菜单
  src/tray.rs         托盘图标
  src/updater.rs      版本检查（静默、不弹窗）
  src/http.rs         WinHTTP 封装
  src/autostart.rs    开机自启（注册表 Run 键）
  src/log.rs          日志落盘
  src/collate.rs      中文名称排序
  src/geom.rs         坐标与缩放换算
  src/iconpick.rs     .ico 文件选择对话框
  assets/app.rc       嵌入 exe 的图标资源
update-site/          更新清单 version.json（程序直接读 Gitee raw，不用自建站点）
                      ⚠️ 目录名沿用旧称，路径已编译进 exe，不能改名或移动
docs/                 更新记录与截图
```

## 开源协议

Copyright (C) 2026 Gathon

本项目以 **[GNU AGPL-3.0](https://www.gnu.org/licenses/agpl-3.0.html)** 协议开源，协议全文见 [LICENSE](LICENSE)。

你可以自由使用、修改、分发，自己用或者公司内部用没有任何额外义务。AGPL-3.0 是强 copyleft 协议：
**基于本项目修改后的版本如果对外分发，必须以同样的协议公开源代码**；把它部署成网络服务供他人使用时，
也要提供对应源码。这条约束的目的是防止有人拿它做闭源的二次打包、或者包装成收费软件。

## 更多

- 仓库（主）：<https://gitee.com/gathon/lightbox>
- 代码镜像：<https://github.com/gzswood/lightbox>（只托管代码，不发布安装包）
- 版本下载：<https://gitee.com/gathon/lightbox/releases>
- 问题反馈：<https://gitee.com/gathon/lightbox/issues>
- 更新记录：[docs/version_list.md](docs/version_list.md)

<div align="center">
<img src="docs/images/xcoder.jpg" width="256" alt="微信公众号：爱学习的xcoder" />

作者：Gathon

微信：gzswood

微信公众号：爱学习的xcoder
</div>
