//! Regression tests for file operations & finalization (#43, #44, #69 Part 4, #73, #87, #95):
//! - Transactional change_target rollback across multiple temporary files
//! - Collision-safe Manager::move_file and equivalent-path handling
//! - Immediate .sgpart cleanup when deleting stopped downloads (#73)
//! - Unhidden output verification and single-pass archive finalization (#87, #95)

use std::sync::Arc;
use std::time::Duration;
use swiftget_engine::{Manager, NewDownload, Status};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;

async fn wait_end(mgr: &Arc<Manager>, id: u64) -> swiftget_engine::DownloadView {
    for _ in 0..1500 {
        let v = mgr.get(id).unwrap();
        if matches!(v.status, Status::Completed | Status::Failed) {
            return v;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("download did not finish in time");
}

async fn wait_paused(mgr: &Arc<Manager>, id: u64) -> swiftget_engine::DownloadView {
    for _ in 0..500 {
        let v = mgr.get(id).unwrap();
        if v.status == Status::Paused && !mgr.is_task_running(id) && v.active_connections == 0 && v.segments.iter().all(|s| !s.3) {
            return v;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("download did not pause cleanly");
}

#[tokio::test]
async fn change_target_rolls_back_earlier_moves_and_restores_all_fields_on_failure() {
    let root = std::env::temp_dir().join(format!("ezoo-fops-ct-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let dir1 = root.join("dir1");
    let dir2 = root.join("dir2");
    std::fs::create_dir_all(&dir1).unwrap();
    std::fs::create_dir_all(&dir2).unwrap();

    let mgr = Manager::new(tokio::runtime::Handle::current(), root.join("app")).unwrap();
    let id = mgr.add(NewDownload {
        url: "http://127.0.0.1:9/video.mp4".into(),
        audio_url: Some("http://127.0.0.1:9/audio.m4a".into()),
        file_name: Some("movie.mp4".into()),
        save_dir: Some(dir1.clone()),
        start: false,
        ..Default::default()
    });

    let orig_part = dir1.join("movie.mp4.sgpart");
    let orig_video = dir1.join(".movie.mp4.video.sgpart");
    std::fs::write(&orig_part, b"part-bytes").unwrap();
    std::fs::write(&orig_video, b"video-bytes").unwrap();

    // Case A: Destination collision on 2nd temp file stops change_target before
    // moving anything, keeping original temp files and record state intact.
    let pre_existing_video = dir2.join(".renamed.mp4.video.sgpart");
    std::fs::write(&pre_existing_video, b"existing-unrelated").unwrap();
    assert!(mgr.change_target(id, &dir2, "renamed.mp4").is_err());
    assert!(orig_part.exists(), "1st temp file must remain at original path");
    assert!(orig_video.exists(), "2nd temp file must remain at original path");
    assert!(!dir2.join("renamed.mp4.sgpart").exists());
    assert_eq!(std::fs::read(&pre_existing_video).unwrap(), b"existing-unrelated");
    assert_eq!(mgr.get(id).unwrap().save_path, dir1.join("movie.mp4"));
    std::fs::remove_file(&pre_existing_video).unwrap();

    // Case B (Windows): Hold exclusive handle on 2nd temp file so 1st move succeeds
    // and 2nd move fails mid-transaction -> 1st move must roll back cleanly!
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        let lock = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&orig_video)
            .unwrap();
        assert!(mgr.change_target(id, &dir2, "renamed.mp4").is_err());
        drop(lock);
        assert_eq!(std::fs::read(&orig_part).unwrap(), b"part-bytes", "1st temp move must roll back");
        assert_eq!(std::fs::read(&orig_video).unwrap(), b"video-bytes");
        assert!(!dir2.join("renamed.mp4.sgpart").exists());
        assert_eq!(mgr.get(id).unwrap().save_path, dir1.join("movie.mp4"));
    }

    // Success once unobstructed: all temp files move and record updates.
    mgr.change_target(id, &dir2, "renamed.mp4").unwrap();
    assert!(!orig_part.exists() && !orig_video.exists());
    assert_eq!(std::fs::read(dir2.join("renamed.mp4.sgpart")).unwrap(), b"part-bytes");
    assert_eq!(std::fs::read(dir2.join(".renamed.mp4.video.sgpart")).unwrap(), b"video-bytes");
    assert_eq!(mgr.get(id).unwrap().save_path, dir2.join("renamed.mp4"));

    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn move_file_preserves_existing_destination_and_handles_equivalent_path() {
    let payload: Arc<Vec<u8>> = Arc::new((0..64 * 1024).map(|i| (i % 251) as u8).collect());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let p_clone = payload.clone();
    tokio::spawn(async move {
        while let Ok((sock, _)) = listener.accept().await {
            let data = p_clone.clone();
            tokio::spawn(async move {
                let (r, mut w) = sock.into_split();
                let mut r = BufReader::new(r);
                loop {
                    let mut line = String::new();
                    if r.read_line(&mut line).await.unwrap_or(0) == 0 || line.trim().is_empty() {
                        break;
                    }
                }
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    data.len()
                );
                let _ = w.write_all(head.as_bytes()).await;
                let _ = w.write_all(&data).await;
            });
        }
    });

    let root = std::env::temp_dir().join(format!("ezoo-fops-mv-{}-{port}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let out = root.join("out");
    let dst = root.join("dst");
    std::fs::create_dir_all(&out).unwrap();
    std::fs::create_dir_all(&dst).unwrap();

    let mgr = Manager::new(tokio::runtime::Handle::current(), root.join("app")).unwrap();
    let id = mgr.add(NewDownload {
        url: format!("http://127.0.0.1:{port}/data.bin"),
        save_dir: Some(out.clone()),
        file_name: Some("data.bin".into()),
        start: true,
        ..Default::default()
    });
    let done = wait_end(&mgr, id).await;
    assert_eq!(done.status, Status::Completed, "{:?}", done.error);

    // Collision with replace=false preserves both files and record
    let existing = dst.join("keep.bin");
    std::fs::write(&existing, b"keep-me").unwrap();
    assert!(mgr.move_file(id, &existing, false).is_err());
    assert_eq!(std::fs::read(&existing).unwrap(), b"keep-me");
    assert_eq!(std::fs::read(out.join("data.bin")).unwrap(), *payload);
    assert_eq!(mgr.get(id).unwrap().save_path, out.join("data.bin"));

    // Equivalent dot-segment path succeeds as no-op without losing file
    mgr.move_file(id, &out.join(".").join("data.bin"), false).unwrap();
    assert_eq!(std::fs::read(out.join("data.bin")).unwrap(), *payload);

    // Clean move succeeds and updates record
    let target = dst.join("moved.bin");
    mgr.move_file(id, &target, false).unwrap();
    assert!(!out.join("data.bin").exists());
    assert_eq!(std::fs::read(&target).unwrap(), *payload);
    assert_eq!(mgr.get(id).unwrap().save_path, target);

    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remove_paused_download_immediately_deletes_hidden_sgpart() {
    let total = 512 * 1024usize;
    let payload: Arc<Vec<u8>> = Arc::new((0..total).map(|i| (i % 247) as u8).collect());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let p_clone = payload.clone();
    tokio::spawn(async move {
        while let Ok((sock, _)) = listener.accept().await {
            let data = p_clone.clone();
            tokio::spawn(async move {
                let (r, mut w) = sock.into_split();
                let mut r = BufReader::new(r);
                let mut range: Option<(usize, Option<usize>)> = None;
                loop {
                    let mut line = String::new();
                    if r.read_line(&mut line).await.unwrap_or(0) == 0 || line.trim().is_empty() {
                        break;
                    }
                    if let Some(v) = line.to_ascii_lowercase().strip_prefix("range: bytes=") {
                        if let Some((a, b)) = v.trim().split_once('-') {
                            range = a.parse().ok().map(|a| (a, b.parse().ok()));
                        }
                    }
                }
                let (a, b) = range.map(|(a, b)| (a, b.unwrap_or(data.len() - 1).min(data.len() - 1))).unwrap_or((0, data.len() - 1));
                let head = format!(
                    "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {a}-{b}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    data.len(),
                    b - a + 1
                );
                if w.write_all(head.as_bytes()).await.is_err() {
                    return;
                }
                for chunk in data[a..=b].chunks(8192) {
                    if w.write_all(chunk).await.is_err() {
                        return;
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            });
        }
    });

    let root = std::env::temp_dir().join(format!("ezoo-fops-rm-{}-{port}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let out = root.join("Compressed");
    std::fs::create_dir_all(&out).unwrap();
    let mgr = Manager::new(tokio::runtime::Handle::current(), root.join("app")).unwrap();
    let id = mgr.add(NewDownload {
        url: format!("http://127.0.0.1:{port}/pack.zip"),
        save_dir: Some(out.clone()),
        file_name: Some("pack.zip".into()),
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
    let _ = wait_paused(&mgr, id).await;

    let part = out.join("pack.zip.sgpart");
    assert!(part.exists(), ".sgpart should exist while paused");
    swiftget_engine::fileio::set_hidden(&part, true);

    mgr.remove(id, false);
    assert!(!part.exists(), "removing a stopped download must delete its hidden .sgpart immediately (#73)");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn completed_archive_is_not_hidden_and_single_pass_verifies() {
    let total = 300 * 1024usize;
    let payload: Arc<Vec<u8>> = Arc::new((0..total).map(|i| ((i * 17) % 251) as u8 | 1).collect());
    let sha_b64 = {
        let d = ring::digest::digest(&ring::digest::SHA256, &payload);
        // base64 encode digest bytes for RFC 9530 Repr-Digest header
        const TBL: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let bytes = d.as_ref();
        let mut s = String::new();
        for c in bytes.chunks(3) {
            let b0 = c[0] as u32;
            let b1 = *c.get(1).unwrap_or(&0) as u32;
            let b2 = *c.get(2).unwrap_or(&0) as u32;
            let n = (b0 << 16) | (b1 << 8) | b2;
            s.push(TBL[((n >> 18) & 63) as usize] as char);
            s.push(TBL[((n >> 12) & 63) as usize] as char);
            s.push(if c.len() > 1 { TBL[((n >> 6) & 63) as usize] as char } else { '=' });
            s.push(if c.len() > 2 { TBL[(n & 63) as usize] as char } else { '=' });
        }
        s
    };

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (p_clone, hdr_clone) = (payload.clone(), Arc::new(sha_b64));
    tokio::spawn(async move {
        while let Ok((sock, _)) = listener.accept().await {
            let (data, digest_b64) = (p_clone.clone(), hdr_clone.clone());
            tokio::spawn(async move {
                let (r, mut w) = sock.into_split();
                let mut r = BufReader::new(r);
                let mut range: Option<(usize, Option<usize>)> = None;
                loop {
                    let mut line = String::new();
                    if r.read_line(&mut line).await.unwrap_or(0) == 0 || line.trim().is_empty() {
                        break;
                    }
                    if let Some(v) = line.to_ascii_lowercase().strip_prefix("range: bytes=") {
                        if let Some((a, b)) = v.trim().split_once('-') {
                            range = a.parse().ok().map(|a| (a, b.parse().ok()));
                        }
                    }
                }
                let (a, b) = range.map(|(a, b)| (a, b.unwrap_or(data.len() - 1).min(data.len() - 1))).unwrap_or((0, data.len() - 1));
                let head = format!(
                    "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {a}-{b}/{}\r\nContent-Length: {}\r\nRepr-Digest: sha-256=:{digest_b64}:\r\nConnection: close\r\n\r\n",
                    data.len(),
                    b - a + 1
                );
                let _ = w.write_all(head.as_bytes()).await;
                let _ = w.write_all(&data[a..=b]).await;
            });
        }
    });

    let root = std::env::temp_dir().join(format!("ezoo-fops-arch-{}-{port}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let out = root.join("Compressed");
    let mgr = Manager::new(tokio::runtime::Handle::current(), root.join("app")).unwrap();
    let id = mgr.add(NewDownload {
        url: format!("http://127.0.0.1:{port}/bundle.7z"),
        save_dir: Some(out.clone()),
        file_name: Some("bundle.7z".into()),
        connections: Some(2),
        start: true,
        ..Default::default()
    });
    let done = wait_end(&mgr, id).await;
    assert_eq!(done.status, Status::Completed, "{:?}", done.error);
    assert!(done.save_path.is_file(), "finished .7z file must exist at save_path (#87)");
    assert!(!out.join("bundle.7z.sgpart").exists(), "temp .sgpart must not remain (#73)");
    assert_eq!(std::fs::read(&done.save_path).unwrap(), *payload);
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_HIDDEN: u32 = 0x2;
        let attrs = std::fs::metadata(&done.save_path).unwrap().file_attributes();
        assert_eq!(attrs & FILE_ATTRIBUTE_HIDDEN, 0, "finished file must not remain hidden");
    }

    let _ = std::fs::remove_dir_all(&root);
}
