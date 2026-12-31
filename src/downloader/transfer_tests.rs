use super::*;
use tokio::sync::mpsc::unbounded_channel;

async fn exercise(url: String, dest: PathBuf, choice: usize, interrupt: u8) -> DownloadEvent {
    let (tx, mut rx) = unbounded_channel();
    let stop = Arc::new(AtomicU8::new(0));
    let handle = tokio::spawn(download_file(
        url,
        MirrorKind::Direct,
        dest,
        choice,
        stop.clone(),
        tx,
    ));
    while let Some(ev) = rx.recv().await {
        match ev {
            DownloadEvent::Progress { downloaded, .. } => {
                if interrupt != 0 && downloaded >= 2 * BLOCK {
                    stop.store(interrupt, Ordering::Relaxed);
                }
            }
            DownloadEvent::Status(s) => println!("{s}"),
            other => {
                handle.await.unwrap();
                return other;
            }
        }
    }
    panic!("no final event")
}

#[tokio::test]
#[ignore = "set GHDL_TEST_URL, GHDL_TEST_DEST and GHDL_TEST_SHA256 to test a public file"]
async fn real_file() {
    let url = std::env::var("GHDL_TEST_URL").unwrap();
    let path = PathBuf::from(std::env::var("GHDL_TEST_DEST").unwrap());
    assert!(!path.exists());
    let expected = std::env::var("GHDL_TEST_SHA256").unwrap();
    let result = exercise(url, path, 0, 0).await;
    println!("{result:?}");
    assert!(matches!(result,DownloadEvent::Finished{sha256,..} if sha256==expected));
}

use std::{
    io::{BufRead, BufReader, Write},
    net::TcpListener,
    sync::atomic::AtomicUsize,
    thread,
};
struct Site {
    url: String,
    dest: PathBuf,
    end: Arc<AtomicU8>,
    calls: Arc<AtomicUsize>,
}
impl Drop for Site {
    fn drop(&mut self) {
        self.end.store(1, Ordering::Relaxed);
        for name in ["", ".ghdl.part", ".ghdl.map"] {
            let _ = std::fs::remove_file(suffix(&self.dest, name));
        }
    }
}
fn server(mode: &'static str) -> Site {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    listener.set_nonblocking(true).unwrap();
    let end = Arc::new(AtomicU8::new(0));
    let calls = Arc::new(AtomicUsize::new(0));
    let site = Site {
        url: format!("http://{addr}/test.zip"),
        dest: std::env::temp_dir().join(format!(
            "ghdl-{}-{}-{}.zip",
            std::process::id(),
            addr.port(),
            mode
        )),
        end: end.clone(),
        calls: calls.clone(),
    };
    thread::spawn(move || {
        while end.load(Ordering::Relaxed) == 0 {
            let Ok((mut stream, _)) = listener.accept() else {
                thread::sleep(Duration::from_millis(4));
                continue;
            };
            let calls = calls.clone();
            thread::spawn(move || {
                let mut range = None;
                for l in BufReader::new(&stream).lines().map_while(Result::ok) {
                    if l.is_empty() {
                        break;
                    }
                    if let Some(v) = l.to_lowercase().strip_prefix("range: bytes=") {
                        let (a, b) = v.split_once('-').unwrap();
                        range = Some((a.parse::<u64>().unwrap(), b.parse::<u64>().unwrap()));
                    }
                }
                let size = 5 * BLOCK + 191;
                if mode == "html" {
                    let _=stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: 3\r\nConnection: close\r\n\r\n404");
                    return;
                }
                if mode == "plain" {
                    range = None
                }
                let (lo, hi) = range.unwrap_or((0, size - 1));
                let mut start = lo;
                if range.is_some() && hi > 0 {
                    let count = calls.fetch_add(1, Ordering::Relaxed);
                    if mode == "retry" && count == 0 {
                        let _ = stream.write_all(
                            b"HTTP/1.1 503 Busy\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        );
                        return;
                    }
                    if mode == "bad" {
                        start += 1
                    }
                    if mode == "slow" {
                        let delay = match lo / BLOCK {
                            0 => 140,
                            1 => 340,
                            _ => 820,
                        };
                        thread::sleep(Duration::from_millis(delay));
                    }
                }
                let status = if range.is_some() {
                    format!("206 Partial Content\r\nContent-Range: bytes {start}-{hi}/{size}")
                } else {
                    "200 OK".into()
                };
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nETag: \"abc\"\r\nConnection: close\r\n\r\n",
                    hi - lo + 1
                );
                for i in lo / BLOCK..=hi / BLOCK {
                    let n = ((hi + 1).min((i + 1) * BLOCK) - lo.max(i * BLOCK)) as usize;
                    if stream.write_all(&vec![(i + 1) as u8; n]).is_err() {
                        break;
                    }
                }
            });
        }
    });
    site
}
impl Site {
    async fn get(&self, stop: u8) -> DownloadEvent {
        exercise(self.url.clone(), self.dest.clone(), 0, stop).await
    }
    fn check(&self) {
        let buf = std::fs::read(&self.dest).unwrap();
        assert_eq!(buf.len(), 5 * BLOCK as usize + 191);
        for (i, b) in buf.chunks(BLOCK as usize).enumerate() {
            assert!(b.iter().all(|v| *v == i as u8 + 1));
        }
        assert!(!suffix(&self.dest, ".ghdl.part").exists());
        assert!(!suffix(&self.dest, ".ghdl.map").exists());
    }
}
#[tokio::test]
async fn resume_and_repair() {
    let site = server("slow");
    assert!(matches!(site.get(PAUSE).await, DownloadEvent::Paused));
    assert!(!site.dest.exists());
    std::fs::OpenOptions::new()
        .write(true)
        .open(suffix(&site.dest, ".ghdl.part"))
        .unwrap()
        .write_all(b"BAD")
        .unwrap();
    let ev = site.get(0).await;
    assert!(
        matches!(ev,DownloadEvent::Finished{resumed,..} if resumed>=BLOCK && resumed<=4*BLOCK+191),
        "{ev:?}"
    );
    site.check();
}
#[tokio::test]
async fn cancel_keeps_existing_target() {
    let site = server("slow");
    std::fs::write(&site.dest, b"previous file").unwrap();
    let result = site.get(CANCEL).await;
    assert!(matches!(result, DownloadEvent::Cancelled), "{result:?}");
    assert_eq!(std::fs::read(&site.dest).unwrap(), b"previous file");
    assert!(!suffix(&site.dest, ".ghdl.map").exists());
    assert!(!suffix(&site.dest, ".ghdl.part").exists());
}
#[tokio::test]
async fn ignores_range_or_returns_bad_range() {
    for mode in ["plain", "bad"] {
        let site = server(mode);
        assert!(matches!(site.get(0).await, DownloadEvent::Finished { .. }));
        site.check();
    }
}
#[tokio::test]
async fn retries_failed_chunk() {
    let site = server("retry");
    assert!(matches!(site.get(0).await, DownloadEvent::Finished { .. }));
    assert_eq!(site.calls.load(Ordering::Relaxed), 7);
    site.check();
}
#[tokio::test]
async fn reject_error_page() {
    let site = server("html");
    assert!(matches!(site.get(0).await, DownloadEvent::Failed(_)));
    assert!(!site.dest.exists());
}
#[test]
fn direct_links_are_never_prefixed() {
    let url = "https://git.example.org/owner/file.zip";
    assert_eq!(
        build_request_url(url, &MirrorKind::Prefix("https://example.com/".into())),
        url
    );
    assert!(
        super::super::parse_release_tag_api(
            "https://github.com/a/b/releases/latest/download/b.zip"
        )
        .is_none()
    );
}
