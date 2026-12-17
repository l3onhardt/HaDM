<p align="center"><strong>简体中文</strong>　·　<a href="README.en.md">English</a></p>

![哈DM · Hakimi Download Manager，适用于 Windows x64 的文件、影音与磁力下载管理器](docs/assets/cover-zh.png)

<p align="center">
  <a href="https://github.com/l3onhardt/HaDM/releases/download/v1.1.3/HaDM-1.1.3-Setup-x64.exe"><img src="docs/assets/get-zh.png" width="286" alt="下载 Windows 安装包"></a>
</p>
<p align="center"><a href="https://github.com/l3onhardt/HaDM/releases/download/v1.1.3/HaDM-v1.1.3-win64.zip">便携版 ZIP</a>　·　<a href="https://github.com/l3onhardt/HaDM/releases/tag/v1.1.3">v1.1.3 发行说明</a>　·　<a href="docs/guide.zh-CN.md">使用手册</a>　·　<a href="docs/development.zh-CN.md">从源码构建</a>　·　<a href="https://github.com/l3onhardt/HaDM/issues">反馈问题</a></p>

**哈DM** 把普通文件、网页影音、BT 种子和磁力链接放进同一个下载列表。粘贴链接即可新建任务，展开详情可以看到每段数据的传输速度。关掉主窗口后，后台还能继续下载。

![哈DM 深色桌面界面，左侧是分类，中间是下载列表，右侧显示速度曲线和分片进度](docs/assets/desktop-zh.png)

<sub>界面截图使用内置示例任务。速度数值仅用于展示界面。</sub>

## 开始下载

1. 在 **Windows 10 / 11 x64** 上运行 [HaDM-1.1.3-Setup-x64.exe](https://github.com/l3onhardt/HaDM/releases/download/v1.1.3/HaDM-1.1.3-Setup-x64.exe)。按当前用户安装，默认目录为 `%LOCALAPPDATA%\Programs\HaDM`。首次运行缺少 WebView2 时需要联网。
2. 复制文件或视频页面的链接，在主窗口按 <kbd>Ctrl</kbd> + <kbd>V</kbd>。也可以把 `.torrent` 文件拖入窗口。
3. 确认保存位置。视频任务可以按源站提供的选项选择画质、音轨和封装格式。需要额外组件时，在首次启动页点 **一键补齐**。

> [!NOTE]
> 此版本的 Windows 安装程序尚未做 Authenticode 签名。可按手册中的步骤对照 [SHA-256 校验文件](https://github.com/l3onhardt/HaDM/releases/download/v1.1.3/HaDM-1.1.3-Setup-x64.exe.sha256) 检查下载内容。

在搜索框粘贴多条链接或聊天文字可批量添加。若部分任务添加失败，检查剩余链接后即可重试。

## 用浏览器接管下载

安装包已包含 Chromium 扩展和本地通信程序。首次连接时，在 **浏览器集成** 中选择 Chrome 或 Edge，点 **打开并复制路径**。在扩展页开启 **开发者模式**，点 **加载已解压的扩展程序**，粘贴路径并确认。回到哈DM，看到 **已连接** 即可使用。

旧版扩展显示“未知来源”或开关变灰时，请先[核对扩展 ID 并重新加载](docs/guide.zh-CN.md#browser)。直接粘贴链接下载无需安装扩展。

| 想做什么 | 操作 |
| --- | --- |
| 只下载音频，或记住常用画质 | 在网页播放器上展开下载菜单，也可以按 <kbd>Alt</kbd> + <kbd>Shift</kbd> + <kbd>D</kbd> |
| 让浏览器处理这一次下载 | 按住 <kbd>Alt</kbd> 点击链接 |
| 从一个网页挑选多个文件 | 右键打开哈DM批量下载，按类型或文件名筛选 |
| 开会时给视频通话留出带宽 | 点主窗口顶部的速度曲线，设置全局限速 |
| 只保留种子中的几个文件 | 打开任务详情，在种子文件列表中勾选需要的项目 |

## 文档与参与

| 文档 | 内容 |
| --- | --- |
| [使用手册](docs/guide.zh-CN.md) | 安装校验、扩展连接、媒体组件、快捷键、故障排查与卸载 |
| [隐私和反馈](docs/guide.zh-CN.md#feedback) | 浏览器权限、本地数据、诊断字段和分享方式 |
| [开发手册](docs/development.zh-CN.md) | 进程架构、源码构建、CLI、测试、打包与贡献 |
| [反馈收件箱](scripts/feedback-inbox.md) | 导入 JSON，或为自托管版本接入 HTTPS 接收服务 |

遇到问题时，打开侧栏 **问题反馈**，写下复现步骤，预览后复制或保存。公开提交 [GitHub Issue](https://github.com/l3onhardt/HaDM/issues/new) 前，请移除联系方式、私人链接和登录信息。

## 许可证

哈DM 的源代码与项目文档按 [MIT 许可证](LICENSE) 发布。第三方依赖和另行下载的媒体工具适用各自的许可证。
