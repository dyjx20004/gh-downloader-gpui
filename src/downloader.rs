use std::path::PathBuf;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use futures::StreamExt;
use reqwest::header::RANGE;
use serde::Deserialize;
mod transfer;
pub use transfer::{download_file, PAUSE, CANCEL};
use url::Url;

pub const DEFAULT_PROBE_URL: &str = "https://github.com/earthonion/GarlicTransfer/releases/download/v0.4.32/GarlicTransfer-Setup-0.4.32-x64.exe";
const PROBE_RANGE_END: usize = 262_143; // 256 KB

static TOKIO_RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();

pub fn runtime() -> &'static tokio::runtime::Runtime {
    TOKIO_RT.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .thread_name("gh-dl-worker")
            .build()
            .expect("failed to build tokio runtime")
    })
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MirrorKind {
    Prefix(String),
    HttpProxy(String),
    Direct,
}

#[derive(Clone, Debug)]
pub enum SpeedStatus {
    Idle,
    Testing,
    Ok {
        elapsed_ms: u64,
        bytes_per_sec: f64,
    },
    Failed(String),
}

#[derive(Clone, Debug)]
pub struct MirrorNode {
    pub id: usize,
    pub name: String,
    pub subtitle: String,
    pub kind: MirrorKind,
    pub status: SpeedStatus,
    pub custom: bool,
}

impl MirrorNode {
    pub fn defaults() -> Vec<Self> {
        vec![
            Self {
                id: 1,
                name: "cdn.gh-proxy.org".into(),
                subtitle: "https://cdn.gh-proxy.org/ · 推荐 CDN 加速".into(),
                kind: MirrorKind::Prefix("https://cdn.gh-proxy.org/".into()),
                status: SpeedStatus::Idle,
                custom: false,
            },
            Self {
                id: 2,
                name: "edgeone.gh-proxy.org".into(),
                subtitle: "https://edgeone.gh-proxy.org/ · EdgeOne 边缘加速".into(),
                kind: MirrorKind::Prefix("https://edgeone.gh-proxy.org/".into()),
                status: SpeedStatus::Idle,
                custom: false,
            },
            Self {
                id: 3,
                name: "本机 Clash (127.0.0.1:7897)".into(),
                subtitle: "HTTP 代理 http://127.0.0.1:7897 · 直走本机代理".into(),
                kind: MirrorKind::HttpProxy("http://127.0.0.1:7897".into()),
                status: SpeedStatus::Idle,
                custom: false,
            },
            Self {
                id: 4,
                name: "gh-proxy.org".into(),
                subtitle: "https://gh-proxy.org/ · 标准公共镜像".into(),
                kind: MirrorKind::Prefix("https://gh-proxy.org/".into()),
                status: SpeedStatus::Idle,
                custom: false,
            },
            Self {
                id: 5,
                name: "直连源站".into(),
                subtitle: "不使用代理与镜像前缀".into(),
                kind: MirrorKind::Direct,
                status: SpeedStatus::Idle,
                custom: false,
            },
        ]
    }
}

#[derive(Clone, Debug, Deserialize)]
pub struct ReleaseAsset {
    pub name: String,
    pub size: u64,
    pub browser_download_url: String,
}

#[derive(Deserialize)]
struct ReleaseResp {
    tag_name: Option<String>,
    assets: Vec<ReleaseAsset>,
}

#[derive(Clone, Debug)]
pub enum DownloadEvent {
    Status(String),
    Paused,
    Progress {
        downloaded: u64,
        total: Option<u64>,
        speed_bps: f64,
        elapsed_secs: f64,
    },
    Finished {
        path: PathBuf,
        bytes: u64,
        resumed: u64,
        sha256: String,
        elapsed_secs: f64,
    },
    Cancelled,
    Failed(String),
}

pub fn normalize_github_url(input: &str) -> Result<String, String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err("请输入下载地址".into());
    }

    // If user pasted an already-proxied URL like https://cdn.gh-proxy.com/https://github.com/...
    if let Some(pos) = trimmed.find("https://github.com/") {
        if pos > 0 {
            return Ok(trimmed[pos..].to_string());
        }
    }
    if let Some(pos) = trimmed.find("https://raw.githubusercontent.com/") {
        if pos > 0 {
            return Ok(trimmed[pos..].to_string());
        }
    }
    if let Some(pos) = trimmed.find("https://objects.githubusercontent.com/") {
        if pos > 0 {
            return Ok(trimmed[pos..].to_string());
        }
    }

    let candidate = if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        trimmed.to_string()
    } else if trimmed.starts_with("github.com/") || trimmed.starts_with("raw.githubusercontent.com/") {
        format!("https://{trimmed}")
    } else {
        return Err("链接格式无效，请以 https:// 开头".into());
    };

    Url::parse(&candidate).map_err(|e| format!("链接解析失败: {e}"))?;
    Ok(candidate)
}

pub fn ensure_trailing_slash(prefix: &str) -> String {
    let p = prefix.trim();
    if p.ends_with('/') {
        p.to_string()
    } else {
        format!("{p}/")
    }
}

pub fn github_host(input: &str) -> bool {
    Url::parse(input).ok().is_some_and(|u| {
        let host = u.host_str().unwrap_or_default();
        host == "github.com" || host == "api.github.com"
            || host == "codeload.github.com" || host.ends_with(".githubusercontent.com")
    })
}

pub fn html_instead_of_file(response: &reqwest::Response, url: &str) -> bool {
    let html = response.headers().get("content-type").and_then(|h| h.to_str().ok())
        .is_some_and(|s| s.to_ascii_lowercase().starts_with("text/html"));
    let name = infer_filename(url).to_ascii_lowercase();
    html && !name.ends_with(".html") && !name.ends_with(".htm")
}

pub fn build_request_url(github_url: &str, kind: &MirrorKind) -> String {
    match kind {
        MirrorKind::Prefix(prefix) if github_host(github_url) => format!("{}{}", ensure_trailing_slash(prefix), github_url),
        _ => github_url.to_string(),
    }
}

pub fn parse_release_tag_api(github_url: &str) -> Option<String> {
    let parsed = Url::parse(github_url).ok()?;
    if parsed.host_str()? != "github.com" {
        return None;
    }
    let segs: Vec<&str> = parsed.path_segments()?.collect();
    // /owner/repo/releases/tag/v1.0.0
    if segs.len() >= 5 && segs[2] == "releases" && segs[3] == "tag" && !segs[4].is_empty() {
        return Some(format!(
            "https://api.github.com/repos/{}/{}/releases/tags/{}",
            segs[0], segs[1], segs[4]
        ));
    }
    // /owner/repo/releases/latest
    if segs.len() >= 4 && segs[2] == "releases" && segs[3] == "latest" && segs[4..].iter().all(|s| s.is_empty()) {
        return Some(format!(
            "https://api.github.com/repos/{}/{}/releases/latest",
            segs[0], segs[1]
        ));
    }
    None
}

pub fn infer_filename(github_url: &str) -> String {
    if let Ok(parsed) = Url::parse(github_url) {
        if let Some(segments) = parsed.path_segments() {
            if let Some(last) = segments.filter(|s| !s.is_empty()).last() {
                let decoded = percent_decode(last);
                let sanitized = sanitize_filename(&decoded);
                if !sanitized.is_empty() {
                    return sanitized;
                }
            }
        }
    }
    "github-download.bin".into()
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(val) = u8::from_str_radix(hex, 16) {
                    out.push(val);
                    i += 3;
                    continue;
                }
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn sanitize_filename(name: &str) -> String {
    name.chars()
        .map(|c| match c {
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' => '_',
            _ => c,
        })
        .collect::<String>()
        .trim()
        .to_string()
}

fn build_client(kind: &MirrorKind, timeout: Option<Duration>) -> Result<reqwest::Client, String> {
    let mut builder = reqwest::Client::builder()
        .user_agent("gh-downloader-gpui/0.1")
        .no_gzip()
        .read_timeout(Duration::from_secs(20))
        .connect_timeout(Duration::from_secs(10));

    if let Some(t) = timeout {
        builder = builder.timeout(t);
    }

    match kind {
        MirrorKind::Prefix(_) | MirrorKind::Direct => {
            builder = builder.no_proxy();
        }
        MirrorKind::HttpProxy(addr) => {
            let proxy = reqwest::Proxy::all(addr).map_err(|e| format!("代理配置无效: {e}"))?;
            builder = builder.proxy(proxy);
        }
    }

    builder.build().map_err(|e| format!("HTTP 客户端初始化失败: {e}"))
}

pub async fn speed_test_mirror(kind: MirrorKind, target_github_url: String) -> SpeedStatus {
    if matches!(kind, MirrorKind::Prefix(_)) && !github_host(&target_github_url) {
        return SpeedStatus::Failed("仅支持 GitHub".into());
    }
    let probe_url = build_request_url(&target_github_url, &kind);
    let client = match build_client(&kind, Some(Duration::from_secs(9))) {
        Ok(c) => c,
        Err(e) => return SpeedStatus::Failed(e),
    };

    let start = Instant::now();
    let resp = match client
        .get(&probe_url)
        .header(RANGE, format!("bytes=0-{PROBE_RANGE_END}"))
        .send()
        .await
    {
        Ok(r) => r,
        Err(e) => {
            let msg = if e.is_timeout() {
                "连接超时".into()
            } else if e.is_connect() {
                "无法连接".into()
            } else {
                format!("请求失败: {e}")
            };
            return SpeedStatus::Failed(msg);
        }
    };

    let status = resp.status();
    if !status.is_success() {
        return SpeedStatus::Failed(format!("HTTP {}", status.as_u16()));
    }

    if html_instead_of_file(&resp, &target_github_url) {
        return SpeedStatus::Failed("返回了网页".into());
    }
    let mut total = 0usize;
    let mut stream = resp.bytes_stream();
    while let Some(chunk) = stream.next().await {
        match chunk {
            Ok(b) => {
                total += b.len();
                if total >= PROBE_RANGE_END + 1 {
                    break;
                }
            }
            Err(e) => {
                if total > 0 {
                    break;
                }
                return SpeedStatus::Failed(format!("读取失败: {e}"));
            }
        }
    }

    if total == 0 { return SpeedStatus::Failed("空响应".into()); }
    let elapsed = start.elapsed();
    let secs = elapsed.as_secs_f64().max(0.001);
    let bps = total as f64 / secs;
    SpeedStatus::Ok {
        elapsed_ms: elapsed.as_millis() as u64,
        bytes_per_sec: bps,
    }
}

pub async fn fetch_release_assets(
    api_url: String,
    kind: MirrorKind,
) -> Result<(String, Vec<ReleaseAsset>), String> {
    // Try via Clash proxy first if available or direct; if selected mirror is HttpProxy use it,
    // otherwise try default client (which respects env HTTP_PROXY) then direct fallback.
    let client = match &kind {
        MirrorKind::HttpProxy(_) => build_client(&kind, Some(Duration::from_secs(12)))?,
        _ => reqwest::Client::builder()
            .user_agent("gh-downloader-gpui/0.1")
            .connect_timeout(Duration::from_secs(8))
            .timeout(Duration::from_secs(12))
            .build()
            .map_err(|e| format!("初始化失败: {e}"))?,
    };

    let resp = client
        .get(&api_url)
        .send()
        .await
        .map_err(|e| format!("获取 Release 列表失败: {e}"))?;

    if !resp.status().is_success() {
        return Err(format!("GitHub API 返回 HTTP {}", resp.status().as_u16()));
    }

    let data: ReleaseResp = resp
        .json()
        .await
        .map_err(|e| format!("解析 Release 数据失败: {e}"))?;

    Ok((data.tag_name.unwrap_or_default(), data.assets))
}

pub fn format_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.2} GB", b / GB)
    } else if b >= MB {
        format!("{:.2} MB", b / MB)
    } else if b >= KB {
        format!("{:.1} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

pub fn format_speed(bps: f64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    if bps >= MB {
        format!("{:.2} MB/s", bps / MB)
    } else if bps >= KB {
        format!("{:.1} KB/s", bps / KB)
    } else {
        format!("{:.0} B/s", bps)
    }
}
