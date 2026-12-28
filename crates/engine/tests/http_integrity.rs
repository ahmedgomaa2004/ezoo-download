//! Regression tests for strict HTTP range validation (#34, #36), remote
//! version validation (#35), lock-free positional disk I/O with dynamic
//! splitting (#37), and partial-download preservation on expired resume links (#70).

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use swiftget_engine::http::{self, build_client_with, probe, Progress, ProxyConfig, Shared};
use swiftget_engine::http_download::{self, FileCheck, HttpJob, SegTable};
use swiftget_engine::limiter::SpeedLimiter;
use swiftget_engine::segments::Segment;
use swiftget_engine::{Manager, NewDownload, RequestHeaders, Status};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone, Default)]
struct Req {
    path: String,
    range: Option<(usize, Option<usize>)>,
    if_range: Option<String>,
}

type RawAnswer = (String, Vec<String>, Vec<u8>, Option<usize>);

async fn serve_raw(handler: Arc<dyn Fn(&Req) -> RawAnswer + Send + Sync>) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((sock, _)) = listener.accept().await {
            let handler = handler.clone();
            tokio::spawn(async move {
                let (r, mut w) = sock.into_split();
                let mut r = BufReader::new(r);
                let mut req = Req::default();
                let mut first = true;
                loop {
                    let mut line = String::new();
                    if r.read_line(&mut line).await.unwrap_or(0) == 0 || line.trim().is_empty() {
                        break;
                    }
                    if first {
                        req.path = line.split_whitespace().nth(1).unwrap_or("/").to_string();
                        first = false;
                        continue;
                    }
                    let l = line.trim_end();
                    let lower = l.to_ascii_lowercase();
                    if let Some(v) = lower.strip_prefix("range: bytes=") {
                        if let Some((a, b)) = v.split_once('-') {
                            req.range = a.parse().ok().map(|a| (a, b.parse().ok()));
                        }
                    } else if lower.starts_with("if-range:") {
                        req.if_range = Some(l[9..].trim().to_string());
                    }
                }
                let (status, headers, body, declared_len) = handler(&req);
                let cl = declared_len.unwrap_or(body.len());
                let mut head = format!("HTTP/1.1 {status}\r\nContent-Length: {cl}\r\nConnection: close\r\n");
                for h in headers {
                    head.push_str(&h);
                    head.push_str("\r\n");
                }
                head.push_str("\r\n");
                if w.write_all(head.as_bytes()).await.is_err() {
                    return;
                }
                for chunk in body.chunks(8192) {
                    if w.write_all(chunk).await.is_err() {
                        return;
                    }
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            });
        }
    });
    port
}

fn data_bytes(len: usize, seed: usize) -> Vec<u8> {
    (0..len).map(|i| ((i * 29 + seed * 13) % 251) as u8).collect()
}

fn shared() -> Arc<Shared> {
    Arc::new(Shared::new(build_client_with(&ProxyConfig::default()).unwrap(), SpeedLimiter::new(0)))
}

fn temp_part(tag: &str, port: u16) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("ezoo-int-{tag}-{}-{port}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir.join("f.sgpart")
}

fn make_job(url: &str, size: usize, part: &std::path::Path, connections: u32, check: FileCheck) -> HttpJob {
    HttpJob {
        url: url.to_string(),
        headers: RequestHeaders::default(),
        user_agent: "test".into(),
        total_size: Some(size as u64),
        resumable: true,
        part_path: part.to_path_buf(),
        connections,
        min_split: 32 * 1024,
        retries: 1,
        progress_base: 0,
        max_request: None,
        limiter: Arc::new(SpeedLimiter::new(0)),
        check,
    }
}

async fn wait_mgr(mgr: &Arc<Manager>, id: u64) -> swiftget_engine::DownloadView {
    for _ in 0..1500 {
        let v = mgr.get(id).unwrap();
        if matches!(v.status, Status::Completed | Status::Failed) {
            return v;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("download did not finish in time: {:?}", mgr.get(id).map(|v| (v.status, v.error)));
}

async fn wait_paused(mgr: &Arc<Manager>, id: u64) -> swiftget_engine::DownloadView {
    for _ in 0..500 {
        let v = mgr.get(id).unwrap();
        if v.status == Status::Paused && !mgr.is_task_running(id) && v.active_connections == 0 && v.segments.iter().all(|s| !s.3) {
            return v;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("download did not pause cleanly: {:?}", mgr.get(id).map(|v| (v.status, v.active_connections)));
}

#[tokio::test]
async fn probe_rejects_malformed_and_inconsistent_206() {
    let body = vec![b'x'; 1000];
    let b2 = body.clone();
    let port = serve_raw(Arc::new(move |req: &Req| match req.path.as_str() {
        "/missing-cr" => ("206 Partial Content".into(), vec![], b2.clone(), None),
        "/bad-cr" => ("206 Partial Content".into(), vec!["Content-Range: bytes bad-range/1000".into()], b2.clone(), None),
        "/reversed-cr" => ("206 Partial Content".into(), vec!["Content-Range: bytes 10-5/1000".into()], b2[..10].to_vec(), None),
        "/end-oob" => ("206 Partial Content".into(), vec!["Content-Range: bytes 0-1500/1000".into()], b2.clone(), None),
        "/nonzero-start" => ("206 Partial Content".into(), vec!["Content-Range: bytes 5-9/1000".into()], b2[..5].to_vec(), None),
        "/len-mismatch" => ("206 Partial Content".into(), vec!["Content-Range: bytes 0-999/1000".into()], b2[..500].to_vec(), None),
        "/valid" => ("206 Partial Content".into(), vec!["Content-Range: bytes 0-999/1000".into()], b2.clone(), None),
        _ => ("404 Not Found".into(), vec![], vec![], None),
    }))
    .await;

    let c = shared().client();
    for path in ["/missing-cr", "/bad-cr", "/reversed-cr", "/end-oob", "/nonzero-start", "/len-mismatch"] {
        let u = format!("http://127.0.0.1:{port}{path}");
        let p = probe(&c, &u, &RequestHeaders::default(), "test").await.unwrap();
        assert!(!p.resumable, "{path} must not be resumable");
        assert_eq!(p.total_size, None, "{path} must not trust total_size");
        http::drop_kept(&u);
    }

    let ok_url = format!("http://127.0.0.1:{port}/valid");
    let p = probe(&c, &ok_url, &RequestHeaders::default(), "test").await.unwrap();
    assert!(p.resumable);
    assert_eq!(p.total_size, Some(1000));
    http::drop_kept(&ok_url);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn segmented_rejects_missing_malformed_and_mismatched_content_range() {
    let total = 64 * 1024usize;
    let payload = Arc::new(data_bytes(total, 1));
    let trunc_calls = Arc::new(AtomicU32::new(0));
    let p_clone = payload.clone();
    let tc = trunc_calls.clone();

    let port = serve_raw(Arc::new(move |req: &Req| {
        let (a, b) = req.range.map(|(a, b)| (a, b.unwrap_or(total - 1))).unwrap_or((0, total - 1));
        match req.path.as_str() {
            "/missing-cr" => ("206 Partial Content".into(), vec![], p_clone[a..=b].to_vec(), None),
            "/wrong-start" => {
                let bad_a = a + 1;
                ("206 Partial Content".into(), vec![format!("Content-Range: bytes {bad_a}-{b}/{total}")], p_clone[bad_a..=b].to_vec(), None)
            }
            "/wrong-end" => {
                let bad_b = b.saturating_sub(10).max(a);
                ("206 Partial Content".into(), vec![format!("Content-Range: bytes {a}-{bad_b}/{total}")], p_clone[a..=bad_b].to_vec(), None)
            }
            "/wrong-total" => (
                "206 Partial Content".into(),
                vec![format!("Content-Range: bytes {a}-{b}/{}", total + 500)],
                p_clone[a..=b].to_vec(),
                None,
            ),
            "/cl-mismatch" => (
                "206 Partial Content".into(),
                vec![format!("Content-Range: bytes {a}-{b}/{total}")],
                p_clone[a..=(a + 127).min(b)].to_vec(),
                None,
            ),
            "/truncated-body-once" => {
                let n = tc.fetch_add(1, Ordering::SeqCst);
                let expected = b - a + 1;
                if n == 0 {
                    // Declare full Content-Length, close early halfway through body
                    (
                        "206 Partial Content".into(),
                        vec![format!("Content-Range: bytes {a}-{b}/{total}")],
                        p_clone[a..a + expected / 2].to_vec(),
                        Some(expected),
                    )
                } else {
                    (
                        "206 Partial Content".into(),
                        vec![format!("Content-Range: bytes {a}-{b}/{total}")],
                        p_clone[a..=b].to_vec(),
                        Some(expected),
                    )
                }
            }
            _ => ("404 Not Found".into(), vec![], vec![], None),
        }
    }))
    .await;

    for (tag, path) in [
        ("missing", "/missing-cr"),
        ("wstart", "/wrong-start"),
        ("wend", "/wrong-end"),
        ("wtotal", "/wrong-total"),
        ("clmis", "/cl-mismatch"),
    ] {
        let part = temp_part(tag, port);
        let segs: SegTable = Arc::new(Mutex::new(Vec::new()));
        let prog = Arc::new(Progress::default());
        let j = make_job(&format!("http://127.0.0.1:{port}{path}"), total, &part, 1, FileCheck::default());
        let res = http_download::run(shared(), j, segs.clone(), prog.clone(), CancellationToken::new()).await;
        assert!(res.is_err(), "{path} must fail");
        assert_eq!(prog.bytes.load(Ordering::Relaxed), 0, "{path} must write 0 bytes");
        let _ = std::fs::remove_dir_all(part.parent().unwrap());
    }

    // Truncated chunked/early-closed body recovers cleanly on retry and writes exact bytes
    let part = temp_part("trunconce", port);
    let segs: SegTable = Arc::new(Mutex::new(Vec::new()));
    let prog = Arc::new(Progress::default());
    let j = make_job(&format!("http://127.0.0.1:{port}/truncated-body-once"), total, &part, 1, FileCheck::default());
    http_download::run(shared(), j, segs, prog, CancellationToken::new()).await.unwrap();
    assert_eq!(std::fs::read(&part).unwrap(), *payload);
    assert!(trunc_calls.load(Ordering::SeqCst) >= 2);
    let _ = std::fs::remove_dir_all(part.parent().unwrap());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn if_range_last_modified_fallback_detects_same_size_change() {
    let size = 1024 * 1024usize;
    let v1 = Arc::new(data_bytes(size, 1));
    let v2 = Arc::new(data_bytes(size, 2));
    let switched = Arc::new(AtomicBool::new(false));
    let lm1 = "Wed, 21 Oct 2015 07:28:00 GMT";
    let lm2 = "Thu, 22 Oct 2015 07:28:00 GMT";

    let (d1, d2, sw) = (v1.clone(), v2.clone(), switched.clone());
    let port = serve_raw(Arc::new(move |req: &Req| {
        let is_v2 = sw.load(Ordering::SeqCst);
        let body = if is_v2 { &d2 } else { &d1 };
        let lm = if is_v2 { lm2 } else { lm1 };
        let headers = vec![format!("Last-Modified: {lm}"), "Accept-Ranges: bytes".into()];
        let stale = req.if_range.as_deref().is_some_and(|ir| ir != lm);
        match req.range {
            Some((a, b)) if !stale && a < body.len() => {
                let b = b.unwrap_or(body.len() - 1).min(body.len() - 1);
                let mut h = headers;
                h.push(format!("Content-Range: bytes {a}-{b}/{size}"));
                ("206 Partial Content".into(), h, body[a..=b].to_vec(), None)
            }
            _ => ("200 OK".into(), headers, body.to_vec(), None),
        }
    }))
    .await;

    // Part A: direct http_download::run with Last-Modified validator catches change via 200 OK
    let part = temp_part("lm-direct", port);
    let url = format!("http://127.0.0.1:{port}/lm.bin");
    let segs: SegTable = Arc::new(Mutex::new(vec![Segment { start: 0, pos: 512 * 1024, end: 512 * 1024, active: false, on_disk: None, reserved: 512 * 1024 }, Segment::new(512 * 1024, size as u64)]));
    let mut initial = vec![0u8; size];
    initial[..512 * 1024].copy_from_slice(&v1[..512 * 1024]);
    std::fs::write(&part, &initial).unwrap();
    switched.store(true, Ordering::SeqCst);

    let j = make_job(&url, size, &part, 1, FileCheck::new(Some(lm1.into()), None));
    let err = http_download::run(shared(), j, segs, Arc::new(Progress::default()), CancellationToken::new()).await.unwrap_err();
    assert!(format!("{err:#}").contains("changed since"), "unexpected error: {err:#}");
    let _ = std::fs::remove_dir_all(part.parent().unwrap());

    // Part B: through Manager, Last-Modified change triggers clean restart to 100% v2
    switched.store(false, Ordering::SeqCst);
    let root = std::env::temp_dir().join(format!("ezoo-int-lm-mgr-{}-{port}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let mgr = Manager::new(tokio::runtime::Handle::current(), root.join("app")).unwrap();
    let id = mgr.add(NewDownload {
        url: format!("http://127.0.0.1:{port}/lm.bin"),
        save_dir: Some(root.join("out")),
        file_name: Some("lm.bin".into()),
        connections: Some(2),
        start: true,
        ..Default::default()
    });
    for _ in 0..400 {
        if mgr.get(id).map(|v| v.downloaded > 128 * 1024).unwrap_or(false) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    mgr.pause(id);
    let _ = wait_paused(&mgr, id).await;
    switched.store(true, Ordering::SeqCst);
    mgr.start(id);
    let done = wait_mgr(&mgr, id).await;
    assert_eq!(done.status, Status::Completed, "{:?}", done.error);
    assert_eq!(std::fs::read(&done.save_path).unwrap(), *v2, "file must be 100% new version");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn validatorless_resume_detects_change_even_when_prior_segment_finished() {
    let size = 512 * 1024usize;
    let half = size / 2;
    let v1 = data_bytes(size, 3);
    let v2 = Arc::new(data_bytes(size, 4));
    let port = serve_raw(Arc::new(move |req: &Req| {
        let (a, b) = req.range.map(|(a, b)| (a, b.unwrap_or(size - 1))).unwrap_or((0, size - 1));
        ("206 Partial Content".into(), vec![format!("Content-Range: bytes {a}-{b}/{size}")], v2[a..=b].to_vec(), None)
    }))
    .await;

    let part = temp_part("crossseg", port);
    let mut partial = vec![0u8; size];
    partial[..half].copy_from_slice(&v1[..half]);
    std::fs::write(&part, &partial).unwrap();
    // Segment 0 finished completely; Segment 1 starts right at `half` (`pos == start`)
    let segs: SegTable = Arc::new(Mutex::new(vec![
        Segment { start: 0, pos: half as u64, end: half as u64, active: false, on_disk: None, reserved: half as u64 },
        Segment::new(half as u64, size as u64),
    ]));
    let j = make_job(&format!("http://127.0.0.1:{port}/no-val.bin"), size, &part, 1, FileCheck::default());
    let err = http_download::run(shared(), j, segs, Arc::new(Progress::default()), CancellationToken::new()).await.unwrap_err();
    assert!(format!("{err:#}").contains("changed since"), "unexpected error: {err:#}");
    let _ = std::fs::remove_dir_all(part.parent().unwrap());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn same_size_etag_change_with_unstarted_segment_is_caught() {
    let size = 512 * 1024usize;
    let half = size / 2;
    let v1 = data_bytes(size, 5);
    let v2 = Arc::new(data_bytes(size, 6));
    let port = serve_raw(Arc::new(move |req: &Req| {
        let headers = vec!["ETag: \"v2\"".into(), "Accept-Ranges: bytes".into()];
        let stale = req.if_range.as_deref() != Some("\"v2\"");
        match req.range {
            Some((a, b)) if !stale && a < size => {
                let b = b.unwrap_or(size - 1).min(size - 1);
                let mut h = headers;
                h.push(format!("Content-Range: bytes {a}-{b}/{size}"));
                ("206 Partial Content".into(), h, v2[a..=b].to_vec(), None)
            }
            _ => ("200 OK".into(), headers, v2.to_vec(), None),
        }
    }))
    .await;

    let part = temp_part("unstarted-etag", port);
    let mut partial = vec![0u8; size];
    partial[..256].copy_from_slice(&v1[..256]);
    std::fs::write(&part, &partial).unwrap();
    let segs: SegTable = Arc::new(Mutex::new(vec![
        Segment { start: 0, pos: 256, end: half as u64, active: false, on_disk: None, reserved: 256 },
        Segment::new(half as u64, size as u64),
    ]));
    // Only Segment 1 is fetched cleanly by giving Segment 0 finished-before-end? Wait:
    // keep Segment 0 unfinished so we explicitly exercise an unstarted Segment at `start = half` too;
    // whichever hits `"v2"` first (Segment 0 with back=64 OR Segment 1 with seg0_done=256) catches FileChanged!
    let j = make_job(&format!("http://127.0.0.1:{port}/etag.bin"), size, &part, 2, FileCheck::new(Some("\"v1\"".into()), None));
    let err = http_download::run(shared(), j, segs, Arc::new(Progress::default()), CancellationToken::new()).await.unwrap_err();
    assert!(format!("{err:#}").contains("changed since"), "unexpected error: {err:#}");
    let _ = std::fs::remove_dir_all(part.parent().unwrap());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_writes_and_dynamic_splits_preserve_integrity_without_holding_lock() {
    let total = 3 * 1024 * 1024 + 313usize;
    let payload = Arc::new(data_bytes(total, 7));
    let p_clone = payload.clone();
    let port = serve_raw(Arc::new(move |req: &Req| {
        let (a, b) = req.range.map(|(a, b)| (a, b.unwrap_or(total - 1).min(total - 1))).unwrap_or((0, total - 1));
        ("206 Partial Content".into(), vec![format!("Content-Range: bytes {a}-{b}/{total}")], p_clone[a..=b].to_vec(), None)
    }))
    .await;

    let part = temp_part("concurrent-split", port);
    let segs: SegTable = Arc::new(Mutex::new(Vec::new()));
    let prog = Arc::new(Progress::default());
    let j = make_job(&format!("http://127.0.0.1:{port}/big.bin"), total, &part, 16, FileCheck::default());

    let cancel = CancellationToken::new();
    let (c2, p2) = (cancel.clone(), prog.clone());
    tokio::spawn(async move {
        while p2.bytes.load(Ordering::Relaxed) < total as u64 / 3 {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        c2.cancel();
    });
    assert!(http_download::run(shared(), j.clone(), segs.clone(), prog.clone(), cancel).await.is_err());

    http_download::run(shared(), j, segs.clone(), prog.clone(), CancellationToken::new()).await.unwrap();
    assert_eq!(prog.bytes.load(Ordering::Relaxed), total as u64);
    assert_eq!(std::fs::read(&part).unwrap(), *payload);
    let _ = std::fs::remove_dir_all(part.parent().unwrap());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn expired_link_on_resume_preserves_partial_download_issue_70() {
    #[derive(Clone, Copy)]
    enum Mode {
        Real,
        ExpiredHtml,
        ExpiredJson,
    }
    let size = 1024 * 1024usize;
    let payload = Arc::new(data_bytes(size, 8));
    let mode = Arc::new(Mutex::new(Mode::Real));
    let (d, m) = (payload.clone(), mode.clone());
    let port = serve_raw(Arc::new(move |req: &Req| {
        let cur = *m.lock().unwrap();
        match cur {
            Mode::Real => {
                let (a, b) = req.range.map(|(a, b)| (a, b.unwrap_or(size - 1).min(size - 1))).unwrap_or((0, size - 1));
                (
                    "206 Partial Content".into(),
                    vec![format!("Content-Range: bytes {a}-{b}/{size}"), "Accept-Ranges: bytes".into(), "ETag: \"iso1\"".into()],
                    d[a..=b].to_vec(),
                    None,
                )
            }
            Mode::ExpiredHtml => (
                "200 OK".into(),
                vec!["Content-Type: text/html; charset=utf-8".into()],
                b"<html><body>Link expired, please re-open download page</body></html>".to_vec(),
                None,
            ),
            Mode::ExpiredJson => (
                "200 OK".into(),
                vec!["Content-Type: application/json".into()],
                br#"{"error":"link_expired","code":410}"#.to_vec(),
                None,
            ),
        }
    }))
    .await;

    let root = std::env::temp_dir().join(format!("ezoo-int-issue70-{}-{port}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let mgr = Manager::new(tokio::runtime::Handle::current(), root.join("app")).unwrap();
    let id = mgr.add(NewDownload {
        url: format!("http://127.0.0.1:{port}/ubuntu.iso"),
        save_dir: Some(root.join("out")),
        file_name: Some("ubuntu.iso".into()),
        connections: Some(2),
        start: true,
        ..Default::default()
    });
    for _ in 0..400 {
        if mgr.get(id).map(|v| v.downloaded >= 400 * 1024).unwrap_or(false) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    mgr.pause(id);
    let before_bytes = wait_paused(&mgr, id).await.downloaded;
    assert!(before_bytes >= 400 * 1024);

    // Subcase A: expired link returns 200 text/html page -> must NOT complete or wipe .sgpart
    *mode.lock().unwrap() = Mode::ExpiredHtml;
    mgr.start(id);
    let v_html = wait_mgr(&mgr, id).await;
    assert_eq!(v_html.status, Status::Failed, "must fail, never mark Completed with KB HTML");
    assert_eq!(v_html.total_size, Some(size as u64));
    assert_eq!(v_html.downloaded, before_bytes);

    // Subcase B: expired link returns 200 application/json small body -> must NOT complete or wipe .sgpart
    *mode.lock().unwrap() = Mode::ExpiredJson;
    mgr.start(id);
    let v_json = wait_mgr(&mgr, id).await;
    assert_eq!(v_json.status, Status::Failed, "must fail, never mark Completed with JSON error");
    assert_eq!(v_json.total_size, Some(size as u64));
    assert_eq!(v_json.downloaded, before_bytes);

    // Recovery: switch server back to real file and resume cleanly from kept .sgpart
    *mode.lock().unwrap() = Mode::Real;
    mgr.start(id);
    let done = wait_mgr(&mgr, id).await;
    assert_eq!(done.status, Status::Completed, "{:?}", done.error);
    assert_eq!(std::fs::read(&done.save_path).unwrap(), *payload);
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn expired_link_on_resume_preserves_unknown_size_partial_download_issue_70() {
    #[derive(Clone, Copy)]
    enum Mode {
        RealStream,
        ExpiredJson,
    }
    let size = 512 * 1024usize;
    let payload = Arc::new(data_bytes(size, 9));
    let mode = Arc::new(Mutex::new(Mode::RealStream));

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (d, m) = (payload.clone(), mode.clone());
    tokio::spawn(async move {
        while let Ok((sock, _)) = listener.accept().await {
            let (d, m) = (d.clone(), m.clone());
            tokio::spawn(async move {
                let (r, mut w) = sock.into_split();
                let mut r = BufReader::new(r);
                loop {
                    let mut line = String::new();
                    if r.read_line(&mut line).await.unwrap_or(0) == 0 || line.trim().is_empty() {
                        break;
                    }
                }
                let cur = *m.lock().unwrap();
                match cur {
                    Mode::RealStream => {
                        let head = "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nConnection: close\r\n\r\n";
                        if w.write_all(head.as_bytes()).await.is_err() {
                            return;
                        }
                        for chunk in d.chunks(8192) {
                            if w.write_all(chunk).await.is_err() {
                                return;
                            }
                            tokio::time::sleep(Duration::from_millis(5)).await;
                        }
                    }
                    Mode::ExpiredJson => {
                        let body = br#"{"error":"link_expired","code":410}"#;
                        let head = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = w.write_all(head.as_bytes()).await;
                        let _ = w.write_all(body).await;
                    }
                }
            });
        }
    });

    let root = std::env::temp_dir().join(format!("ezoo-int-issue70-nosize-{}-{port}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let mgr = Manager::new(tokio::runtime::Handle::current(), root.join("app")).unwrap();
    let id = mgr.add(NewDownload {
        url: format!("http://127.0.0.1:{port}/stream.bin"),
        save_dir: Some(root.join("out")),
        file_name: Some("stream.bin".into()),
        connections: Some(1),
        start: true,
        ..Default::default()
    });
    for _ in 0..400 {
        if mgr.get(id).map(|v| v.downloaded >= 128 * 1024).unwrap_or(false) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    mgr.pause(id);
    let paused = wait_paused(&mgr, id).await;
    let before_bytes = paused.downloaded;
    assert!(before_bytes >= 128 * 1024, "expected >=128 KiB downloaded before pause, got {before_bytes}");
    assert_eq!(paused.total_size, None, "test requires unknown initial total_size");

    // Expired link returning small JSON error must NOT wipe partial state or mark Completed
    *mode.lock().unwrap() = Mode::ExpiredJson;
    mgr.start(id);
    let v_json = wait_mgr(&mgr, id).await;
    assert_eq!(v_json.status, Status::Failed, "must fail, never mark Completed with JSON error");
    assert_eq!(v_json.total_size, None);
    assert_eq!(v_json.downloaded, before_bytes);

    // Server returns real unknown-size stream -> restart completes with exact bytes
    *mode.lock().unwrap() = Mode::RealStream;
    mgr.start(id);
    let done = wait_mgr(&mgr, id).await;
    assert_eq!(done.status, Status::Completed, "{:?}", done.error);
    assert_eq!(std::fs::read(&done.save_path).unwrap(), *payload);
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn etag_change_and_multinode_anchor_check_when_seg0_unstarted() {
    let size = 512 * 1024usize;
    let half = size / 2;
    let v1 = Arc::new(data_bytes(size, 11));
    let v2 = Arc::new(data_bytes(size, 12));
    let same_content = Arc::new(AtomicBool::new(false));

    let (d1, d2, sc) = (v1.clone(), v2.clone(), same_content.clone());
    let port = serve_raw(Arc::new(move |req: &Req| {
        let same = sc.load(Ordering::SeqCst);
        let body = if same { &d1 } else { &d2 };
        let etag = if same { "\"node1\"" } else { "\"v2\"" };
        let headers = vec![format!("ETag: {etag}"), "Accept-Ranges: bytes".into()];
        let stale = req.if_range.as_deref().is_some_and(|ir| ir != etag);
        match req.range {
            Some((a, b)) if !stale && a < size => {
                let b = b.unwrap_or(size - 1).min(size - 1);
                let mut h = headers;
                h.push(format!("Content-Range: bytes {a}-{b}/{size}"));
                ("206 Partial Content".into(), h, body[a..=b].to_vec(), None)
            }
            _ => ("200 OK".into(), headers, body.to_vec(), None),
        }
    }))
    .await;

    // 1) Segment 0 is completely unstarted (`pos == 0`), Segment 1 already wrote 256 bytes of v1,
    //    and the server now serves v2 at the same size with a new ETag -> must fail with FileChanged.
    let part_changed = temp_part("seg0-unstarted-changed", port);
    let mut disk_v1 = vec![0u8; size];
    disk_v1[half..half + 256].copy_from_slice(&v1[half..half + 256]);
    std::fs::write(&part_changed, &disk_v1).unwrap();
    let segs_changed: SegTable = Arc::new(Mutex::new(vec![
        Segment::new(0, half as u64),
        Segment { start: half as u64, pos: (half + 256) as u64, end: size as u64, active: false, on_disk: None, reserved: (half + 256) as u64 },
    ]));
    let j_changed = make_job(&format!("http://127.0.0.1:{port}/changed.bin"), size, &part_changed, 1, FileCheck::new(Some("\"v1\"".into()), None));
    let err = http_download::run(shared(), j_changed, segs_changed, Arc::new(Progress::default()), CancellationToken::new()).await.unwrap_err();
    assert!(format!("{err:#}").contains("changed since"), "unexpected error: {err:#}");
    let _ = std::fs::remove_dir_all(part_changed.parent().unwrap());

    // 2) Same layout (`seg0_done == 0`, Segment 1 wrote 256 bytes of v1), but server serves
    //    identical bytes under a different node ETag -> anchor check verifies disk vs remote and completes.
    same_content.store(true, Ordering::SeqCst);
    let part_same = temp_part("seg0-unstarted-same", port);
    std::fs::write(&part_same, &disk_v1).unwrap();
    let segs_same: SegTable = Arc::new(Mutex::new(vec![
        Segment::new(0, half as u64),
        Segment { start: half as u64, pos: (half + 256) as u64, end: size as u64, active: false, on_disk: None, reserved: (half + 256) as u64 },
    ]));
    let j_same = make_job(&format!("http://127.0.0.1:{port}/same.bin"), size, &part_same, 1, FileCheck::new(Some("\"node0\"".into()), None));
    http_download::run(shared(), j_same, segs_same, Arc::new(Progress::default()), CancellationToken::new()).await.unwrap();
    assert_eq!(std::fs::read(&part_same).unwrap(), *v1);
    let _ = std::fs::remove_dir_all(part_same.parent().unwrap());
}
