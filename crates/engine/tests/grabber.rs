//! Site Grabber: links that name no file ("get.php?id=5") but give one are
//! found, with the server's name for them; a link is asked what it is.

use std::sync::Arc;
use swiftget_engine::grabber::{self, Checked, GrabOptions, GrabProgress};
use swiftget_engine::http::{build_client_with, ProxyConfig};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

async fn site() -> u16 {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((s, _)) = l.accept().await {
            tokio::spawn(async move {
                let (r, mut w) = s.into_split();
                let mut r = BufReader::new(r);
                let mut first = String::new();
                if r.read_line(&mut first).await.unwrap_or(0) == 0 {
                    return;
                }
                loop {
                    let mut l = String::new();
                    if r.read_line(&mut l).await.unwrap_or(0) == 0 || l.trim().is_empty() {
                        break;
                    }
                }
                let path = first.split_whitespace().nth(1).unwrap_or("/").to_string();
                let (ct, extra, body): (&str, &str, Vec<u8>) = match path.as_str() {
                    "/" => ("text/html", "", br#"<a href="/get.php?id=5">Download</a> <a href="/more">more</a> <a href="/about">about</a>"#.to_vec()),
                    "/more" => ("text/html", "", br#"<a href="/dl/77">the second file</a>"#.to_vec()),
                    "/get.php?id=5" => ("application/octet-stream", "Content-Disposition: attachment; filename=\"report 2026.zip\"\r\n", vec![1; 5000]),
                    "/dl/77" => ("application/pdf", "", vec![2; 3000]),
                    "/about" => ("text/html", "", b"<p>hello</p>".to_vec()),
                    _ => {
                        let _ = w.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
                        return;
                    }
                };
                let head = format!("HTTP/1.1 200 OK\r\nContent-Type: {ct}\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                let _ = w.write_all(head.as_bytes()).await;
                let _ = w.write_all(&body).await;
            });
        }
    });
    port
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn files_behind_links_with_no_file_name() {
    let port = site().await;
    let client = build_client_with(&ProxyConfig::default()).unwrap();
    let opts = GrabOptions {
        start_url: format!("http://127.0.0.1:{port}/"),
        depth: 0,
        other_sites: false,
        no_parent: false,
        exts: Vec::new(),
        include: Vec::new(),
        exclude: Vec::new(),
        max_pages: 50,
        parallel: 2,
        headers: Default::default(),
        user_agent: "test".into(),
    };
    // the start page only: its "Download" link (no file name) is asked, and is a file
    let found = grabber::crawl(client.clone(), opts.clone(), Arc::new(GrabProgress::default()), CancellationToken::new(), |_| {}).await;
    let names: Vec<&str> = found.iter().map(|f| f.name.as_str()).collect();
    assert_eq!(names, vec!["report 2026.zip"], "{found:?}");
    // one level deeper: the next page's "/dl/77" too
    let found = grabber::crawl(client.clone(), GrabOptions { depth: 1, ..opts }, Arc::new(GrabProgress::default()), CancellationToken::new(), |_| {}).await;
    assert!(found.iter().any(|f| f.url.ends_with("/dl/77") && f.ext == "pdf"), "{found:?}");
    assert_eq!(found.len(), 2, "{found:?}");

    // a link is asked what it is
    let ask = |p: &str| format!("http://127.0.0.1:{port}{p}");
    match grabber::check_link(&client, &ask("/get.php?id=5"), &Default::default(), "test").await {
        Checked::File { name, size } => {
            assert_eq!(name, "report 2026.zip");
            assert_eq!(size, Some(5000));
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(grabber::check_link(&client, &ask("/about"), &Default::default(), "test").await, Checked::Page);
    assert!(matches!(grabber::check_link(&client, &ask("/nothing"), &Default::default(), "test").await, Checked::Gone(_)));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn crawls_privatebin_paste_and_plain_text_link_lists() {
    use ring::aead::{Aad, LessSafeKey, Nonce, UnboundKey, AES_256_GCM};
    use std::io::Write;
    use std::num::NonZeroU32;

    const B58: &[u8; 58] = b"123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz";
    let b64 = |bytes: &[u8]| -> String {
        const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = String::new();
        for chunk in bytes.chunks(3) {
            let (b0, b1, b2) = (chunk[0], *chunk.get(1).unwrap_or(&0), *chunk.get(2).unwrap_or(&0));
            out.push(T[(b0 >> 2) as usize] as char);
            out.push(T[(((b0 & 3) << 4) | (b1 >> 4)) as usize] as char);
            out.push(if chunk.len() > 1 { T[(((b1 & 0xf) << 2) | (b2 >> 6)) as usize] as char } else { '=' });
            out.push(if chunk.len() > 2 { T[(b2 & 0x3f) as usize] as char } else { '=' });
        }
        out
    };
    let b58 = |bytes: &[u8]| -> String {
        let mut num = bytes.to_vec();
        let mut out = Vec::new();
        while !num.is_empty() {
            let (mut rem, mut next) = (0u32, Vec::new());
            for &b in &num {
                let acc = (rem << 8) | (b as u32);
                let q = (acc / 58) as u8;
                rem = acc % 58;
                if !next.is_empty() || q != 0 {
                    next.push(q);
                }
            }
            out.push(B58[rem as usize] as char);
            num = next;
        }
        out.into_iter().rev().collect()
    };

    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    let key_material = [0x5Au8; 32];
    let frag = b58(&key_material);
    let iv = [0x33u8; 12];
    let salt = [0x44u8; 8];
    let iterations = 1000u32;
    let adata = serde_json::json!([
        [b64(&iv), b64(&salt), iterations, 256, 128, "aes", "gcm", "zlib"],
        "plaintext",
        0,
        0
    ]);
    let mut derived = [0u8; 32];
    ring::pbkdf2::derive(ring::pbkdf2::PBKDF2_HMAC_SHA256, NonZeroU32::new(iterations).unwrap(), &salt, &key_material, &mut derived);
    let paste_inner = format!(
        r#"{{"paste":"Mirrors:\nhttp://127.0.0.1:{port}/files/game.part1.rar\nhttp://127.0.0.1:{port}/files/game.part2.rar"}}"#
    );
    let mut enc = flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::default());
    enc.write_all(paste_inner.as_bytes()).unwrap();
    let mut ct = enc.finish().unwrap();
    let key = LessSafeKey::new(UnboundKey::new(&AES_256_GCM, &derived).unwrap());
    let aad = serde_json::to_vec(&adata).unwrap();
    key.seal_in_place_append_tag(Nonce::try_assume_unique_for_key(&iv).unwrap(), Aad::from(&aad), &mut ct).unwrap();
    let pb_json = serde_json::to_vec(&serde_json::json!({
        "status": 0,
        "v": 2,
        "adata": adata,
        "ct": b64(&ct),
    }))
    .unwrap();
    let landing_html = format!(r#"<html><body><a href="/?a1b2c3d4e5f60708#{frag}">Download mirrors</a></body></html>"#);
    let raw_list = format!("http://127.0.0.1:{port}/files/patch.zip\nhttp://127.0.0.1:{port}/files/extras.7z\n");

    tokio::spawn(async move {
        while let Ok((s, _)) = l.accept().await {
            let (pb_json, landing_html, raw_list) = (pb_json.clone(), landing_html.clone(), raw_list.clone());
            tokio::spawn(async move {
                let (r, mut w) = s.into_split();
                let mut r = BufReader::new(r);
                let mut first = String::new();
                if r.read_line(&mut first).await.unwrap_or(0) == 0 {
                    return;
                }
                let mut wants_json = false;
                loop {
                    let mut line = String::new();
                    if r.read_line(&mut line).await.unwrap_or(0) == 0 || line.trim().is_empty() {
                        break;
                    }
                    let low = line.to_ascii_lowercase();
                    if low.starts_with("accept:") && low.contains("application/json") {
                        wants_json = true;
                    }
                }
                let path = first.split_whitespace().nth(1).unwrap_or("/");
                let (ct, body): (&str, Vec<u8>) = match path {
                    "/" => ("text/html", landing_html.into_bytes()),
                    "/?a1b2c3d4e5f60708" if wants_json => ("application/json", pb_json),
                    "/?a1b2c3d4e5f60708" => ("text/html", b"<html><script src='/app.js'></script></html>".to_vec()),
                    "/raw/list" => ("text/plain; charset=utf-8", raw_list.into_bytes()),
                    _ => {
                        let _ = w.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
                        return;
                    }
                };
                let head = format!("HTTP/1.1 200 OK\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                let _ = w.write_all(head.as_bytes()).await;
                let _ = w.write_all(&body).await;
            });
        }
    });

    let client = build_client_with(&ProxyConfig::default()).unwrap();
    let base_opts = |url: String, depth: u32| GrabOptions {
        start_url: url,
        depth,
        other_sites: false,
        no_parent: false,
        exts: Vec::new(),
        include: Vec::new(),
        exclude: Vec::new(),
        max_pages: 50,
        parallel: 2,
        headers: Default::default(),
        user_agent: "test".into(),
    };

    // 1. Direct PrivateBin paste URL (issue #23)
    let found = grabber::crawl(
        client.clone(),
        base_opts(format!("http://127.0.0.1:{port}/?a1b2c3d4e5f60708#{frag}"), 0),
        Arc::new(GrabProgress::default()),
        CancellationToken::new(),
        |_| {},
    )
    .await;
    let names: Vec<&str> = found.iter().map(|f| f.name.as_str()).collect();
    assert_eq!(names, vec!["game.part1.rar", "game.part2.rar"], "{found:?}");

    // 2. Deep-link crawl from landing page -> PrivateBin paste -> archive links (issue #6)
    let found = grabber::crawl(
        client.clone(),
        base_opts(format!("http://127.0.0.1:{port}/"), 1),
        Arc::new(GrabProgress::default()),
        CancellationToken::new(),
        |_| {},
    )
    .await;
    let names: Vec<&str> = found.iter().map(|f| f.name.as_str()).collect();
    assert_eq!(names, vec!["game.part1.rar", "game.part2.rar"], "{found:?}");

    // 3. Raw text/plain link list paste
    let found = grabber::crawl(
        client,
        base_opts(format!("http://127.0.0.1:{port}/raw/list"), 0),
        Arc::new(GrabProgress::default()),
        CancellationToken::new(),
        |_| {},
    )
    .await;
    let names: Vec<&str> = found.iter().map(|f| f.name.as_str()).collect();
    assert_eq!(names, vec!["patch.zip", "extras.7z"], "{found:?}");
}
