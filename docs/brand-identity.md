# 哈DM（哈基米 Download Manager）品牌与视觉识别规范

## 1. 品牌命名体系

| 维度 | 中文（zh-CN） | 英文（en-US） | 使用场景 |
| --- | --- | --- | --- |
| **品牌简称 / Wordmark** | **哈DM** | **HaDM** | 侧边栏主标识、托盘浮窗、扩展弹窗、菜单项、快捷方式 |
| **产品全称** | **哈基米 Download Manager** | **Hakimi Download Manager** | 窗口标题副名、设置页关于卡片、欢迎页副标题、对外介绍 |
| **标准组合展示名** | **哈DM — 哈基米 Download Manager** | **HaDM — Hakimi Download Manager** | 桌面窗口标题、浏览器扩展名称、系统托盘悬停提示、安装器名称 |
| **品牌 Slogan** | 哈气全开 · 多线程高速与全网影音下载管理器 | Full-hiss multi-connection & media download manager | 设置页关于卡片、发布说明 |

> 命名由来：取自橘猫“哈气 / 哈基米”高频爆发意象，以“哈”替代传统 DM 前缀，传达瞬间拉满带宽、零妥协的极速下载性格。

## 2. 应用图标规范

- **主视觉母版**：`docs/assets/hadm-icon-512.png`（512×512 RGBA，Superellipse Squircle `p = 4.6`，顶部微高光内描边）
- **核心识别元素**：
  1. 经典飞机耳橘猫“哈气”神态（圆润贴耳轮廓、犀利眯眼、张口露双尖牙）；
  2. 暖橘—珊瑚红径向速度射线背景（浅色/深色 Windows 11 Mica 与任务栏下均具备高边界对比度）；
  3. 右下角深海蓝光泽下载徽章（衔接应用主色调，16px–256px 全尺寸可读）。

### 图标资产映射表

| 目标平台 / 模块 | 路径 | 规格 |
| --- | --- | --- |
| Tauri 桌面端 & Windows EXE | `apps/pdm-ui/src-tauri/icons/icon.ico` | 16 / 24 / 32 / 48 / 64 / 128 / 256 多层 ICO |
| Tauri PNG 图标 | `apps/pdm-ui/src-tauri/icons/{32x32,128x128,icon}.png` | 32 / 128 / 256 RGBA |
| 桌面 UI 侧边栏 / 托盘浮窗 / 关于页 | `apps/pdm-ui/src/assets/hadm-icon.png` | 128×128 RGBA |
| 桌面前端 Favicon | `apps/pdm-ui/public/favicon.png` | 64×64 RGBA |
| Win32 后台系统托盘 | `crates/pdm-daemon/assets/tray-32.png` | 32×32 RGBA（`CreateIconFromResourceEx` 原生加载） |
| Chromium MV3 浏览器扩展 | `extensions/pdm-browser/public/icons/icon{16,32,48,128}.png` | 16 / 32 / 48 / 128 RGBA |

## 3. 技术标识兼容约定

为保证现有安装、固定 Chrome 扩展 ID（`ggajagfongigbcheckdcldgcbbffgenc`）、本地 IPC 管道、Native Messaging 宿主（`com.pdm.native_host`）与自定义协议（`pdm://`）零破坏升级，所有底层二进制文件名、Crate 名称与协议标识保持向后兼容，全部用户可见界面、图标、安装包与扩展文案均统一升级为 **哈DM（哈基米 Download Manager）**。
