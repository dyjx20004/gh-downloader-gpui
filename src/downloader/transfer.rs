//! Range transfers share a pooled client. Only the coordinator writes to disk.
use super::{
    DownloadEvent, MirrorKind, build_client, build_request_url, format_bytes, html_instead_of_file,
};
use anyhow::{Context, Result, bail, ensure};
use futures::{StreamExt, stream::FuturesUnordered};
use reqwest::{Client, Response, StatusCode, header::*};
use sha2::{Digest, Sha256};
use std::{
    fs::OpenOptions,
    io::SeekFrom,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU8, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::{
    fs::{self, File},
    io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt},
    sync::mpsc::UnboundedSender,
    time::sleep,
};

pub const PAUSE: u8 = 1;
pub const CANCEL: u8 = 2;
const BLOCK: u64 = 1024 * 1024;
const RETRIES: usize = 3;
type Events = UnboundedSender<DownloadEvent>;

struct Meter<'a> {
    tx: &'a Events,
    start: Instant,
    last: Instant,
    base: Instant,
    previous: u64,
    resumed: u64,
}
impl Meter<'_> {
    fn note(&self, s: impl Into<String>) {
        let _ = self.tx.send(DownloadEvent::Status(s.into()));
    }
    fn update(&mut self, n: u64, total: Option<u64>, force: bool) {
        if !force && self.last.elapsed() < Duration::from_millis(100) {
            return;
        }
        let now = Instant::now();
        let speed =
            n.saturating_sub(self.previous) as f64 / self.base.elapsed().as_secs_f64().max(0.01);
        let _ = self.tx.send(DownloadEvent::Progress {
            downloaded: n,
            total,
            speed_bps: speed,
            elapsed_secs: self.start.elapsed().as_secs_f64(),
        });
        if self.base.elapsed() >= Duration::from_secs(1) {
            self.base = now;
            self.previous = n;
        }
        self.last = now;
    }
    fn reset(&mut self, n: u64, total: Option<u64>) {
        self.resumed = n;
        self.previous = n;
        self.base = Instant::now();
        self.update(n, total, true);
    }
}

fn suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut s = path.as_os_str().to_owned();
    s.push(suffix);
    s.into()
}

fn validator(r: &Response) -> Option<HeaderValue> {
    r.headers()
        .get(ETAG)
        .filter(|v| v.as_bytes().starts_with(b"\""))
        .or_else(|| r.headers().get(LAST_MODIFIED))
        .cloned()
}
fn range_info(r: &Response) -> Option<(u64, u64, u64)> {
    let v = r
        .headers()
        .get(CONTENT_RANGE)?
        .to_str()
        .ok()?
        .strip_prefix("bytes ")?;
    let (a, t) = v.split_once('/')?;
    let (lo, hi) = a.split_once('-')?;
    Some((lo.parse().ok()?, hi.parse().ok()?, t.parse().ok()?))
}
fn encoded(r: &Response) -> bool {
    r.headers()
        .get(CONTENT_ENCODING)
        .is_some_and(|v| v != "identity")
}
fn validate(r: &Response, url: &str) -> Result<()> {
    ensure!(r.status().is_success(), "服务器返回 HTTP {}", r.status());
    ensure!(!encoded(r), "服务器返回了不支持的压缩编码");
    ensure!(
        !html_instead_of_file(r, url),
        "服务器返回了网页，请检查下载链接或切换节点"
    );
    Ok(())
}
async fn request(client: &Client, url: &str, range: bool) -> Result<Response> {
    for n in 0..=RETRIES {
        let mut q = client.get(url).header(ACCEPT_ENCODING, "identity");
        if range {
            q = q.header(RANGE, "bytes=0-0");
        }
        match q.send().await {
            Ok(r) if !r.status().is_server_error() || n == RETRIES => return Ok(r),
            Err(e) if n == RETRIES => return Err(e.without_url().into()),
            _ => sleep(Duration::from_millis(400 << n)).await,
        }
    }
    unreachable!()
}

struct Source<'a> {
    client: &'a Client,
    original: &'a str,
    resolved: String,
    total: u64,
    tag: Option<HeaderValue>,
}
enum Part {
    Data(u64, Vec<u8>, bool),
    Restart,
}
impl Source<'_> {
    async fn chunk(&self, index: u64, tx: &Events) -> Result<Part> {
        let lo = index * BLOCK;
        let hi = (lo + BLOCK).min(self.total) - 1;
        let len = (hi - lo + 1) as usize;
        for attempt in 0..=RETRIES {
            // Re-resolve signed redirects if the cached URL expires.
            let url = if attempt == 0 {
                &self.resolved
            } else {
                self.original
            };
            let mut q = self
                .client
                .get(url)
                .header(ACCEPT_ENCODING, "identity")
                .header(RANGE, format!("bytes={lo}-{hi}"));
            if let Some(tag) = &self.tag {
                q = q.header(IF_RANGE, tag);
            }
            let result: Result<Part> = async {
                let mut r = q.send().await.map_err(|e| e.without_url())?;
                if matches!(
                    r.status(),
                    StatusCode::OK
                        | StatusCode::RANGE_NOT_SATISFIABLE
                        | StatusCode::PRECONDITION_FAILED
                ) {
                    return Ok(Part::Restart);
                }
                validate(&r, self.original)?;
                if r.status() != StatusCode::PARTIAL_CONTENT
                    || range_info(&r) != Some((lo, hi, self.total))
                    || validator(&r) != self.tag
                    || r.content_length().is_some_and(|n| n != len as u64)
                {
                    return Ok(Part::Restart);
                }
                let mut buf = Vec::with_capacity(len);
                while let Some(data) = r.chunk().await.map_err(|e| e.without_url())? {
                    ensure!(buf.len() + data.len() <= len, "响应超过分片范围");
                    buf.extend_from_slice(&data);
                }
                ensure!(buf.len() == len, "分片提前结束");
                Ok(Part::Data(index, buf, attempt > 0))
            }
            .await;
            match result {
                Ok(p) => return Ok(p),
                Err(e) if attempt == RETRIES => {
                    return Err(e).with_context(|| format!("分片 {} 重试后仍失败", index + 1));
                }
                Err(_) => {
                    let _ = tx.send(DownloadEvent::Status(format!(
                        "分片 {} 正在重试（{}/{RETRIES}）",
                        index + 1,
                        attempt + 1
                    )));
                    sleep(Duration::from_millis(500 << attempt)).await;
                }
            }
        }
        unreachable!()
    }
}

// The map contains a 32-byte resource identity followed by a SHA-256 per block.
// Never persist signed URLs. Validate the bytes again before reusing any block.
struct PartialFile {
    data: File,
    map: File,
}
impl PartialFile {
    async fn reset(&mut self) -> Result<()> {
        self.map.set_len(0).await?;
        self.map.rewind().await?;
        self.data.set_len(0).await?;
        self.data.rewind().await?;
        Ok(())
    }
    async fn resume(&mut self, src: &Source<'_>, m: &mut Meter<'_>) -> Result<Vec<bool>> {
        let count = src.total.div_ceil(BLOCK);
        ensure!(count <= 16_777_216, "文件过大，请使用单连接");
        let mut done = vec![false; count as usize];
        let mut id = Sha256::new();
        id.update(b"GH-DL-v1");
        id.update(BLOCK.to_le_bytes());
        id.update(src.total.to_le_bytes());
        id.update(src.original.as_bytes());
        id.update([0]);
        if let Some(tag) = &src.tag {
            id.update(tag.as_bytes());
        }
        let key: [u8; 32] = id.finalize().into();
        let mut header = [0; 32];
        let existing = self.map.metadata().await?.len();
        if src.tag.is_none()
            || existing < 32
            || existing > 32 * (count + 1)
            || self.map.read_exact(&mut header).await.is_err()
            || header != key
            || self.data.metadata().await?.len() > src.total
        {
            self.reset().await?;
            self.map.write_all(&key).await?;
            self.map.flush().await?;
        } else {
            m.note("正在校验上次下载的分片…");
            let mut data = vec![0; BLOCK as usize];
            let mut hash = [0; 32];
            let mut valid = 0;
            for i in 0..(existing / 32 - 1) {
                self.map.read_exact(&mut hash).await?;
                if hash == [0; 32] {
                    continue;
                }
                let lo = i * BLOCK;
                let len = (src.total - lo).min(BLOCK) as usize;
                self.data.seek(SeekFrom::Start(lo)).await?;
                if self.data.read_exact(&mut data[..len]).await.is_ok()
                    && Sha256::digest(&data[..len])[..] == hash
                {
                    done[i as usize] = true;
                    valid += len as u64;
                }
            }
            m.reset(valid, Some(src.total));
        }
        Ok(done)
    }
    async fn put(&mut self, i: u64, buf: &[u8]) -> Result<()> {
        self.data.seek(SeekFrom::Start(i * BLOCK)).await?;
        self.data.write_all(buf).await?;
        self.data.flush().await?;
        self.map.seek(SeekFrom::Start(32 * (i + 1))).await?;
        self.map.write_all(&Sha256::digest(buf)).await?;
        self.map.flush().await?;
        Ok(())
    }
}

struct Tuner {
    limit: usize,
    auto: bool,
    base: Instant,
    bytes: u64,
    best: Option<(usize, f64)>,
}
impl Tuner {
    fn new(choice: usize) -> Self {
        Self {
            limit: if choice == 0 { 6 } else { choice.clamp(1, 32) },
            auto: choice == 0,
            base: Instant::now(),
            bytes: 0,
            best: None,
        }
    }
    fn sample(&mut self, bytes: u64, retried: bool, remaining: usize) {
        if !self.auto {
            return;
        }
        self.bytes += bytes;
        if retried {
            self.limit = (self.limit / 2).max(2);
            self.auto = false;
            return;
        }
        if self.bytes < BLOCK * self.limit as u64
            || self.base.elapsed() < Duration::from_millis(1400)
        {
            return;
        }
        let rate = self.bytes as f64 / self.base.elapsed().as_secs_f64();
        if let Some((previous, bps)) = self.best {
            if rate < bps * 1.08 {
                self.limit = previous;
                self.auto = false;
                return;
            }
        }
        let next = match self.limit {
            6 => 8,
            8 => 16,
            16 => 32,
            _ => return,
        };
        if remaining < next * 2 {
            self.auto = false;
            return;
        }
        self.best = Some((self.limit, rate));
        self.limit = next;
        self.base = Instant::now();
        self.bytes = 0;
    }
}

async fn parallel(
    src: &Source<'_>,
    files: &mut PartialFile,
    choice: usize,
    m: &mut Meter<'_>,
) -> Result<bool> {
    let done = files.resume(src, m).await?;
    let mut todo = done
        .iter()
        .enumerate()
        .filter_map(|(i, d)| (!d).then_some(i as u64));
    let mut remaining = done.iter().filter(|d| !**d).count();
    let mut pool = FuturesUnordered::new();
    let mut tuner = Tuner::new(choice);
    let mut n = m.resumed;
    let mut displayed = 0;
    m.update(n, Some(src.total), true);
    while remaining > 0 {
        let limit = tuner.limit.min(remaining);
        if displayed != limit {
            let mode = if choice == 0 { "自动" } else { "手动" };
            let resume = if m.resumed > 0 {
                format!(" · 已续传 {}", format_bytes(m.resumed))
            } else {
                String::new()
            };
            m.note(format!("{mode} · {limit} 路分片 · 每片 1 MB{resume}"));
            displayed = limit;
        }
        while pool.len() < limit {
            let Some(i) = todo.next() else { break };
            pool.push(src.chunk(i, m.tx));
        }
        let Some(part) = pool.next().await else {
            bail!("分片队列提前结束")
        };
        match part? {
            Part::Restart => return Ok(false),
            Part::Data(i, buf, retry) => {
                files.put(i, &buf).await.context("写入分片失败")?;
                n += buf.len() as u64;
                remaining -= 1;
                if retry {
                    displayed = 0;
                }
                tuner.sample(buf.len() as u64, retry, remaining);
                m.update(n, Some(src.total), remaining == 0);
            }
        }
    }
    ensure!(n == src.total, "分片总长度不符");
    Ok(true)
}

async fn single(
    client: &Client,
    url: &str,
    mut response: Option<Response>,
    files: &mut PartialFile,
    m: &mut Meter<'_>,
) -> Result<u64> {
    m.note("单连接下载 · 中断后将从头重试");
    for attempt in 0..=RETRIES {
        let mut r = match response.take() {
            Some(r) => r,
            None => request(client, url, false).await?,
        };
        validate(&r, url)?;
        ensure!(
            r.status() == StatusCode::OK && !r.headers().contains_key(CONTENT_RANGE),
            "服务器未返回完整文件"
        );
        let total = r.content_length();
        files.reset().await?;
        m.reset(0, total);
        let mut n = 0;
        loop {
            match r.chunk().await {
                Ok(Some(b)) => {
                    files.data.write_all(&b).await?;
                    n += b.len() as u64;
                    m.update(n, total, false);
                }
                Ok(None) if total.is_none_or(|size| size == n) => {
                    m.update(n, total, true);
                    return Ok(n);
                }
                _ => break,
            }
        }
        if attempt < RETRIES {
            m.note(format!(
                "连接中断，单连接重新下载（{}/{RETRIES}）",
                attempt + 1
            ));
            sleep(Duration::from_millis(500 << attempt)).await;
        }
    }
    bail!("下载多次中断，请切换节点")
}

async fn transfer(
    client: &Client,
    url: &str,
    files: &mut PartialFile,
    choice: usize,
    m: &mut Meter<'_>,
) -> Result<(u64, String)> {
    let mut whole = None;
    let mut expected = None;
    if choice != 1 {
        let r = request(client, url, true).await?;
        match r.status() {
            StatusCode::OK => whole = Some(r),
            StatusCode::PARTIAL_CONTENT => {
                validate(&r, url)?;
                if let Some((0, 0, total)) = range_info(&r)
                    && total > 0
                {
                    let src = Source {
                        client,
                        original: url,
                        resolved: r.url().to_string(),
                        total,
                        tag: validator(&r),
                    };
                    drop(r);
                    if total > BLOCK
                        && src.tag.is_some()
                        && parallel(&src, files, choice, m).await?
                    {
                        expected = Some(total);
                    }
                }
            }
            StatusCode::BAD_REQUEST
            | StatusCode::RANGE_NOT_SATISFIABLE
            | StatusCode::NOT_IMPLEMENTED
            | StatusCode::FORBIDDEN => {}
            _ => validate(&r, url)?,
        }
    }
    let bytes = match expected {
        Some(n) => n,
        None => single(client, url, whole, files, m).await?,
    };
    files.data.flush().await?;
    files.data.sync_all().await?;
    ensure!(
        files.data.metadata().await?.len() == bytes,
        "文件长度校验失败"
    );
    m.note("正在检查文件并计算 SHA-256…");
    files.data.rewind().await?;
    let mut hash = Sha256::new();
    let mut buf = vec![0; BLOCK as usize];
    let mut block_hash = [0; 32];
    if expected.is_some() {
        files.map.seek(SeekFrom::Start(32)).await?;
    }
    let mut left = bytes;
    while left > 0 {
        let len = left.min(BLOCK) as usize;
        files.data.read_exact(&mut buf[..len]).await?;
        if expected.is_some() {
            files.map.read_exact(&mut block_hash).await?;
            ensure!(
                Sha256::digest(&buf[..len])[..] == block_hash,
                "分片校验失败，请重新选择相同的保存位置修复"
            );
        }
        hash.update(&buf[..len]);
        left -= len as u64;
    }
    Ok((
        bytes,
        hash.finalize().iter().map(|b| format!("{b:02x}")).collect(),
    ))
}

async fn run(
    url: String,
    kind: MirrorKind,
    dest: PathBuf,
    choice: usize,
    stop: Arc<AtomicU8>,
    tx: &Events,
) -> Result<DownloadEvent> {
    let client = build_client(&kind, None).map_err(anyhow::Error::msg)?;
    let start = Instant::now();
    let mut m = Meter {
        tx,
        start,
        last: start,
        base: start,
        previous: 0,
        resumed: 0,
    };
    let part = suffix(&dest, ".ghdl.part");
    let map = suffix(&dest, ".ghdl.map");
    // Both files are private to this job. Lock the map before touching the payload.
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&map)
        .context("无法打开续传记录")?;
    lock.try_lock().context("相同目标已有下载任务")?;
    let data = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&part)
        .context("无法打开临时文件")?;
    let mut files = PartialFile {
        data: File::from_std(data),
        map: File::from_std(lock),
    };
    let request_url = build_request_url(&url, &kind);
    let result = tokio::select! {
        biased;
        _=async{while stop.load(Ordering::Relaxed)==0{sleep(Duration::from_millis(80)).await;}}=>None,
        r=transfer(&client,&request_url,&mut files,choice,&mut m)=>Some(r),
    };
    files.data.flush().await?;
    files.map.flush().await?;
    let resumable = files.map.metadata().await?.len() >= 32;
    drop(files.data);
    // Honour a stop that arrived during the final disk write, before committing the file.
    let result = if stop.load(Ordering::Relaxed) == 0 {
        result
    } else {
        None
    };
    let event = match result {
        Some(Ok((bytes, sha256))) => {
            fs::rename(&part, &dest)
                .await
                .context("无法保存，请检查目标是否被占用")?;
            DownloadEvent::Finished {
                path: dest,
                bytes,
                resumed: m.resumed,
                sha256,
                elapsed_secs: start.elapsed().as_secs_f64(),
            }
        }
        None if stop.load(Ordering::Relaxed) == PAUSE && resumable => {
            return Ok(DownloadEvent::Paused);
        }
        Some(Err(e)) if resumable => return Err(e.context("已保留分片，选择相同路径可续传")),
        other => {
            fs::remove_file(&part).await.context("无法清理临时文件")?;
            let _ = fs::remove_file(&map).await;
            return match other {
                Some(Err(e)) => Err(e),
                _ if stop.load(Ordering::Relaxed) == PAUSE => Ok(DownloadEvent::Paused),
                _ => Ok(DownloadEvent::Cancelled),
            };
        }
    };
    let _ = fs::remove_file(&map).await;
    drop(files.map);
    Ok(event)
}
pub async fn download_file(
    url: String,
    kind: MirrorKind,
    dest: PathBuf,
    choice: usize,
    stop: Arc<AtomicU8>,
    tx: Events,
) {
    let event = run(url, kind, dest, choice, stop, &tx)
        .await
        .unwrap_or_else(|e| DownloadEvent::Failed(format!("{e:#}")));
    let _ = tx.send(event);
}

#[cfg(test)]
#[path = "transfer_tests.rs"]
mod tests;
