#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod downloader;
mod text_input;

use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use gpui::{
    App, Bounds, ClipboardItem, Context, Entity, FocusHandle, Focusable, Image, ImageFormat,
    MouseButton, MouseDownEvent, MouseMoveEvent, ScrollHandle, SharedString, Subscription,
    TitlebarOptions, Window, WindowBounds, WindowOptions, canvas, div, fill, img, point,
    prelude::*, px, relative, rgb, rgba, size,
};
use gpui_platform_windows::WindowsPlatform;

use downloader::{
    DEFAULT_PROBE_URL, DownloadEvent, MirrorKind, MirrorNode, ReleaseAsset, SpeedStatus,
    build_request_url, download_file, ensure_trailing_slash, fetch_release_assets, format_bytes,
    format_speed, infer_filename, normalize_github_url, parse_release_tag_api, runtime,
    speed_test_mirror,
};
use text_input::{TextInput, TextInputEvent, bind_text_input_keys};

#[derive(Clone, Debug)]
enum DownloadState {
    Idle,
    PickingPath,
    Downloading {
        dest: PathBuf,
        downloaded: u64,
        total: Option<u64>,
        speed_bps: f64,
        elapsed_secs: f64,
    },
    Finished {
        dest: PathBuf,
        bytes: u64,
        elapsed_secs: f64,
    },
    Cancelled,
    Failed(String),
}

const APP_ICON_PNG: &[u8] = include_bytes!("../assets/app-icon.png");
const SCROLLBAR_MARGIN: f32 = 8.0;
const SCROLLBAR_MIN_THUMB: f32 = 36.0;
const SCROLLBAR_WIDTH: f32 = 8.0;
const SCROLLBAR_HIT_WIDTH: f32 = 16.0;
const SCROLL_FADE_HEIGHT: f32 = 22.0;

/// Compute `(thumb_top, thumb_height)` relative to the track when content overflows.
fn scrollbar_metrics(
    track_h: f32,
    viewport_h: f32,
    max_scroll: f32,
    scroll_y: f32,
) -> Option<(f32, f32)> {
    if max_scroll <= 0.5 || viewport_h <= 1.0 || track_h <= 1.0 {
        return None;
    }
    let content_h = viewport_h + max_scroll;
    let thumb_h = (track_h * (viewport_h / content_h))
        .max(SCROLLBAR_MIN_THUMB)
        .min(track_h);
    let travel = (track_h - thumb_h).max(0.0);
    let ratio = (scroll_y / max_scroll).clamp(0.0, 1.0);
    Some((travel * ratio, thumb_h))
}

struct GhDownloaderApp {
    focus_handle: FocusHandle,
    app_icon: Arc<Image>,
    scroll_handle: ScrollHandle,
    scrollbar_drag: Option<(f32, f32)>,
    scrollbar_hovered: bool,
    mirrors: Vec<MirrorNode>,
    selected_mirror_id: usize,
    next_mirror_id: usize,
    url_input: Entity<TextInput>,
    custom_mirror_input: Entity<TextInput>,
    show_add_mirror: bool,
    download_state: DownloadState,
    cancel_flag: Option<Arc<AtomicBool>>,
    toast: Option<(String, bool)>, // (message, is_error)
    release_assets: Vec<ReleaseAsset>,
    release_tag: String,
    loading_release: bool,
    _subscriptions: Vec<Subscription>,
}

impl Focusable for GhDownloaderApp {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl GhDownloaderApp {
    fn new(cx: &mut Context<Self>) -> Self {
        let url_input = cx.new(|cx| {
            TextInput::new(
                "粘贴 GitHub Release / ZIP / Raw 下载地址，例如 https://github.com/...",
                cx,
            )
        });
        let custom_mirror_input = cx.new(|cx| {
            TextInput::new(
                "输入自定义加速前缀 (如 https://hk.gh-proxy.com/) 或代理 (http://127.0.0.1:7890)",
                cx,
            )
        });

        let sub1 = cx.subscribe(&url_input, |this, _, event: &TextInputEvent, cx| match event {
            TextInputEvent::Changed => {
                this.toast = None;
                this.release_assets.clear();
                this.release_tag.clear();
                cx.notify();
            }
            TextInputEvent::Submitted => {
                this.start_download_flow(cx);
            }
        });

        let sub2 = cx.subscribe(
            &custom_mirror_input,
            |this, _, event: &TextInputEvent, cx| {
                if let TextInputEvent::Submitted = event {
                    this.add_custom_mirror_from_text(cx);
                }
            },
        );

        let mirrors = MirrorNode::defaults();
        let next_mirror_id = mirrors.len() + 1;

        Self {
            focus_handle: cx.focus_handle(),
            app_icon: Arc::new(Image::from_bytes(ImageFormat::Png, APP_ICON_PNG.to_vec())),
            scroll_handle: ScrollHandle::new(),
            scrollbar_drag: None,
            scrollbar_hovered: false,
            mirrors,
            selected_mirror_id: 1,
            next_mirror_id,
            url_input,
            custom_mirror_input,
            show_add_mirror: false,
            download_state: DownloadState::Idle,
            cancel_flag: None,
            toast: None,
            release_assets: Vec::new(),
            release_tag: String::new(),
            loading_release: false,
            _subscriptions: vec![sub1, sub2],
        }
    }

    fn selected_mirror(&self) -> Option<&MirrorNode> {
        self.mirrors.iter().find(|m| m.id == self.selected_mirror_id)
    }

    fn fastest_mirror_id(&self) -> Option<usize> {
        self.mirrors
            .iter()
            .filter_map(|m| match m.status {
                SpeedStatus::Ok { bytes_per_sec, .. } => Some((m.id, bytes_per_sec)),
                _ => None,
            })
            .max_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal))
            .map(|(id, _)| id)
    }

    fn probe_target_url(&self, cx: &App) -> String {
        let raw = self.url_input.read(cx).text();
        if let Ok(norm) = normalize_github_url(&raw) {
            if parse_release_tag_api(&norm).is_none() {
                return norm;
            }
        }
        DEFAULT_PROBE_URL.to_string()
    }

    fn test_single_mirror(&mut self, mirror_id: usize, cx: &mut Context<Self>) {
        let Some(mirror) = self.mirrors.iter_mut().find(|m| m.id == mirror_id) else {
            return;
        };
        if matches!(mirror.status, SpeedStatus::Testing) {
            return;
        }
        mirror.status = SpeedStatus::Testing;
        let kind = mirror.kind.clone();
        let probe_url = self.probe_target_url(cx);
        cx.notify();

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        runtime().spawn(async move {
            let res = speed_test_mirror(kind, probe_url).await;
            let _ = tx.send(res);
        });

        cx.spawn(async move |this, cx| {
            if let Some(status) = rx.recv().await {
                let _ = this.update(cx, |this, cx| {
                    if let Some(m) = this.mirrors.iter_mut().find(|m| m.id == mirror_id) {
                        m.status = status;
                    }
                    cx.notify();
                });
            }
        })
        .detach();
    }

    fn test_all_mirrors(&mut self, cx: &mut Context<Self>) {
        let ids: Vec<usize> = self.mirrors.iter().map(|m| m.id).collect();
        self.toast = Some(("正在并发测速全部加速节点（256 KB 实测）...".into(), false));
        for id in ids {
            self.test_single_mirror(id, cx);
        }
    }

    fn select_fastest(&mut self, cx: &mut Context<Self>) {
        if let Some(best_id) = self.fastest_mirror_id() {
            self.selected_mirror_id = best_id;
            if let Some(m) = self.selected_mirror() {
                self.toast = Some((format!("已切换至最快节点：{}", m.name), false));
            }
            cx.notify();
        } else {
            self.toast = Some(("请先点击「全部测速」获取节点速度".into(), true));
            cx.notify();
        }
    }

    fn add_custom_mirror_from_text(&mut self, cx: &mut Context<Self>) {
        let raw = self.custom_mirror_input.read(cx).text();
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            self.toast = Some(("请输入加速域名或代理地址".into(), true));
            cx.notify();
            return;
        }
        let normalized = if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
            trimmed.to_string()
        } else {
            format!("https://{trimmed}")
        };
        let Ok(parsed) = url::Url::parse(&normalized) else {
            self.toast = Some(("地址格式不正确，例如 https://hk.gh-proxy.com/".into(), true));
            cx.notify();
            return;
        };

        let host = parsed.host_str().unwrap_or("自定义节点").to_string();
        let is_local_proxy =
            host == "127.0.0.1" || host.eq_ignore_ascii_case("localhost") || parsed.port().is_some();

        let (name, subtitle, kind) = if is_local_proxy {
            let port_str = parsed.port().map(|p| format!(":{p}")).unwrap_or_default();
            (
                format!("代理 {host}{port_str}"),
                format!("HTTP 代理 {normalized}"),
                MirrorKind::HttpProxy(normalized),
            )
        } else {
            let prefix = ensure_trailing_slash(&normalized);
            (
                host,
                format!("{prefix} · 自定义加速前缀"),
                MirrorKind::Prefix(prefix),
            )
        };

        let id = self.next_mirror_id;
        self.next_mirror_id += 1;
        self.mirrors.push(MirrorNode {
            id,
            name: name.clone(),
            subtitle,
            kind,
            status: SpeedStatus::Idle,
            custom: true,
        });
        self.selected_mirror_id = id;
        self.show_add_mirror = false;
        self.toast = Some((format!("已添加并选中节点：{name}"), false));
        cx.notify();
    }

    fn remove_mirror(&mut self, id: usize, cx: &mut Context<Self>) {
        self.mirrors.retain(|m| m.id != id);
        if self.selected_mirror_id == id {
            if let Some(first) = self.mirrors.first() {
                self.selected_mirror_id = first.id;
            }
        }
        cx.notify();
    }

    fn parse_release_clicked(&mut self, cx: &mut Context<Self>) {
        let raw = self.url_input.read(cx).text();
        let norm = match normalize_github_url(&raw) {
            Ok(u) => u,
            Err(e) => {
                self.toast = Some((e, true));
                cx.notify();
                return;
            }
        };
        let Some(api_url) = parse_release_tag_api(&norm) else {
            self.toast = Some(("当前链接不是 Release 标签页，可直接点击下载".into(), false));
            cx.notify();
            return;
        };
        let kind = self
            .selected_mirror()
            .map(|m| m.kind.clone())
            .unwrap_or(MirrorKind::Direct);
        self.loading_release = true;
        self.release_assets.clear();
        self.toast = Some(("正在获取 Release 文件列表...".into(), false));
        cx.notify();

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        runtime().spawn(async move {
            let res = fetch_release_assets(api_url, kind).await;
            let _ = tx.send(res);
        });

        cx.spawn(async move |this, cx| {
            if let Some(res) = rx.recv().await {
                let _ = this.update(cx, |this, cx| {
                    this.loading_release = false;
                    match res {
                        Ok((tag, assets)) => {
                            let count = assets.len();
                            this.release_tag = tag;
                            this.release_assets = assets;
                            this.toast = Some((
                                format!("已解析出 {count} 个文件，点击下方文件名即可填入下载"),
                                false,
                            ));
                        }
                        Err(e) => {
                            this.toast = Some((e, true));
                        }
                    }
                    cx.notify();
                });
            }
        })
        .detach();
    }

    fn start_download_flow(&mut self, cx: &mut Context<Self>) {
        if matches!(
            self.download_state,
            DownloadState::Downloading { .. } | DownloadState::PickingPath
        ) {
            return;
        }

        let raw = self.url_input.read(cx).text();
        let github_url = match normalize_github_url(&raw) {
            Ok(u) => u,
            Err(e) => {
                self.toast = Some((e, true));
                cx.notify();
                return;
            }
        };

        if parse_release_tag_api(&github_url).is_some() {
            self.toast = Some((
                "你填的是 Release 网页链接，请先点「解析 Release 文件」选择具体安装包".into(),
                true,
            ));
            cx.notify();
            return;
        }

        let Some(mirror) = self.selected_mirror().cloned() else {
            self.toast = Some(("请先选择一个加速节点".into(), true));
            cx.notify();
            return;
        };

        let suggested_name = infer_filename(&github_url);
        let default_dir = dirs::download_dir()
            .or_else(dirs::home_dir)
            .unwrap_or_else(|| PathBuf::from("."));

        self.download_state = DownloadState::PickingPath;
        self.toast = Some(("请在弹出窗口中选择保存位置...".into(), false));
        cx.notify();

        let prompt_rx = cx.prompt_for_new_path(&default_dir, Some(&suggested_name));

        cx.spawn(async move |this, cx| {
            let chosen = match prompt_rx.await {
                Ok(Ok(Some(path))) => path,
                Ok(Ok(None)) => {
                    let _ = this.update(cx, |this, cx| {
                        this.download_state = DownloadState::Idle;
                        this.toast = Some(("已取消选择保存位置".into(), false));
                        cx.notify();
                    });
                    return;
                }
                Ok(Err(e)) => {
                    let _ = this.update(cx, |this, cx| {
                        this.download_state = DownloadState::Failed(format!("打开保存窗口失败: {e}"));
                        cx.notify();
                    });
                    return;
                }
                Err(_) => {
                    let _ = this.update(cx, |this, cx| {
                        this.download_state = DownloadState::Idle;
                        cx.notify();
                    });
                    return;
                }
            };

            let cancel = Arc::new(AtomicBool::new(false));
            let cancel_clone = cancel.clone();
            let dest_for_state = chosen.clone();
            let mirror_name = mirror.name.clone();

            let _ = this.update(cx, |this, cx| {
                this.cancel_flag = Some(cancel);
                this.download_state = DownloadState::Downloading {
                    dest: dest_for_state,
                    downloaded: 0,
                    total: None,
                    speed_bps: 0.0,
                    elapsed_secs: 0.0,
                };
                this.toast = Some((format!("正在通过 {mirror_name} 加速下载..."), false));
                cx.notify();
            });

            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
            runtime().spawn(download_file(
                github_url,
                mirror.kind,
                chosen,
                cancel_clone,
                tx,
            ));

            while let Some(ev) = rx.recv().await {
                let done = matches!(
                    ev,
                    DownloadEvent::Finished { .. }
                        | DownloadEvent::Cancelled
                        | DownloadEvent::Failed(_)
                );
                let _ = this.update(cx, |this, cx| {
                    match ev {
                        DownloadEvent::Progress {
                            downloaded,
                            total,
                            speed_bps,
                            elapsed_secs,
                        } => {
                            if let DownloadState::Downloading { dest, .. } = &this.download_state {
                                let dest = dest.clone();
                                this.download_state = DownloadState::Downloading {
                                    dest,
                                    downloaded,
                                    total,
                                    speed_bps,
                                    elapsed_secs,
                                };
                            }
                        }
                        DownloadEvent::Finished {
                            path,
                            bytes,
                            elapsed_secs,
                        } => {
                            this.cancel_flag = None;
                            this.download_state = DownloadState::Finished {
                                dest: path,
                                bytes,
                                elapsed_secs,
                            };
                            this.toast = Some(("下载完成！".into(), false));
                        }
                        DownloadEvent::Cancelled => {
                            this.cancel_flag = None;
                            this.download_state = DownloadState::Cancelled;
                            this.toast = Some(("已取消下载".into(), false));
                        }
                        DownloadEvent::Failed(err) => {
                            this.cancel_flag = None;
                            this.download_state = DownloadState::Failed(err.clone());
                            this.toast = Some((err, true));
                        }
                    }
                    cx.notify();
                });
                if done {
                    break;
                }
            }
        })
        .detach();
    }

    fn cancel_download(&mut self, cx: &mut Context<Self>) {
        if let Some(flag) = &self.cancel_flag {
            flag.store(true, Ordering::Relaxed);
            self.toast = Some(("正在取消下载...".into(), false));
            cx.notify();
        }
    }

    fn render_mirror_card(
        &self,
        mirror: &MirrorNode,
        is_fastest: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let selected = mirror.id == self.selected_mirror_id;
        let mirror_id = mirror.id;
        let is_testing = matches!(mirror.status, SpeedStatus::Testing);

        let (badge_text, badge_bg, badge_fg) = match &mirror.status {
            SpeedStatus::Idle => ("未测速".to_string(), rgb(0x1e293b), rgb(0xcbd5e1)),
            SpeedStatus::Testing => ("测速中...".to_string(), rgb(0x422006), rgb(0xfbbf24)),
            SpeedStatus::Ok {
                elapsed_ms,
                bytes_per_sec,
            } => {
                let sec = *elapsed_ms as f64 / 1000.0;
                let prefix = if is_fastest { "★ 最快 · " } else { "" };
                let label = format!("{prefix}{:.2}s · {}", sec, format_speed(*bytes_per_sec));
                if is_fastest {
                    (label, rgb(0x052e16), rgb(0x4ade80))
                } else if *bytes_per_sec >= 200_000.0 {
                    (label, rgb(0x083344), rgb(0x38bdf8))
                } else {
                    (label, rgb(0x422006), rgb(0xfbbf24))
                }
            }
            SpeedStatus::Failed(reason) => (
                format!("不可用: {reason}"),
                rgb(0x450a0a),
                rgb(0xf87171),
            ),
        };

        div()
            .id(("mirror-card", mirror_id))
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .w_full()
            .px(px(14.0))
            .py(px(10.0))
            .rounded(px(10.0))
            .bg(if selected { rgb(0x13274a) } else { rgb(0x121c30) })
            .border_1()
            .border_color(if selected { rgb(0x3b82f6) } else { rgb(0x1d2b44) })
            .cursor_pointer()
            .hover(|s| {
                s.bg(if selected { rgb(0x17315e) } else { rgb(0x18253e) })
                    .border_color(if selected { rgb(0x60a5fa) } else { rgb(0x334155) })
            })
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, _, _, cx| {
                    this.selected_mirror_id = mirror_id;
                    cx.notify();
                }),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(12.0))
                    .min_w_0()
                    .flex_1()
                    .child(
                        // Radio circle
                        div()
                            .flex()
                            .items_center()
                            .justify_center()
                            .w(px(18.0))
                            .h(px(18.0))
                            .rounded_full()
                            .border_2()
                            .border_color(if selected { rgb(0x3b82f6) } else { rgb(0x475569) })
                            .child(if selected {
                                div().w(px(8.0)).h(px(8.0)).rounded_full().bg(rgb(0x60a5fa))
                            } else {
                                div()
                            }),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(2.0))
                            .min_w_0()
                            .child(
                                div()
                                    .text_size(px(14.0))
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(rgb(0xf8fafc))
                                    .child(mirror.name.clone()),
                            )
                            .child(
                                div()
                                    .text_size(px(12.0))
                                    .text_color(rgb(0x94a3b8))
                                    .child(mirror.subtitle.clone()),
                            ),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .flex_shrink_0()
                    .child(
                        div()
                            .px(px(10.0))
                            .py(px(4.0))
                            .rounded(px(999.0))
                            .bg(badge_bg)
                            .text_size(px(12.0))
                            .font_weight(gpui::FontWeight::MEDIUM)
                            .text_color(badge_fg)
                            .child(badge_text),
                    )
                    .child(
                        div()
                            .id(("test-btn", mirror_id))
                            .px(px(10.0))
                            .py(px(5.0))
                            .rounded(px(6.0))
                            .bg(rgb(0x1e293b))
                            .border_1()
                            .border_color(rgb(0x334155))
                            .text_size(px(12.0))
                            .text_color(rgb(0xe2e8f0))
                            .cursor_pointer()
                            .hover(|s| s.bg(rgb(0x334155)))
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |this, _, _, cx| {
                                    cx.stop_propagation();
                                    this.test_single_mirror(mirror_id, cx);
                                }),
                            )
                            .child(if is_testing { "..." } else { "测速" }),
                    )
                    .when(mirror.custom, |row| {
                        row.child(
                            div()
                                .id(("del-btn", mirror_id))
                                .px(px(8.0))
                                .py(px(5.0))
                                .rounded(px(6.0))
                                .bg(rgb(0x2d161b))
                                .border_1()
                                .border_color(rgb(0x7f1d1d))
                                .text_size(px(12.0))
                                .text_color(rgb(0xfca5a5))
                                .cursor_pointer()
                                .hover(|s| s.bg(rgb(0x450a0a)))
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(move |this, _, _, cx| {
                                        cx.stop_propagation();
                                        this.remove_mirror(mirror_id, cx);
                                    }),
                                )
                                .child("删"),
                        )
                    }),
            )
    }

    fn render_download_panel(&self, cx: &mut Context<Self>) -> impl IntoElement {
        match &self.download_state {
            DownloadState::Idle => div()
                .text_size(px(12.5))
                .text_color(rgb(0x94a3b8))
                .child("点击「下载」后将弹出系统保存位置窗口，支持实时显示进度与下载速度。"),
            DownloadState::PickingPath => div()
                .text_size(px(13.0))
                .text_color(rgb(0x93c5fd))
                .child("正在等待选择文件保存位置..."),
            DownloadState::Downloading {
                dest,
                downloaded,
                total,
                speed_bps,
                elapsed_secs,
            } => {
                let ratio = total
                    .filter(|t| *t > 0)
                    .map(|t| (*downloaded as f64 / t as f64).clamp(0.0, 1.0))
                    .unwrap_or(0.0);
                let pct_text = if total.is_some() {
                    format!("{:.1}%", ratio * 100.0)
                } else {
                    "下载中".into()
                };
                let size_text = if let Some(t) = total {
                    format!("{} / {}", format_bytes(*downloaded), format_bytes(*t))
                } else {
                    format_bytes(*downloaded)
                };
                let speed_text = format_speed(*speed_bps);
                let file_name = dest
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| dest.display().to_string());

                div()
                    .flex()
                    .flex_col()
                    .gap(px(8.0))
                    .w_full()
                    .p(px(12.0))
                    .rounded(px(8.0))
                    .bg(rgb(0x0b1220))
                    .border_1()
                    .border_color(rgb(0x1e3a5f))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .justify_between()
                            .items_center()
                            .child(
                                div()
                                    .text_size(px(13.0))
                                    .font_weight(gpui::FontWeight::MEDIUM)
                                    .text_color(rgb(0xe2e8f0))
                                    .child(format!("正在下载：{file_name}")),
                            )
                            .child(
                                div()
                                    .text_size(px(13.0))
                                    .font_weight(gpui::FontWeight::BOLD)
                                    .text_color(rgb(0x60a5fa))
                                    .child(pct_text),
                            ),
                    )
                    .child(
                        div()
                            .w_full()
                            .h(px(8.0))
                            .rounded_full()
                            .bg(rgb(0x1e293b))
                            .overflow_hidden()
                            .child(
                                div()
                                    .h_full()
                                    .w(relative(ratio as f32))
                                    .rounded_full()
                                    .bg(rgb(0x3b82f6)),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .justify_between()
                            .text_size(px(12.0))
                            .text_color(rgb(0x94a3b8))
                            .child(size_text)
                            .child(format!("速度：{speed_text} · 用时 {:.1}s", elapsed_secs)),
                    )
            }
            DownloadState::Finished {
                dest,
                bytes,
                elapsed_secs,
            } => {
                let avg = *bytes as f64 / elapsed_secs.max(0.001);
                let path_display = dest.display().to_string();
                let reveal_target = dest.clone();
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(12.0))
                    .w_full()
                    .p(px(12.0))
                    .rounded(px(8.0))
                    .bg(rgb(0x052e16))
                    .border_1()
                    .border_color(rgb(0x166534))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(3.0))
                            .min_w_0()
                            .flex_1()
                            .child(
                                div()
                                    .text_size(px(13.5))
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(rgb(0x4ade80))
                                    .child(format!(
                                        "下载完成 · {} · 用时 {:.2}s（均速 {}）",
                                        format_bytes(*bytes),
                                        elapsed_secs,
                                        format_speed(avg)
                                    )),
                            )
                            .child(
                                div()
                                    .text_size(px(12.0))
                                    .text_color(rgb(0x86efac))
                                    .child(path_display),
                            ),
                    )
                    .child(
                        div()
                            .id("reveal-btn")
                            .px(px(12.0))
                            .py(px(7.0))
                            .rounded(px(6.0))
                            .bg(rgb(0x15803d))
                            .text_size(px(12.5))
                            .font_weight(gpui::FontWeight::MEDIUM)
                            .text_color(rgb(0xffffff))
                            .cursor_pointer()
                            .hover(|s| s.bg(rgb(0x16a34a)))
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |_, _, _, cx| {
                                    cx.reveal_path(&reveal_target);
                                }),
                            )
                            .child("打开所在文件夹"),
                    )
            }
            DownloadState::Cancelled => div()
                .p(px(10.0))
                .rounded(px(8.0))
                .bg(rgb(0x1e293b))
                .text_size(px(12.5))
                .text_color(rgb(0xcbd5e1))
                .child("下载已取消，临时文件已自动清理。"),
            DownloadState::Failed(err) => div()
                .p(px(10.0))
                .rounded(px(8.0))
                .bg(rgb(0x450a0a))
                .border_1()
                .border_color(rgb(0x991b1b))
                .text_size(px(12.5))
                .text_color(rgb(0xfca5a5))
                .child(format!("下载失败：{err}")),
        }
    }

    fn render_scrollbar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let scroll_handle = self.scroll_handle.clone();
        let hovered = self.scrollbar_hovered;
        let dragging = self.scrollbar_drag.is_some();

        div()
            .id("main-scrollbar")
            .absolute()
            .top(px(SCROLLBAR_MARGIN))
            .bottom(px(SCROLLBAR_MARGIN))
            .right(px(2.0))
            .w(px(SCROLLBAR_HIT_WIDTH))
            .on_hover(cx.listener(|this, is_hovered: &bool, _, cx| {
                if this.scrollbar_hovered != *is_hovered {
                    this.scrollbar_hovered = *is_hovered;
                    cx.notify();
                }
            }))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, event: &MouseDownEvent, _, cx| {
                    let bounds = this.scroll_handle.bounds();
                    let viewport_h = f32::from(bounds.size.height);
                    let max_scroll = f32::from(this.scroll_handle.max_offset().y);
                    let current_scroll = (-f32::from(this.scroll_handle.offset().y))
                        .clamp(0.0, max_scroll.max(0.0));
                    let track_h = (viewport_h - SCROLLBAR_MARGIN * 2.0).max(0.0);

                    let Some((thumb_top, thumb_h)) =
                        scrollbar_metrics(track_h, viewport_h, max_scroll, current_scroll)
                    else {
                        return;
                    };

                    cx.stop_propagation();
                    let click_y = f32::from(event.position.y);
                    let local_y = click_y - f32::from(bounds.origin.y) - SCROLLBAR_MARGIN;
                    let on_thumb = local_y >= thumb_top && local_y <= thumb_top + thumb_h;

                    let start_scroll = if on_thumb {
                        current_scroll
                    } else {
                        let travel = (track_h - thumb_h).max(1.0);
                        let target_top = (local_y - thumb_h * 0.5).clamp(0.0, travel);
                        let next_scroll = (target_top / travel * max_scroll).clamp(0.0, max_scroll);
                        this.scroll_handle.set_offset(point(px(0.0), px(-next_scroll)));
                        next_scroll
                    };

                    this.scrollbar_drag = Some((click_y, start_scroll));
                    cx.notify();
                }),
            )
            .child(
                canvas(
                    |_, _, _| (),
                    move |bounds, _, window, _| {
                        let viewport_h = f32::from(scroll_handle.bounds().size.height);
                        let max_scroll = f32::from(scroll_handle.max_offset().y);
                        let current_scroll = (-f32::from(scroll_handle.offset().y))
                            .clamp(0.0, max_scroll.max(0.0));
                        let track_h = f32::from(bounds.size.height);

                        let Some((thumb_top, thumb_h)) =
                            scrollbar_metrics(track_h, viewport_h, max_scroll, current_scroll)
                        else {
                            return;
                        };

                        let bar_w = if dragging || hovered {
                            SCROLLBAR_WIDTH + 1.5
                        } else {
                            SCROLLBAR_WIDTH
                        };
                        let bar_x = bounds.right() - px(bar_w + 2.0);
                        let track_bounds = Bounds::new(
                            point(bar_x, bounds.origin.y),
                            size(px(bar_w), bounds.size.height),
                        );
                        let track_color = if dragging || hovered {
                            rgba(0xffffff26)
                        } else {
                            rgba(0xffffff16)
                        };
                        window.paint_quad(
                            fill(track_bounds, track_color).corner_radii(px(bar_w * 0.5)),
                        );

                        let thumb_bounds = Bounds::new(
                            point(bar_x, bounds.origin.y + px(thumb_top)),
                            size(px(bar_w), px(thumb_h)),
                        );
                        let thumb_color = if dragging {
                            rgba(0x60a5faff)
                        } else if hovered {
                            rgba(0xcbd5e1e0)
                        } else {
                            rgba(0x94a3b8b0)
                        };
                        window.paint_quad(
                            fill(thumb_bounds, thumb_color).corner_radii(px(bar_w * 0.5)),
                        );
                    },
                )
                .size_full(),
            )
    }

    fn render_scroll_fades(&self) -> impl IntoElement {
        let scroll_handle = self.scroll_handle.clone();
        canvas(
            |_, _, _| (),
            move |bounds, _, window, _| {
                let max_scroll = f32::from(scroll_handle.max_offset().y);
                if max_scroll <= 0.5 {
                    return;
                }
                let current_scroll =
                    (-f32::from(scroll_handle.offset().y)).clamp(0.0, max_scroll);
                let steps = 6;
                let step_h = SCROLL_FADE_HEIGHT / steps as f32;

                // Top fade when scrolled down
                if current_scroll > 0.5 {
                    let strength = (current_scroll / 24.0).clamp(0.0, 1.0);
                    for i in 0..steps {
                        let t = 1.0 - (i as f32 / steps as f32);
                        let alpha = ((t * t * 0.88 * strength) * 255.0).round() as u32;
                        let strip = Bounds::new(
                            point(bounds.origin.x, bounds.origin.y + px(i as f32 * step_h)),
                            size(bounds.size.width, px(step_h + 0.5)),
                        );
                        window.paint_quad(fill(strip, rgba((0x070b14 << 8) | alpha)));
                    }
                }

                // Bottom fade when more content lies below
                let remaining = max_scroll - current_scroll;
                if remaining > 0.5 {
                    let strength = (remaining / 24.0).clamp(0.0, 1.0);
                    for i in 0..steps {
                        let t = (i + 1) as f32 / steps as f32;
                        let alpha = ((t * t * 0.88 * strength) * 255.0).round() as u32;
                        let y = bounds.bottom() - px(SCROLL_FADE_HEIGHT) + px(i as f32 * step_h);
                        let strip = Bounds::new(
                            point(bounds.origin.x, y),
                            size(bounds.size.width, px(step_h + 0.5)),
                        );
                        window.paint_quad(fill(strip, rgba((0x070b14 << 8) | alpha)));
                    }
                }
            },
        )
        .absolute()
        .inset_0()
    }
}

impl Render for GhDownloaderApp {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let fastest_id = self.fastest_mirror_id();
        let raw_url = self.url_input.read(cx).text();
        let normalized_url = normalize_github_url(&raw_url).ok();
        let is_release_tag = normalized_url
            .as_deref()
            .and_then(parse_release_tag_api)
            .is_some();
        let preview_url = normalized_url.as_ref().and_then(|u| {
            self.selected_mirror()
                .map(|m| build_request_url(u, &m.kind))
        });
        let is_downloading = matches!(self.download_state, DownloadState::Downloading { .. });
        let is_picking = matches!(self.download_state, DownloadState::PickingPath);
        let can_download = normalized_url.is_some() && !is_release_tag && !is_picking;

        let mirrors_snapshot = self.mirrors.clone();
        let mirror_cards: Vec<_> = mirrors_snapshot
            .iter()
            .map(|m| {
                self.render_mirror_card(m, fastest_id == Some(m.id), cx)
                    .into_any_element()
            })
            .collect();

        div()
            .id("root-container")
            .track_focus(&self.focus_handle)
            .relative()
            .size_full()
            .overflow_hidden()
            .bg(rgb(0x070b14))
            .text_color(rgb(0xf1f5f9))
            .font_family("Microsoft YaHei UI")
            .on_mouse_move(cx.listener(|this, event: &MouseMoveEvent, _, cx| {
                let Some((start_y, start_scroll)) = this.scrollbar_drag else {
                    return;
                };
                if event.pressed_button != Some(MouseButton::Left) {
                    this.scrollbar_drag = None;
                    cx.notify();
                    return;
                }
                let viewport_h = f32::from(this.scroll_handle.bounds().size.height);
                let max_scroll = f32::from(this.scroll_handle.max_offset().y);
                let track_h = (viewport_h - SCROLLBAR_MARGIN * 2.0).max(0.0);
                if let Some((_, thumb_h)) =
                    scrollbar_metrics(track_h, viewport_h, max_scroll, start_scroll)
                {
                    let travel = (track_h - thumb_h).max(1.0);
                    let delta_y = f32::from(event.position.y) - start_y;
                    let next_scroll =
                        (start_scroll + delta_y * (max_scroll / travel)).clamp(0.0, max_scroll);
                    this.scroll_handle.set_offset(point(px(0.0), px(-next_scroll)));
                    cx.notify();
                }
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    if this.scrollbar_drag.take().is_some() {
                        cx.notify();
                    }
                }),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    if this.scrollbar_drag.take().is_some() {
                        cx.notify();
                    }
                }),
            )
            .child(
                canvas(
                    |_, _, _| (),
                    |bounds, _, window, _| {
                        let steps = 10;
                        let glow_h = 160.0_f32;
                        let step_h = glow_h / steps as f32;
                        for i in 0..steps {
                            let t = 1.0 - (i as f32 / steps as f32);
                            let alpha = ((t * t * 0.11) * 255.0).round() as u32;
                            let strip = Bounds::new(
                                point(bounds.origin.x, bounds.origin.y + px(i as f32 * step_h)),
                                size(bounds.size.width, px(step_h + 0.5)),
                            );
                            window.paint_quad(fill(strip, rgba((0x1d4ed8 << 8) | alpha)));
                        }
                    },
                )
                .absolute()
                .top(px(0.0))
                .left(px(0.0))
                .right(px(0.0))
                .h(px(160.0)),
            )
            .child(
                div()
                    .id("main-scroll-area")
                    .size_full()
                    .overflow_y_scroll()
                    .track_scroll(&self.scroll_handle)
                    .flex()
                    .flex_col()
                    .pt(px(20.0))
                    .pb(px(20.0))
                    .pl(px(20.0))
                    .pr(px(24.0))
                    .gap(px(14.0))
                    // Header
                    .child(
                        div()
                            .flex_shrink_0()
                            .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(12.0))
                            .child(
                                img(self.app_icon.clone())
                                    .w(px(40.0))
                                    .h(px(40.0))
                                    .rounded(px(10.0))
                                    .flex_shrink_0(),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap(px(2.0))
                                    .child(
                                        div()
                                            .text_size(px(20.0))
                                            .font_weight(gpui::FontWeight::BOLD)
                                            .text_color(rgb(0xf8fafc))
                                            .child("GitHub 下载加速器"),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(12.0))
                                            .text_color(rgb(0x94a3b8))
                                            .child("多节点并发测速 · 一键选择加速源 · 弹出保存位置高速下载"),
                                    ),
                            ),
                    )
                    .child(
                        div()
                            .px(px(9.0))
                            .py(px(3.0))
                            .rounded(px(6.0))
                            .bg(rgb(0x0d1526))
                            .border_1()
                            .border_color(rgb(0x1e293b))
                            .text_size(px(11.0))
                            .text_color(rgb(0x94a3b8))
                            .child("Rust + GPUI"),
                    ),
            )
            // Section 1: Mirrors
            .child(
                div()
                    .flex_shrink_0()
                    .flex()
                    .flex_col()
                    .gap(px(10.0))
                    .p(px(14.0))
                    .rounded(px(12.0))
                    .bg(rgb(0x0d1424))
                    .border_1()
                    .border_color(rgb(0x172236))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_size(px(14.0))
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(rgb(0xe2e8f0))
                                    .child("1. 选择加速节点"),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .gap(px(8.0))
                                    .child(
                                        div()
                                            .id("test-all-btn")
                                            .px(px(12.0))
                                            .py(px(6.0))
                                            .rounded(px(7.0))
                                            .bg(rgb(0x13223b))
                                            .border_1()
                                            .border_color(rgb(0x2563eb))
                                            .text_size(px(12.5))
                                            .font_weight(gpui::FontWeight::MEDIUM)
                                            .text_color(rgb(0x93c5fd))
                                            .cursor_pointer()
                                            .hover(|s| s.bg(rgb(0x1e3a8a)).text_color(rgb(0xffffff)))
                                            .on_mouse_down(
                                                MouseButton::Left,
                                                cx.listener(|this, _, _, cx| {
                                                    this.test_all_mirrors(cx);
                                                }),
                                            )
                                            .child("全部测速"),
                                    )
                                    .child(
                                        div()
                                            .id("pick-fastest-btn")
                                            .px(px(11.0))
                                            .py(px(6.0))
                                            .rounded(px(7.0))
                                            .bg(rgb(0x1e293b))
                                            .border_1()
                                            .border_color(rgb(0x334155))
                                            .text_size(px(12.5))
                                            .text_color(rgb(0xe2e8f0))
                                            .cursor_pointer()
                                            .hover(|s| s.bg(rgb(0x334155)))
                                            .on_mouse_down(
                                                MouseButton::Left,
                                                cx.listener(|this, _, _, cx| {
                                                    this.select_fastest(cx);
                                                }),
                                            )
                                            .child("选最快"),
                                    )
                                    .child(
                                        div()
                                            .id("toggle-add-mirror-btn")
                                            .px(px(11.0))
                                            .py(px(6.0))
                                            .rounded(px(7.0))
                                            .bg(rgb(0x1e293b))
                                            .border_1()
                                            .border_color(rgb(0x334155))
                                            .text_size(px(12.5))
                                            .text_color(rgb(0xe2e8f0))
                                            .cursor_pointer()
                                            .hover(|s| s.bg(rgb(0x334155)))
                                            .on_mouse_down(
                                                MouseButton::Left,
                                                cx.listener(|this, _, window, cx| {
                                                    this.show_add_mirror = !this.show_add_mirror;
                                                    if this.show_add_mirror {
                                                        window.focus(
                                                            &this.custom_mirror_input.focus_handle(cx),
                                                            cx,
                                                        );
                                                    }
                                                    cx.notify();
                                                }),
                                            )
                                            .child(if self.show_add_mirror {
                                                "收起"
                                            } else {
                                                "+ 自定义域名"
                                            }),
                                    ),
                            ),
                    )
                    .when(self.show_add_mirror, |panel| {
                        panel.child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(8.0))
                                .child(div().flex_1().child(self.custom_mirror_input.clone()))
                                .child(
                                    div()
                                        .id("confirm-add-mirror-btn")
                                        .px(px(14.0))
                                        .py(px(9.0))
                                        .rounded(px(8.0))
                                        .bg(rgb(0x059669))
                                        .text_size(px(13.0))
                                        .font_weight(gpui::FontWeight::MEDIUM)
                                        .text_color(rgb(0xffffff))
                                        .cursor_pointer()
                                        .hover(|s| s.bg(rgb(0x10b981)))
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(|this, _, window, cx| {
                                                this.add_custom_mirror_from_text(cx);
                                                this.custom_mirror_input
                                                    .update(cx, |inp, cx| inp.clear(window, cx));
                                            }),
                                        )
                                        .child("添加"),
                                ),
                        )
                    })
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(7.0))
                            .children(mirror_cards),
                    ),
            )
            // Section 2: URL Input
            .child(
                div()
                    .flex_shrink_0()
                    .flex()
                    .flex_col()
                    .gap(px(10.0))
                    .p(px(14.0))
                    .rounded(px(12.0))
                    .bg(rgb(0x0d1424))
                    .border_1()
                    .border_color(rgb(0x172236))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_size(px(14.0))
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(rgb(0xe2e8f0))
                                    .child("2. 输入 GitHub 下载地址"),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .gap(px(8.0))
                                    .child(
                                        div()
                                            .id("paste-url-btn")
                                            .px(px(10.0))
                                            .py(px(5.0))
                                            .rounded(px(6.0))
                                            .bg(rgb(0x1e293b))
                                            .border_1()
                                            .border_color(rgb(0x334155))
                                            .text_size(px(12.0))
                                            .text_color(rgb(0xe2e8f0))
                                            .cursor_pointer()
                                            .hover(|s| s.bg(rgb(0x334155)))
                                            .on_mouse_down(
                                                MouseButton::Left,
                                                cx.listener(|this, _, window, cx| {
                                                    this.url_input.update(cx, |inp, cx| {
                                                        inp.paste_clipboard(window, cx);
                                                    });
                                                }),
                                            )
                                            .child("粘贴剪贴板"),
                                    )
                                    .child(
                                        div()
                                            .id("clear-url-btn")
                                            .px(px(10.0))
                                            .py(px(5.0))
                                            .rounded(px(6.0))
                                            .bg(rgb(0x1e293b))
                                            .border_1()
                                            .border_color(rgb(0x334155))
                                            .text_size(px(12.0))
                                            .text_color(rgb(0x94a3b8))
                                            .cursor_pointer()
                                            .hover(|s| s.bg(rgb(0x334155)))
                                            .on_mouse_down(
                                                MouseButton::Left,
                                                cx.listener(|this, _, window, cx| {
                                                    this.url_input
                                                        .update(cx, |inp, cx| inp.clear(window, cx));
                                                }),
                                            )
                                            .child("清空"),
                                    ),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(10.0))
                            .child(div().flex_1().child(self.url_input.clone()))
                            .child(if is_downloading {
                                div()
                                    .id("cancel-dl-btn")
                                    .px(px(18.0))
                                    .h(px(38.0))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .rounded(px(8.0))
                                    .bg(rgb(0xdc2626))
                                    .text_size(px(13.5))
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(rgb(0xffffff))
                                    .cursor_pointer()
                                    .hover(|s| s.bg(rgb(0xef4444)))
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|this, _, _, cx| {
                                            this.cancel_download(cx);
                                        }),
                                    )
                                    .child("取消下载")
                            } else {
                                div()
                                    .id("start-dl-btn")
                                    .px(px(20.0))
                                    .h(px(38.0))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .rounded(px(8.0))
                                    .bg(if can_download {
                                        rgb(0x2563eb)
                                    } else {
                                        rgb(0x1e293b)
                                    })
                                    .border_1()
                                    .border_color(if can_download {
                                        rgb(0x3b82f6)
                                    } else {
                                        rgb(0x334155)
                                    })
                                    .text_size(px(13.5))
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(if can_download {
                                        rgb(0xffffff)
                                    } else {
                                        rgb(0x94a3b8)
                                    })
                                    .cursor_pointer()
                                    .hover(|s| {
                                        if can_download {
                                            s.bg(rgb(0x3b82f6))
                                        } else {
                                            s.bg(rgb(0x273549))
                                        }
                                    })
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|this, _, _, cx| {
                                            this.start_download_flow(cx);
                                        }),
                                    )
                                    .child(if is_picking { "选择位置中..." } else { "下载" })
                            }),
                    )
                    // Release tag auto-helper
                    .when(is_release_tag, |panel| {
                        panel.child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .px(px(10.0))
                                .py(px(8.0))
                                .rounded(px(8.0))
                                .bg(rgb(0x172554))
                                .border_1()
                                .border_color(rgb(0x1d4ed8))
                                .child(
                                    div()
                                        .text_size(px(12.0))
                                        .text_color(rgb(0xbfdbfe))
                                        .child("检测到 Release 标签页链接，可一键解析出里面的安装包直链："),
                                )
                                .child(
                                    div()
                                        .id("parse-release-btn")
                                        .px(px(10.0))
                                        .py(px(4.0))
                                        .rounded(px(6.0))
                                        .bg(rgb(0x2563eb))
                                        .text_size(px(12.0))
                                        .text_color(rgb(0xffffff))
                                        .cursor_pointer()
                                        .hover(|s| s.bg(rgb(0x3b82f6)))
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(|this, _, _, cx| {
                                                this.parse_release_clicked(cx);
                                            }),
                                        )
                                        .child(if self.loading_release {
                                            "解析中..."
                                        } else {
                                            "解析 Release 文件"
                                        }),
                                ),
                        )
                    })
                    .when(!self.release_assets.is_empty(), |panel| {
                        panel.child(
                            div()
                                .flex()
                                .flex_row()
                                .flex_wrap()
                                .gap(px(6.0))
                                .children(self.release_assets.iter().enumerate().map(|(i, a)| {
                                    let dl_url = a.browser_download_url.clone();
                                    let label =
                                        format!("{} ({})", a.name, format_bytes(a.size));
                                    div()
                                        .id(("asset-pill", i))
                                        .px(px(10.0))
                                        .py(px(5.0))
                                        .rounded(px(6.0))
                                        .bg(rgb(0x1e293b))
                                        .border_1()
                                        .border_color(rgb(0x334155))
                                        .text_size(px(12.0))
                                        .text_color(rgb(0x93c5fd))
                                        .cursor_pointer()
                                        .hover(|s| {
                                            s.bg(rgb(0x1d4ed8)).text_color(rgb(0xffffff))
                                        })
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(move |this, _, window, cx| {
                                                this.url_input.update(cx, |inp, cx| {
                                                    inp.set_text(dl_url.clone(), window, cx);
                                                });
                                                this.release_assets.clear();
                                                cx.notify();
                                            }),
                                        )
                                        .child(label)
                                })),
                        )
                    })
                    // Preview accelerated URL
                    .when_some(preview_url, |panel, final_url| {
                        let copy_url = final_url.clone();
                        panel.child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .gap(px(8.0))
                                .px(px(10.0))
                                .py(px(6.0))
                                .rounded(px(6.0))
                                .bg(rgb(0x0b1220))
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .overflow_hidden()
                                        .text_size(px(11.5))
                                        .text_color(rgb(0x64748b))
                                        .child(format!("加速地址：{final_url}")),
                                )
                                .child(
                                    div()
                                        .id("copy-preview-btn")
                                        .flex_shrink_0()
                                        .px(px(8.0))
                                        .py(px(3.0))
                                        .rounded(px(5.0))
                                        .bg(rgb(0x1e293b))
                                        .text_size(px(11.5))
                                        .text_color(rgb(0xcbd5e1))
                                        .cursor_pointer()
                                        .hover(|s| s.bg(rgb(0x334155)))
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(move |this, _, _, cx| {
                                                cx.write_to_clipboard(ClipboardItem::new_string(
                                                    copy_url.clone(),
                                                ));
                                                this.toast =
                                                    Some(("已复制加速下载链接".into(), false));
                                                cx.notify();
                                            }),
                                        )
                                        .child("复制"),
                                ),
                        )
                    }),
            )
            // Section 3: Progress / Status
            .child(
                div()
                    .flex_shrink_0()
                    .flex()
                    .flex_col()
                    .gap(px(8.0))
                    .p(px(14.0))
                    .rounded(px(12.0))
                    .bg(rgb(0x0d1424))
                    .border_1()
                    .border_color(rgb(0x172236))
                    .child(self.render_download_panel(cx))
                    .when_some(self.toast.clone(), |panel, (msg, is_err)| {
                        panel.child(
                            div()
                                .text_size(px(12.0))
                                .text_color(if is_err { rgb(0xf87171) } else { rgb(0x93c5fd) })
                                .child(msg),
                        )
                    }),
            ),
            )
            .child(self.render_scroll_fades())
            .child(self.render_scrollbar(cx))
    }
}

fn main() {
    let platform = Rc::new(
        WindowsPlatform::new(false).expect("failed to initialize GPUI WindowsPlatform"),
    );

    gpui::Application::with_platform(platform).run(move |cx: &mut App| {
        bind_text_input_keys(cx);

        let bounds = Bounds::centered(None, size(px(880.0), px(760.0)), cx);
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            titlebar: Some(TitlebarOptions {
                title: Some(SharedString::from("GitHub 下载加速器 (Rust + GPUI)")),
                ..Default::default()
            }),
            ..Default::default()
        };

        let opening = cx.open_window(options, |_window, cx| cx.new(GhDownloaderApp::new));
        cx.spawn(async move |cx| {
            let window = opening.await?;
            let _ = cx.update(|cx| {
                let _ = window.update(cx, |view, window, cx| {
                    window.focus(&view.url_input.focus_handle(cx), cx);
                    cx.activate(true);
                });
            });
            anyhow::Ok(())
        })
        .detach();
    });
}
