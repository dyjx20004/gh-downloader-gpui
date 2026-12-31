# Repository Guidelines

## Project Structure & Module Organization

This Windows desktop application uses Rust 2024 and GPUI 0.3 with Direct3D 11.

- `src/main.rs` manages window setup, application state, event handlers, and download progress.
- `src/downloader.rs` handles URL normalization, mirror definitions, speed probes, Release requests, and streaming downloads.
- `src/text_input.rs` implements editing, selection, and clipboard support. Keep shared themes and controls in `src/ui.rs`.
- `assets/` contains application icons. `shaders_cso/` supplies precompiled shaders. Keep generated binaries in `target/`.

## Build, Test, and Development Commands

Run PowerShell from the repository root. For direct Cargo commands, configure the shader directory once per session.

```powershell
$env:GPUI_SHADERS_DIR = "$PWD\shaders_cso"
cargo check --locked
cargo run --locked
cargo test --locked
```

Use `cargo check` for type checking, `cargo run` to launch the desktop app, and `cargo test` to run Rust tests. The `--locked` flag preserves dependency versions.

For a packaged build, run `powershell -ExecutionPolicy Bypass -File .\build.ps1`. The script expects the stable Windows GNU toolchain under `$HOME\.rustup` and Python on PATH. It builds `target\release\gh-downloader-gpui.exe` and embeds the manifest and icons.

On an MSVC setup, run `cargo build --release --locked` with the shader variable above, then embed and verify Windows resources separately.

```powershell
python tools\embed_manifest.py target\release\gh-downloader-gpui.exe app.manifest assets\app.ico
```

## Coding Style & Naming Conventions

Use four-space indentation and Rust conventions. Name modules and functions in `snake_case`, types in `UpperCamelCase`, and constants in `SCREAMING_SNAKE_CASE`. Check formatting with `cargo fmt --check` and lint with `cargo clippy --locked --all-targets`. Keep network and file operations off the GPUI thread. Use Simplified Chinese for user-facing text.

## Testing Guidelines

There is no automated suite or coverage threshold yet. Add Rust `#[test]` cases inside a module-local `#[cfg(test)] mod tests`. Name tests by behavior, such as `normalizes_prefixed_github_url`. Prefer deterministic inputs over live mirrors.

For UI changes, check both themes, narrow windows, and long URLs. For download changes, verify Release selection, save-dialog cancellation, progress, and partial-file cleanup.

## Commit & Pull Request Guidelines

Follow the existing `feat:`, `feat(ui):`, and `build:` patterns with a short imperative summary. Describe the change, link relevant issues, and list checks performed. Include screenshots for visual changes and note the Windows display scale.

## Agent Workflow

After each completed task, verify the changes, commit only task-related edits, and automatically push to the current branch's upstream. Skip unchanged tasks. Never force-push. Report the commit hash and push result, including any blockers.
