# GitHub 下载加速器贡献指南

## 项目结构

本项目使用 Rust 2024、GPUI 0.3 和 Direct3D 11 开发 Windows 桌面应用。

- `src/main.rs` 管理窗口、应用状态、事件处理和下载进度展示。
- `src/downloader.rs` 负责链接规范化、节点定义、测速、Release 解析和流式下载。
- `src/text_input.rs` 处理文本编辑、选区和剪贴板交互。`src/ui.rs` 定义主题和通用控件。
- `assets/` 存放应用图标，`shaders_cso/` 存放预编译着色器，`target/` 存放构建产物。

## 本地开发

在仓库根目录打开 PowerShell。直接使用 Cargo 时，每个新会话先设置着色器路径。

```powershell
$env:GPUI_SHADERS_DIR = "$PWD\shaders_cso"
cargo check --locked  # 检查类型
cargo run --locked    # 启动应用
cargo test --locked   # 运行测试
```

## 构建 Windows 程序

两种工具链都需要在命令行中能调用 Python。输出文件为 `target\release\gh-downloader-gpui.exe`。

**GNU 工具链**需安装在 `$HOME\.rustup` 下。运行以下脚本完成编译、嵌入应用清单和图标并验证资源。

```powershell
powershell -ExecutionPolicy Bypass -File .\build.ps1
```

**MSVC 工具链**需先设置上面的着色器路径。编译成功后再嵌入并验证资源。

```powershell
cargo build --release --locked
python tools\embed_manifest.py target\release\gh-downloader-gpui.exe app.manifest assets\app.ico
```

## 代码规范

使用四个空格缩进。模块和函数使用 `snake_case`，类型使用 `UpperCamelCase`，常量使用 `SCREAMING_SNAKE_CASE`。避免在 GPUI 主线程执行阻塞式网络请求或文件操作。

使用 `cargo fmt --check` 检查格式，使用 `cargo clippy --locked --all-targets` 检查代码。

## 测试与验收

当前没有自动化测试套件或覆盖率门槛。新增单元测试放在对应模块的 `#[cfg(test)] mod tests` 中，使用 `#[test]` 标注。按行为命名，例如 `normalizes_prefixed_github_url`。优先使用固定输入，避免依赖公网节点。

- 修改界面时，检查深浅主题、窄窗口和长链接显示，并记录 Windows 显示缩放比例。
- 修改下载流程时，验证 Release 文件选择、取消另存为、进度更新，以及中途取消后是否清理 `.part` 文件。

## 提交前缀

功能、界面和构建改动分别沿用 `feat:`、`feat(ui):` 和 `build:`，例如 `feat(ui): 优化节点测速状态显示`。
