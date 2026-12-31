# GitHub 下载加速器 (Rust + GPUI)

基于 **Rust + GPUI (`0.3.0`)** 编写的 Windows 轻量级原生桌面下载加速工具，单文件可执行程序、低内存占用、GPU 加速渲染。

## 功能特性

- **内置常用加速节点**：
  - `https://cdn.gh-proxy.org/`（默认选中）
  - `https://edgeone.gh-proxy.org/`
  - `本机 Clash (127.0.0.1:7897)`（走本地 HTTP 代理）
  - `https://gh-proxy.org/`
  - `直连源站`
  - 支持在界面内临时 **添加 / 删除自定义加速域名或本地代理**
- **并发测速 & 一键选最快**：
  - 支持「全部测速」与单节点「测速」，真实探测 256 KB 耗时与吞吐速度，自动标出 `★ 最快` 节点
- **智能链接识别**：
  - 支持粘贴 GitHub 原始直链，也自动去重已带加速前缀的链接，下方实时预览并一键复制加速地址
  - 支持粘贴 `/releases/tag/...` 或 `/releases/latest` 网页地址，一键解析出该版本全部 Release 安装包并点选填入
- **原生保存弹窗与分片下载**：
  - 点击「下载」（或回车）弹出 Windows 原生「另存为」窗口，自动填充文件名
  - 实时展示进度条、百分比、已下载/总大小、瞬时速度与耗时。完成后可复制 SHA-256 或打开所在文件夹。

## 并发与续传

- 粘贴普通 HTTP 或 HTTPS 文件链接时，界面只显示直连和 HTTP 代理。GitHub 镜像用于 GitHub 地址。需要登录的链接仍然需要访问权限，程序不会读取浏览器的登录信息。
- 默认自动跟随重定向并探测 Range。文件大于 1 MiB 且服务器提供可用于校验的 ETag 或 Last-Modified 时，从最多 6 路开始，每片 1 MiB。视剩余分片和实测速度尝试 8、16、32 路，提速不足时回退，发生重试时降低并发。也可指定连接数上限。
- 分片失败最多重试 3 次。若服务端忽略 Range、范围不一致或版本变化，程序会重新请求完整文件。单连接模式不使用分片，中断后从头下载。
- 「暂停」保留已写入的分片。点击「继续」确认原保存位置，或重启后选择相同的链接、节点与保存位置。程序会验证文件标识及每个分片的 SHA-256，损坏的分片会重新下载。「取消下载」清除当前任务的临时文件。续传使用目标文件旁的 .ghdl.part 和 .ghdl.map，请勿手动修改。
- 最后写入完成并校验后才替换目标文件。点击结果中的 SHA-256 可复制完整摘要，供与发布方的校验值核对。

## 使用方式

[下载最新版 Windows x64 EXE](https://github.com/dyjx20004/gh-downloader-gpui/releases/latest/download/gh-downloader-gpui.exe)，双击即可运行。[历史版本和校验文件](https://github.com/dyjx20004/gh-downloader-gpui/releases)可在 Releases 查看。

每次推送到 `main` 后，GitHub Actions 会构建 Windows x64 发布版，嵌入并验证应用清单和图标。构建成功后自动发布 EXE 和 SHA-256 校验文件。一次推送包含多个提交时，以最后一个提交为准。也可在 Actions 中选择「构建并发布 Windows 版」，手动运行 `main` 分支的工作流。

## 本地编译（Windows `x86_64-pc-windows-gnu`）

项目已预编好 `gpui_renderer_d3d11` 所需的 16 个 DirectX 着色器（`shaders_cso/`）与 Common-Controls v6 清单（`app.manifest`），无需安装 Visual Studio / Windows SDK：

```powershell
powershell -ExecutionPolicy Bypass -File .\build.ps1
```

编译产物位于 `target\release\gh-downloader-gpui.exe`。
