//! Site Grabber: explores a web site from a start page and collects the
//! files it links to (images, videos, music, archives, documents...).

use crate::http::SendOrdered;
use crate::config::wildcard_match;
use crate::filename;
use crate::http::request;
use crate::model::RequestHeaders;
use regex::Regex;
use reqwest::Client;
use std::collections::{HashSet, VecDeque};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone)]
pub struct GrabOptions {
    pub start_url: String,
    /// levels of pages to explore below the start page (0 = start page only)
    pub depth: u32,
    /// explore pages of other sites too (one level)
    pub other_sites: bool,
    /// don't go above the start page's folder
    pub no_parent: bool,
    /// file types to collect; empty = every file that isn't a web page
    pub exts: Vec<String>,
    /// only addresses matching one of these (* allowed); empty = all
    pub include: Vec<String>,
    /// skip addresses matching any of these
    pub exclude: Vec<String>,
    /// stop after this many pages
    pub max_pages: usize,
    /// pages explored at the same time (1-10)
    pub parallel: usize,
    pub headers: RequestHeaders,
    pub user_agent: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct FoundFile {
    pub url: String,
    pub name: String,
    pub ext: String,
    /// the link's text (used as the description)
    pub text: String,
    /// page the link was found on
    pub page: String,
}

/// Live counters for the grabber window.
#[derive(Default)]
pub struct GrabProgress {
    pub pages_done: AtomicUsize,
    pub pages_queued: AtomicUsize,
    pub files: AtomicUsize,
    pub current: Mutex<String>,
    /// pages the site didn't give (refused, not found, no answer)
    pub pages_failed: AtomicUsize,
    /// the start page has almost no links of its own but scripts: its
    /// links are made in the browser (the add-in's "Download all links"
    /// sees them, a program asking the site doesn't)
    pub made_by_scripts: std::sync::atomic::AtomicBool,
}

const PAGE_EXTS: [&str; 13] =
    ["", "html", "htm", "php", "asp", "aspx", "jsp", "shtml", "cfm", "cgi", "pl", "xhtml", "phtml"];

const BASE58_ALPHABET: &[u8; 58] = b"123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz";
/// Maximum PBKDF2 iteration count accepted for PrivateBin pastes (prevents CPU DoS).
const MAX_PRIVATEBIN_ITERATIONS: u32 = 1_000_000;
/// Maximum uncompressed size of a PrivateBin paste (8 MB, prevents zip bombs).
const MAX_PRIVATEBIN_PLAIN: usize = 8 * 1024 * 1024;

pub fn is_page_ext(ext: &str) -> bool {
    PAGE_EXTS.contains(&ext)
}

/// True when `u` matches the PrivateBin v2 paste URL shape:
/// `https://<host>/<path>?<16-hex-paste-id>#<base58-key>` (e.g. `paste.fitgirl-repacks.site`).
pub fn is_privatebin_url(u: &url::Url) -> bool {
    let Some(q) = u.query() else { return false };
    let id = q.strip_prefix("pasteid=").unwrap_or(q);
    if id.len() != 16 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
        return false;
    }
    let Some(frag) = u.fragment() else { return false };
    (32..=64).contains(&frag.len()) && frag.bytes().all(|b| BASE58_ALPHABET.contains(&b))
}

fn decode_base58_key(s: &str) -> Option<[u8; 32]> {
    if s.is_empty() {
        return None;
    }
    let mut digits: Vec<u8> = Vec::new();
    for b in s.bytes() {
        let val = BASE58_ALPHABET.iter().position(|&c| c == b)? as u32;
        let mut carry = val;
        for d in &mut digits {
            let x = (*d as u32) * 58 + carry;
            *d = (x & 0xff) as u8;
            carry = x >> 8;
        }
        while carry > 0 {
            digits.push((carry & 0xff) as u8);
            carry >>= 8;
        }
    }
    let leading_zeros = s.bytes().take_while(|&b| b == b'1').count();
    let total = leading_zeros + digits.len();
    if total > 32 {
        return None;
    }
    let mut out = [0u8; 32];
    let start = 32 - digits.len();
    for (i, &byte) in digits.iter().rev().enumerate() {
        out[start + i] = byte;
    }
    Some(out)
}

fn decode_base64(input: &str) -> Option<Vec<u8>> {
    let mut buf = Vec::with_capacity(input.len() * 3 / 4);
    let mut chunk = [0u8; 4];
    let mut n = 0usize;
    let mut saw_pad = false;
    for b in input.bytes() {
        if b.is_ascii_whitespace() {
            continue;
        }
        if saw_pad && b != b'=' {
            return None;
        }
        let v = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' => {
                saw_pad = true;
                64
            }
            _ => return None,
        };
        chunk[n] = v;
        n += 1;
        if n == 4 {
            if chunk[0] == 64 || chunk[1] == 64 {
                return None;
            }
            buf.push((chunk[0] << 2) | (chunk[1] >> 4));
            if chunk[2] != 64 {
                buf.push((chunk[1] << 4) | (chunk[2] >> 2));
                if chunk[3] != 64 {
                    buf.push((chunk[2] << 6) | chunk[3]);
                }
            } else if chunk[3] != 64 {
                return None;
            }
            n = 0;
        }
    }
    if n != 0 {
        return None;
    }
    Some(buf)
}

fn inflate_bounded(data: &[u8], limit: usize) -> Option<Vec<u8>> {
    use std::io::Read;
    let try_raw = || -> Option<Vec<u8>> {
        let mut out = Vec::new();
        flate2::read::DeflateDecoder::new(data).take((limit + 1) as u64).read_to_end(&mut out).ok()?;
        (out.len() <= limit).then_some(out)
    };
    try_raw().or_else(|| {
        let mut out = Vec::new();
        flate2::read::ZlibDecoder::new(data).take((limit + 1) as u64).read_to_end(&mut out).ok()?;
        (out.len() <= limit).then_some(out)
    })
}

/// Decrypt a PrivateBin v2 JSON response using the Base58 key from the URL fragment.
pub fn decrypt_privatebin_v2(json_bytes: &[u8], fragment: &str) -> Option<String> {
    use ring::aead::{Aad, LessSafeKey, Nonce, UnboundKey, AES_256_GCM};
    use std::num::NonZeroU32;

    let key_material = decode_base58_key(fragment)?;
    let root: serde_json::Value = serde_json::from_slice(json_bytes).ok()?;
    if root.get("v").and_then(|v| v.as_u64()) != Some(2) {
        return None;
    }
    if root.get("status").and_then(|s| s.as_i64()).unwrap_or(0) != 0 {
        return None;
    }
    let adata = root.get("adata")?;
    let spec = adata.as_array()?.first()?.as_array()?;
    if spec.len() < 8 {
        return None;
    }
    let iv = decode_base64(spec[0].as_str()?)?;
    if iv.len() != 12 {
        return None;
    }
    let salt = decode_base64(spec[1].as_str()?)?;
    if !(8..=64).contains(&salt.len()) {
        return None;
    }
    let iterations = u32::try_from(spec[2].as_u64()?).ok()?;
    if iterations == 0 || iterations > MAX_PRIVATEBIN_ITERATIONS {
        return None;
    }
    if spec[3].as_u64() != Some(256) || spec[4].as_u64() != Some(128) {
        return None;
    }
    if spec[5].as_str() != Some("aes") || spec[6].as_str() != Some("gcm") {
        return None;
    }
    let compression = spec[7].as_str().unwrap_or("");
    if !matches!(compression, "" | "none" | "zlib") {
        return None;
    }

    let mut ct = decode_base64(root.get("ct")?.as_str()?)?;
    if ct.len() < 16 || ct.len() > 4 * 1024 * 1024 {
        return None;
    }

    let mut derived = [0u8; 32];
    ring::pbkdf2::derive(
        ring::pbkdf2::PBKDF2_HMAC_SHA256,
        NonZeroU32::new(iterations)?,
        &salt,
        &key_material,
        &mut derived,
    );
    let aad = serde_json::to_vec(adata).ok()?;
    let key = LessSafeKey::new(UnboundKey::new(&AES_256_GCM, &derived).ok()?);
    let nonce = Nonce::try_assume_unique_for_key(&iv).ok()?;
    let plain = key.open_in_place(nonce, Aad::from(&aad), &mut ct).ok()?;
    let bytes = if compression == "zlib" {
        inflate_bounded(plain, MAX_PRIVATEBIN_PLAIN)?
    } else {
        if plain.len() > MAX_PRIVATEBIN_PLAIN {
            return None;
        }
        plain.to_vec()
    };
    let text = String::from_utf8(bytes).ok()?;
    if let Ok(obj) = serde_json::from_str::<serde_json::Value>(&text) {
        if let Some(paste) = obj.get("paste").and_then(|p| p.as_str()) {
            return Some(paste.to_string());
        }
    }
    Some(text)
}

fn anchor_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(r#"(?is)<a\b[^>]*?\bhref\s*=\s*(?:"([^"]*)"|'([^']*)'|([^\s>]+))[^>]*>(.*?)</a\s*>"#).unwrap()
    })
}

fn attr_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        // every attribute that may hold an address, quoted or not
        Regex::new(
            r#"(?i)[\s"'](src|href|poster|action|content|data|value|data-[a-z0-9_-]*(?:src|href|url|file|link|download|video|audio|original))\s*=\s*(?:"([^"]*)"|'([^']*)'|([^\s"'<>`]+))"#,
        )
        .unwrap()
    })
}

/// srcset="a.jpg 1x, b.jpg 2x" (pictures in several sizes: all of them)
fn srcset_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r#"(?i)\bsrcset\s*=\s*(?:"([^"]*)"|'([^']*)')"#).unwrap())
}

/// <base href="...">: the address the page's own links start from
fn base_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r#"(?i)<base\b[^>]*?\bhref\s*=\s*(?:"([^"]*)"|'([^']*)'|([^\s>]+))"#).unwrap())
}

fn tag_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"(?s)<[^>]*>").unwrap())
}

fn decode_entities(s: &str) -> String {
    s.replace("&amp;", "&")
        .replace("&#38;", "&")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&nbsp;", " ")
}

/// Every link of an HTML page as (absolute address, link text).
pub fn extract_links(html: &str, base: &str) -> Vec<(String, String)> {
    let Ok(mut base) = url::Url::parse(base) else { return Vec::new() };
    // a page that says where its links start from
    if let Some(c) = base_re().captures(html) {
        let b = c.get(1).or(c.get(2)).or(c.get(3)).map(|m| decode_entities(m.as_str().trim())).unwrap_or_default();
        if let Ok(u) = base.join(&b) {
            if matches!(u.scheme(), "http" | "https") {
                base = u;
            }
        }
    }
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    let mut push = |raw: &str, text: String| {
        let raw = decode_entities(raw.trim());
        if raw.is_empty()
            || raw.starts_with('#')
            || ["javascript:", "mailto:", "data:", "tel:", "about:"]
                .iter()
                .any(|p| raw.to_ascii_lowercase().starts_with(p))
        {
            return;
        }
        let Ok(mut u) = base.join(&raw) else { return };
        if !matches!(u.scheme(), "http" | "https") {
            return;
        }
        if !is_privatebin_url(&u) {
            u.set_fragment(None);
        }
        let s = u.to_string();
        if seen.insert(s.clone()) {
            out.push((s, text));
        }
    };
    for c in anchor_re().captures_iter(html) {
        let href = c.get(1).or(c.get(2)).or(c.get(3)).map(|m| m.as_str()).unwrap_or("");
        let text = c.get(4).map(|m| tag_re().replace_all(m.as_str(), " ").to_string()).unwrap_or_default();
        let text = decode_entities(&text).split_whitespace().collect::<Vec<_>>().join(" ");
        push(href, text);
    }
    for c in attr_re().captures_iter(html) {
        let name = c.get(1).map(|m| m.as_str().to_ascii_lowercase()).unwrap_or_default();
        let v = c.get(2).or(c.get(3)).or(c.get(4)).map(|m| m.as_str()).unwrap_or("").trim();
        // content=, value=, action= hold other things too: only a full
        // address or one from the site's root
        let loose = matches!(name.as_str(), "content" | "value" | "action" | "data");
        if (loose && !(v.starts_with("http") || v.starts_with("//") || (v.starts_with('/') && v.len() > 1))) || v.contains(' ') {
            continue;
        }
        push(v, String::new());
    }
    for c in srcset_re().captures_iter(html) {
        let v = c.get(1).or(c.get(2)).map(|m| m.as_str()).unwrap_or("");
        for part in v.split(',') {
            if let Some(u) = part.split_whitespace().next() {
                push(u, String::new());
            }
        }
    }
    // addresses written as text (lists of links in a post, a note, JSON in
    // a script): many pages have their file links only like that
    for m in text_url_re().find_iter(html) {
        let u = m.as_str().trim_end_matches(['.', ',', ';', ':', '!', '?', '\\']);
        // written inside JSON: "\/" is "/", "\u0026" is "&"
        push(&u.replace("\\/", "/").replace("\\u0026", "&"), String::new());
    }
    out
}

fn text_url_re() -> &'static regex::Regex {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| regex::Regex::new(r#"https?:(?:\\?/){2}[^\s"'<>()\[\]{}|^`]+"#).unwrap())
}

fn ext_of(u: &url::Url) -> String {
    let last = u.path_segments().and_then(|mut s| s.next_back()).unwrap_or("");
    let last = percent_encoding::percent_decode_str(last).decode_utf8_lossy().to_string();
    filename::extension(&last)
}

fn wanted_ext(opts: &GrabOptions, ext: &str) -> bool {
    if opts.exts.is_empty() {
        return !is_page_ext(ext);
    }
    opts.exts.iter().any(|e| wildcard_match(e.trim_start_matches('.'), ext))
}

fn allowed(opts: &GrabOptions, url: &str) -> bool {
    if opts.exclude.iter().any(|p| !p.is_empty() && wildcard_match(p, url)) {
        return false;
    }
    opts.include.iter().all(|p| p.is_empty()) || opts.include.iter().any(|p| !p.is_empty() && wildcard_match(p, url))
}

/// What an address gave: a page to read, or a file (its name from the server).
enum Fetched {
    Page(String, String),
    File { url: String, name: String },
}

/// The name a file answer gives itself (the server's, else its address's).
fn answer_name(resp: &reqwest::Response) -> String {
    resp.headers()
        .get(reqwest::header::CONTENT_DISPOSITION)
        .and_then(|v| v.to_str().ok())
        .and_then(filename::from_content_disposition)
        .or_else(|| filename::from_url(resp.url().as_str()))
        .map(|n| filename::sanitize(&n))
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| "download".into())
}

fn is_page_type(ct: &str) -> bool {
    ct.is_empty() || ct.contains("html") || ct.contains("xml")
}

fn is_text_paste_type(ct: &str) -> bool {
    ct.contains("text/plain") || ct.contains("text/markdown") || ct.contains("application/json")
}

fn is_same_site(host: &str, start_host: &str) -> bool {
    if host == start_host {
        return true;
    }
    let a = host.strip_prefix("www.").unwrap_or(host);
    let b = start_host.strip_prefix("www.").unwrap_or(start_host);
    if a == b {
        return true;
    }
    b.contains('.') && a.ends_with(&format!(".{b}"))
}

async fn read_body_bounded(mut resp: reqwest::Response, max_bytes: usize) -> Option<Vec<u8>> {
    let mut body = Vec::new();
    while let Some(chunk) = resp.chunk().await.ok()? {
        body.extend_from_slice(&chunk);
        if body.len() > max_bytes {
            break;
        }
    }
    Some(body)
}

async fn fetch_page(client: &Client, url: &str, opts: &GrabOptions, is_start: bool) -> Option<Fetched> {
    if let Ok(mut parsed) = url::Url::parse(url) {
        if is_privatebin_url(&parsed) {
            let fragment = parsed.fragment().unwrap_or("").to_string();
            parsed.set_fragment(None);
            let req_url = parsed.to_string();
            if let Ok(resp) = request(client, &req_url, &opts.headers, &opts.user_agent)
                .header(reqwest::header::ACCEPT, "application/json")
                .header("X-Requested-With", "JSONHttpRequest")
                .send_ordered()
                .await
            {
                if resp.status().is_success() {
                    let final_url = resp.url().to_string();
                    if let Some(body) = read_body_bounded(resp, 4 * 1024 * 1024).await {
                        if let Some(plain) = decrypt_privatebin_v2(&body, &fragment) {
                            return Some(Fetched::Page(final_url, plain));
                        }
                    }
                }
            }
        }
    }
    let resp = request(client, url, &opts.headers, &opts.user_agent).send_ordered().await.ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let ct = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    let attached = resp
        .headers()
        .get(reqwest::header::CONTENT_DISPOSITION)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.to_ascii_lowercase().contains("attachment"));
    let final_url = resp.url().to_string();
    // Raw link lists / pastes (text/plain, markdown, JSON) that aren't explicit
    // attachments: scrape them when they actually contain URLs (issues #6/#23).
    if !attached && is_text_paste_type(&ct) && (is_start || ext_of(resp.url()).is_empty()) {
        let name = filename::ensure_extension(answer_name(&resp), Some(&ct));
        let body = read_body_bounded(resp, 4 * 1024 * 1024).await?;
        let text = String::from_utf8_lossy(&body).into_owned();
        if text_url_re().is_match(&text) {
            return Some(Fetched::Page(final_url, text));
        }
        return Some(Fetched::File { url: final_url, name });
    }
    // an address with no file name of its own ("get.php?id=5", "/file/abc")
    // that answers with a file: a file (only its first bytes were read)
    if attached || !is_page_type(&ct) {
        // no extension in the name: the one of its type ("77" + application/pdf)
        let name = filename::ensure_extension(answer_name(&resp), Some(&ct));
        return Some(Fetched::File { url: final_url, name });
    }
    // read at most 4 MB of a page
    let body = read_body_bounded(resp, 4 * 1024 * 1024).await?;
    Some(Fetched::Page(final_url, String::from_utf8_lossy(&body).into_owned()))
}

/// What a link turned out to be when the server was asked.
#[derive(Debug, Clone, PartialEq)]
pub enum Checked {
    /// a file: the server's name for it and its size
    File { name: String, size: Option<u64> },
    /// a web page
    Page,
    /// no good (not found, refused...): why, in short
    Gone(String),
}

/// Ask the server what a link is, without downloading it.
pub async fn check_link(client: &Client, url: &str, headers: &RequestHeaders, ua: &str) -> Checked {
    let asked = tokio::time::timeout(std::time::Duration::from_secs(20), crate::http::probe_quick(client, url, headers, ua)).await;
    crate::http::drop_kept(url);
    match asked {
        Ok(Ok(p)) => {
            let ct = p.content_type.clone().unwrap_or_default().to_ascii_lowercase();
            if (ct.contains("html") || ct.contains("xhtml")) && p.kind == crate::model::DownloadKind::Http {
                Checked::Page
            } else {
                Checked::File { name: p.file_name.clone(), size: p.total_size }
            }
        }
        Ok(Err(e)) => Checked::Gone(format!("{e:#}").chars().take(120).collect()),
        Err(_) => Checked::Gone("no answer".into()),
    }
}

/// Worth asking the server about: an address that names no file but looks
/// like a download ("download.php?id=5", "/get/123", "?dl=1").
pub fn looks_like_download(url: &str, text: &str) -> bool {
    let l = url.to_ascii_lowercase();
    let t = text.to_lowercase();
    let words = ["download", "/dl/", "dl=", "/get/", "get.php", "file", "attachment", "/d/", "mirror", "fetch"];
    words.iter().any(|w| l.contains(w)) || ["download", "تحميل", "تنزيل"].iter().any(|w| t.contains(w))
}

/// Links beyond the levels to explore that are asked whether they are files.
const MAX_ASKED: usize = 300;

/// Explore the site and return the files found (in the order found).
pub async fn crawl(
    client: Client,
    opts: GrabOptions,
    progress: Arc<GrabProgress>,
    cancel: CancellationToken,
    on_file: impl Fn(FoundFile) + Send + Sync + 'static,
) -> Vec<FoundFile> {
    let Ok(start) = url::Url::parse(&opts.start_url) else { return Vec::new() };
    let start_host = start.host_str().unwrap_or("").to_ascii_lowercase();
    let start_dir = {
        let p = start.path();
        p[..p.rfind('/').map(|i| i + 1).unwrap_or(p.len())].to_string()
    };
    let on_file = Arc::new(on_file);
    let mut found: Vec<FoundFile> = Vec::new();
    let mut seen_files: HashSet<String> = HashSet::new();
    let mut seen_pages: HashSet<String> = HashSet::new();
    // (url, level, only to see whether it is a file)
    let mut queue: VecDeque<(String, u32, bool)> = VecDeque::new();
    queue.push_back((opts.start_url.clone(), 0, false));
    let mut asked = 0usize;
    seen_pages.insert(opts.start_url.clone());
    progress.pages_queued.store(1, Ordering::Relaxed);
    let parallel = opts.parallel.clamp(1, 10);

    while !queue.is_empty() && !cancel.is_cancelled() {
        let mut batch = Vec::new();
        while batch.len() < parallel {
            match queue.pop_front() {
                Some(item) => batch.push(item),
                None => break,
            }
        }
        let mut tasks = tokio::task::JoinSet::new();
        for (url, level, only_ask) in batch {
            let client = client.clone();
            let opts2 = opts.clone();
            if let Ok(mut c) = progress.current.lock() {
                *c = url.clone();
            }
            tasks.spawn(async move {
                let page = fetch_page(&client, &url, &opts2, level == 0).await;
                (url, level, only_ask, page)
            });
        }
        while let Some(res) = tokio::select! {
            r = tasks.join_next() => r,
            _ = cancel.cancelled() => None,
        } {
            let Ok((url, level, only_ask, page)) = res else { continue };
            progress.pages_done.fetch_add(1, Ordering::Relaxed);
            let (page_url, html) = match page {
                Some(Fetched::Page(u, h)) if !only_ask => (u, h),
                Some(Fetched::File { url: file_url, name }) => {
                    let ext = filename::extension(&name);
                    let new = seen_files.insert(url.clone()) | seen_files.insert(file_url.clone());
                    if wanted_ext(&opts, &ext) && new {
                        let f = FoundFile { url: url.clone(), name, ext, text: String::new(), page: url.clone() };
                        progress.files.fetch_add(1, Ordering::Relaxed);
                        on_file(f.clone());
                        found.push(f);
                    }
                    continue;
                }
                None => {
                    progress.pages_failed.fetch_add(1, Ordering::Relaxed);
                    continue;
                }
                _ => continue,
            };
            let links = extract_links(&html, &page_url);
            // the start page: links made in the browser by its scripts?
            if level == 0 {
                let own = links.iter().filter(|(l, _)| url::Url::parse(l).is_ok_and(|u| u.host_str().unwrap_or("").eq_ignore_ascii_case(&start_host))).count();
                let scripts = html.matches("<script").count();
                if own < 5 && scripts >= 3 {
                    progress.made_by_scripts.store(true, Ordering::Relaxed);
                }
            }
            for (link, text) in links {
                let Ok(u) = url::Url::parse(&link) else { continue };
                let host = u.host_str().unwrap_or("").to_ascii_lowercase();
                let ext = ext_of(&u);
                if !allowed(&opts, &link) {
                    continue;
                }
                if is_page_ext(&ext) && (opts.exts.is_empty() || !wanted_ext(&opts, &ext)) {
                    // a page: explore it later if it's within the limits
                    let same = is_same_site(&host, &start_host);
                    let next_level = level + 1;
                    let ok_site = same || opts.other_sites;
                    let ok_parent = !opts.no_parent || host != start_host || u.path().starts_with(&start_dir);
                    if next_level <= opts.depth
                        && ok_site
                        && ok_parent
                        && seen_pages.len() < opts.max_pages.max(1)
                        && seen_pages.insert(link.clone())
                    {
                        queue.push_back((link, next_level, false));
                        progress.pages_queued.fetch_add(1, Ordering::Relaxed);
                    } else if asked < MAX_ASKED
                        && ext.is_empty()
                        && (looks_like_download(&link, &text) || (same && asked < MAX_ASKED / 2 && !u.query().is_some_and(|q| q.len() > 120)))
                        && seen_pages.insert(link.clone())
                    {
                        // too deep to explore, but an address with no file
                        // name may be a file ("/media/123"): only asked; the
                        // ones that look like downloads first
                        asked += 1;
                        if looks_like_download(&link, &text) {
                            queue.push_front((link, next_level, true));
                        } else {
                            queue.push_back((link, next_level, true));
                        }
                        progress.pages_queued.fetch_add(1, Ordering::Relaxed);
                    } else if asked < MAX_ASKED && looks_like_download(&link, &text) && seen_pages.insert(link.clone()) {
                        // a page address (".php") that looks like a download
                        asked += 1;
                        queue.push_back((link, next_level, true));
                        progress.pages_queued.fetch_add(1, Ordering::Relaxed);
                    }
                    continue;
                }
                if wanted_ext(&opts, &ext) && seen_files.insert(link.clone()) {
                    let name = filename::from_url(&link).unwrap_or_else(|| "download".into());
                    let f = FoundFile { url: link, name, ext, text: text.clone(), page: url.clone() };
                    progress.files.fetch_add(1, Ordering::Relaxed);
                    on_file(f.clone());
                    found.push(f);
                }
            }
        }
    }
    found
}

/// File types of the grabber's ready-made filters.
pub fn template_exts(template: i32) -> Vec<String> {
    let list = match template {
        // all images
        1 => "jpg jpeg png gif webp bmp svg tif tiff ico heic",
        // all videos
        2 => "mp4 mkv avi mov wmv flv webm m4v ts 3gp mpg mpeg",
        // all music
        3 => "mp3 wav flac aac ogg m4a wma opus",
        // archives + programs
        4 => "zip rar 7z tar gz tgz bz2 xz iso exe msi apk dmg",
        // documents
        5 => "pdf doc docx xls xlsx ppt pptx txt epub",
        // every file
        _ => "",
    };
    list.split_whitespace().map(String::from).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn links_written_as_text() {
        let html = r#"<pre>Mirror 1: https://files.example/part1.rar, and https://files.example/part2.rar.</pre>
            <script>var u = "https:\/\/cdn.example\/v.mp4"; var w = "https:\/\/cdn.example\/get?id=1\u0026t=2";</script>"#;
        let links: Vec<String> = extract_links(html, "https://site/").into_iter().map(|(u, _)| u).collect();
        assert!(links.contains(&"https://files.example/part1.rar".to_string()), "{links:?}");
        assert!(links.contains(&"https://files.example/part2.rar".to_string()), "{links:?}");
        assert!(links.contains(&"https://cdn.example/v.mp4".to_string()), "{links:?}");
        assert!(links.contains(&"https://cdn.example/get?id=1&t=2".to_string()), "{links:?}");
    }

    #[test]
    fn links_from_html() {
        let html = r##"<html><body>
            <a href="files/a.pdf">Document <b>A</b></a>
            <a href='/b.pdf?x=1&amp;y=2'>B</a>
            <a href="#top">top</a> <a href="mailto:x@y.z">mail</a>
            <img src="//cdn.example.com/p.png"> <a href=page2.html>next</a>
        </body></html>"##;
        let l = extract_links(html, "https://example.com/dir/index.html");
        let urls: Vec<&str> = l.iter().map(|(u, _)| u.as_str()).collect();
        assert!(urls.contains(&"https://example.com/dir/files/a.pdf"));
        assert!(urls.contains(&"https://example.com/b.pdf?x=1&y=2"));
        assert!(urls.contains(&"https://cdn.example.com/p.png"));
        assert!(urls.contains(&"https://example.com/dir/page2.html"));
        assert!(!urls.iter().any(|u| u.contains("mailto") || u.ends_with("#top")));
        assert_eq!(l.iter().find(|(u, _)| u.ends_with("a.pdf")).unwrap().1, "Document A");
    }

    #[test]
    fn more_kinds_of_links() {
        let html = r#"<html><head><base href="https://cdn.example.com/files/">
            <meta property="og:video" content="https://v.example.com/clip.mp4">
            <meta name="description" content="a page about things"></head>
            <img srcset="small.jpg 1x, big.jpg 2x"> <video src=movie.webm></video>
            <a href=report.pdf>Report <a data-download-url="/get/zip9.zip">x</a>
            <button data-file="setup.exe">Get</button> <form action="send.php"></form> <input value="12">"#;
        let links: Vec<String> = super::extract_links(html, "https://www.example.com/page").into_iter().map(|(l, _)| l).collect();
        for want in [
            "https://cdn.example.com/files/report.pdf",
            "https://cdn.example.com/files/small.jpg",
            "https://cdn.example.com/files/big.jpg",
            "https://cdn.example.com/files/movie.webm",
            "https://cdn.example.com/get/zip9.zip",
            "https://cdn.example.com/files/setup.exe",
            "https://v.example.com/clip.mp4",
        ] {
            assert!(links.iter().any(|l| l == want), "{want} missing in {links:?}");
        }
        assert!(!links.iter().any(|l| l.contains("about%20things") || l.ends_with("/12") || l.ends_with("send.php")), "{links:?}");
    }

    fn encode_base64_for_test(bytes: &[u8]) -> String {
        const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = String::new();
        for chunk in bytes.chunks(3) {
            let b0 = chunk[0];
            let b1 = *chunk.get(1).unwrap_or(&0);
            let b2 = *chunk.get(2).unwrap_or(&0);
            out.push(T[(b0 >> 2) as usize] as char);
            out.push(T[(((b0 & 3) << 4) | (b1 >> 4)) as usize] as char);
            out.push(if chunk.len() > 1 { T[(((b1 & 0xf) << 2) | (b2 >> 6)) as usize] as char } else { '=' });
            out.push(if chunk.len() > 2 { T[(b2 & 0x3f) as usize] as char } else { '=' });
        }
        out
    }

    fn encode_base58_for_test(bytes: &[u8]) -> String {
        let mut num = bytes.to_vec();
        let mut out = Vec::new();
        while !num.is_empty() {
            let mut rem = 0u32;
            let mut next = Vec::new();
            for &b in &num {
                let acc = (rem << 8) | (b as u32);
                let q = (acc / 58) as u8;
                rem = acc % 58;
                if !next.is_empty() || q != 0 {
                    next.push(q);
                }
            }
            out.push(BASE58_ALPHABET[rem as usize] as char);
            num = next;
        }
        for &b in bytes.iter().take_while(|&&b| b == 0) {
            let _ = b;
            out.push('1');
        }
        out.into_iter().rev().collect()
    }

    #[test]
    fn privatebin_v2_roundtrip_bounds_and_fragment_preservation() {
        use ring::aead::{Aad, LessSafeKey, Nonce, UnboundKey, AES_256_GCM};
        use std::io::Write;
        use std::num::NonZeroU32;

        let key_material = [0x42u8; 32];
        let frag = encode_base58_for_test(&key_material);
        let url_str = format!("https://paste.fitgirl-repacks.site/?b77191e75aebd849#{frag}");
        let parsed = url::Url::parse(&url_str).unwrap();
        assert!(is_privatebin_url(&parsed));

        // extract_links preserves PrivateBin fragments while stripping normal ones
        let html = format!(r#"<a href="{url_str}">Paste</a><a href="https://example.com/page#section">Normal</a>"#);
        let links = extract_links(&html, "https://fitgirl-repacks.site/");
        assert!(links.iter().any(|(u, _)| u == &url_str), "{links:?}");
        assert!(links.iter().any(|(u, _)| u == "https://example.com/page"), "{links:?}");

        // Encrypt a PrivateBin v2 payload with raw deflate + AES-256-GCM + PBKDF2
        let iv = [0x11u8; 12];
        let salt = [0x22u8; 8];
        let iterations = 1000u32;
        let adata = serde_json::json!([
            [encode_base64_for_test(&iv), encode_base64_for_test(&salt), iterations, 256, 128, "aes", "gcm", "zlib"],
            "plaintext",
            0,
            0
        ]);
        let mut derived = [0u8; 32];
        ring::pbkdf2::derive(ring::pbkdf2::PBKDF2_HMAC_SHA256, NonZeroU32::new(iterations).unwrap(), &salt, &key_material, &mut derived);
        let plain_json = r#"{"paste":"https://cdn.example/part01.rar\nhttps://cdn.example/part02.rar"}"#;
        let mut enc = flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::default());
        enc.write_all(plain_json.as_bytes()).unwrap();
        let mut buf = enc.finish().unwrap();
        let key = LessSafeKey::new(UnboundKey::new(&AES_256_GCM, &derived).unwrap());
        let aad = serde_json::to_vec(&adata).unwrap();
        key.seal_in_place_append_tag(Nonce::try_assume_unique_for_key(&iv).unwrap(), Aad::from(&aad), &mut buf).unwrap();
        let payload = serde_json::json!({
            "status": 0,
            "v": 2,
            "adata": adata,
            "ct": encode_base64_for_test(&buf),
        });
        let raw = serde_json::to_vec(&payload).unwrap();

        let decrypted = decrypt_privatebin_v2(&raw, &frag).expect("should decrypt");
        assert_eq!(decrypted, "https://cdn.example/part01.rar\nhttps://cdn.example/part02.rar");

        // Wrong key fails
        let wrong_frag = encode_base58_for_test(&[0x99u8; 32]);
        assert!(decrypt_privatebin_v2(&raw, &wrong_frag).is_none());

        // Excessive PBKDF2 iterations rejected without spinning
        let mut dos = payload.clone();
        dos["adata"][0][2] = serde_json::json!(99_999_999u64);
        assert!(decrypt_privatebin_v2(&serde_json::to_vec(&dos).unwrap(), &frag).is_none());
    }
}
