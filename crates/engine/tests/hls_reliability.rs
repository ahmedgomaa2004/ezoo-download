//! Regression tests for HLS reliability (#39, #40, #41, #42, #69 Part 3):
//! - Saved-segment identity validation on resume
//! - Multiple EXT-X-MAP & strict Content-Range / 200 fallback for byte ranges
//! - Streaming resource limits (playlist, key, init map, media segment)
//! - Header/body timeouts and cancellation during every fetch phase
//! - Streaming AES-128 decryption & redirect-relative URL resolution

use cbc::cipher::{block_padding::Pkcs7, BlockEncryptMut, KeyIvInit};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use swiftget_engine::hls::{self, HlsJob, HlsLimits};
use swiftget_engine::http::{build_client_with, Progress, ProxyConfig, Shared};
use swiftget_engine::limiter::SpeedLimiter;
use swiftget_engine::RequestHeaders;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone, Default)]
struct HlsReq {
    path: String,
    range: Option<(usize, Option<usize>)>,
    referer: Option<String>,
    cookie: Option<String>,
}

enum HlsResp {
    Static {
        status: String,
        headers: Vec<String>,
        body: Vec<u8>,
        chunk_size: Option<usize>,
        delay_before_head: Duration,
        stall_after: Option<usize>,
    },
    HangHead,
}

impl HlsResp {
    fn ok(body: Vec<u8>) -> Self {
        Self::Static {
            status: "200 OK".into(),
            headers: vec![],
            body,
            chunk_size: None,
            delay_before_head: Duration::ZERO,
            stall_after: None,
        }
    }
    fn with_headers(mut self, extra: Vec<String>) -> Self {
        if let Self::Static { headers, .. } = &mut self {
            headers.extend(extra);
        }
        self
    }
}

async fn serve_hls(handler: Arc<dyn Fn(&HlsReq) -> HlsResp + Send + Sync>) -> u16 {
    serve_hls_on("127.0.0.1", handler).await
}

async fn serve_hls_on(ip: &str, handler: Arc<dyn Fn(&HlsReq) -> HlsResp + Send + Sync>) -> u16 {
    let listener = TcpListener::bind(format!("{ip}:0")).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((sock, _)) = listener.accept().await {
            let handler = handler.clone();
            tokio::spawn(async move {
                let (r, mut w) = sock.into_split();
                let mut r = BufReader::new(r);
                let mut req = HlsReq::default();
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
                    if let Some(v) = line.trim_end().to_ascii_lowercase().strip_prefix("range: bytes=") {
                        if let Some((a, b)) = v.split_once('-') {
                            req.range = a.parse().ok().map(|a| (a, b.parse().ok()));
                        }
                    } else if let Some((k, v)) = line.trim_end().split_once(':') {
                        if k.eq_ignore_ascii_case("referer") {
                            req.referer = Some(v.trim().to_string());
                        } else if k.eq_ignore_ascii_case("cookie") {
                            req.cookie = Some(v.trim().to_string());
                        }
                    }
                }
                match handler(&req) {
                    HlsResp::HangHead => {
                        tokio::time::sleep(Duration::from_secs(60)).await;
                    }
                    HlsResp::Static {
                        status,
                        headers,
                        body,
                        chunk_size,
                        delay_before_head,
                        stall_after,
                    } => {
                        if !delay_before_head.is_zero() {
                            tokio::time::sleep(delay_before_head).await;
                        }
                        let mut has_cl = headers.iter().any(|h| h.to_ascii_lowercase().starts_with("content-length:"));
                        let use_chunked = chunk_size.is_some() && !has_cl;
                        let mut head = format!("HTTP/1.1 {status}\r\nConnection: close\r\n");
                        for h in &headers {
                            head.push_str(h);
                            head.push_str("\r\n");
                        }
                        if !has_cl && !use_chunked {
                            head.push_str(&format!("Content-Length: {}\r\n", body.len()));
                            has_cl = true;
                        }
                        if use_chunked {
                            head.push_str("Transfer-Encoding: chunked\r\n");
                        }
                        let _ = has_cl;
                        head.push_str("\r\n");
                        if w.write_all(head.as_bytes()).await.is_err() {
                            return;
                        }
                        let step = chunk_size.unwrap_or_else(|| body.len().max(1));
                        let mut sent = 0usize;
                        for chunk in body.chunks(step) {
                            if use_chunked {
                                let frame = format!("{:x}\r\n", chunk.len());
                                if w.write_all(frame.as_bytes()).await.is_err()
                                    || w.write_all(chunk).await.is_err()
                                    || w.write_all(b"\r\n").await.is_err()
                                {
                                    return;
                                }
                            } else if w.write_all(chunk).await.is_err() {
                                return;
                            }
                            sent += chunk.len();
                            if stall_after.is_some_and(|n| sent >= n) {
                                tokio::time::sleep(Duration::from_secs(60)).await;
                                return;
                            }
                            tokio::time::sleep(Duration::from_millis(1)).await;
                        }
                        if use_chunked {
                            let _ = w.write_all(b"0\r\n\r\n").await;
                        }
                    }
                }
            });
        }
    });
    port
}

fn shared() -> Arc<Shared> {
    Arc::new(Shared::new(build_client_with(&ProxyConfig::default()).unwrap(), SpeedLimiter::new(0)))
}

fn job(url: &str, dir: &std::path::Path) -> HlsJob {
    HlsJob {
        url: url.to_string(),
        headers: RequestHeaders::default(),
        user_agent: "test".into(),
        output: dir.join("out.mp4"),
        temp_dir: dir.join("parts"),
        connections: 3,
        retries: 0,
        limiter: Arc::new(SpeedLimiter::new(0)),
        clip: None,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn hls_resume_reuses_verified_segments_and_invalidates_changed_or_unverified() {
    #[derive(Clone, Copy)]
    enum PlaylistState {
        V1,
        V2ChangedUrl,
        V2Reordered,
    }
    let state = Arc::new(Mutex::new(PlaylistState::V1));
    let fail_seg1 = Arc::new(Mutex::new(true));
    let seg_hits: Arc<Mutex<HashMap<String, u32>>> = Arc::new(Mutex::new(HashMap::new()));

    let (st, fs1, hits) = (state.clone(), fail_seg1.clone(), seg_hits.clone());
    let port = serve_hls(Arc::new(move |req: &HlsReq| {
        let cur = *st.lock().unwrap();
        match req.path.as_str() {
            "/list.m3u8" => {
                let body = match cur {
                    PlaylistState::V1 => "#EXTM3U\n#EXTINF:4,\n/s0_v1.ts\n#EXTINF:4,\n/s1_v1.ts\n#EXT-X-ENDLIST\n",
                    PlaylistState::V2ChangedUrl => "#EXTM3U\n#EXTINF:4,\n/s0_v1.ts\n#EXTINF:4,\n/s1_v2.ts\n#EXT-X-ENDLIST\n",
                    PlaylistState::V2Reordered => "#EXTM3U\n#EXTINF:4,\n/s1_v2.ts\n#EXTINF:4,\n/s0_v1.ts\n#EXT-X-ENDLIST\n",
                };
                HlsResp::ok(body.as_bytes().to_vec())
            }
            p if p.starts_with("/s") => {
                *hits.lock().unwrap().entry(p.to_string()).or_default() += 1;
                if p == "/s1_v1.ts" && *fs1.lock().unwrap() {
                    return HlsResp::Static {
                        status: "500 Internal Server Error".into(),
                        headers: vec![],
                        body: vec![],
                        chunk_size: None,
                        delay_before_head: Duration::ZERO,
                        stall_after: None,
                    };
                }
                HlsResp::ok(format!("DATA:{p}|").into_bytes())
            }
            _ => HlsResp::Static {
                status: "404 Not Found".into(),
                headers: vec![],
                body: vec![],
                chunk_size: None,
                delay_before_head: Duration::ZERO,
                stall_after: None,
            },
        }
    }))
    .await;

    let dir = std::env::temp_dir().join(format!("ezoo-hls-resume-{}-{port}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let mut j = job(&format!("http://127.0.0.1:{port}/list.m3u8"), &dir);
    j.connections = 1; // deterministic order: segment 0 completes before segment 1 fails

    // Run 1: s0_v1 succeeds (writes 000000.part + .meta), s1_v1 fails -> resume state left on disk
    assert!(hls::run(shared(), j.clone(), Arc::new(Progress::default()), CancellationToken::new()).await.is_err());
    assert_eq!(seg_hits.lock().unwrap().get("/s0_v1.ts").copied(), Some(1));
    assert!(dir.join("parts/000000.part").exists());
    assert!(dir.join("parts/000000.meta").exists());

    // Run 2 (same playlist, s1 fixed): s0_v1 MUST be reused without re-fetching!
    *fail_seg1.lock().unwrap() = false;
    let out_reuse = dir.join("out_reuse.mp4");
    let mut j2 = HlsJob { output: out_reuse.clone(), ..j.clone() };
    j2.temp_dir = dir.join("parts_keep");
    // Copy parts dir to keep original for subsequent subtests too
    std::fs::create_dir_all(&j2.temp_dir).unwrap();
    std::fs::copy(dir.join("parts/000000.part"), j2.temp_dir.join("000000.part")).unwrap();
    std::fs::copy(dir.join("parts/000000.meta"), j2.temp_dir.join("000000.meta")).unwrap();
    hls::run(shared(), j2, Arc::new(Progress::default()), CancellationToken::new()).await.unwrap();
    assert_eq!(seg_hits.lock().unwrap().get("/s0_v1.ts").copied(), Some(1), "unchanged verified segment must be reused");
    assert_eq!(std::fs::read(&out_reuse).unwrap(), b"DATA:/s0_v1.ts|DATA:/s1_v1.ts|");

    // Run 3: remove .meta from 000000.part -> orphan .part without .meta MUST NOT be trusted/reused!
    std::fs::remove_file(dir.join("parts/000000.meta")).unwrap();
    hls::run(shared(), HlsJob { output: dir.join("out_nometa.mp4"), ..j.clone() }, Arc::new(Progress::default()), CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(seg_hits.lock().unwrap().get("/s0_v1.ts").copied(), Some(2), "orphan .part without .meta must redownload");

    // Run 4: plant stale segment from V1 and switch playlist to V2ChangedUrl (index 1 url changed) & V2Reordered
    *state.lock().unwrap() = PlaylistState::V1;
    *fail_seg1.lock().unwrap() = true;
    assert!(hls::run(shared(), j.clone(), Arc::new(Progress::default()), CancellationToken::new()).await.is_err());
    // Also place fake stale 000001.part with old s1_v1 content & wrong/missing meta
    std::fs::write(dir.join("parts/000001.part"), b"STALE").unwrap();
    *state.lock().unwrap() = PlaylistState::V2ChangedUrl;
    let out_v2 = dir.join("out_v2.mp4");
    hls::run(shared(), HlsJob { output: out_v2.clone(), ..j.clone() }, Arc::new(Progress::default()), CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(std::fs::read(&out_v2).unwrap(), b"DATA:/s0_v1.ts|DATA:/s1_v2.ts|");

    // Reordered playlist: pre-seed 000000/000001 from V2ChangedUrl and reorder -> neither index matches!
    std::fs::create_dir_all(dir.join("parts")).unwrap();
    std::fs::write(dir.join("parts/000000.part"), b"STALE0").unwrap();
    std::fs::write(dir.join("parts/000001.part"), b"STALE1").unwrap();
    *state.lock().unwrap() = PlaylistState::V2Reordered;
    let out_reord = dir.join("out_reord.mp4");
    hls::run(shared(), HlsJob { output: out_reord.clone(), ..j }, Arc::new(Progress::default()), CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(std::fs::read(&out_reord).unwrap(), b"DATA:/s1_v2.ts|DATA:/s0_v1.ts|");

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn hls_multiple_ext_x_map_and_clip_selects_matching_map() {
    let init_blob = b"INIT1_AAAINIT2_BBBBBB".to_vec(); // [0..9) = INIT1_AAA, [9..21) = INIT2_BBBBBB
    let ib = init_blob.clone();
    let port = serve_hls(Arc::new(move |req: &HlsReq| match req.path.as_str() {
        "/list.m3u8" => HlsResp::ok(
            concat!(
                "#EXTM3U\n",
                "#EXT-X-MAP:URI=\"/inits.mp4\",BYTERANGE=\"9@0\"\n",
                "#EXTINF:4.0,\n/s0.m4s\n",
                "#EXTINF:4.0,\n/s1.m4s\n",
                "#EXT-X-MAP:URI=\"/inits.mp4\",BYTERANGE=\"12@9\"\n",
                "#EXTINF:4.0,\n/s2.m4s\n",
                "#EXT-X-ENDLIST\n"
            )
            .as_bytes()
            .to_vec(),
        ),
        "/inits.mp4" => {
            let (a, b) = req.range.map(|(a, b)| (a, b.unwrap_or(ib.len() - 1))).unwrap();
            HlsResp::Static {
                status: "206 Partial Content".into(),
                headers: vec![format!("Content-Range: bytes {a}-{b}/{}", ib.len())],
                body: ib[a..=b].to_vec(),
                chunk_size: None,
                delay_before_head: Duration::ZERO,
                stall_after: None,
            }
        }
        "/s0.m4s" => HlsResp::ok(b"[S0]".to_vec()),
        "/s1.m4s" => HlsResp::ok(b"[S1]".to_vec()),
        "/s2.m4s" => HlsResp::ok(b"[S2]".to_vec()),
        _ => HlsResp::Static {
            status: "404 Not Found".into(),
            headers: vec![],
            body: vec![],
            chunk_size: None,
            delay_before_head: Duration::ZERO,
            stall_after: None,
        },
    }))
    .await;

    let dir = std::env::temp_dir().join(format!("ezoo-hls-multimap-{}-{port}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    // Full download: emits init1 once before s0+s1, then init2 before s2
    let full = job(&format!("http://127.0.0.1:{port}/list.m3u8"), &dir);
    hls::run(shared(), full.clone(), Arc::new(Progress::default()), CancellationToken::new()).await.unwrap();
    assert_eq!(std::fs::read(&full.output).unwrap(), b"INIT1_AAA[S0][S1]INIT2_BBBBBB[S2]");

    // Clip touching only s2 (8.5s .. 11.5s): emits ONLY init2 + s2
    let mut clipped = job(&format!("http://127.0.0.1:{port}/list.m3u8"), &dir);
    clipped.output = dir.join("clip.mp4");
    clipped.clip = Some((8.5, 11.5));
    hls::run(shared(), clipped.clone(), Arc::new(Progress::default()), CancellationToken::new()).await.unwrap();
    assert_eq!(std::fs::read(&clipped.output).unwrap(), b"INIT2_BBBBBB[S2]");

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hls_byte_range_strict_content_range_and_200_fallback() {
    let media = b"0123456789ABCDEF".to_vec();
    let m1 = media.clone();
    let port = serve_hls(Arc::new(move |req: &HlsReq| match req.path.as_str() {
        "/missing-cr.m3u8" => HlsResp::ok(b"#EXTM3U\n#EXTINF:4,\n#EXT-X-BYTERANGE:4@2\n/missing-cr.bin\n#EXT-X-ENDLIST\n".to_vec()),
        "/missing-cr.bin" => HlsResp::Static {
            status: "206 Partial Content".into(),
            headers: vec![],
            body: m1[2..6].to_vec(),
            chunk_size: None,
            delay_before_head: Duration::ZERO,
            stall_after: None,
        },
        "/wrong-start.m3u8" => HlsResp::ok(b"#EXTM3U\n#EXTINF:4,\n#EXT-X-BYTERANGE:4@2\n/wrong-start.bin\n#EXT-X-ENDLIST\n".to_vec()),
        "/wrong-start.bin" => HlsResp::Static {
            status: "206 Partial Content".into(),
            headers: vec![format!("Content-Range: bytes 0-3/{}", m1.len())],
            body: m1[0..4].to_vec(),
            chunk_size: None,
            delay_before_head: Duration::ZERO,
            stall_after: None,
        },
        "/wrong-end.m3u8" => HlsResp::ok(b"#EXTM3U\n#EXTINF:4,\n#EXT-X-BYTERANGE:4@2\n/wrong-end.bin\n#EXT-X-ENDLIST\n".to_vec()),
        "/wrong-end.bin" => HlsResp::Static {
            status: "206 Partial Content".into(),
            headers: vec![format!("Content-Range: bytes 2-4/{}", m1.len())],
            body: m1[2..5].to_vec(),
            chunk_size: None,
            delay_before_head: Duration::ZERO,
            stall_after: None,
        },
        "/200-ok.m3u8" => HlsResp::ok(b"#EXTM3U\n#EXTINF:4,\n#EXT-X-BYTERANGE:5@4\n/full200.bin\n#EXT-X-ENDLIST\n".to_vec()),
        "/full200.bin" => HlsResp::Static {
            status: "200 OK".into(),
            headers: vec![],
            body: m1.clone(),
            chunk_size: Some(3),
            delay_before_head: Duration::ZERO,
            stall_after: None,
        },
        "/200-short.m3u8" => HlsResp::ok(b"#EXTM3U\n#EXTINF:4,\n#EXT-X-BYTERANGE:5@4\n/short200.bin\n#EXT-X-ENDLIST\n".to_vec()),
        "/short200.bin" => HlsResp::ok(m1[..6].to_vec()),
        _ => HlsResp::ok(vec![]),
    }))
    .await;

    let dir = std::env::temp_dir().join(format!("ezoo-hls-br-{}-{port}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    for bad in ["/missing-cr.m3u8", "/wrong-start.m3u8", "/wrong-end.m3u8", "/200-short.m3u8"] {
        let j = job(&format!("http://127.0.0.1:{port}{bad}"), &dir);
        assert!(hls::run(shared(), j, Arc::new(Progress::default()), CancellationToken::new()).await.is_err(), "{bad} must fail");
    }

    // Bounded 200 OK fallback slices exact byte range [4..9) = "45678"
    let ok_job = job(&format!("http://127.0.0.1:{port}/200-ok.m3u8"), &dir);
    hls::run(shared(), ok_job.clone(), Arc::new(Progress::default()), CancellationToken::new()).await.unwrap();
    assert_eq!(std::fs::read(&ok_job.output).unwrap(), b"45678");

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hls_enforces_streaming_size_limits_for_playlist_key_init_and_segment() {
    let port = serve_hls(Arc::new(move |req: &HlsReq| match req.path.as_str() {
        "/big-list.m3u8" => HlsResp::Static {
            status: "200 OK".into(),
            headers: vec![],
            body: format!("#EXTM3U\n#EXT-X-TARGETDURATION:4\n{}\n#EXT-X-ENDLIST\n", "#".repeat(2000)).into_bytes(),
            chunk_size: Some(256), // chunked without Content-Length!
            delay_before_head: Duration::ZERO,
            stall_after: None,
        },
        "/bad-key.m3u8" => HlsResp::ok(b"#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=\"/k\"\n#EXTINF:4,\n/s\n#EXT-X-ENDLIST\n".to_vec()),
        "/k" => HlsResp::ok(vec![0u8; 32]), // valid-sized key limit is >16, must still reject !=16 AND oversized key
        "/big-key.m3u8" => HlsResp::ok(b"#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=\"/kb\"\n#EXTINF:4,\n/s\n#EXT-X-ENDLIST\n".to_vec()),
        "/kb" => HlsResp::Static {
            status: "200 OK".into(),
            headers: vec![],
            body: vec![1u8; 4096],
            chunk_size: Some(512),
            delay_before_head: Duration::ZERO,
            stall_after: None,
        },
        "/big-init.m3u8" => HlsResp::ok(b"#EXTM3U\n#EXT-X-MAP:URI=\"/init\"\n#EXTINF:4,\n/s\n#EXT-X-ENDLIST\n".to_vec()),
        "/init" => HlsResp::Static {
            status: "200 OK".into(),
            headers: vec![],
            body: vec![2u8; 4096],
            chunk_size: Some(512),
            delay_before_head: Duration::ZERO,
            stall_after: None,
        },
        "/big-seg.m3u8" => HlsResp::ok(b"#EXTM3U\n#EXTINF:4,\n/seg\n#EXT-X-ENDLIST\n".to_vec()),
        "/seg" => HlsResp::Static {
            status: "200 OK".into(),
            headers: vec![],
            body: vec![3u8; 4096],
            chunk_size: Some(256), // streamed chunked without Content-Length
            delay_before_head: Duration::ZERO,
            stall_after: None,
        },
        _ => HlsResp::ok(b"ok".to_vec()),
    }))
    .await;

    let limits = HlsLimits {
        headers_timeout: Duration::from_secs(2),
        stall_timeout: Duration::from_secs(2),
        max_playlist_bytes: 512,
        max_key_bytes: 1024,
        max_init_bytes: 1024,
        max_segment_bytes: 1024,
    };

    let dir = std::env::temp_dir().join(format!("ezoo-hls-limits-{}-{port}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    for path in ["/big-list.m3u8", "/bad-key.m3u8", "/big-key.m3u8", "/big-init.m3u8", "/big-seg.m3u8"] {
        let j = job(&format!("http://127.0.0.1:{port}{path}"), &dir);
        assert!(
            hls::run_with_limits(shared(), j.clone(), Arc::new(Progress::default()), CancellationToken::new(), limits)
                .await
                .is_err(),
            "{path} must fail limit/key check"
        );
        assert!(!dir.join("parts/000000.tmp").exists(), "temp file must be cleaned on failure for {path}");
        assert!(!dir.join("parts/000000.part").exists(), "oversized part must not exist for {path}");
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hls_timeouts_and_cancellation_during_playlist_key_init_and_segment() {
    let port = serve_hls(Arc::new(move |req: &HlsReq| match req.path.as_str() {
        "/hang-head.m3u8" => HlsResp::HangHead,
        "/stall-body.m3u8" => HlsResp::Static {
            status: "200 OK".into(),
            headers: vec!["Content-Length: 200".into()],
            body: b"#EXTM3U\n".to_vec(),
            chunk_size: Some(8),
            delay_before_head: Duration::ZERO,
            stall_after: Some(8),
        },
        "/cancel-key.m3u8" => HlsResp::ok(b"#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=\"/hang\"\n#EXTINF:4,\n/s\n#EXT-X-ENDLIST\n".to_vec()),
        "/cancel-init.m3u8" => HlsResp::ok(b"#EXTM3U\n#EXT-X-MAP:URI=\"/hang\"\n#EXTINF:4,\n/s\n#EXT-X-ENDLIST\n".to_vec()),
        "/cancel-retry.m3u8" => HlsResp::ok(b"#EXTM3U\n#EXTINF:4,\n/fail\n#EXT-X-ENDLIST\n".to_vec()),
        "/hang" => HlsResp::HangHead,
        "/fail" => HlsResp::Static {
            status: "503 Service Unavailable".into(),
            headers: vec![],
            body: vec![],
            chunk_size: None,
            delay_before_head: Duration::ZERO,
            stall_after: None,
        },
        _ => HlsResp::ok(vec![]),
    }))
    .await;

    let fast_limits = HlsLimits {
        headers_timeout: Duration::from_millis(200),
        stall_timeout: Duration::from_millis(200),
        ..HlsLimits::default()
    };

    let dir = std::env::temp_dir().join(format!("ezoo-hls-to-cancel-{}-{port}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    // Header timeout & body stall timeout complete quickly (~200ms) instead of hanging
    for path in ["/hang-head.m3u8", "/stall-body.m3u8"] {
        let j = job(&format!("http://127.0.0.1:{port}{path}"), &dir);
        let r = tokio::time::timeout(
            Duration::from_secs(3),
            hls::run_with_limits(shared(), j, Arc::new(Progress::default()), CancellationToken::new(), fast_limits),
        )
        .await
        .expect("timeout did not fire in time");
        assert!(r.is_err());
    }

    // Cancellation during playlist, key, init map, and worker retry backoff
    for (path, retries) in [
        ("/hang-head.m3u8", 0u32),
        ("/cancel-key.m3u8", 0u32),
        ("/cancel-init.m3u8", 0u32),
        ("/cancel-retry.m3u8", 5u32),
    ] {
        let cancel = CancellationToken::new();
        let c2 = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(80)).await;
            c2.cancel();
        });
        let mut j = job(&format!("http://127.0.0.1:{port}{path}"), &dir);
        j.retries = retries;
        let err = tokio::time::timeout(Duration::from_secs(3), hls::run(shared(), j, Arc::new(Progress::default()), cancel))
            .await
            .expect("cancellation hung")
            .unwrap_err();
        assert!(err.is::<swiftget_engine::http_download::Cancelled>(), "expected Cancelled for {path}, got {err:#}");
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn hls_streaming_aes128_decrypt_and_redirect_resolution() {
    let key: [u8; 16] = [0x10; 16];
    let iv_explicit: [u8; 16] = [0x22; 16];
    let plain0: Vec<u8> = (0..500usize).map(|i| (i * 17 % 251) as u8).collect();
    let plain1: Vec<u8> = (0..777usize).map(|i| (i * 31 % 241) as u8).collect();
    let init_bytes = b"MP4INIT".to_vec();

    let enc = |plain: &[u8], iv: &[u8; 16]| {
        let mut ct = plain.to_vec();
        let pad_len = ((plain.len() / 16) + 1) * 16;
        ct.resize(pad_len, 0);
        cbc::Encryptor::<aes::Aes128>::new_from_slices(&key, iv)
            .unwrap()
            .encrypt_padded_mut::<Pkcs7>(&mut ct, plain.len())
            .unwrap();
        ct
    };

    // Seq defaults to 5 -> implicit IV for seg1 is 5u128.to_be_bytes()
    let ct0 = enc(&plain0, &iv_explicit);
    let ct1 = enc(&plain1, &5u128.to_be_bytes());
    let init_c = init_bytes.clone();

    let port_holder = Arc::new(AtomicU32::new(0));
    let ph = port_holder.clone();
    let port = serve_hls(Arc::new(move |req: &HlsReq| {
        let port = ph.load(Ordering::Relaxed);
        match req.path.as_str() {
            "/watch/entry.m3u8" => HlsResp::ok(vec![])
                .with_headers(vec!["Location: /cdn/v1/master.m3u8".into()])
                .set_status("302 Found"),
            "/cdn/v1/master.m3u8" => HlsResp::ok(
                b"#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1200000\nvariants/hd.m3u8\n".to_vec(),
            ),
            "/cdn/v1/variants/hd.m3u8" => HlsResp::ok(vec![])
                .with_headers(vec!["Location: /media/hd/index.m3u8".into()])
                .set_status("302 Found"),
            "/media/hd/index.m3u8" => HlsResp::ok(
                format!(
                    "#EXTM3U\n#EXT-X-MEDIA-SEQUENCE:4\n#EXT-X-MAP:URI=\"init.bin\"\n#EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\",IV=0x{}\n#EXTINF:4,\nseg0.ts\n#EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\"\n#EXTINF:4,\nhttp://127.0.0.1:{port}/abs/seg1.ts\n#EXT-X-ENDLIST\n",
                    iv_explicit.iter().map(|b| format!("{b:02x}")).collect::<String>()
                )
                .into_bytes(),
            ),
            "/media/hd/init.bin" => HlsResp::ok(init_c.clone()),
            "/media/hd/key.bin" => HlsResp::ok(key.to_vec()),
            "/media/hd/seg0.ts" => HlsResp::Static {
                status: "200 OK".into(),
                headers: vec![],
                body: ct0.clone(),
                chunk_size: Some(13), // odd chunk size across AES blocks
                delay_before_head: Duration::ZERO,
                stall_after: None,
            },
            "/abs/seg1.ts" => HlsResp::Static {
                status: "200 OK".into(),
                headers: vec![],
                body: ct1.clone(),
                chunk_size: Some(13),
                delay_before_head: Duration::ZERO,
                stall_after: None,
            },
            _ => HlsResp::Static {
                status: "404 Not Found".into(),
                headers: vec![],
                body: vec![],
                chunk_size: None,
                delay_before_head: Duration::ZERO,
                stall_after: None,
            },
        }
    }))
    .await;
    port_holder.store(port as u32, Ordering::Relaxed);

    let dir = std::env::temp_dir().join(format!("ezoo-hls-aes-redir-{}-{port}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let j = job(&format!("http://127.0.0.1:{port}/watch/entry.m3u8"), &dir);
    hls::run(shared(), j.clone(), Arc::new(Progress::default()), CancellationToken::new()).await.unwrap();

    let mut expected = Vec::new();
    expected.extend_from_slice(&init_bytes);
    expected.extend_from_slice(&plain0);
    expected.extend_from_slice(&plain1);
    assert_eq!(std::fs::read(&j.output).unwrap(), expected);

    let _ = std::fs::remove_dir_all(&dir);
}

trait RespExt {
    fn set_status(self, s: &str) -> Self;
}

impl RespExt for HlsResp {
    fn set_status(mut self, s: &str) -> Self {
        if let Self::Static { status, .. } = &mut self {
            *status = s.to_string();
        }
        self
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn hls_resume_invalidates_rotated_key_and_init_map_bytes() {
    #[derive(Clone, Copy)]
    enum Phase {
        V1FailSeg1,
        V2RotatedKey,
        V2FailSeg1,
        V3RotatedInit,
    }

    let key_v1: [u8; 16] = [0x11; 16];
    let key_v2: [u8; 16] = [0x22; 16];
    let iv: [u8; 16] = [0x33; 16];
    let init_v1 = b"INIT_V1!".to_vec();
    let init_v2 = b"INIT_V2!".to_vec();

    let plain0_v1 = b"segment0-version1-plaintext".to_vec();
    let plain0_v2 = b"segment0-version2-plaintext".to_vec();
    let plain1_v2 = b"segment1-version2-plaintext".to_vec();
    let plain0_v3 = b"segment0-version3-plaintext".to_vec();
    let plain1_v3 = b"segment1-version3-plaintext".to_vec();

    let enc = |plain: &[u8], key: &[u8; 16]| {
        let mut ct = plain.to_vec();
        let pad_len = ((plain.len() / 16) + 1) * 16;
        ct.resize(pad_len, 0);
        cbc::Encryptor::<aes::Aes128>::new_from_slices(key, &iv)
            .unwrap()
            .encrypt_padded_mut::<Pkcs7>(&mut ct, plain.len())
            .unwrap();
        ct
    };

    let seg0_v1 = enc(&plain0_v1, &key_v1);
    let seg0_v2 = enc(&plain0_v2, &key_v2);
    let seg1_v2 = enc(&plain1_v2, &key_v2);
    let seg0_v3 = enc(&plain0_v3, &key_v2);
    let seg1_v3 = enc(&plain1_v3, &key_v2);

    let phase = Arc::new(Mutex::new(Phase::V1FailSeg1));
    let seg0_hits = Arc::new(AtomicU32::new(0));
    let iv_hex: String = iv.iter().map(|b| format!("{b:02x}")).collect();
    let playlist = format!(
        "#EXTM3U\n#EXT-X-MAP:URI=\"/init.bin\"\n#EXT-X-KEY:METHOD=AES-128,URI=\"/key.bin\",IV=0x{iv_hex}\n#EXTINF:4,\n/s0.ts\n#EXTINF:4,\n/s1.ts\n#EXT-X-ENDLIST\n"
    )
    .into_bytes();

    let (ph, hits, iv1, iv2) = (phase.clone(), seg0_hits.clone(), init_v1.clone(), init_v2.clone());
    let port = serve_hls(Arc::new(move |req: &HlsReq| {
        let cur = *ph.lock().unwrap();
        match req.path.as_str() {
            "/list.m3u8" => HlsResp::ok(playlist.clone()),
            "/init.bin" => match cur {
                Phase::V1FailSeg1 | Phase::V2RotatedKey | Phase::V2FailSeg1 => HlsResp::ok(iv1.clone()),
                Phase::V3RotatedInit => HlsResp::ok(iv2.clone()),
            },
            "/key.bin" => match cur {
                Phase::V1FailSeg1 => HlsResp::ok(key_v1.to_vec()),
                Phase::V2RotatedKey | Phase::V2FailSeg1 | Phase::V3RotatedInit => HlsResp::ok(key_v2.to_vec()),
            },
            "/s0.ts" => {
                hits.fetch_add(1, Ordering::SeqCst);
                match cur {
                    Phase::V1FailSeg1 => HlsResp::ok(seg0_v1.clone()),
                    Phase::V2RotatedKey | Phase::V2FailSeg1 => HlsResp::ok(seg0_v2.clone()),
                    Phase::V3RotatedInit => HlsResp::ok(seg0_v3.clone()),
                }
            }
            "/s1.ts" => match cur {
                Phase::V1FailSeg1 | Phase::V2FailSeg1 => HlsResp::ok(vec![]).set_status("500 Internal Server Error"),
                Phase::V2RotatedKey => HlsResp::ok(seg1_v2.clone()),
                Phase::V3RotatedInit => HlsResp::ok(seg1_v3.clone()),
            },
            _ => HlsResp::ok(vec![]).set_status("404 Not Found"),
        }
    }))
    .await;

    let dir = std::env::temp_dir().join(format!("ezoo-hls-rotate-{}-{port}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let mut j = job(&format!("http://127.0.0.1:{port}/list.m3u8"), &dir);
    j.connections = 1;

    // Part A: Save seg0 decrypted with key_v1, then rotate /key.bin at the same URI & IV
    assert!(hls::run(shared(), j.clone(), Arc::new(Progress::default()), CancellationToken::new()).await.is_err());
    assert_eq!(seg0_hits.load(Ordering::SeqCst), 1);
    assert!(dir.join("parts/000000.part").exists());
    assert!(dir.join("parts/000000.meta").exists());

    *phase.lock().unwrap() = Phase::V2RotatedKey;
    let out_v2 = dir.join("out_v2.mp4");
    hls::run(
        shared(),
        HlsJob { output: out_v2.clone(), ..j.clone() },
        Arc::new(Progress::default()),
        CancellationToken::new(),
    )
    .await
    .unwrap();
    assert_eq!(seg0_hits.load(Ordering::SeqCst), 2, "key rotation at same URI must invalidate saved seg0");
    let mut expected_v2 = init_v1.clone();
    expected_v2.extend_from_slice(&plain0_v2);
    expected_v2.extend_from_slice(&plain1_v2);
    assert_eq!(std::fs::read(&out_v2).unwrap(), expected_v2);

    // Part B: Save seg0 under init_v1 + key_v2, then rotate /init.bin bytes at the same URL
    *phase.lock().unwrap() = Phase::V2FailSeg1;
    assert!(hls::run(shared(), j.clone(), Arc::new(Progress::default()), CancellationToken::new()).await.is_err());
    assert_eq!(seg0_hits.load(Ordering::SeqCst), 3);

    *phase.lock().unwrap() = Phase::V3RotatedInit;
    let out_v3 = dir.join("out_v3.mp4");
    hls::run(
        shared(),
        HlsJob { output: out_v3.clone(), ..j },
        Arc::new(Progress::default()),
        CancellationToken::new(),
    )
    .await
    .unwrap();
    assert_eq!(seg0_hits.load(Ordering::SeqCst), 4, "init-map byte rotation at same URL must invalidate saved seg0");
    let mut expected_v3 = init_v2.clone();
    expected_v3.extend_from_slice(&plain0_v3);
    expected_v3.extend_from_slice(&plain1_v3);
    assert_eq!(std::fs::read(&out_v3).unwrap(), expected_v3);

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn hls_resolve_master_extracts_qualities_estimated_sizes_and_audio_tracks() {
    let seen_referer = Arc::new(Mutex::new(None::<String>));
    let seen_cookie = Arc::new(Mutex::new(None::<String>));
    let sr = seen_referer.clone();
    let sc = seen_cookie.clone();
    let port = serve_hls(Arc::new(move |req| match req.path.as_str() {
        "/movie/master.m3u8" => {
            *sr.lock().unwrap() = req.referer.clone();
            *sc.lock().unwrap() = req.cookie.clone();
            let master = concat!(
                "#EXTM3U\n",
                "#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"a1\",NAME=\"English\",AUTOSELECT=YES,URI=\"audio/en.m3u8\"\n",
                "#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"a1\",NAME=\"Arabic\",DEFAULT=YES,AUTOSELECT=YES,URI=\"audio/ar.m3u8\"\n",
                "#EXT-X-STREAM-INF:BANDWIDTH=800000,RESOLUTION=640x360,CODECS=\"avc1.4d401e\",AUDIO=\"a1\"\n360/index.m3u8\n",
                "#EXT-X-STREAM-INF:BANDWIDTH=4800000,AVERAGE-BANDWIDTH=4000000,RESOLUTION=1920x1080,FRAME-RATE=60.0,CODECS=\"avc1.64002a\",AUDIO=\"a1\"\n1080/index.m3u8\n",
                "#EXT-X-STREAM-INF:BANDWIDTH=2400000,RESOLUTION=1280x720,CODECS=\"avc1.64001f\",AUDIO=\"a1\"\n720/index.m3u8\n",
            );
            HlsResp::ok(master.as_bytes().to_vec())
                .with_headers(vec!["Content-Type: application/vnd.apple.mpegurl".into()])
        }
        "/movie/1080/index.m3u8" => {
            let media = "#EXTM3U\n#EXT-X-TARGETDURATION:10\n#EXTINF:10.0,\ns1.ts\n#EXTINF:10.0,\ns2.ts\n#EXT-X-ENDLIST\n";
            HlsResp::ok(media.as_bytes().to_vec())
                .with_headers(vec!["Content-Type: application/vnd.apple.mpegurl".into()])
        }
        _ => HlsResp::ok(vec![]).set_status("404 Not Found"),
    }))
    .await;

    let headers = RequestHeaders {
        referer: Some("https://site.example/watch/1".into()),
        cookies: Some("session=abc".into()),
        ..Default::default()
    };
    let info = hls::resolve_master(
        &shared(),
        &format!("http://127.0.0.1:{port}/movie/master.m3u8"),
        &headers,
        "test-ua",
        &CancellationToken::new(),
    )
    .await
    .unwrap();

    assert_eq!(seen_referer.lock().unwrap().as_deref(), Some("https://site.example/watch/1"));
    assert_eq!(seen_cookie.lock().unwrap().as_deref(), Some("session=abc"));
    assert_eq!(info.site, "HLS");
    assert_eq!(info.title, "movie");
    assert_eq!(info.options.len(), 4, "{:?}", info.options);
    assert_eq!(info.options[0].quality, "1080p60");
    assert_eq!(info.options[0].tag, "Full HD");
    assert_eq!(info.options[0].codec, "H.264");
    assert_eq!(info.options[0].duration, 20);
    // 4_000_000 bps * 20s / 8 = 10_000_000 bytes
    assert_eq!(info.options[0].size, 10_000_000);
    assert!(info.options[0].sub.starts_with('~'), "sub={}", info.options[0].sub);
    assert_eq!(
        info.options[0].audio_url.as_deref(),
        Some(format!("http://127.0.0.1:{port}/movie/audio/ar.m3u8").as_str())
    );
    assert_eq!(info.options[1].quality, "720p");
    assert_eq!(info.options[1].size, 6_000_000);
    assert_eq!(info.options[2].quality, "360p");
    assert_eq!(info.options[3].quality, "audio");
    assert_eq!(info.options[3].video_url, format!("http://127.0.0.1:{port}/movie/audio/ar.m3u8"));
}

#[tokio::test]
async fn hls_separate_audio_downloads_and_muxes_to_mp4() {
    let Some(ffmpeg) = swiftget_engine::mux::find_ffmpeg() else {
        return;
    };
    let dir = std::env::temp_dir().join(format!("ezoo-hls-sep-mux-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let save_dir = dir.join("out");
    std::fs::create_dir_all(&save_dir).unwrap();

    // Generate real video-only and audio-only MPEG-TS segments with ffmpeg.
    let v_ts = dir.join("v.ts");
    let a_ts = dir.join("a.ts");
    let ok_v = std::process::Command::new(&ffmpeg)
        .args(["-hide_banner", "-loglevel", "error", "-y", "-f", "lavfi", "-i", "testsrc=size=320x240:rate=25:duration=2", "-c:v", "mpeg4", "-an", "-f", "mpegts"])
        .arg(&v_ts)
        .status()
        .unwrap();
    assert!(ok_v.success());
    let ok_a = std::process::Command::new(&ffmpeg)
        .args(["-hide_banner", "-loglevel", "error", "-y", "-f", "lavfi", "-i", "sine=frequency=440:duration=2", "-c:a", "aac", "-vn", "-f", "mpegts"])
        .arg(&a_ts)
        .status()
        .unwrap();
    assert!(ok_a.success());
    let v_bytes = Arc::new(std::fs::read(&v_ts).unwrap());
    let a_bytes = Arc::new(std::fs::read(&a_ts).unwrap());

    let (vb, ab) = (v_bytes.clone(), a_bytes.clone());
    let port = serve_hls(Arc::new(move |req| match req.path.as_str() {
        "/video/index.m3u8" => HlsResp::ok(b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2.0,\nseg0.ts\n#EXT-X-ENDLIST\n".to_vec())
            .with_headers(vec!["Content-Type: application/vnd.apple.mpegurl".into()]),
        "/video/seg0.ts" => HlsResp::ok((*vb).clone()),
        "/audio/index.m3u8" => HlsResp::ok(b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2.0,\nseg0.ts\n#EXT-X-ENDLIST\n".to_vec())
            .with_headers(vec!["Content-Type: application/vnd.apple.mpegurl".into()]),
        "/audio/seg0.ts" => HlsResp::ok((*ab).clone()),
        _ => HlsResp::ok(vec![]).set_status("404 Not Found"),
    }))
    .await;

    let mgr = swiftget_engine::Manager::new(tokio::runtime::Handle::current(), dir.join("data")).unwrap();
    let id = mgr.add(swiftget_engine::NewDownload {
        url: format!("http://127.0.0.1:{port}/video/index.m3u8"),
        audio_url: Some(format!("http://127.0.0.1:{port}/audio/index.m3u8")),
        file_name: Some("clip.mp4".into()),
        save_dir: Some(save_dir.clone()),
        start: true,
        ..Default::default()
    });

    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        let v = mgr.get(id).unwrap();
        if v.status == swiftget_engine::Status::Completed {
            break;
        }
        assert_ne!(v.status, swiftget_engine::Status::Failed, "download failed: {:?}", v.error);
        assert!(tokio::time::Instant::now() < deadline, "timed out waiting for separate-audio HLS mux");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let out_file = save_dir.join("clip.mp4");
    assert!(out_file.is_file(), "final MP4 must exist");
    let probe = std::process::Command::new(&ffmpeg).arg("-i").arg(&out_file).output().unwrap();
    let info = String::from_utf8_lossy(&probe.stderr);
    assert!(info.contains("mp4") && info.contains("Video: mpeg4") && info.contains("Audio: aac"), "{info}");
    // Verify no leftover temp files/dirs in save_dir
    let leftover: Vec<String> = std::fs::read_dir(&save_dir)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(leftover, vec!["clip.mp4".to_string()], "no temp files should remain");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn hls_single_stream_named_mp4_is_remuxed_from_mpegts_to_mp4() {
    let Some(ffmpeg) = swiftget_engine::mux::find_ffmpeg() else {
        return;
    };
    let dir = std::env::temp_dir().join(format!("ezoo-hls-mp4-remux-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let save_dir = dir.join("out");
    std::fs::create_dir_all(&save_dir).unwrap();

    let ts = dir.join("muxed.ts");
    let ok = std::process::Command::new(&ffmpeg)
        .args([
            "-hide_banner", "-loglevel", "error", "-y",
            "-f", "lavfi", "-i", "testsrc=size=320x240:rate=25:duration=2",
            "-f", "lavfi", "-i", "sine=frequency=440:duration=2",
            "-c:v", "mpeg4", "-c:a", "aac", "-f", "mpegts",
        ])
        .arg(&ts)
        .status()
        .unwrap();
    assert!(ok.success());
    let ts_bytes = Arc::new(std::fs::read(&ts).unwrap());

    let tb = ts_bytes.clone();
    let port = serve_hls(Arc::new(move |req| match req.path.as_str() {
        "/index.m3u8" => HlsResp::ok(b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2.0,\nseg0.ts\n#EXT-X-ENDLIST\n".to_vec())
            .with_headers(vec!["Content-Type: application/vnd.apple.mpegurl".into()]),
        "/seg0.ts" => HlsResp::ok((*tb).clone()),
        _ => HlsResp::ok(vec![]).set_status("404 Not Found"),
    }))
    .await;

    let mgr = swiftget_engine::Manager::new(tokio::runtime::Handle::current(), dir.join("data")).unwrap();
    let id = mgr.add(swiftget_engine::NewDownload {
        url: format!("http://127.0.0.1:{port}/index.m3u8"),
        file_name: Some("single.mp4".into()),
        save_dir: Some(save_dir.clone()),
        start: true,
        ..Default::default()
    });

    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        let v = mgr.get(id).unwrap();
        if v.status == swiftget_engine::Status::Completed {
            break;
        }
        assert_ne!(v.status, swiftget_engine::Status::Failed, "download failed: {:?}", v.error);
        assert!(tokio::time::Instant::now() < deadline, "timed out waiting for HLS remux");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let out_file = save_dir.join("single.mp4");
    assert!(out_file.is_file());
    let probe = std::process::Command::new(&ffmpeg).arg("-i").arg(&out_file).output().unwrap();
    let info = String::from_utf8_lossy(&probe.stderr);
    assert!(info.contains("mov,mp4") && info.contains("Video: mpeg4") && info.contains("Audio: aac"), "{info}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn hls_resolve_master_does_not_leak_cookies_cross_host() {
    let master_cookie = Arc::new(Mutex::new(None::<String>));
    let variant_cookie = Arc::new(Mutex::new(None::<String>));
    let redir_master_cookie = Arc::new(Mutex::new(None::<String>));
    let redir_variant_cookie = Arc::new(Mutex::new(None::<String>));

    let vc = variant_cookie.clone();
    let rmc = redir_master_cookie.clone();
    let rvc = redir_variant_cookie.clone();
    // Server B on distinct host 127.0.0.2
    let port_b = serve_hls_on(
        "127.0.0.2",
        Arc::new(move |req| match req.path.as_str() {
            "/cdn/1080/index.m3u8" => {
                *vc.lock().unwrap() = req.cookie.clone();
                HlsResp::ok(b"#EXTM3U\n#EXT-X-TARGETDURATION:10\n#EXTINF:10.0,\ns1.ts\n#EXT-X-ENDLIST\n".to_vec())
                    .with_headers(vec!["Content-Type: application/vnd.apple.mpegurl".into()])
            }
            "/redir/master.m3u8" => {
                *rmc.lock().unwrap() = req.cookie.clone();
                HlsResp::ok(
                    b"#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=2000000,RESOLUTION=1280x720\n720/index.m3u8\n".to_vec(),
                )
                .with_headers(vec!["Content-Type: application/vnd.apple.mpegurl".into()])
            }
            "/redir/720/index.m3u8" => {
                *rvc.lock().unwrap() = req.cookie.clone();
                HlsResp::ok(b"#EXTM3U\n#EXT-X-TARGETDURATION:10\n#EXTINF:10.0,\ns1.ts\n#EXT-X-ENDLIST\n".to_vec())
                    .with_headers(vec!["Content-Type: application/vnd.apple.mpegurl".into()])
            }
            _ => HlsResp::ok(vec![]).set_status("404 Not Found"),
        }),
    )
    .await;

    let mc = master_cookie.clone();
    // Server A on 127.0.0.1 whose master points its variant at Server B (127.0.0.2)
    let port_a = serve_hls_on(
        "127.0.0.1",
        Arc::new(move |req| match req.path.as_str() {
            "/master.m3u8" => {
                *mc.lock().unwrap() = req.cookie.clone();
                let body = format!(
                    "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=4000000,RESOLUTION=1920x1080\nhttp://127.0.0.2:{port_b}/cdn/1080/index.m3u8\n"
                );
                HlsResp::ok(body.into_bytes())
                    .with_headers(vec!["Content-Type: application/vnd.apple.mpegurl".into()])
            }
            "/redir.m3u8" => HlsResp::ok(vec![])
                .set_status("302 Found")
                .with_headers(vec![format!("Location: http://127.0.0.2:{port_b}/redir/master.m3u8")]),
            _ => HlsResp::ok(vec![]).set_status("404 Not Found"),
        }),
    )
    .await;

    // 1. Direct cross-host variant probe: master receives host A's cookie, variant on host B must NOT.
    let headers = RequestHeaders {
        cookies: Some("session=host-a-secret".into()),
        ..Default::default()
    };
    let info = hls::resolve_master(
        &shared(),
        &format!("http://127.0.0.1:{port_a}/master.m3u8"),
        &headers,
        "test-ua",
        &CancellationToken::new(),
    )
    .await
    .unwrap();
    assert_eq!(info.options.len(), 1);
    assert_eq!(info.options[0].duration, 10);
    assert_eq!(master_cookie.lock().unwrap().as_deref(), Some("session=host-a-secret"));
    assert_eq!(
        variant_cookie.lock().unwrap().as_deref(),
        None,
        "master-scoped cookie must not leak to cross-host variant probe"
    );

    // 2. Cross-host redirect of master: neither redirected master nor its relative variant gets host A's cookie.
    let info2 = hls::resolve_master(
        &shared(),
        &format!("http://127.0.0.1:{port_a}/redir.m3u8"),
        &headers,
        "test-ua",
        &CancellationToken::new(),
    )
    .await
    .unwrap();
    assert_eq!(info2.options.len(), 1);
    assert_eq!(info2.options[0].duration, 10);
    assert_eq!(
        redir_master_cookie.lock().unwrap().as_deref(),
        None,
        "cross-host redirect must strip Cookie header"
    );
    assert_eq!(
        redir_variant_cookie.lock().unwrap().as_deref(),
        None,
        "variant probe after cross-host master redirect must not re-attach host A's cookie"
    );

    // 3. Per-target BrowserCookie re-scoping: host A gets only host A's cookie, host B gets only host B's.
    *master_cookie.lock().unwrap() = None;
    *variant_cookie.lock().unwrap() = None;
    let browser_cookies = vec![
        swiftget_engine::ytdlp::BrowserCookie {
            domain: "127.0.0.1".into(),
            name: "host_a".into(),
            value: "1".into(),
            path: "/".into(),
            secure: false,
            expiration_date: None,
        },
        swiftget_engine::ytdlp::BrowserCookie {
            domain: "127.0.0.2".into(),
            name: "host_b".into(),
            value: "2".into(),
            path: "/cdn".into(),
            secure: false,
            expiration_date: None,
        },
    ];
    let info3 = hls::resolve_master_timeout(
        &shared(),
        &format!("http://127.0.0.1:{port_a}/master.m3u8"),
        &RequestHeaders::default(),
        Some(&browser_cookies),
        "test-ua",
        Duration::from_secs(10),
    )
    .await
    .unwrap();
    assert_eq!(info3.options.len(), 1);
    assert_eq!(info3.options[0].duration, 10);
    assert_eq!(master_cookie.lock().unwrap().as_deref(), Some("host_a=1"));
    assert_eq!(
        variant_cookie.lock().unwrap().as_deref(),
        Some("host_b=2"),
        "variant probe must only receive cookies scoped to its own host/path"
    );
}
