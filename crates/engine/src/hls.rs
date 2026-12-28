//! HLS (.m3u8) video streams: download every part with several connections,
//! decrypt AES-128 parts when needed, then join them into one video file.
//!
//! DRM protected streams (SAMPLE-AES, Widevine, FairPlay...) are refused on
//! purpose. Live streams (no #EXT-X-ENDLIST) are refused too.

use crate::http::{client_for, parse_content_range, request, ConnGuard, HttpStatus, NetDrop, Progress, SendOrdered, Shared};
use crate::http_download::Cancelled;
use crate::m3u8::{self, best_variant, parse_master, parse_media, InitMap};
use crate::model::{fmt_size, RequestHeaders};
use crate::ytdlp::{BrowserCookie, YtInfo, YtOption};
use anyhow::{anyhow, bail, Context};
use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

#[derive(Clone)]
pub struct HlsJob {
    pub url: String,
    pub headers: RequestHeaders,
    pub user_agent: String,
    /// final output file (written as .sgpart first by the caller)
    pub output: PathBuf,
    pub temp_dir: PathBuf,
    pub connections: u32,
    pub retries: u32,
    pub limiter: Arc<crate::limiter::SpeedLimiter>,
    /// only the parts that play between these seconds ("Download a part")
    pub clip: Option<(f64, f64)>,
}

/// Configurable timeouts and byte-size limits for HLS fetches.
#[derive(Debug, Clone, Copy)]
pub struct HlsLimits {
    pub headers_timeout: Duration,
    pub stall_timeout: Duration,
    pub max_playlist_bytes: u64,
    pub max_key_bytes: u64,
    pub max_init_bytes: u64,
    pub max_segment_bytes: u64,
}

impl Default for HlsLimits {
    fn default() -> Self {
        Self {
            headers_timeout: Duration::from_secs(20),
            stall_timeout: Duration::from_secs(20),
            max_playlist_bytes: m3u8::MAX_PLAYLIST_BYTES as u64,
            max_key_bytes: 1024,
            max_init_bytes: 16 * 1024 * 1024,
            max_segment_bytes: 128 * 1024 * 1024,
        }
    }
}

/// Non-retryable size limit violation.
#[derive(Debug)]
struct Oversized(String);
impl std::fmt::Display for Oversized {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for Oversized {}

/// Streaming AES-128 CBC decryptor with PKCS#7 unpadding at EOF.
struct StreamAes128 {
    dec: cbc::Decryptor<aes::Aes128>,
    pending: Vec<u8>,
}

impl StreamAes128 {
    fn new(key: &[u8], iv: &[u8; 16]) -> anyhow::Result<Self> {
        use cbc::cipher::KeyIvInit;
        let dec = cbc::Decryptor::<aes::Aes128>::new_from_slices(key, iv)
            .map_err(|_| anyhow!("invalid AES key length"))?;
        Ok(Self { dec, pending: Vec::new() })
    }

    /// Decrypt all complete non-final 16-byte blocks, keeping the trailing
    /// 1..=16 bytes buffered so `finish()` can unpad PKCS#7 at EOF.
    fn push(&mut self, data: &[u8]) -> Option<Vec<u8>> {
        use cbc::cipher::BlockDecryptMut;
        if data.is_empty() {
            return None;
        }
        self.pending.extend_from_slice(data);
        let full_blocks = self.pending.len().saturating_sub(1) / 16;
        if full_blocks == 0 {
            return None;
        }
        let take = full_blocks * 16;
        let mut out = Vec::with_capacity(take);
        for chunk in self.pending[..take].chunks_exact(16) {
            let mut block = cbc::cipher::Block::<cbc::Decryptor<aes::Aes128>>::default();
            block.copy_from_slice(chunk);
            self.dec.decrypt_block_mut(&mut block);
            out.extend_from_slice(&block);
        }
        self.pending.drain(..take);
        Some(out)
    }

    fn finish(mut self) -> anyhow::Result<Vec<u8>> {
        use cbc::cipher::{block_padding::Pkcs7, BlockDecryptMut};
        if self.pending.len() != 16 {
            bail!("could not decrypt stream part");
        }
        let len = self
            .dec
            .decrypt_padded_mut::<Pkcs7>(&mut self.pending)
            .map_err(|_| anyhow!("could not decrypt stream part"))?
            .len();
        self.pending.truncate(len);
        Ok(self.pending)
    }
}

async fn send_with_timeout(
    shared: &Shared,
    job: &HlsJob,
    url: &str,
    range: Option<(u64, u64)>,
    max_bytes: u64,
    headers_timeout: Duration,
    cancel: &CancellationToken,
) -> anyhow::Result<(reqwest::Response, String, bool)> {
    let mut rb = request(&client_for(&shared.client(), url), url, &job.headers, &job.user_agent);
    if let Some((off, len)) = range {
        if len == 0 {
            bail!("invalid empty HLS byte range");
        }
        if len > max_bytes {
            return Err(Oversized(format!("HLS resource exceeds {max_bytes} byte limit")).into());
        }
        let last = off
            .checked_add(len)
            .and_then(|end| end.checked_sub(1))
            .ok_or_else(|| anyhow!("HLS byte range overflow"))?;
        rb = rb.header(reqwest::header::RANGE, format!("bytes={off}-{last}"));
    }

    let resp = tokio::select! {
        r = tokio::time::timeout(headers_timeout, rb.send_ordered()) => match r {
            Ok(r) => r?,
            Err(_) => return Err(NetDrop("the server did not answer (timed out)").into()),
        },
        _ = cancel.cancelled() => return Err(Cancelled.into()),
    };

    if !resp.status().is_success() {
        return Err(HttpStatus(resp.status().as_u16()).into());
    }
    let partial = resp.status() == reqwest::StatusCode::PARTIAL_CONTENT;
    let final_url = resp.url().to_string();

    if let Some((off, len)) = range {
        let req_last = off + len - 1;
        if partial {
            let raw = resp
                .headers()
                .get(reqwest::header::CONTENT_RANGE)
                .and_then(|v| v.to_str().ok())
                .ok_or_else(|| anyhow!("server returned missing Content-Range for HLS byte range"))?;
            let cr = parse_content_range(raw)
                .ok_or_else(|| anyhow!("server returned invalid Content-Range for HLS byte range"))?;
            if cr.start != off || cr.end != req_last {
                bail!(
                    "server returned mismatched Content-Range ({}-{} instead of {off}-{req_last})",
                    cr.start,
                    cr.end
                );
            }
            if let Some(cl) = resp.content_length() {
                if cl != len {
                    bail!("server returned mismatched Content-Length {cl} for {len}-byte HLS range");
                }
            }
        } else {
            let need_end = off
                .checked_add(len)
                .ok_or_else(|| anyhow!("HLS byte range overflow"))?;
            if need_end > max_bytes {
                return Err(Oversized(format!("HLS un-ranged response exceeds {max_bytes} byte limit")).into());
            }
            if resp.content_length().is_some_and(|cl| cl < need_end) {
                bail!("a part of the stream is shorter than its list says");
            }
        }
    } else if resp.content_length().is_some_and(|cl| cl > max_bytes) {
        return Err(Oversized(format!("HLS response exceeds {max_bytes} byte limit")).into());
    }

    Ok((resp, final_url, partial))
}

async fn acquire_rate(limiter: &crate::limiter::SpeedLimiter, bytes: usize, cancel: &CancellationToken) -> anyhow::Result<()> {
    tokio::select! {
        _ = limiter.acquire(bytes) => Ok(()),
        _ = cancel.cancelled() => Err(Cancelled.into()),
    }
}

async fn fetch_bounded_vec(
    shared: &Shared,
    job: &HlsJob,
    url: &str,
    range: Option<(u64, u64)>,
    max_bytes: u64,
    limits: HlsLimits,
    cancel: &CancellationToken,
) -> anyhow::Result<(Vec<u8>, String)> {
    let (mut resp, final_url, partial) =
        send_with_timeout(shared, job, url, range, max_bytes, limits.headers_timeout, cancel).await?;
    let mut out = Vec::new();
    let mut wire_pos = 0u64;

    loop {
        let chunk = tokio::select! {
            r = tokio::time::timeout(limits.stall_timeout, resp.chunk()) => match r {
                Ok(r) => r?,
                Err(_) => return Err(NetDrop("connection timed out").into()),
            },
            _ = cancel.cancelled() => return Err(Cancelled.into()),
        };
        let Some(chunk) = chunk else { break };

        if let Some((off, len)) = range {
            if partial {
                if out.len() as u64 + chunk.len() as u64 > len {
                    bail!("server sent more bytes than requested for HLS byte range");
                }
                out.extend_from_slice(&chunk);
                if out.len() as u64 >= len {
                    break;
                }
            } else {
                let target_end = off + len;
                let c_start = wire_pos;
                let c_end = wire_pos.saturating_add(chunk.len() as u64);
                wire_pos = c_end;
                if c_end > off && c_start < target_end {
                    let s = off.saturating_sub(c_start) as usize;
                    let e = (target_end.min(c_end) - c_start) as usize;
                    out.extend_from_slice(&chunk[s..e]);
                }
                if wire_pos >= target_end {
                    break;
                }
            }
        } else {
            if (out.len() as u64).saturating_add(chunk.len() as u64) > max_bytes {
                return Err(Oversized(format!("HLS response exceeds {max_bytes} byte limit")).into());
            }
            out.extend_from_slice(&chunk);
        }
    }

    if let Some((_, len)) = range {
        if partial {
            if out.len() as u64 != len {
                return Err(NetDrop("a part of the stream came incomplete").into());
            }
        } else if out.len() as u64 != len {
            bail!("a part of the stream is shorter than its list says");
        }
    }

    Ok((out, final_url))
}

async fn fetch_text(
    shared: &Shared,
    job: &HlsJob,
    url: &str,
    max_bytes: u64,
    limits: HlsLimits,
    cancel: &CancellationToken,
) -> anyhow::Result<(String, String)> {
    let (b, at) = fetch_bounded_vec(shared, job, url, None, max_bytes, limits, cancel).await?;
    Ok((String::from_utf8_lossy(&b).into_owned(), at))
}

#[allow(clippy::too_many_arguments)]
async fn fetch_to_part_file(
    shared: &Shared,
    job: &HlsJob,
    part: &m3u8::Part,
    key_bytes: Option<&[u8]>,
    part_path: &Path,
    meta_path: &Path,
    fingerprint: &str,
    limits: HlsLimits,
    cancel: &CancellationToken,
) -> anyhow::Result<u64> {
    let (mut resp, _, partial) = send_with_timeout(
        shared,
        job,
        &part.url,
        part.range,
        limits.max_segment_bytes,
        limits.headers_timeout,
        cancel,
    )
    .await?;

    let mut aes = match (&part.key, key_bytes) {
        (Some(k), Some(kb)) => {
            let iv = k.iv.unwrap_or_else(|| (part.sequence as u128).to_be_bytes());
            Some(StreamAes128::new(kb, &iv)?)
        }
        (Some(_), None) => bail!("missing key"),
        (None, _) => None,
    };

    let tmp = part_path.with_extension("tmp");
    let mut file = tokio::fs::File::create(&tmp).await?;
    let mut wire_pos = 0u64;
    let mut received = 0u64;
    let mut written = 0u64;

    let stream_res: anyhow::Result<()> = async {
        loop {
            let chunk = tokio::select! {
                r = tokio::time::timeout(limits.stall_timeout, resp.chunk()) => match r {
                    Ok(r) => r?,
                    Err(_) => return Err(NetDrop("connection timed out").into()),
                },
                _ = cancel.cancelled() => return Err(Cancelled.into()),
            };
            let Some(chunk) = chunk else { break };

            let slice: &[u8] = if let Some((off, len)) = part.range {
                if partial {
                    if received.saturating_add(chunk.len() as u64) > len {
                        bail!("server sent more bytes than requested for HLS byte range");
                    }
                    received += chunk.len() as u64;
                    &chunk
                } else {
                    let target_end = off + len;
                    let c_start = wire_pos;
                    let c_end = wire_pos.saturating_add(chunk.len() as u64);
                    wire_pos = c_end;
                    if c_end > off && c_start < target_end {
                        let s = off.saturating_sub(c_start) as usize;
                        let e = (target_end.min(c_end) - c_start) as usize;
                        received += (e - s) as u64;
                        &chunk[s..e]
                    } else if wire_pos >= target_end {
                        break;
                    } else {
                        continue;
                    }
                }
            } else {
                if received.saturating_add(chunk.len() as u64) > limits.max_segment_bytes {
                    return Err(Oversized(format!(
                        "HLS segment exceeds {} byte limit",
                        limits.max_segment_bytes
                    ))
                    .into());
                }
                received += chunk.len() as u64;
                &chunk
            };

            acquire_rate(&shared.limiter, slice.len(), cancel).await?;
            acquire_rate(&job.limiter, slice.len(), cancel).await?;

            if let Some(dec) = aes.as_mut() {
                if let Some(plain) = dec.push(slice) {
                    file.write_all(&plain).await?;
                    written += plain.len() as u64;
                }
            } else {
                file.write_all(slice).await?;
                written += slice.len() as u64;
            }

            if let Some((off, len)) = part.range {
                let done_range = if partial { received >= len } else { wire_pos >= off + len };
                if done_range {
                    break;
                }
            }
        }

        if let Some((_, len)) = part.range {
            if partial && received != len {
                return Err(NetDrop("a part of the stream came incomplete").into());
            }
            if !partial && received != len {
                bail!("a part of the stream is shorter than its list says");
            }
        }

        if let Some(dec) = aes.take() {
            let tail = dec.finish()?;
            if !tail.is_empty() {
                file.write_all(&tail).await?;
                written += tail.len() as u64;
            }
        }

        file.flush().await?;
        file.sync_data().await?;
        Ok(())
    }
    .await;

    // Ensure the OS file handle is closed before renaming or deleting on Windows.
    let std_file = file.into_std().await;
    drop(std_file);

    if let Err(e) = stream_res {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }

    if let Err(e) = std::fs::rename(&tmp, part_path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e.into());
    }

    let meta_tmp = meta_path.with_extension("meta.tmp");
    let meta_body = format!("{fingerprint}\n{written}\n");
    let meta_res = (|| -> std::io::Result<()> {
        let mut mf = std::fs::File::create(&meta_tmp)?;
        mf.write_all(meta_body.as_bytes())?;
        mf.sync_data()?;
        drop(mf);
        std::fs::rename(&meta_tmp, meta_path)?;
        Ok(())
    })();
    if let Err(e) = meta_res {
        let _ = std::fs::remove_file(&meta_tmp);
        let _ = std::fs::remove_file(part_path);
        return Err(e.into());
    }

    Ok(written)
}

fn part_file(dir: &Path, i: usize) -> PathBuf {
    dir.join(format!("{i:06}.part"))
}

fn part_meta_file(dir: &Path, i: usize) -> PathBuf {
    dir.join(format!("{i:06}.meta"))
}

fn segment_fingerprint(
    media_url: &str,
    index: usize,
    part: &m3u8::Part,
    key_hash: Option<&[u8]>,
    init_hash: Option<&[u8]>,
) -> String {
    let mut ctx = ring::digest::Context::new(&ring::digest::SHA256);
    let feed_bytes = |c: &mut ring::digest::Context, b: &[u8]| {
        c.update(&(b.len() as u64).to_le_bytes());
        c.update(b);
    };
    let feed_range = |c: &mut ring::digest::Context, r: Option<(u64, u64)>| match r {
        Some((off, len)) => {
            c.update(&[1]);
            c.update(&off.to_le_bytes());
            c.update(&len.to_le_bytes());
        }
        None => c.update(&[0]),
    };

    feed_bytes(&mut ctx, b"hls-seg-v2");
    feed_bytes(&mut ctx, media_url.as_bytes());
    ctx.update(&(index as u64).to_le_bytes());
    ctx.update(&part.sequence.to_le_bytes());
    feed_bytes(&mut ctx, part.url.as_bytes());
    feed_range(&mut ctx, part.range);
    match &part.key {
        Some(k) => {
            ctx.update(&[1]);
            feed_bytes(&mut ctx, k.uri.as_bytes());
            match k.iv {
                Some(iv) => {
                    ctx.update(&[1]);
                    ctx.update(&iv);
                }
                None => ctx.update(&[0]),
            }
            feed_bytes(&mut ctx, key_hash.unwrap_or(&[]));
        }
        None => ctx.update(&[0]),
    }
    match &part.map {
        Some(m) => {
            ctx.update(&[1]);
            feed_bytes(&mut ctx, m.url.as_bytes());
            feed_range(&mut ctx, m.range);
            feed_bytes(&mut ctx, init_hash.unwrap_or(&[]));
        }
        None => ctx.update(&[0]),
    }

    ctx.finish().as_ref().iter().map(|b| format!("{b:02x}")).collect()
}

fn verify_saved_part(part: &Path, meta: &Path, expected_fp: &str) -> Option<u64> {
    let text = std::fs::read_to_string(meta).ok()?;
    let mut lines = text.lines();
    let fp = lines.next()?.trim();
    let len: u64 = lines.next()?.trim().parse().ok()?;
    if lines.next().is_some() || fp != expected_fp {
        return None;
    }
    let disk_len = std::fs::metadata(part).ok()?.len();
    (disk_len == len).then_some(len)
}

/// Whether a URL path clearly points to an HLS playlist (`.m3u8`).
pub fn is_hls_url(url: &str) -> bool {
    let path = url.split(&['?', '#'][..]).next().unwrap_or("");
    path.to_ascii_lowercase().ends_with(".m3u8")
}

/// Build an HTTP `Cookie` header from browser cookies strictly matching
/// `target_url`'s host, scheme (`secure`), and path.
pub fn cookie_header_for_url(cookies: &[BrowserCookie], target_url: &str) -> Option<String> {
    let parsed = url::Url::parse(target_url).ok()?;
    let scheme = parsed.scheme();
    if scheme != "http" && scheme != "https" {
        return None;
    }
    let host = parsed.host_str()?.to_ascii_lowercase();
    let url_path = parsed.path();
    let mut pairs = Vec::new();
    for c in cookies {
        if c.name.is_empty()
            || c.name.contains(['\r', '\n', ';', '\0', '='])
            || c.name.chars().any(char::is_whitespace)
            || c.value.contains(['\r', '\n', ';', '\0'])
        {
            continue;
        }
        if c.secure && scheme != "https" {
            continue;
        }
        let dom = c.domain.trim().trim_start_matches('.').to_ascii_lowercase();
        if dom.is_empty() {
            continue;
        }
        if host != dom && !host.ends_with(&format!(".{dom}")) {
            continue;
        }
        let cpath = c.path.trim();
        if !cpath.is_empty() && cpath != "/" {
            let trimmed = cpath.trim_end_matches('/');
            if url_path != trimmed && !url_path.starts_with(&format!("{trimmed}/")) {
                continue;
            }
        }
        pairs.push(format!("{}={}", c.name, c.value));
    }
    (!pairs.is_empty()).then(|| pairs.join("; "))
}

fn codec_from_hls(codecs: Option<&str>) -> &'static str {
    let Some(raw) = codecs else { return "" };
    for tok in raw.split(',').map(|s| s.trim().to_ascii_lowercase()) {
        if tok.starts_with("av01") {
            return "AV1";
        }
        if tok.starts_with("hvc1") || tok.starts_with("hev1") {
            return "HEVC";
        }
        if tok.starts_with("vp09") || tok.starts_with("vp9") {
            return "VP9";
        }
        if tok.starts_with("avc1") || tok.starts_with("avc3") {
            return "H.264";
        }
    }
    ""
}

fn title_from_hls_url(url: &str) -> String {
    let Ok(parsed) = url::Url::parse(url) else {
        return "video".into();
    };
    let generic = ["master", "index", "playlist", "manifest", "chunklist", "stream", "video"];
    let segs: Vec<&str> = parsed
        .path_segments()
        .map(|s| s.filter(|p| !p.is_empty()).collect())
        .unwrap_or_default();
    for seg in segs.iter().rev() {
        let stem = seg.strip_suffix(".m3u8").or_else(|| seg.strip_suffix(".M3U8")).unwrap_or(seg);
        let clean = crate::filename::sanitize(stem);
        let lower = clean.to_ascii_lowercase();
        if !clean.is_empty() && !generic.contains(&lower.as_str()) {
            return clean;
        }
    }
    "video".into()
}

fn same_cookie_origin(from: &str, to: &str) -> bool {
    let (Ok(a), Ok(b)) = (url::Url::parse(from), url::Url::parse(to)) else {
        return false;
    };
    let downgraded = a.scheme() == "https" && b.scheme() != "https";
    !downgraded
        && a.host_str().map(str::to_ascii_lowercase) == b.host_str().map(str::to_ascii_lowercase)
        && a.port_or_known_default() == b.port_or_known_default()
}

/// Resolve an HLS master (or media) playlist into selectable download options
/// with estimated file sizes and matched separate audio tracks.
pub async fn resolve_master(
    shared: &Shared,
    url: &str,
    headers: &RequestHeaders,
    user_agent: &str,
    cancel: &CancellationToken,
) -> anyhow::Result<YtInfo> {
    resolve_master_with_limits(shared, url, headers, None, user_agent, HlsLimits::default(), cancel).await
}

/// Same as [`resolve_master`], with explicit timeouts, streaming size bounds,
/// and optional raw `browser_cookies` re-scoped independently per fetch target.
pub async fn resolve_master_with_limits(
    shared: &Shared,
    url: &str,
    headers: &RequestHeaders,
    browser_cookies: Option<&[BrowserCookie]>,
    user_agent: &str,
    limits: HlsLimits,
    cancel: &CancellationToken,
) -> anyhow::Result<YtInfo> {
    let mut master_headers = headers.clone();
    if let Some(list) = browser_cookies {
        master_headers.cookies = cookie_header_for_url(list, url);
        master_headers.extra.retain(|(k, _)| !k.eq_ignore_ascii_case("cookie"));
    }
    let job = HlsJob {
        url: url.to_string(),
        headers: master_headers,
        user_agent: user_agent.to_string(),
        output: PathBuf::new(),
        temp_dir: PathBuf::new(),
        connections: 1,
        retries: 0,
        limiter: Arc::new(crate::limiter::SpeedLimiter::new(0)),
        clip: None,
    };
    let (text, final_url) = fetch_text(shared, &job, url, limits.max_playlist_bytes, limits, cancel)
        .await
        .context("could not load HLS playlist")?;
    if !text.trim_start().starts_with("#EXTM3U") {
        bail!("not a valid HLS playlist");
    }
    let opt_headers: Vec<(String, String)> = headers
        .referer
        .as_ref()
        .map(|r| vec![("Referer".into(), r.clone())])
        .unwrap_or_default();
    let title = title_from_hls_url(&final_url);

    let master = parse_master(&final_url, &text)?;
    if master.variants.is_empty() {
        let pl = parse_media(&final_url, &text)?;
        if pl.parts.is_empty() {
            bail!("the playlist has no parts");
        }
        let duration = pl.duration().round() as u64;
        return Ok(YtInfo {
            title,
            site: "HLS".into(),
            options: vec![YtOption {
                key: "video|MP4".into(),
                label: "Video · MP4".into(),
                sub: String::new(),
                quality: "video".into(),
                video_url: final_url,
                audio_url: None,
                ext: "mp4".into(),
                size: 0,
                headers: opt_headers,
                tag: String::new(),
                codec: String::new(),
                duration,
                kbps: 0,
            }],
            subtitles: Vec::new(),
            chapters: Vec::new(),
        });
    }

    let mut variants = master.variants;
    variants.sort_by(|a, b| {
        b.height
            .cmp(&a.height)
            .then_with(|| {
                b.frame_rate
                    .unwrap_or(0.0)
                    .partial_cmp(&a.frame_rate.unwrap_or(0.0))
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
            .then_with(|| {
                b.average_bandwidth
                    .unwrap_or(b.bandwidth)
                    .cmp(&a.average_bandwidth.unwrap_or(a.bandwidth))
            })
    });

    // Best-effort probe of the first variant playlist for total duration (and DRM check).
    // Cookies are re-scoped to the variant URL (or dropped on cross-host/port/downgrade)
    // so master-scoped cookies are never sent to a different CDN host.
    let mut duration = 0u64;
    if let Some(first) = variants.first() {
        let mut probe_headers = headers.clone();
        if let Some(list) = browser_cookies {
            probe_headers.cookies = cookie_header_for_url(list, &first.url);
            probe_headers.extra.retain(|(k, _)| !k.eq_ignore_ascii_case("cookie"));
        } else if !same_cookie_origin(url, &final_url) || !same_cookie_origin(url, &first.url) {
            probe_headers.cookies = None;
            probe_headers.extra.retain(|(k, _)| !k.eq_ignore_ascii_case("cookie"));
        }
        let probe_job = HlsJob {
            url: first.url.clone(),
            headers: probe_headers,
            ..job
        };
        if let Ok((media_text, media_url)) = fetch_text(shared, &probe_job, &first.url, limits.max_playlist_bytes, limits, cancel).await {
            if media_text.trim_start().starts_with("#EXTM3U") {
                match parse_media(&media_url, &media_text) {
                    Ok(pl) => duration = pl.duration().round() as u64,
                    Err(e) if e.to_string().contains("DRM") => return Err(e),
                    Err(_) => {}
                }
            }
        }
    }

    let mut options = Vec::new();
    let mut seen_keys = HashSet::new();
    for v in variants {
        let bw = v.average_bandwidth.unwrap_or(v.bandwidth);
        let kbps = bw / 1000;
        let fps = v.frame_rate.map(|f| f.round() as u64).unwrap_or(0);
        let q = if v.height > 0 {
            if fps > 30 {
                format!("{}p{fps}", v.height)
            } else {
                format!("{}p", v.height)
            }
        } else if kbps > 0 {
            format!("{kbps}k")
        } else {
            "Video".into()
        };
        let codec = codec_from_hls(v.codecs.as_deref());
        let key = if !codec.is_empty() && codec != "H.264" {
            format!("{q}|MP4 {codec}")
        } else {
            format!("{q}|MP4")
        };
        if !seen_keys.insert(key.clone()) {
            continue;
        }
        let tag = crate::ytdlp::quality_tag(v.height);
        let named = if tag.is_empty() { q.clone() } else { format!("{q} {tag}") };
        let codec_suffix = if codec == "AV1" { " AV1" } else { "" };
        let size = if duration > 0 && bw > 0 { bw.saturating_mul(duration) / 8 } else { 0 };
        let sub = if size > 0 {
            format!("~{}", fmt_size(size))
        } else if kbps > 0 {
            format!("{kbps} kbps")
        } else {
            String::new()
        };
        options.push(YtOption {
            key,
            label: format!("{named} · MP4{codec_suffix}"),
            sub,
            quality: q,
            video_url: v.url,
            audio_url: v.audio_url,
            ext: "mp4".into(),
            size,
            headers: opt_headers.clone(),
            tag: tag.into(),
            codec: codec.into(),
            duration,
            kbps,
        });
    }

    if let Some(audio) = master
        .audios
        .iter()
        .max_by_key(|a| (a.default as u8) * 2 + (a.autoselect as u8))
    {
        options.push(YtOption {
            key: "audio|M4A".into(),
            label: if !audio.name.is_empty() {
                format!("Audio only · {} (M4A)", audio.name)
            } else {
                "Audio only · M4A".into()
            },
            sub: String::new(),
            quality: "audio".into(),
            video_url: audio.url.clone(),
            audio_url: None,
            ext: "m4a".into(),
            size: 0,
            headers: opt_headers,
            tag: String::new(),
            codec: String::new(),
            duration,
            kbps: 0,
        });
    }

    if options.is_empty() {
        bail!("no downloadable video variant found in HLS playlist");
    }

    Ok(YtInfo {
        title,
        site: "HLS".into(),
        options,
        subtitles: Vec::new(),
        chapters: Vec::new(),
    })
}

/// Resolve an HLS master (or media) playlist with a wall-clock timeout.
pub async fn resolve_master_timeout(
    shared: &Shared,
    url: &str,
    headers: &RequestHeaders,
    browser_cookies: Option<&[BrowserCookie]>,
    user_agent: &str,
    timeout: Duration,
) -> anyhow::Result<YtInfo> {
    let cancel = CancellationToken::new();
    match tokio::time::timeout(
        timeout,
        resolve_master_with_limits(shared, url, headers, browser_cookies, user_agent, HlsLimits::default(), &cancel),
    )
    .await
    {
        Ok(r) => r,
        Err(_) => {
            cancel.cancel();
            bail!("timed out reading HLS playlist")
        }
    }
}

/// Gets the stream (or only the parts of `job.clip`) into `job.output`.
/// Gives when the first part it took starts in the stream (seconds; 0
/// without a clip): the clip starts that much later in the file.
pub async fn run(
    shared: Arc<Shared>,
    job: HlsJob,
    progress: Arc<Progress>,
    cancel: CancellationToken,
) -> anyhow::Result<f64> {
    run_with_limits(shared, job, progress, cancel, HlsLimits::default()).await
}

/// Same as [`run`], with explicit timeouts and streaming size bounds.
pub async fn run_with_limits(
    shared: Arc<Shared>,
    job: HlsJob,
    progress: Arc<Progress>,
    cancel: CancellationToken,
    limits: HlsLimits,
) -> anyhow::Result<f64> {
    let job = Arc::new(job);
    // 1. playlist (follow a master playlist to its best quality)
    // the addresses in a list are relative to where it came from in the end
    let (mut text, mut url) = fetch_text(&shared, &job, &job.url, limits.max_playlist_bytes, limits, &cancel)
        .await
        .context("could not load playlist")?;
    if !text.trim_start().starts_with("#EXTM3U") {
        bail!("not a valid HLS playlist");
    }
    if text.contains("#EXT-X-STREAM-INF") {
        let variant = best_variant(&url, &text)?.ok_or_else(|| anyhow!("no video variant found"))?;
        (text, url) = fetch_text(&shared, &job, &variant, limits.max_playlist_bytes, limits, &cancel)
            .await
            .context("could not load variant playlist")?;
    }
    let playlist = parse_media(&url, &text)?;
    if !playlist.ended {
        bail!("live streams are not supported (the playlist has no end)");
    }
    if playlist.parts.is_empty() {
        bail!("the playlist has no parts");
    }
    // a part of the video: only the parts that play then
    let (chosen, first_at) = match job.clip {
        Some((a, b)) => {
            let (c, at) = playlist.parts_between(a, b);
            if c.is_empty() {
                bail!("the part asked for is after the end of the video");
            }
            (c, at)
        }
        None => ((0..playlist.parts.len()).collect(), 0.0),
    };
    std::fs::create_dir_all(&job.temp_dir)?;

    // 2. keys & initialization maps (only for chosen segments)
    let mut keys: HashMap<String, Vec<u8>> = HashMap::new();
    let mut init_maps: HashMap<InitMap, Vec<u8>> = HashMap::new();
    for p in chosen.iter().map(|&i| &playlist.parts[i]) {
        if let Some(k) = &p.key {
            if !keys.contains_key(&k.uri) {
                let (bytes, _) =
                    fetch_bounded_vec(&shared, &job, &k.uri, None, limits.max_key_bytes, limits, &cancel)
                        .await
                        .context("could not load key")?;
                if bytes.len() != 16 {
                    bail!("invalid AES key length");
                }
                keys.insert(k.uri.clone(), bytes);
            }
        }
        if let Some(m) = &p.map {
            if !init_maps.contains_key(m) {
                let (bytes, _) =
                    fetch_bounded_vec(&shared, &job, &m.url, m.range, limits.max_init_bytes, limits, &cancel)
                        .await
                        .context("could not load initialization map")?;
                init_maps.insert(m.clone(), bytes);
            }
        }
    }
    let keys = Arc::new(keys);
    let init_maps = Arc::new(init_maps);
    let parts = Arc::new(playlist.parts);
    let chosen = Arc::new(chosen);

    let key_digests: HashMap<&str, ring::digest::Digest> = keys
        .iter()
        .map(|(u, b)| (u.as_str(), ring::digest::digest(&ring::digest::SHA256, b)))
        .collect();
    let init_digests: HashMap<&InitMap, ring::digest::Digest> = init_maps
        .iter()
        .map(|(m, b)| (m, ring::digest::digest(&ring::digest::SHA256, b)))
        .collect();
    // 3. Validate existing saved parts by segment identity before reusing them.
    let total = chosen.len();
    progress.parts_total.store(total as u32, Ordering::Relaxed);
    let chosen_set: HashSet<usize> = chosen.iter().copied().collect();
    let mut reusable: HashSet<usize> = HashSet::new();
    let mut fingerprints: HashMap<usize, String> = HashMap::with_capacity(total);
    let mut done_bytes = 0u64;
    let mut done = 0u32;
    for &i in chosen.iter() {
        let ppath = part_file(&job.temp_dir, i);
        let mpath = part_meta_file(&job.temp_dir, i);
        let key_hash = parts[i].key.as_ref().and_then(|k| key_digests.get(k.uri.as_str())).map(|d| d.as_ref());
        let init_hash = parts[i].map.as_ref().and_then(|m| init_digests.get(m)).map(|d| d.as_ref());
        let fp = segment_fingerprint(&url, i, &parts[i], key_hash, init_hash);
        if let Some(len) = verify_saved_part(&ppath, &mpath, &fp) {
            reusable.insert(i);
            done += 1;
            done_bytes += len;
        } else {
            let _ = std::fs::remove_file(&ppath);
            let _ = std::fs::remove_file(&mpath);
            let _ = std::fs::remove_file(ppath.with_extension("tmp"));
            let _ = std::fs::remove_file(mpath.with_extension("meta.tmp"));
        }
        fingerprints.insert(i, fp);
    }
    if let Ok(entries) = std::fs::read_dir(&job.temp_dir) {
        for ent in entries.flatten() {
            let path = ent.path();
            let name = ent.file_name();
            let name = name.to_string_lossy();
            let idx = name
                .strip_suffix(".part")
                .or_else(|| name.strip_suffix(".meta"))
                .and_then(|s| s.parse::<usize>().ok());
            match idx {
                Some(i) if chosen_set.contains(&i) => {}
                _ => {
                    let _ = std::fs::remove_file(&path);
                }
            }
        }
    }
    progress.parts_done.store(done, Ordering::Relaxed);
    progress.bytes.store(done_bytes, Ordering::Relaxed);

    let reusable = Arc::new(reusable);
    let fingerprints = Arc::new(fingerprints);
    let next = Arc::new(AtomicUsize::new(0));
    let child = cancel.child_token();
    let mut set = JoinSet::new();
    for _ in 0..job.connections.clamp(1, 16) {
        let (shared, job, progress, child, next, parts, keys, chosen, reusable, fingerprints) = (
            shared.clone(),
            job.clone(),
            progress.clone(),
            child.clone(),
            next.clone(),
            parts.clone(),
            keys.clone(),
            chosen.clone(),
            reusable.clone(),
            fingerprints.clone(),
        );
        set.spawn(async move {
            loop {
                if child.is_cancelled() {
                    return Err(Cancelled.into());
                }
                let n = next.fetch_add(1, Ordering::Relaxed);
                if n >= chosen.len() {
                    return Ok::<(), anyhow::Error>(());
                }
                let i = chosen[n];
                if reusable.contains(&i) {
                    continue;
                }
                let ppath = part_file(&job.temp_dir, i);
                let mpath = part_meta_file(&job.temp_dir, i);
                let fp = &fingerprints[&i];
                let key_bytes = parts[i].key.as_ref().and_then(|k| keys.get(&k.uri)).map(Vec::as_slice);
                let mut attempt = 0;
                loop {
                    let _g = ConnGuard::new(&progress);
                    let r = fetch_to_part_file(
                        &shared,
                        &job,
                        &parts[i],
                        key_bytes,
                        &ppath,
                        &mpath,
                        fp,
                        limits,
                        &child,
                    )
                    .await;
                    drop(_g);
                    match r {
                        Ok(n) => {
                            progress.bytes.fetch_add(n, Ordering::Relaxed);
                            progress.parts_done.fetch_add(1, Ordering::Relaxed);
                            break;
                        }
                        Err(e) if e.is::<Cancelled>() => return Err(e),
                        Err(e) if e.is::<Oversized>() => return Err(e),
                        Err(e) => {
                            attempt += 1;
                            if attempt > job.retries {
                                return Err(e);
                            }
                            tokio::select! {
                                _ = tokio::time::sleep(Duration::from_secs((attempt as u64 * 2).min(20))) => {},
                                _ = child.cancelled() => return Err(Cancelled.into()),
                            }
                        }
                    }
                }
            }
        });
    }
    let mut first_error = None;
    while let Some(r) = set.join_next().await {
        let r = r.map_err(|e| anyhow!("worker crashed: {e}")).and_then(|r| r);
        if let Err(e) = r {
            if first_error.is_none() && !cancel.is_cancelled() {
                first_error = Some(e);
            }
            child.cancel();
        }
    }
    if cancel.is_cancelled() {
        return Err(Cancelled.into());
    }
    if let Some(e) = first_error {
        return Err(e);
    }

    // 4. join everything into one file, emitting each initialization map before
    // the segments it applies to
    progress.assembling.store(true, Ordering::Relaxed);
    let temp_dir = job.temp_dir.clone();
    let output = job.output.clone();
    let c2 = cancel.clone();
    let asm = tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
        let mut out = std::io::BufWriter::new(std::fs::File::create(&output)?);
        let mut last_map: Option<&InitMap> = None;
        for &i in chosen.iter() {
            if c2.is_cancelled() {
                drop(out);
                let _ = std::fs::remove_file(&output);
                return Err(Cancelled.into());
            }
            if let Some(m) = parts[i].map.as_ref() {
                if last_map != Some(m) {
                    let init = init_maps
                        .get(m)
                        .ok_or_else(|| anyhow!("missing initialization map"))?;
                    out.write_all(init)?;
                    last_map = Some(m);
                }
            }
            let mut f = std::fs::File::open(part_file(&temp_dir, i))?;
            std::io::copy(&mut f, &mut out)?;
        }
        out.flush()?;
        if let Ok(inner) = out.into_inner() {
            let _ = inner.sync_all();
        }
        let _ = std::fs::remove_dir_all(&temp_dir);
        Ok(())
    })
    .await?;
    progress.assembling.store(false, Ordering::Relaxed);
    asm?;
    Ok(first_at)
}

#[cfg(test)]
mod tests {
    use super::*;
    use cbc::cipher::{block_padding::Pkcs7, BlockEncryptMut, KeyIvInit};

    #[test]
    fn streaming_aes128_matches_oneshot_decrypt() {
        let key: [u8; 16] = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16];
        let iv: [u8; 16] = [16, 15, 14, 13, 12, 11, 10, 9, 8, 7, 6, 5, 4, 3, 2, 1];
        for plain_len in [16usize, 32, 37, 1000] {
            let plain: Vec<u8> = (0..plain_len).map(|i| (i * 19 % 251) as u8).collect();
            let mut ct = plain.clone();
            let pad_len = ((plain_len / 16) + 1) * 16;
            ct.resize(pad_len, 0);
            cbc::Encryptor::<aes::Aes128>::new_from_slices(&key, &iv)
                .unwrap()
                .encrypt_padded_mut::<Pkcs7>(&mut ct, plain_len)
                .unwrap();

            for chunk_size in [1usize, 7, 16, 33] {
                let mut dec = StreamAes128::new(&key, &iv).unwrap();
                let mut got = Vec::new();
                for c in ct.chunks(chunk_size) {
                    if let Some(p) = dec.push(c) {
                        got.extend_from_slice(&p);
                    }
                }
                got.extend_from_slice(&dec.finish().unwrap());
                assert_eq!(got, plain, "plain_len={plain_len} chunk_size={chunk_size}");
            }
        }
    }

    #[test]
    fn hls_url_and_host_scoped_cookies() {
        assert!(is_hls_url("https://cdn.example/v/master.m3u8"));
        assert!(is_hls_url("https://cdn.example/v/master.M3U8?token=abc#frag"));
        assert!(!is_hls_url("https://cdn.example/v/video.mp4?ref=a.m3u8"));

        let cookies = vec![
            BrowserCookie { domain: ".example.com".into(), name: "sid".into(), value: "1".into(), path: "/".into(), secure: true, expiration_date: None },
            BrowserCookie { domain: "cdn.example.com".into(), name: "scoped".into(), value: "2".into(), path: "/video".into(), secure: false, expiration_date: None },
            BrowserCookie { domain: "evil.com".into(), name: "leak".into(), value: "3".into(), path: "/".into(), secure: false, expiration_date: None },
            BrowserCookie { domain: ".example.com".into(), name: "bad\r\n".into(), value: "4".into(), path: "/".into(), secure: false, expiration_date: None },
            BrowserCookie { domain: ".example.com".into(), name: "bad=name".into(), value: "5".into(), path: "/".into(), secure: false, expiration_date: None },
            BrowserCookie { domain: ".example.com".into(), name: "bad name".into(), value: "6".into(), path: "/".into(), secure: false, expiration_date: None },
        ];
        assert_eq!(
            cookie_header_for_url(&cookies, "https://cdn.example.com/video/master.m3u8").as_deref(),
            Some("sid=1; scoped=2")
        );
        // Secure cookie must not be sent over plain HTTP, and /other path must not get /video cookie
        assert_eq!(cookie_header_for_url(&cookies, "http://cdn.example.com/other/master.m3u8"), None);
        assert_eq!(
            cookie_header_for_url(&cookies, "http://cdn.example.com/video/master.m3u8").as_deref(),
            Some("scoped=2")
        );
    }
}
