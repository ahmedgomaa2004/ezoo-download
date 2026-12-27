//! Regression tests for #81: automatically removing completed downloads from
//! their queue while retaining them in All/Completed and keeping the file on disk.

use std::sync::Arc;
use std::time::Duration;
use swiftget_engine::config::MAIN_QUEUE;
use swiftget_engine::{Event, Manager, NewDownload, Status};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;

async fn serve_static(payload: Arc<Vec<u8>>) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((sock, _)) = listener.accept().await {
            let payload = payload.clone();
            tokio::spawn(async move {
                let (r, mut w) = sock.into_split();
                let mut r = BufReader::new(r);
                let mut path = String::new();
                let mut first = true;
                loop {
                    let mut line = String::new();
                    if r.read_line(&mut line).await.unwrap_or(0) == 0 || line.trim().is_empty() {
                        break;
                    }
                    if first {
                        path = line.split_whitespace().nth(1).unwrap_or("/").to_string();
                        first = false;
                    }
                }
                if path == "/fail" {
                    let _ = w.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
                    return;
                }
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nContent-Type: application/octet-stream\r\nConnection: close\r\n\r\n",
                    payload.len()
                );
                let _ = w.write_all(head.as_bytes()).await;
                let _ = w.write_all(&payload).await;
            });
        }
    });
    port
}

async fn wait_status(mgr: &Arc<Manager>, id: u64, want_done: bool) -> swiftget_engine::DownloadView {
    for _ in 0..800 {
        let v = mgr.get(id).unwrap();
        if want_done && v.status == Status::Completed {
            return v;
        }
        if !want_done && v.status == Status::Failed {
            return v;
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    panic!("download {id} did not settle in time: {:?}", mgr.get(id).map(|v| (v.status, v.error)));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn completed_download_is_auto_removed_from_queue_when_enabled() {
    let payload = Arc::new(vec![0x42u8; 64 * 1024]);
    let port = serve_static(payload.clone()).await;
    let root = std::env::temp_dir().join(format!("ezoo-qclean-on-{}-{port}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let mgr = Manager::new(tokio::runtime::Handle::current(), root.join("app")).unwrap();

    let qid = mgr.add_queue("AutoClean", 1, Some(root.join("qout"))).unwrap();
    assert!(mgr.settings().queue(qid).unwrap().remove_completed, "default must be true");

    let ok_id = mgr.add(NewDownload {
        url: format!("http://127.0.0.1:{port}/good.bin"),
        file_name: Some("good.bin".into()),
        queue: Some(qid),
        start: false,
        ..Default::default()
    });
    let paused_id = mgr.add(NewDownload {
        url: format!("http://127.0.0.1:{port}/paused.bin"),
        file_name: Some("paused.bin".into()),
        queue: Some(qid),
        start: false,
        ..Default::default()
    });
    let fail_id = mgr.add(NewDownload {
        url: format!("http://127.0.0.1:{port}/fail"),
        file_name: Some("fail.bin".into()),
        queue: Some(qid),
        start: false,
        ..Default::default()
    });

    // Only remove paused_id after starting queue by starting only ok_id + fail_id?
    // Even simpler: start ok_id + fail_id via queue, pause paused_id so it stays Status::Paused in queue.
    mgr.start_queue(qid);
    mgr.pause(paused_id);

    let ok_view = wait_status(&mgr, ok_id, true).await;
    let fail_view = wait_status(&mgr, fail_id, false).await;

    // Wait a moment for runner post-completion & schedule check to settle
    let mut saw_queue_done = false;
    for _ in 0..100 {
        for ev in mgr.take_events() {
            if matches!(ev, Event::QueueDone(id) if id == qid) {
                saw_queue_done = true;
            }
        }
        if saw_queue_done {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    assert_eq!(ok_view.status, Status::Completed);
    assert_eq!(ok_view.queue, None, "completed item must be cleared from queue");
    assert_eq!(std::fs::read(&ok_view.save_path).unwrap(), *payload, "downloaded file must remain intact on disk");
    assert!(mgr.snapshot().iter().any(|v| v.id == ok_id && v.status == Status::Completed), "must remain in main list");

    // Failed and paused downloads must remain in the queue
    assert_eq!(fail_view.queue, Some(qid));
    let q_ids: Vec<u64> = mgr.queue_files(qid).into_iter().map(|v| v.id).collect();
    assert!(!q_ids.contains(&ok_id), "completed item must not appear in queue_files");
    assert!(q_ids.contains(&paused_id), "paused item must stay in queue_files");
    assert!(q_ids.contains(&fail_id), "failed item must stay in queue_files");
    assert!(saw_queue_done, "Event::QueueDone should still fire for the queue");

    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn completed_download_remains_in_queue_when_auto_remove_disabled() {
    let payload = Arc::new(vec![0x24u8; 32 * 1024]);
    let port = serve_static(payload.clone()).await;
    let root = std::env::temp_dir().join(format!("ezoo-qclean-off-{}-{port}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let mgr = Manager::new(tokio::runtime::Handle::current(), root.join("app")).unwrap();

    let mut q = mgr.settings().queue(MAIN_QUEUE).unwrap().clone();
    q.remove_completed = false;
    mgr.update_queue(q).unwrap();

    let id = mgr.add(NewDownload {
        url: format!("http://127.0.0.1:{port}/keep.bin"),
        file_name: Some("keep.bin".into()),
        queue: Some(MAIN_QUEUE),
        start: false,
        ..Default::default()
    });
    mgr.start_queue(MAIN_QUEUE);

    let done = wait_status(&mgr, id, true).await;
    assert_eq!(done.status, Status::Completed);
    assert_eq!(done.queue, Some(MAIN_QUEUE), "item must stay in queue when remove_completed is false");
    assert!(mgr.queue_files(MAIN_QUEUE).iter().any(|v| v.id == id));
    assert_eq!(std::fs::read(&done.save_path).unwrap(), *payload);

    let _ = std::fs::remove_dir_all(&root);
}
