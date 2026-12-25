//! The engine against a server that misbehaves on demand.

use super::*;
use std::sync::atomic::AtomicUsize;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const PIECE: u64 = 64 * 1024;

#[derive(Default)]
struct Faults {
    /// Cut this many responses halfway.
    cut: AtomicUsize,
    /// Leave this many responses hanging after the headers.
    stall: AtomicUsize,
    /// Answer this many requests with 503.
    overload: AtomicUsize,
    /// Flip a byte in this many responses.
    corrupt: AtomicUsize,
    /// Requests a link is good for before it expires; 0 means forever.
    link_uses: AtomicUsize,
    ignore_ranges: AtomicBool,
    offline: AtomicBool,
    /// Delay before each response, to keep a transfer running long enough to interrupt.
    slow_ms: AtomicU64,
}

struct Server {
    port: u16,
    data: Arc<Vec<u8>>,
    faults: Arc<Faults>,
    links: Arc<AtomicUsize>,
    served: Arc<AtomicU64>,
}

fn take(counter: &AtomicUsize) -> bool {
    counter
        .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
        .is_ok()
}

fn sample(len: usize) -> Vec<u8> {
    let mut x = 0x2545_f491_4f6c_dd1du64;
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x as u8
        })
        .collect()
}

impl Server {
    async fn start(len: usize) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let server = Self {
            port: listener.local_addr().unwrap().port(),
            data: Arc::new(sample(len)),
            faults: Arc::default(),
            links: Arc::default(),
            served: Arc::default(),
        };
        let uses = Arc::new(Mutex::new(std::collections::HashMap::<String, usize>::new()));
        let (data, faults, served) = (
            server.data.clone(),
            server.faults.clone(),
            server.served.clone(),
        );
        tokio::spawn(async move {
            loop {
                let (socket, _) = listener.accept().await.unwrap();
                let (data, faults, served, uses) =
                    (data.clone(), faults.clone(), served.clone(), uses.clone());
                tokio::spawn(async move {
                    let _ = serve(socket, data, faults, served, uses).await;
                });
            }
        });
        server
    }

    fn job(&self, dir: &Path) -> Job {
        let (port, links, faults) = (self.port, self.links.clone(), self.faults.clone());
        Job {
            part: dir.join("work/1.part"),
            state: dir.join("work/1.json"),
            size: self.data.len() as u64,
            crc32: Some(crc32fast::hash(&self.data)),
            link: Arc::new(move || {
                let (links, faults) = (links.clone(), faults.clone());
                Box::pin(async move {
                    if faults.offline.load(Ordering::SeqCst) {
                        return Err(LinkError::Retry("offline".into()));
                    }
                    let n = links.fetch_add(1, Ordering::SeqCst);
                    Ok(format!("http://127.0.0.1:{port}/link{n}"))
                })
            }),
            options: Options {
                connections: 4,
                limiter: Arc::default(),
                piece_size: PIECE,
                commit_every: Duration::from_millis(20),
                backoff_base: Duration::from_millis(5),
                backoff_max: Duration::from_millis(40),
            },
        }
    }
}

async fn serve(
    mut socket: TcpStream,
    data: Arc<Vec<u8>>,
    faults: Arc<Faults>,
    served: Arc<AtomicU64>,
    uses: Arc<Mutex<std::collections::HashMap<String, usize>>>,
) -> std::io::Result<()> {
    loop {
        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            let mut byte = [0u8; 1];
            if socket.read(&mut byte).await? == 0 {
                return Ok(());
            }
            head.push(byte[0]);
        }
        let head = String::from_utf8_lossy(&head).to_lowercase();
        let path = head.split(' ').nth(1).unwrap().to_string();
        let range = head
            .lines()
            .find_map(|l| l.strip_prefix("range: bytes="))
            .unwrap();
        let (start, end) = range.trim().split_once('-').unwrap();
        let (start, end): (usize, usize) = (start.parse().unwrap(), end.parse().unwrap());

        tokio::time::sleep(Duration::from_millis(faults.slow_ms.load(Ordering::SeqCst))).await;
        if faults.offline.load(Ordering::SeqCst) {
            return Ok(());
        }
        let limit = faults.link_uses.load(Ordering::SeqCst);
        let expired = {
            let mut uses = uses.lock().unwrap();
            let count = uses.entry(path).or_default();
            *count += 1;
            limit > 0 && *count > limit
        };
        if expired {
            socket
                .write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n")
                .await?;
            continue;
        }
        if take(&faults.overload) {
            socket
                .write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\n\r\n")
                .await?;
            continue;
        }
        if faults.ignore_ranges.load(Ordering::SeqCst) {
            let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", data.len());
            socket.write_all(head.as_bytes()).await?;
            socket.write_all(&data).await?;
            continue;
        }
        let mut body = data[start..=end].to_vec();
        let head = format!(
            "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {start}-{end}/{}\r\n\r\n",
            body.len(),
            data.len()
        );
        socket.write_all(head.as_bytes()).await?;
        if take(&faults.stall) {
            tokio::time::sleep(Duration::from_secs(60)).await;
            return Ok(());
        }
        if take(&faults.corrupt) {
            body[0] ^= 0xff;
        }
        if take(&faults.cut) {
            let half = body.len() / 2;
            socket.write_all(&body[..half]).await?;
            served.fetch_add(half as u64, Ordering::SeqCst);
            return Ok(());
        }
        socket.write_all(&body).await?;
        served.fetch_add(body.len() as u64, Ordering::SeqCst);
    }
}

fn client() -> reqwest::Client {
    http_client(Duration::from_millis(300)).unwrap()
}

/// Run to the end without anyone pressing pause.
async fn finish(job: Job) -> Result<Outcome, Failure> {
    let (_stop, stopped) = watch::channel(false);
    tokio::time::timeout(
        Duration::from_secs(30),
        run(client(), job, Arc::default(), stopped),
    )
    .await
    .expect("download hung")
}

async fn assert_complete(server: &Server, dir: &Path) {
    let result = finish(server.job(dir)).await;
    let crc32 = crc32fast::hash(&server.data);
    assert_eq!(result, Ok(Outcome::Complete { crc32 }));
    assert!(std::fs::read(dir.join("work/1.part")).unwrap() == *server.data);
}

#[tokio::test(flavor = "multi_thread")]
async fn downloads_an_identical_file() {
    for len in [1, PIECE as usize, PIECE as usize * 9 + 123] {
        let dir = tempfile::tempdir().unwrap();
        let server = Server::start(len).await;
        assert_complete(&server, dir.path()).await;
        assert_eq!(server.served.load(Ordering::SeqCst), len as u64);
        assert_eq!(server.links.load(Ordering::SeqCst), 1);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn survives_cut_stalled_and_overloaded_connections() {
    let dir = tempfile::tempdir().unwrap();
    let server = Server::start(PIECE as usize * 20 + 7).await;
    server.faults.cut.store(9, Ordering::SeqCst);
    server.faults.stall.store(3, Ordering::SeqCst);
    server.faults.overload.store(12, Ordering::SeqCst);
    assert_complete(&server, dir.path()).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn replaces_links_that_expire() {
    let dir = tempfile::tempdir().unwrap();
    let server = Server::start(PIECE as usize * 30).await;
    server.faults.link_uses.store(5, Ordering::SeqCst);
    assert_complete(&server, dir.path()).await;
    assert!(server.links.load(Ordering::SeqCst) >= 6);
}

#[tokio::test(flavor = "multi_thread")]
async fn waits_out_a_lost_connection() {
    let dir = tempfile::tempdir().unwrap();
    let server = Server::start(PIECE as usize * 12).await;
    server.faults.offline.store(true, Ordering::SeqCst);
    let progress = Arc::new(Progress::default());
    let (_stop, stopped) = watch::channel(false);
    let task = tokio::spawn(run(
        client(),
        server.job(dir.path()),
        progress.clone(),
        stopped,
    ));
    // Far longer than any fixed number of retries would last.
    tokio::time::sleep(Duration::from_millis(900)).await;
    assert!(!task.is_finished());
    assert_eq!(progress.phase(), Phase::Waiting);
    server.faults.offline.store(false, Ordering::SeqCst);
    let done = tokio::time::timeout(Duration::from_secs(10), task)
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(done, Ok(Outcome::Complete { .. })));
}

#[tokio::test(flavor = "multi_thread")]
async fn pausing_keeps_every_byte() {
    let dir = tempfile::tempdir().unwrap();
    let server = Server::start(PIECE as usize * 40).await;
    server.faults.slow_ms.store(20, Ordering::SeqCst);
    let progress = Arc::new(Progress::default());
    let (stop, stopped) = watch::channel(false);
    let task = tokio::spawn(run(
        client(),
        server.job(dir.path()),
        progress.clone(),
        stopped,
    ));
    while progress.done() < PIECE * 8 {
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    stop.send(true).unwrap();
    assert_eq!(task.await.unwrap(), Ok(Outcome::Stopped));
    let kept = saved_bytes(&dir.path().join("work/1.json"));
    assert_eq!(kept, progress.done());
    assert!(kept >= PIECE * 8);

    server.faults.slow_ms.store(0, Ordering::SeqCst);
    server.served.store(0, Ordering::SeqCst);
    assert_complete(&server, dir.path()).await;
    assert_eq!(
        server.served.load(Ordering::SeqCst),
        server.data.len() as u64 - kept
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn continues_after_being_killed() {
    let dir = tempfile::tempdir().unwrap();
    let server = Server::start(PIECE as usize * 40).await;
    server.faults.slow_ms.store(20, Ordering::SeqCst);
    let state = dir.path().join("work/1.json");
    let (_stop, stopped) = watch::channel(false);
    let task = tokio::spawn(run(
        client(),
        server.job(dir.path()),
        Arc::default(),
        stopped,
    ));
    while saved_bytes(&state) < PIECE * 8 {
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    // No goodbye: the task is dropped wherever it happens to be.
    task.abort();
    let _ = task.await;
    // Let disk work that was already handed to the OS finish.
    tokio::time::sleep(Duration::from_millis(150)).await;
    let kept = saved_bytes(&state);
    // What a power cut leaves behind: anything not covered by the saved state is garbage.
    let saved = Saved::read(&state).unwrap();
    let part = dir.path().join("work/1.part");
    let mut bytes = std::fs::read(&part).unwrap();
    for (i, piece) in saved.pieces.iter().enumerate() {
        let start = i * PIECE as usize;
        bytes[start + piece.done as usize..start + PIECE as usize].fill(0xAA);
    }
    std::fs::write(&part, bytes).unwrap();

    server.faults.slow_ms.store(0, Ordering::SeqCst);
    server.served.store(0, Ordering::SeqCst);
    assert_complete(&server, dir.path()).await;
    assert!(server.served.load(Ordering::SeqCst) <= server.data.len() as u64 - kept);
}

#[tokio::test(flavor = "multi_thread")]
async fn repairs_only_the_damaged_piece() {
    let dir = tempfile::tempdir().unwrap();
    let server = Server::start(PIECE as usize * 10).await;
    assert_complete(&server, dir.path()).await;
    // The disk loses a few bytes of a piece already recorded as finished.
    let part = dir.path().join("work/1.part");
    let mut bytes = std::fs::read(&part).unwrap();
    bytes[PIECE as usize * 3 + 5] ^= 1;
    std::fs::write(&part, bytes).unwrap();
    server.served.store(0, Ordering::SeqCst);
    assert_complete(&server, dir.path()).await;
    assert_eq!(server.served.load(Ordering::SeqCst), PIECE);
}

#[tokio::test(flavor = "multi_thread")]
async fn bad_data_is_fetched_again_or_reported() {
    let dir = tempfile::tempdir().unwrap();
    let server = Server::start(PIECE as usize * 4).await;
    server.faults.corrupt.store(1, Ordering::SeqCst);
    assert_complete(&server, dir.path()).await;

    let dir = tempfile::tempdir().unwrap();
    server.faults.corrupt.store(usize::MAX, Ordering::SeqCst);
    assert_eq!(finish(server.job(dir.path())).await, Err(Failure::Corrupt));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_different_file_on_put_starts_over() {
    let dir = tempfile::tempdir().unwrap();
    let old = Server::start(PIECE as usize * 6).await;
    let mut job = old.job(dir.path());
    job.crc32 = None;
    finish(job).await.unwrap();
    // Same size, but put.io now reports a checksum the saved state was not made for.
    let new = Server::start(PIECE as usize * 6).await;
    assert_complete(&new, dir.path()).await;
    assert_eq!(new.served.load(Ordering::SeqCst), PIECE * 6);

    let mut job = new.job(dir.path());
    job.size -= 1;
    job.crc32 = None;
    assert_eq!(finish(job).await, Err(Failure::Changed));
}

#[tokio::test(flavor = "multi_thread")]
async fn gives_up_on_final_answers() {
    let dir = tempfile::tempdir().unwrap();
    let server = Server::start(PIECE as usize * 4).await;
    server.faults.ignore_ranges.store(true, Ordering::SeqCst);
    assert!(matches!(
        finish(server.job(dir.path())).await,
        Err(Failure::Refused(_))
    ));
    let mut job = server.job(dir.path());
    job.link = Arc::new(|| Box::pin(async { Err(LinkError::Gone) }));
    assert_eq!(finish(job).await, Err(Failure::Gone));
}

#[test]
fn content_range_parsing() {
    assert_eq!(parse_content_range("bytes 5-9/100"), Some((5, Some(100))));
    assert_eq!(parse_content_range("bytes 5-9/*"), Some((5, None)));
    assert_eq!(parse_content_range("items 5-9/100"), None);
}

#[tokio::test(flavor = "multi_thread")]
async fn connections_share_one_speed_limit() {
    let dir = tempfile::tempdir().unwrap();
    let server = Server::start(PIECE as usize * 16).await;
    let job = server.job(dir.path());
    // Half a second's worth.
    job.options.limiter.set(PIECE * 32);
    let started = Instant::now();
    assert!(matches!(finish(job).await, Ok(Outcome::Complete { .. })));
    let took = started.elapsed();
    assert!(took >= Duration::from_millis(300), "{took:?}");
    assert!(took < Duration::from_secs(3), "{took:?}");
}
