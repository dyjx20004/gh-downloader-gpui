# GitHub 下载加速器 (Rust + GPUI)

基于 **Rust + GPUI (`0.3.0`)** 编写的 Windows 轻量级原生桌面下载加速工具，单文件可执行程序、低内存占用、GPU 加速渲染。

## 功能特性

- **内置常用加速节点**：
  - `https://cdn.gh-proxy.org/`（默认选中）
  - `https://edgeone.gh-proxy.org/`
  - `本机 Clash (127.0.0.1:7897)`（走本地 HTTP 代理）
  - `https://gh-proxy.org/`
  - `直连 GitHub`
  - 支持在界面内临时 **添加 / 删除自定义加速域名或本地代理**
- **并发测速 & 一键选最快**：
  - 支持「全部测速」与单节点「测速」，真实探测 256 KB 耗时与吞吐速度，自动标出 `★ 最快` 节点
- **智能链接识别**：
  - 支持粘贴 GitHub 原始直链，也自动去重已带加速前缀的链接，下方实时预览并一键复制加速地址
  - 支持粘贴 `/releases/tag/...` 或 `/releases/latest` 网页地址，一键解析出该版本全部 Release 安装包并点选填入
- **原生保存弹窗 & 流式下载**：
  - 点击「下载」（或回车）弹出 Windows 原生「另存为」窗口，自动填充文件名
  - 实时展示进度条、百分比、已下载/总大小、瞬时速度与耗时，支持中途取消下载（自动清理 `.part` 临时文件），完成后可一键打开所在文件夹

## 使用方式

直接前往 [Releases](https://github.com/dyjx20004/gh-downloader-gpui/releases) 下载 `gh-downloader-gpui.exe`，双击即可运行（无需安装运行时或附带 DLL）。

## 本地编译（Windows `x86_64-pc-windows-gnu`）

项目已预编好 `gpui_renderer_d3d11` 所需的 16 个 DirectX 着色器（`shaders_cso/`）与 Common-Controls v6 清单（`app.manifest`），无需安装 Visual Studio / Windows SDK：

```powershell
powershell -ExecutionPolicy Bypass -File .\build.ps1
```

编译产物位于 `target\release\gh-downloader-gpui.exe`。
