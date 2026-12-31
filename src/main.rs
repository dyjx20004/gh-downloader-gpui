#![cfg_attr(not(any(debug_assertions, test)), windows_subsystem = "windows")]

mod ui;
use ui::*;
mod downloader;
mod text_input;

use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};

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
        resumed: u64,
        sha256: String,
        elapsed_secs: f64,
    },
    Paused {
        url: String,
        dest: PathBuf,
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
    parallelism: usize,
    probe_generation: u64,
    url_input: Entity<TextInput>,
    custom_mirror_input: Entity<TextInput>,
    show_add_mirror: bool,
    download_state: DownloadState,
    cancel_flag: Option<Arc<AtomicU8>>,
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
        let url_input =
            cx.new(|cx| TextInput::new("粘贴 GitHub Release 或其他 HTTP / HTTPS 文件直链", cx));
        let custom_mirror_input =
            cx.new(|cx| TextInput::new("加速域名或代理地址，如 http://127.0.0.1:7890", cx));

        let sub1 = cx.subscribe(
            &url_input,
            |this, _, event: &TextInputEvent, cx| match event {
                TextInputEvent::Changed => {
                    this.toast = None;
                    if matches!(
                        this.download_state,
                        DownloadState::Failed(_)
                            | DownloadState::Cancelled
                            | DownloadState::Paused { .. }
                    ) {
                        this.download_state = DownloadState::Idle;
                    }
                    this.release_assets.clear();
                    this.release_tag.clear();
                    this.probe_generation += 1;
                    for m in &mut this.mirrors {
                        m.status = SpeedStatus::Idle;
                    }
                    if this.direct_only(cx)
                        && this
                            .selected_mirror()
                            .is_some_and(|m| matches!(m.kind, MirrorKind::Prefix(_)))
                    {
                        this.selected_mirror_id = 5;
                    }
                    cx.notify();
                }
                TextInputEvent::Submitted => {
                    this.start_download_flow(cx);
                }
            },
        );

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
            parallelism: 0,
            probe_generation: 0,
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

    fn direct_only(&self, cx: &App) -> bool {
        normalize_github_url(&self.url_input.read(cx).text())
            .is_ok_and(|u| !downloader::github_host(&u))
    }

    fn selected_mirror(&self) -> Option<&MirrorNode> {
        self.mirrors
            .iter()
            .find(|m| m.id == self.selected_mirror_id)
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
        let generation = self.probe_generation;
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
                    if this.probe_generation != generation {
                        return;
                    }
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
        let direct_only = self.direct_only(cx);
        let ids: Vec<usize> = self
            .mirrors
            .iter()
            .filter(|m| !direct_only || !matches!(m.kind, MirrorKind::Prefix(_)))
            .map(|m| m.id)
            .collect();
        self.toast = Some(("正在测速可用节点（每个最多 256 KB）...".into(), false));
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
        let is_local_proxy = host == "127.0.0.1"
            || host.eq_ignore_ascii_case("localhost")
            || parsed.port().is_some();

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

        if self.direct_only(cx) && matches!(kind, MirrorKind::Prefix(_)) {
            self.toast = Some((
                "当前为非 GitHub 直链，请选择直连或添加 HTTP 代理".into(),
                true,
            ));
            cx.notify();
            return;
        }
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
        self.toast = None;
        self.mirrors.retain(|m| m.id != id);
        if self.selected_mirror_id == id {
            self.selected_mirror_id = 5;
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
        self.toast = None;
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
                    if this.url_input.read(cx).text() != raw {
                        cx.notify();
                        return;
                    }
                    match res {
                        Ok((tag, assets)) => {
                            let count = assets.len();
                            this.release_tag = tag;
                            this.release_assets = assets;
                            this.toast =
                                Some((format!("{} · 共 {count} 个文件", this.release_tag), false));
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
            if !self.loading_release {
                self.parse_release_clicked(cx);
            }
            return;
        }

        let Some(mirror) = self.selected_mirror().cloned() else {
            self.toast = Some(("请先选择一个加速节点".into(), true));
            cx.notify();
            return;
        };

        let parallelism = self.parallelism;
        let resume = match &self.download_state {
            DownloadState::Paused { url, dest } if url == &github_url => Some(dest.clone()),
            _ => None,
        };
        let suggested_name = resume
            .as_ref()
            .and_then(|p| p.file_name())
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| infer_filename(&github_url));
        let default_dir = resume
            .as_ref()
            .and_then(|p| p.parent())
            .map(PathBuf::from)
            .or_else(dirs::download_dir)
            .or_else(dirs::home_dir)
            .unwrap_or_else(|| PathBuf::from("."));

        self.download_state = DownloadState::PickingPath;
        self.toast = None;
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
                        this.download_state =
                            DownloadState::Failed(format!("打开保存窗口失败: {e}"));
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

            let cancel = Arc::new(AtomicU8::new(0));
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
                github_url.clone(),
                mirror.kind,
                chosen.clone(),
                parallelism,
                cancel_clone,
                tx,
            ));

            while let Some(ev) = rx.recv().await {
                let done = matches!(
                    ev,
                    DownloadEvent::Finished { .. }
                        | DownloadEvent::Paused
                        | DownloadEvent::Cancelled
                        | DownloadEvent::Failed(_)
                );
                let _ = this.update(cx, |this, cx| {
                    match ev {
                        DownloadEvent::Status(msg) => this.toast = Some((msg, false)),
                        DownloadEvent::Paused => {
                            this.cancel_flag = None;
                            this.download_state = DownloadState::Paused {
                                url: github_url.clone(),
                                dest: chosen.clone(),
                            };
                            this.toast = None;
                        }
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
                            resumed,
                            sha256,
                            elapsed_secs,
                        } => {
                            this.cancel_flag = None;
                            this.download_state = DownloadState::Finished {
                                dest: path,
                                bytes,
                                resumed,
                                sha256,
                                elapsed_secs,
                            };
                            this.toast = None;
                        }
                        DownloadEvent::Cancelled => {
                            this.cancel_flag = None;
                            this.download_state = DownloadState::Cancelled;
                            this.toast = None;
                        }
                        DownloadEvent::Failed(err) => {
                            this.cancel_flag = None;
                            this.download_state = DownloadState::Failed(err);
                            this.toast = None;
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
            flag.store(downloader::CANCEL, Ordering::Relaxed);
            self.toast = Some(("正在取消下载...".into(), false));
            cx.notify();
        }
    }

    fn mirror_row(
        &self,
        m: &MirrorNode,
        fastest: bool,
        compact: bool,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let t = *cx.global::<Theme>();
        let id = m.id;
        let selected = id == self.selected_mirror_id;
        let testing = matches!(m.status, SpeedStatus::Testing);
        let (label, color) = match &m.status {
            SpeedStatus::Idle => ("未测速".to_string(), t.muted),
            SpeedStatus::Testing => ("测速中…".into(), t.warning),
            SpeedStatus::Failed(e) => (format!("不可用 · {e}"), t.negative),
            SpeedStatus::Ok {
                elapsed_ms,
                bytes_per_sec,
            } => {
                let prefix = if fastest { "最快 · " } else { "" };
                (
                    format!(
                        "{prefix}{} · {:.2} s",
                        format_speed(*bytes_per_sec),
                        *elapsed_ms as f64 / 1000.
                    ),
                    if fastest { t.positive } else { t.sub },
                )
            }
        };
        let description = m
            .subtitle
            .split_once(" · ")
            .map_or(m.subtitle.as_str(), |(_, v)| v);
        let description = if m.custom { &m.subtitle } else { description };
        row(8.)
            .w_full()
            .min_h(px(56.))
            .py(px(6.))
            .px(px(12.))
            .rounded(px(10.))
            .when(selected, |r| r.bg(rgb(t.selected)))
            .child(
                row(12.)
                    .id(("node", id))
                    .when(m.custom, |r| r.tooltip(full_text(m.subtitle.clone())))
                    .tab_index(0)
                    .flex_1()
                    .min_w_0()
                    .min_h(px(44.))
                    .border_1()
                    .border_color(rgba(0))
                    .rounded(px(8.))
                    .cursor_pointer()
                    .hover(|r| r.text_color(rgb(t.link)))
                    .focus_visible(|r| r.border_color(rgb(t.link)))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.selected_mirror_id = id;
                        this.toast = None;
                        cx.notify();
                    }))
                    .child(
                        row(0.)
                            .size(px(18.))
                            .flex_shrink_0()
                            .justify_center()
                            .rounded_full()
                            .border_2()
                            .border_color(rgb(if selected { t.link } else { t.muted }))
                            .when(selected, |r| {
                                r.child(div().size(px(8.)).rounded_full().bg(rgb(t.link)))
                            }),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(
                                div()
                                    .truncate()
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .child(m.name.clone()),
                            )
                            .child(
                                meta(compact)
                                    .truncate()
                                    .text_color(rgb(t.muted))
                                    .child(description.to_owned()),
                            ),
                    )
                    .child(
                        row(6.)
                            .max_w(relative(0.46))
                            .min_w_0()
                            .child(
                                div()
                                    .size(px(8.))
                                    .flex_shrink_0()
                                    .rounded_full()
                                    .bg(rgb(color)),
                            )
                            .child(
                                meta(compact)
                                    .truncate()
                                    .text_color(rgb(color))
                                    .id(("status", id))
                                    .tooltip(full_text(label.clone()))
                                    .child(label),
                            ),
                    ),
            )
            .child(
                t.link_button(("test", id), "测速")
                    .when(testing, |b| {
                        b.cursor_default().text_color(rgb(t.muted)).tab_stop(false)
                    })
                    .on_click(cx.listener(move |this, _, _, cx| this.test_single_mirror(id, cx))),
            )
            .when(m.custom, |r| {
                r.child(
                    t.link_button(("delete", id), "删除")
                        .text_color(rgb(t.negative))
                        .on_click(cx.listener(move |this, _, _, cx| this.remove_mirror(id, cx))),
                )
            })
    }

    fn nodes(&self, compact: bool, cx: &mut Context<Self>) -> impl IntoElement {
        let t = *cx.global::<Theme>();
        let direct_only = self.direct_only(cx);
        let fastest = self.fastest_mirror_id();
        let testing = self
            .mirrors
            .iter()
            .any(|m| matches!(m.status, SpeedStatus::Testing));
        t.panel()
            .child(
                row(8.)
                    .child(heading(if direct_only {
                        "直连与代理"
                    } else {
                        "加速节点"
                    }))
                    .child(div().flex_1())
                    .child(
                        t.button("add", "")
                            .child(icon(if self.show_add_mirror {
                                "\u{e711}"
                            } else {
                                "\u{e710}"
                            }))
                            .child(if self.show_add_mirror {
                                "收起"
                            } else {
                                "添加节点"
                            })
                            .on_click(cx.listener(|this, _, w, cx| {
                                this.show_add_mirror = !this.show_add_mirror;
                                this.toast = None;
                                if this.show_add_mirror {
                                    w.focus(&this.custom_mirror_input.focus_handle(cx), cx);
                                }
                                cx.notify();
                            })),
                    )
                    .child(
                        t.button("fast", "选最快")
                            .on_click(cx.listener(|this, _, _, cx| this.select_fastest(cx))),
                    )
                    .child(
                        t.button("probe", "")
                            .text_color(rgb(t.link))
                            .child(icon("\u{e9d9}"))
                            .child(if testing {
                                "测速中…"
                            } else {
                                "全部测速"
                            })
                            .when(testing, |b| {
                                b.cursor_default().tab_stop(false).text_color(rgb(t.muted))
                            })
                            .when(!testing, |b| {
                                b.on_click(cx.listener(|this, _, _, cx| this.test_all_mirrors(cx)))
                            }),
                    ),
            )
            .when(self.show_add_mirror, |p| {
                p.child(
                    row(12.)
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .child(self.custom_mirror_input.clone()),
                        )
                        .child(t.button("confirm", "添加").on_click(
                            cx.listener(|this, _, _, cx| this.add_custom_mirror_from_text(cx)),
                        )),
                )
            })
            .child(
                div().flex().flex_col().gap(px(4.)).children(
                    self.mirrors
                        .iter()
                        .filter(|m| !direct_only || !matches!(m.kind, MirrorKind::Prefix(_)))
                        .map(|m| self.mirror_row(m, fastest == Some(m.id), compact, cx)),
                ),
            )
    }

    fn render_download_panel(&self, compact: bool, cx: &mut Context<Self>) -> impl IntoElement {
        let t = *cx.global::<Theme>();
        match &self.download_state {
            DownloadState::Idle => div(),
            DownloadState::PickingPath => div()
                .text_size(px(13.0))
                .text_color(rgb(t.link))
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
                    .bg(rgb(t.canvas))
                    .border_1()
                    .border_color(rgb(t.selected))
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
                                    .text_color(rgb(t.ink))
                                    .truncate()
                                    .child(format!("正在下载：{file_name}")),
                            )
                            .child(
                                div()
                                    .text_size(px(13.0))
                                    .font_weight(gpui::FontWeight::BOLD)
                                    .text_color(rgb(t.link))
                                    .child(pct_text),
                            ),
                    )
                    .child(
                        div()
                            .w_full()
                            .h(px(8.0))
                            .rounded_full()
                            .bg(rgb(t.selected))
                            .overflow_hidden()
                            .child(
                                div()
                                    .h_full()
                                    .w(relative(ratio as f32))
                                    .rounded_full()
                                    .bg(rgb(t.primary)),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .justify_between()
                            .text_size(px(if compact { 12. } else { 13. }))
                            .text_color(rgb(t.sub))
                            .child(size_text)
                            .child(format!("速度：{speed_text} · 用时 {:.1}s", elapsed_secs)),
                    )
            }
            DownloadState::Finished {
                dest,
                bytes,
                resumed,
                sha256,
                elapsed_secs,
            } => {
                let avg = bytes.saturating_sub(*resumed) as f64 / elapsed_secs.max(0.001);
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
                    .bg(rgb(t.canvas))
                    .border_1()
                    .border_color(rgb(t.selected))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(3.0))
                            .min_w_0()
                            .flex_1()
                            .child(
                                div()
                                    .text_size(px(14.))
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(rgb(t.positive))
                                    .child(format!(
                                        "下载完成 · {} · 用时 {:.2}s（均速 {}）",
                                        format_bytes(*bytes),
                                        elapsed_secs,
                                        format_speed(avg)
                                    )),
                            )
                            .child(
                                div()
                                    .text_size(px(if compact { 12. } else { 13. }))
                                    .text_color(rgb(t.sub))
                                    .truncate()
                                    .id("path")
                                    .tooltip(full_text(path_display.clone()))
                                    .child(path_display),
                            )
                            .child(
                                div().id("copy-hash").text_size(px(11.5)).text_color(rgb(t.positive))
                                    .cursor_pointer()
                                    .on_mouse_down(MouseButton::Left, cx.listener({
                                        let value = sha256.clone();
                                        move |this, _, _, cx| {
                                            cx.write_to_clipboard(ClipboardItem::new_string(value.clone()));
                                            this.toast = Some(("已复制完整 SHA-256".into(), false));
                                            cx.notify();
                                        }
                                    }))
                                    .child(format!("SHA-256  {}…{}  ·  点击复制", &sha256[..16], &sha256[56..])),
                            ),
                    )
                    .child(
                        t.button("reveal-btn", "打开所在文件夹")
                            .on_click(cx.listener(move |_, _, _, cx| {
                                cx.reveal_path(&reveal_target);
                            })),
                    )
            }
            DownloadState::Paused { .. } => div()
                .text_size(px(13.0))
                .text_color(rgb(t.link))
                .child("已暂停。点击「继续」并选择原保存位置，可续传已校验的分片。单连接下载会从头开始。"),
            DownloadState::Cancelled => div()
                .p(px(10.0))
                .rounded(px(8.0))
                .bg(rgb(t.selected))
                .text_size(px(14.))
                .text_color(rgb(t.sub))
                .child("下载已取消，临时文件已自动清理。"),
            DownloadState::Failed(err) => div()
                .p(px(10.0))
                .rounded(px(8.0))
                .bg(rgb(t.canvas))
                .border_1()
                .border_color(rgb(t.selected))
                .text_size(px(14.))
                .text_color(rgb(t.negative))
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
                    let current_scroll =
                        (-f32::from(this.scroll_handle.offset().y)).clamp(0.0, max_scroll.max(0.0));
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
                        this.scroll_handle
                            .set_offset(point(px(0.0), px(-next_scroll)));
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
                        let current_scroll =
                            (-f32::from(scroll_handle.offset().y)).clamp(0.0, max_scroll.max(0.0));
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

    fn render_scroll_fades(&self, theme: Theme) -> impl IntoElement {
        let scroll_handle = self.scroll_handle.clone();
        canvas(
            |_, _, _| (),
            move |bounds, _, window, _| {
                let max_scroll = f32::from(scroll_handle.max_offset().y);
                if max_scroll <= 0.5 {
                    return;
                }
                let current_scroll = (-f32::from(scroll_handle.offset().y)).clamp(0.0, max_scroll);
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
                        window.paint_quad(fill(strip, rgba((theme.canvas << 8) | alpha)));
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
                        window.paint_quad(fill(strip, rgba((theme.canvas << 8) | alpha)));
                    }
                }
            },
        )
        .absolute()
        .inset_0()
    }
}

impl Render for GhDownloaderApp {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = *cx.global::<Theme>();
        let compact = window.viewport_size().width <= px(1180.);
        let gutter = if compact { 24. } else { 36. };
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

        let enabled =
            normalized_url.is_some() && !is_picking && (!is_release_tag || !self.loading_release);
        let action = if is_downloading {
            "取消下载"
        } else if is_picking {
            "选择位置…"
        } else if is_release_tag {
            if self.loading_release {
                "解析中…"
            } else {
                "解析文件"
            }
        } else if matches!(self.download_state, DownloadState::Failed(_)) {
            "重新下载"
        } else if matches!(self.download_state, DownloadState::Paused { .. }) {
            "继续下载"
        } else {
            "开始下载"
        };
        let submit = t
            .button("submit", "")
            .min_w(px(122.))
            .bg(rgb(if is_downloading {
                t.negative
            } else {
                t.primary
            }))
            .text_color(rgb(if is_downloading && t.dark() {
                t.canvas
            } else {
                0xffffff
            }))
            .hover(|b| {
                b.opacity(0.9).bg(rgb(if is_downloading {
                    t.negative
                } else {
                    t.primary
                }))
            })
            .when(!is_downloading && !enabled, |b| {
                b.tab_stop(false)
                    .cursor_default()
                    .opacity(0.55)
                    .hover(|b| b.opacity(0.55))
            })
            .when(is_downloading || enabled, |b| {
                b.on_click(cx.listener(move |this, _, _, cx| {
                    if is_downloading {
                        this.cancel_download(cx)
                    } else {
                        this.start_download_flow(cx)
                    }
                }))
            })
            .child(icon(if is_downloading {
                "\u{e711}"
            } else if is_release_tag {
                "\u{e8fd}"
            } else {
                "\u{e896}"
            }))
            .child(action);
        let header = row(12.)
            .flex_shrink_0()
            .child(img(self.app_icon.clone()).size(px(40.)))
            .child(
                div()
                    .flex_1()
                    .text_size(px(24.))
                    .line_height(px(32.))
                    .font_weight(gpui::FontWeight::BOLD)
                    .child("GitHub 下载加速器"),
            )
            .child(
                t.button("theme", "")
                    .child(icon(if t.dark() { "\u{e706}" } else { "\u{e708}" }))
                    .child(if t.dark() {
                        "浅色模式"
                    } else {
                        "深色模式"
                    })
                    .on_click(cx.listener(move |_, _, _, cx| {
                        cx.set_global(if t.dark() { LIGHT } else { DARK });
                        cx.notify();
                    })),
            );
        let mut panel = t
            .panel()
            .child(
                row(4.)
                    .child(heading("下载地址"))
                    .child(div().flex_1())
                    .when(!raw_url.is_empty(), |r| {
                        r.child(
                            t.link_button("clear", "清空")
                                .text_color(rgb(t.sub))
                                .on_click(cx.listener(|this, _, w, cx| {
                                    this.url_input.update(cx, |i, cx| i.clear(w, cx));
                                    w.focus(&this.url_input.focus_handle(cx), cx);
                                })),
                        )
                    })
                    .child(
                        t.link_button("paste", "")
                            .child(icon("\u{e77f}"))
                            .child("粘贴")
                            .on_click(cx.listener(|this, _, w, cx| {
                                this.url_input.update(cx, |i, cx| i.paste_clipboard(w, cx));
                                w.focus(&this.url_input.focus_handle(cx), cx);
                            })),
                    ),
            )
            .child(
                row(12.)
                    .child(div().flex_1().min_w_0().child(self.url_input.clone()))
                    .when(is_downloading, |r| {
                        r.child(t.button("pause-btn", "暂停").on_click(cx.listener(
                            |this, _, _, cx| {
                                if let Some(flag) = &this.cancel_flag {
                                    flag.store(downloader::PAUSE, Ordering::Relaxed);
                                    this.toast = Some(("正在暂停…".into(), false));
                                    cx.notify();
                                }
                            },
                        )))
                    })
                    .child(submit),
            )
            .child(
                row(6.)
                    .flex_wrap()
                    .child(meta(compact).text_color(rgb(t.sub)).child("并发连接"))
                    .children([0usize, 1, 6, 8, 16, 32].into_iter().map(|n| {
                        let label = match n {
                            0 => "自动".to_string(),
                            1 => "单连接".to_string(),
                            _ => format!("{n} 路"),
                        };
                        t.button(("workers", n), "")
                            .h(px(32.))
                            .px(px(9.))
                            .when(self.parallelism == n, |b| {
                                b.bg(rgb(t.selected))
                                    .border_color(rgb(t.link))
                                    .text_color(rgb(t.link))
                            })
                            .when(is_downloading || is_picking, |b| {
                                b.tab_stop(false).cursor_default().opacity(0.7)
                            })
                            .when(!is_downloading && !is_picking, |b| {
                                b.on_click(cx.listener(move |this, _, _, cx| {
                                    this.parallelism = n;
                                    cx.notify();
                                }))
                            })
                            .child(label)
                    })),
            );
        if !self.release_assets.is_empty() {
            panel = panel.child(div().flex().flex_col().gap(px(4.)).children(
                self.release_assets.iter().enumerate().map(|(i, a)| {
                    let url = a.browser_download_url.clone();
                    t.link_button(("asset", i), "")
                        .tooltip(full_text(a.name.clone()))
                        .justify_between()
                        .child(div().truncate().child(a.name.clone()))
                        .child(
                            meta(compact)
                                .flex_shrink_0()
                                .text_color(rgb(t.sub))
                                .child(format_bytes(a.size)),
                        )
                        .on_click(cx.listener(move |this, _, w, cx| {
                            this.url_input
                                .update(cx, |i, cx| i.set_text(url.clone(), w, cx));
                            w.focus(&this.url_input.focus_handle(cx), cx);
                            this.scroll_handle.set_offset(point(px(0.), px(0.)));
                            cx.notify();
                        }))
                }),
            ));
        } else if let Some(url) = preview_url.filter(|_| !is_release_tag) {
            panel = panel.child(
                row(8.)
                    .child(meta(compact).text_color(rgb(t.muted)).child("下载链接"))
                    .child(
                        meta(compact)
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_color(rgb(t.sub))
                            .id("preview")
                            .tooltip(full_text(url.clone()))
                            .child(url.clone()),
                    )
                    .child(t.link_button("copy", "复制链接").on_click(cx.listener(
                        move |this, _, _, cx| {
                            cx.write_to_clipboard(ClipboardItem::new_string(url.clone()));
                            this.toast = Some(("已复制链接".into(), false));
                            cx.notify();
                        },
                    ))),
            );
        } else if !raw_url.trim().is_empty() && normalized_url.is_none() && self.toast.is_none() {
            panel = panel.child(
                meta(compact)
                    .text_color(rgb(t.negative))
                    .child("链接格式无效，请检查地址是否完整。"),
            );
        }
        if !matches!(self.download_state, DownloadState::Idle) {
            panel = panel.child(self.render_download_panel(compact, cx));
        }
        if let Some((msg, error)) = &self.toast {
            panel = panel.child(
                meta(compact)
                    .text_color(rgb(if *error { t.negative } else { t.sub }))
                    .child(msg.clone()),
            );
        }

        div()
            .id("root-container")
            .track_focus(&self.focus_handle)
            .relative()
            .size_full()
            .overflow_hidden()
            .bg(rgb(t.canvas))
            .text_color(rgb(t.ink))
            .text_size(px(14.))
            .line_height(px(20.))
            .on_key_down(cx.listener(|this, e: &gpui::KeyDownEvent, w, cx| {
                match e.keystroke.key.as_str() {
                    "tab" => {
                        if e.keystroke.modifiers.shift {
                            w.focus_prev(cx)
                        } else {
                            w.focus_next(cx)
                        }
                        cx.stop_propagation();
                    }
                    "escape" if this.show_add_mirror => {
                        this.show_add_mirror = false;
                        w.focus(&this.url_input.focus_handle(cx), cx);
                        cx.notify();
                    }
                    _ => {}
                }
            }))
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
                    this.scroll_handle
                        .set_offset(point(px(0.0), px(-next_scroll)));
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
                div()
                    .id("main-scroll-area")
                    .size_full()
                    .overflow_y_scroll()
                    .track_scroll(&self.scroll_handle)
                    .flex()
                    .flex_col()
                    .items_center()
                    .px(px(gutter))
                    .py(px(24.))
                    .child(
                        div()
                            .w_full()
                            .max_w(px(1080.))
                            .flex_shrink_0()
                            .flex()
                            .flex_col()
                            .gap(px(16.))
                            .child(header)
                            .child(panel)
                            .child(self.nodes(compact, cx)),
                    ),
            )
            .child(self.render_scroll_fades(t))
            .child(self.render_scrollbar(cx))
    }
}

fn main() {
    let platform =
        Rc::new(WindowsPlatform::new(false).expect("failed to initialize GPUI WindowsPlatform"));

    gpui::Application::with_platform(platform).run(move |cx: &mut App| {
        cx.set_global(DARK);
        bind_text_input_keys(cx);

        let bounds = Bounds::centered(None, size(px(880.0), px(760.0)), cx);
        let options = WindowOptions {
            window_min_size: Some(size(px(660.), px(460.))),
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            titlebar: Some(TitlebarOptions {
                title: Some(SharedString::from("GitHub 下载加速器")),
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
