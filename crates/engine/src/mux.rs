//! Joining a video-only and an audio-only file into one playable file.
//! Uses ffmpeg in "copy" mode: no re-encoding, so it takes seconds and keeps
//! the original quality.

use crate::model::Chapter;
use anyhow::{bail, Context};
use std::path::{Path, PathBuf};
use std::process::Command;

/// A helper program (ffmpeg, yt-dlp): the copy in the app's "tools"
/// folder wins, then one next to EzooDownload.exe, then PATH.
pub fn find_tool(name: &str) -> Option<PathBuf> {
    // the app said where its own copy is (Android: EZOO_FFMPEG, the ffmpeg
    // inside the app, set by crates/android)
    let env_name = format!("EZOO_{}", name.to_ascii_uppercase().replace('-', "_"));
    if let Some(p) = std::env::var_os(&env_name).map(PathBuf::from).filter(|p| p.is_file()) {
        return Some(p);
    }
    let exe_name = if cfg!(windows) { format!("{name}.exe") } else { name.to_string() };
    // yt-dlp: its folder build first (it starts much faster)
    if name == "yt-dlp" {
        if let Some(p) = crate::tools::ytdlp_folder_build() {
            return Some(p);
        }
    }
    if let Some(p) = crate::tools::bundled(name) {
        return Some(p);
    }
    if let Ok(me) = std::env::current_exe() {
        let local = me.with_file_name(&exe_name);
        if local.exists() {
            return Some(local);
        }
        let in_folder = me.with_file_name(name).join("bin").join(&exe_name);
        if in_folder.exists() {
            return Some(in_folder);
        }
    }
    let mut probe = Command::new(&exe_name);
    probe.arg("--version");
    hide_window(&mut probe);
    match probe.output() {
        Ok(o) if o.status.success() => Some(PathBuf::from(exe_name)),
        // ffmpeg prints its version with -version and fails on --version
        Ok(_) if name == "ffmpeg" => {
            let mut p = Command::new(&exe_name);
            p.arg("-version");
            hide_window(&mut p);
            p.output().ok().filter(|o| o.status.success()).map(|_| PathBuf::from(&exe_name))
        }
        _ => None,
    }
}

pub fn find_ffmpeg() -> Option<PathBuf> {
    find_tool("ffmpeg")
}

/// ffmpeg muxer name for the final file extension. The output path ends in
/// `.sgpart` while downloading, so ffmpeg can't guess it from the name.
pub fn format_for(file_name: &str) -> &'static str {
    match crate::filename::extension(file_name).as_str() {
        "webm" => "webm",
        "mkv" => "matroska",
        "m4a" | "mp4" | "m4v" | "mov" => "mp4",
        _ => "matroska",
    }
}

/// Files from this size on are written once only: the "plays while still
/// loading" order of an MP4 file (+faststart) writes the whole file a second
/// time, minutes for a big video, and a file on the computer plays and
/// winds forward as well without it.
const FASTSTART_UP_TO: u64 = 1 << 30;

fn len_of(p: &Path) -> u64 {
    std::fs::metadata(p).map(|m| m.len()).unwrap_or(0)
}

/// Run ffmpeg (`cmd`, its output file last) and tell how far it is: how much
/// of `expected` bytes `output` has. Stopped at once when `cancel` fires.
/// Gives what ffmpeg said when it failed.
pub fn run_watched(
    cmd: &mut Command,
    output: &Path,
    expected: u64,
    on: &dyn Fn(f64),
    cancel: Option<&tokio_util::sync::CancellationToken>,
) -> anyhow::Result<()> {
    use std::io::Read;
    use std::process::Stdio;
    hide_window(cmd);
    let mut child = cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::piped()).spawn().context("could not start ffmpeg")?;
    let mut stderr = child.stderr.take();
    let errors = std::thread::spawn(move || {
        let mut s = String::new();
        if let Some(e) = stderr.as_mut() {
            let _ = e.read_to_string(&mut s);
        }
        s
    });
    let status = loop {
        if let Some(st) = child.try_wait()? {
            break st;
        }
        if cancel.is_some_and(|c| c.is_cancelled()) {
            let _ = child.kill();
            let _ = child.wait();
            let _ = errors.join();
            return Err(crate::http_download::Cancelled.into());
        }
        if expected > 0 {
            on((len_of(output) as f64 / expected as f64).min(0.99));
        }
        std::thread::sleep(std::time::Duration::from_millis(300));
    };
    let said = errors.join().unwrap_or_default();
    if !status.success() {
        let last = said.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("unknown error").to_string();
        bail!("{last}");
    }
    on(1.0);
    Ok(())
}

/// Escape a value for the FFMETADATA1 format.
fn escape_ffmetadata(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '=' => out.push_str("\\="),
            ';' => out.push_str("\\;"),
            '#' => out.push_str("\\#"),
            '\n' => out.push_str("\\\n"),
            '\r' => {}
            c => out.push(c),
        }
    }
    out
}

/// Format video chapters as an `;FFMETADATA1` document (TIMEBASE=1/1000).
/// Returns an empty string when there are no valid chapters to emit.
pub fn format_ffmetadata_chapters(chapters: &[Chapter]) -> String {
    let mut body = String::new();
    for c in chapters {
        if !c.start_secs.is_finite() || !c.end_secs.is_finite() || c.start_secs < 0.0 || c.end_secs <= c.start_secs {
            continue;
        }
        let title = c.title.trim();
        if title.is_empty() {
            continue;
        }
        let start_ms = (c.start_secs * 1000.0).round() as u64;
        let end_ms = (c.end_secs * 1000.0).round() as u64;
        if end_ms <= start_ms {
            continue;
        }
        body.push_str(&format!(
            "[CHAPTER]\nTIMEBASE=1/1000\nSTART={start_ms}\nEND={end_ms}\ntitle={}\n",
            escape_ffmetadata(title)
        ));
    }
    if body.is_empty() {
        String::new()
    } else {
        format!(";FFMETADATA1\n{body}")
    }
}

/// RAII temporary `.ffmeta` file removed automatically when dropped.
struct TempMeta(PathBuf);

impl TempMeta {
    fn write(near: &Path, content: &str) -> anyhow::Result<Self> {
        use std::io::Write;
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let name = near.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| "out".into());
        let pid = std::process::id();
        for _ in 0..64 {
            let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let path = near.with_file_name(format!(".{name}.{pid}.{n}.ffmeta"));
            match std::fs::OpenOptions::new().write(true).create_new(true).open(&path) {
                Ok(mut f) => {
                    if let Err(e) = f.write_all(content.as_bytes()) {
                        drop(f);
                        let _ = std::fs::remove_file(&path);
                        return Err(e).context("could not write chapter metadata file");
                    }
                    return Ok(Self(path));
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e).context("could not create chapter metadata file"),
            }
        }
        bail!("could not allocate unique chapter metadata file")
    }
    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempMeta {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

pub fn merge(
    video: &Path,
    audio: &Path,
    output: &Path,
    final_name: &str,
    on: &dyn Fn(f64),
    cancel: Option<&tokio_util::sync::CancellationToken>,
) -> anyhow::Result<()> {
    merge_with_chapters(video, audio, output, final_name, &[], on, cancel)
}

/// Merge separate video and audio files, optionally embedding chapters via
/// `ffmetadata`. If embedding chapters fails (e.g. an older bundled ffmpeg
/// without `ffmetadata`), retries once without chapters so downloads succeed.
pub fn merge_with_chapters(
    video: &Path,
    audio: &Path,
    output: &Path,
    final_name: &str,
    chapters: &[Chapter],
    on: &dyn Fn(f64),
    cancel: Option<&tokio_util::sync::CancellationToken>,
) -> anyhow::Result<()> {
    let Some(ffmpeg) = find_ffmpeg() else {
        bail!("{MISSING}");
    };
    let format = format_for(final_name);
    let expected = len_of(video) + len_of(audio);
    let run_once = |meta: Option<&Path>| -> anyhow::Result<()> {
        let mut cmd = Command::new(&ffmpeg);
        cmd.args(["-hide_banner", "-loglevel", "error", "-y", "-i"])
            .arg(video)
            .arg("-i")
            .arg(audio);
        if let Some(m) = meta {
            cmd.args(["-f", "ffmetadata", "-i"])
                .arg(m)
                .args(["-map", "0:v:0", "-map", "1:a:0", "-map_chapters", "2", "-c", "copy"]);
        } else {
            cmd.args(["-map", "0:v:0", "-map", "1:a:0", "-c", "copy"]);
        }
        if format == "mp4" && expected < FASTSTART_UP_TO {
            // play while still loading, like normal web videos
            cmd.args(["-movflags", "+faststart"]);
        }
        cmd.args(["-f", format]).arg(output);
        run_watched(&mut cmd, output, expected, on, cancel)
    };
    let meta_text = (format != "mp3").then(|| format_ffmetadata_chapters(chapters)).filter(|s| !s.is_empty());
    let res = match meta_text.and_then(|txt| match TempMeta::write(output, &txt) {
        Ok(tm) => Some(tm),
        Err(e) => {
            eprintln!("chapters skipped ({e})");
            None
        }
    }) {
        Some(tm) => match run_once(Some(tm.path())) {
            Ok(()) => Ok(()),
            Err(e) if e.is::<crate::http_download::Cancelled>() => Err(e),
            Err(e) => {
                eprintln!("chapters could not be embedded ({e}), retrying without chapters");
                run_once(None)
            }
        },
        None => run_once(None),
    };
    res.map_err(|e| match e.downcast::<crate::http_download::Cancelled>() {
        Ok(c) => anyhow::Error::new(c),
        Err(e) => anyhow::anyhow!("ffmpeg could not merge video and audio: {e}"),
    })
}

/// What to say when our ffmpeg.exe is not there (it comes with the setup).
pub const MISSING: &str = "ffmpeg.exe is missing from the \"tools\" folder of Ezoo Download and could not be downloaded again (no internet, or an antivirus removes it): install Ezoo Download again, or allow ffmpeg.exe in the antivirus";

/// A joined stream (HLS, a .ts file) into an ordinary MP4 file: plays in
/// every player, with seeking. Nothing is re-encoded.
pub fn ts_to_mp4(input: &Path, output: &Path, on: &dyn Fn(f64), cancel: Option<&tokio_util::sync::CancellationToken>) -> anyhow::Result<()> {
    ts_to_mp4_with_chapters(input, output, &[], on, cancel)
}

/// The same as [`ts_to_mp4`], optionally embedding chapters via `ffmetadata`
/// with a fallback retry without chapters if embedding fails.
pub fn ts_to_mp4_with_chapters(
    input: &Path,
    output: &Path,
    chapters: &[Chapter],
    on: &dyn Fn(f64),
    cancel: Option<&tokio_util::sync::CancellationToken>,
) -> anyhow::Result<()> {
    let Some(ffmpeg) = find_ffmpeg() else {
        bail!("{MISSING}");
    };
    // an MP4 file is a bit smaller than the stream it comes from
    let expected = len_of(input) * 95 / 100;
    let run_once = |meta: Option<&Path>| -> anyhow::Result<()> {
        let mut cmd = Command::new(&ffmpeg);
        cmd.args(["-hide_banner", "-loglevel", "error", "-y", "-f", "mpegts", "-i"]).arg(input);
        if let Some(m) = meta {
            cmd.args(["-f", "ffmetadata", "-i"])
                .arg(m)
                .args(["-map", "0:v?", "-map", "0:a?", "-map_chapters", "1", "-c", "copy"]);
        } else {
            cmd.args(["-map", "0:v?", "-map", "0:a?", "-c", "copy"]);
        }
        if expected < FASTSTART_UP_TO {
            cmd.args(["-movflags", "+faststart"]);
        }
        cmd.args(["-f", "mp4"]).arg(output);
        run_watched(&mut cmd, output, expected, on, cancel)
    };
    let meta_text = Some(format_ffmetadata_chapters(chapters)).filter(|s| !s.is_empty());
    let r = match meta_text.and_then(|txt| match TempMeta::write(output, &txt) {
        Ok(tm) => Some(tm),
        Err(e) => {
            eprintln!("chapters skipped ({e})");
            None
        }
    }) {
        Some(tm) => match run_once(Some(tm.path())) {
            Ok(()) => Ok(()),
            Err(e) if e.is::<crate::http_download::Cancelled>() => Err(e),
            Err(e) => {
                eprintln!("chapters could not be embedded ({e}), retrying without chapters");
                run_once(None)
            }
        },
        None => run_once(None),
    };
    let made = std::fs::metadata(output).map(|m| m.len() > 0).unwrap_or(false);
    match r {
        Ok(()) if made => Ok(()),
        Ok(()) => {
            let _ = std::fs::remove_file(output);
            bail!("ffmpeg could not make the MP4 file: nothing was written")
        }
        Err(e) => {
            let _ = std::fs::remove_file(output);
            if e.is::<crate::http_download::Cancelled>() {
                return Err(e);
            }
            bail!("ffmpeg could not make the MP4 file: {e}")
        }
    }
}

/// Embed chapter markers into an already-downloaded single video file
/// (`mp4`/`mkv`/`webm`/`mov`/`m4v`) without re-encoding.
pub fn embed_chapters(
    input: &Path,
    output: &Path,
    final_name: &str,
    chapters: &[Chapter],
    on: &dyn Fn(f64),
    cancel: Option<&tokio_util::sync::CancellationToken>,
) -> anyhow::Result<()> {
    let Some(ffmpeg) = find_ffmpeg() else {
        bail!("{MISSING}");
    };
    let meta_text = format_ffmetadata_chapters(chapters);
    if meta_text.is_empty() {
        bail!("no valid chapters to embed");
    }
    let meta = TempMeta::write(output, &meta_text)?;
    let format = format_for(final_name);
    let expected = len_of(input);
    let mut cmd = Command::new(&ffmpeg);
    cmd.args(["-hide_banner", "-loglevel", "error", "-y", "-i"])
        .arg(input)
        .args(["-f", "ffmetadata", "-i"])
        .arg(meta.path())
        .args(["-map", "0", "-map_chapters", "1", "-c", "copy"]);
    if format == "mp4" && expected < FASTSTART_UP_TO {
        cmd.args(["-movflags", "+faststart"]);
    }
    cmd.args(["-f", format]).arg(output);
    let r = run_watched(&mut cmd, output, expected, on, cancel);
    let made = std::fs::metadata(output).map(|m| m.len() > 0).unwrap_or(false);
    match r {
        Ok(()) if made => Ok(()),
        Ok(()) => {
            let _ = std::fs::remove_file(output);
            bail!("ffmpeg could not embed chapters: nothing was written")
        }
        Err(e) => {
            let _ = std::fs::remove_file(output);
            if e.is::<crate::http_download::Cancelled>() {
                return Err(e);
            }
            bail!("ffmpeg could not embed chapters: {e}")
        }
    }
}

/// "Play while downloading" for picture + sound in two files: one playable
/// file of what is there so far (the first `video_ready` / `audio_ready`
/// bytes, nothing is re-encoded, takes a moment). `output` gets a
/// Matroska (.mkv) file: it takes every kind of picture and sound.
pub fn preview_snapshot(video: &Path, video_ready: u64, audio: Option<(&Path, u64)>, output: &Path) -> anyhow::Result<()> {
    let Some(ffmpeg) = find_ffmpeg() else {
        bail!("{MISSING}");
    };
    // only the part with no gap ("subfile": ffmpeg reads just those bytes)
    let part = |p: &Path, n: u64| {
        let mut s = std::ffi::OsString::from(format!("subfile,,start,0,end,{n},,:"));
        s.push(p.as_os_str());
        s
    };
    let mut cmd = Command::new(&ffmpeg);
    cmd.args(["-hide_banner", "-loglevel", "error", "-y", "-protocol_whitelist", "file,subfile", "-i"])
        .arg(part(video, video_ready));
    if let Some((a, n)) = audio {
        cmd.arg("-i").arg(part(a, n)).args(["-map", "0:v:0", "-map", "1:a:0"]);
    } else {
        cmd.args(["-map", "0:v:0"]);
    }
    cmd.args(["-c", "copy", "-f", "matroska"]).arg(output);
    hide_window(&mut cmd);
    let out = cmd.output().context("could not start ffmpeg")?;
    // the cut at the end makes ffmpeg complain; what it wrote is fine
    let made = std::fs::metadata(output).map(|m| m.len() > 1024).unwrap_or(false);
    if !made {
        let err = String::from_utf8_lossy(&out.stderr);
        let last = err.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("unknown error");
        bail!("ffmpeg could not prepare the preview: {last}");
    }
    Ok(())
}

/// Turn a downloaded sound (or video) file into an MP3 file.
pub fn to_mp3(input: &Path, output: &Path, kbps: u64, title: Option<&str>) -> anyhow::Result<()> {
    to_mp3_watched(input, output, kbps, title, &|_| {}, None)
}

/// The same, telling how far it is.
pub fn to_mp3_watched(
    input: &Path,
    output: &Path,
    kbps: u64,
    title: Option<&str>,
    on: &dyn Fn(f64),
    cancel: Option<&tokio_util::sync::CancellationToken>,
) -> anyhow::Result<()> {
    let Some(ffmpeg) = find_ffmpeg() else {
        bail!("{MISSING}");
    };
    // the sound usually comes at about 128 kb/s
    let expected = len_of(input) * kbps.max(32) / 128;
    let mut cmd = Command::new(&ffmpeg);
    cmd.args(["-hide_banner", "-loglevel", "error", "-y", "-i"])
        .arg(input)
        .args(["-vn", "-map", "0:a:0", "-map_metadata", "-1", "-c:a", "libmp3lame", "-b:a"])
        .arg(format!("{kbps}k"))
        // the name shows on phones, car radios and players
        .args(["-id3v2_version", "3"]);
    if let Some(t) = title.map(str::trim).filter(|t| !t.is_empty()) {
        cmd.arg("-metadata").arg(format!("title={}", t.chars().take(200).collect::<String>()));
    }
    cmd.args(["-f", "mp3"]).arg(output);
    run_watched(&mut cmd, output, expected, on, cancel).map_err(|e| match e.downcast::<crate::http_download::Cancelled>() {
        Ok(c) => anyhow::Error::new(c),
        Err(e) => anyhow::anyhow!("ffmpeg could not make the MP3 file: {e}"),
    })
}

pub(crate) fn hide_window(cmd: &mut Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(not(windows))]
    let _ = cmd;
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn preview_of_half_downloaded_video_and_sound() {
        let Some(ffmpeg) = find_ffmpeg() else { return };
        let dir = std::env::temp_dir().join(format!("swiftget-preview-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let (v, a) = (dir.join(".x.video.sgpart"), dir.join(".x.audio.sgpart"));
        let gen = |args: &[&str], out: &Path| {
            let ok = Command::new(&ffmpeg).args(["-hide_banner", "-loglevel", "error", "-y"]).args(args).arg(out).status().unwrap();
            assert!(ok.success());
        };
        // like YouTube: fragmented MP4, picture and sound apart
        gen(&["-f", "lavfi", "-i", "testsrc=size=320x240:rate=25:duration=20", "-c:v", "mpeg4", "-an", "-movflags", "+frag_keyframe+empty_moov", "-f", "mp4"], &v);
        gen(&["-f", "lavfi", "-i", "sine=frequency=440:duration=20", "-c:a", "aac", "-vn", "-movflags", "+frag_keyframe+empty_moov", "-f", "mp4"], &a);
        // the files are full size already (sparse), only half is real
        let (vl, al) = (std::fs::metadata(&v).unwrap().len(), std::fs::metadata(&a).unwrap().len());
        let out = dir.join("x (preview).mkv");
        preview_snapshot(&v, vl / 2, Some((&a, al / 2)), &out).unwrap();
        let probe = Command::new(&ffmpeg).arg("-i").arg(&out).output().unwrap();
        let info = String::from_utf8_lossy(&probe.stderr);
        assert!(info.contains("Video: mpeg4") && info.contains("Audio: aac"), "{info}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stream_to_mp4() {
        let Some(ffmpeg) = find_ffmpeg() else { return };
        let dir = std::env::temp_dir().join(format!("swiftget-ts-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let ts = dir.join("x.ts.sgpart");
        let ok = Command::new(&ffmpeg)
            .args(["-hide_banner", "-loglevel", "error", "-y", "-f", "lavfi", "-i", "testsrc=size=320x240:rate=25:duration=2", "-f", "lavfi", "-i", "sine=duration=2", "-c:v", "mpeg4", "-c:a", "aac", "-f", "mpegts"])
            .arg(&ts)
            .status()
            .unwrap();
        assert!(ok.success());
        let out = dir.join("x.mp4.tmp");
        ts_to_mp4(&ts, &out, &|_| {}, None).unwrap();
        let probe = Command::new(&ffmpeg).arg("-i").arg(&out).output().unwrap();
        let info = String::from_utf8_lossy(&probe.stderr);
        assert!(info.contains("mp4") && info.contains("Audio: aac"), "{info}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn makes_mp3() {
        let Some(ffmpeg) = find_ffmpeg() else { return };
        let dir = std::env::temp_dir().join("swiftget-mp3-test");
        let _ = std::fs::create_dir_all(&dir);
        let a = dir.join("a.m4a.sgpart");
        let ok = Command::new(&ffmpeg)
            .args(["-hide_banner", "-loglevel", "error", "-y", "-f", "lavfi", "-i", "sine=frequency=440:duration=2", "-c:a", "aac", "-f", "mp4"])
            .arg(&a)
            .status()
            .unwrap();
        assert!(ok.success());
        let out = dir.join("song.mp3.tmp");
        to_mp3(&a, &out, 192, Some("Song")).unwrap();
        let probe = Command::new(&ffmpeg).arg("-i").arg(&out).output().unwrap();
        let info = String::from_utf8_lossy(&probe.stderr);
        assert!(info.contains("Audio: mp3") && info.contains("Song"), "{info}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Real merge, only when ffmpeg is installed (skipped otherwise).
    #[test]
    fn merges_video_and_audio() {
        let Some(ffmpeg) = find_ffmpeg() else { return };
        let dir = std::env::temp_dir().join("swiftget-mux-test");
        let _ = std::fs::create_dir_all(&dir);
        let (v, a) = (dir.join("v.mp4"), dir.join("a.m4a"));
        let gen = |args: &[&str]| {
            let ok = Command::new(&ffmpeg).args(["-hide_banner", "-loglevel", "error", "-y"]).args(args).status().unwrap();
            assert!(ok.success());
        };
        gen(&["-f", "lavfi", "-i", "testsrc=size=320x240:rate=25:duration=2", "-c:v", "mpeg4", "-an", v.to_str().unwrap()]);
        gen(&["-f", "lavfi", "-i", "sine=frequency=440:duration=2", "-c:a", "aac", "-vn", a.to_str().unwrap()]);
        // the output still has the .sgpart name while downloading
        let out = dir.join("Clip [1080p].mp4.sgpart");
        let last = std::cell::Cell::new(0.0);
        merge(&v, &a, &out, "Clip [1080p].mp4", &|f| last.set(f), None).unwrap();
        // the second bar reaches its end
        assert_eq!(last.get(), 1.0);
        let probe = Command::new(&ffmpeg).arg("-i").arg(&out).output().unwrap();
        let info = String::from_utf8_lossy(&probe.stderr);
        assert!(info.contains("Video: mpeg4") && info.contains("Audio: aac"), "{info}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn formats() {
        assert_eq!(format_for("a [1080p].mp4"), "mp4");
        assert_eq!(format_for("a.webm"), "webm");
        assert_eq!(format_for("a.mkv"), "matroska");
    }

    #[test]
    fn ffmetadata_escapes_special_chars_and_formats_timestamps() {
        assert_eq!(format_ffmetadata_chapters(&[]), "");
        let ch = vec![
            Chapter { title: "Intro = 1; #test\\ok\nline2\r".into(), start_secs: 0.0, end_secs: 1.25 },
            Chapter { title: "Skip zero".into(), start_secs: 2.0, end_secs: 2.0 },
            Chapter { title: "   ".into(), start_secs: 2.0, end_secs: 3.0 },
            Chapter { title: "Outro".into(), start_secs: 1.25, end_secs: 10.5 },
        ];
        let s = format_ffmetadata_chapters(&ch);
        assert_eq!(
            s,
            ";FFMETADATA1\n\
             [CHAPTER]\nTIMEBASE=1/1000\nSTART=0\nEND=1250\ntitle=Intro \\= 1\\; \\#test\\\\ok\\\nline2\n\
             [CHAPTER]\nTIMEBASE=1/1000\nSTART=1250\nEND=10500\ntitle=Outro\n"
        );
    }

    #[test]
    fn merges_video_and_audio_with_chapters() {
        let Some(ffmpeg) = find_ffmpeg() else { return };
        let dir = std::env::temp_dir().join(format!("swiftget-mux-ch-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let (v, a) = (dir.join("v.mp4"), dir.join("a.m4a"));
        let gen = |args: &[&str]| {
            let ok = Command::new(&ffmpeg).args(["-hide_banner", "-loglevel", "error", "-y"]).args(args).status().unwrap();
            assert!(ok.success());
        };
        gen(&["-f", "lavfi", "-i", "testsrc=size=320x240:rate=25:duration=2", "-c:v", "mpeg4", "-an", v.to_str().unwrap()]);
        gen(&["-f", "lavfi", "-i", "sine=frequency=440:duration=2", "-c:a", "aac", "-vn", a.to_str().unwrap()]);
        let out = dir.join("Clip [1080p].mp4.sgpart");
        let ch = vec![
            Chapter { title: "Intro = 1; #test".into(), start_secs: 0.0, end_secs: 1.0 },
            Chapter { title: "Part Two".into(), start_secs: 1.0, end_secs: 2.0 },
        ];
        merge_with_chapters(&v, &a, &out, "Clip [1080p].mp4", &ch, &|_| {}, None).unwrap();
        let probe = Command::new(&ffmpeg).arg("-i").arg(&out).output().unwrap();
        let info = String::from_utf8_lossy(&probe.stderr);
        assert!(info.contains("Chapter #0:0"), "{info}");
        assert!(info.contains("Intro = 1; #test"), "{info}");
        assert!(info.contains("Part Two"), "{info}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn embeds_chapters_in_single_mp4() {
        let Some(ffmpeg) = find_ffmpeg() else { return };
        let dir = std::env::temp_dir().join(format!("swiftget-embed-ch-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let v = dir.join("v.mp4.sgpart");
        let ok = Command::new(&ffmpeg)
            .args(["-hide_banner", "-loglevel", "error", "-y", "-f", "lavfi", "-i", "testsrc=size=320x240:rate=25:duration=2", "-c:v", "mpeg4", "-an", "-f", "mp4"])
            .arg(&v)
            .status()
            .unwrap();
        assert!(ok.success());
        let out = dir.join("v.mp4.chtmp");
        let ch = vec![
            Chapter { title: "Opening".into(), start_secs: 0.0, end_secs: 1.0 },
            Chapter { title: "Ending".into(), start_secs: 1.0, end_secs: 2.0 },
        ];
        embed_chapters(&v, &out, "v.mp4", &ch, &|_| {}, None).unwrap();
        let probe = Command::new(&ffmpeg).arg("-i").arg(&out).output().unwrap();
        let info = String::from_utf8_lossy(&probe.stderr);
        assert!(info.contains("Chapter #0:0"), "{info}");
        assert!(info.contains("Opening") && info.contains("Ending"), "{info}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn temp_meta_uses_create_new_and_cleans_up_on_drop() {
        let dir = std::env::temp_dir().join(format!("swiftget-tempmeta-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join("video.mp4.sgpart");
        let a = TempMeta::write(&target, ";FFMETADATA1\n").unwrap();
        let b = TempMeta::write(&target, ";FFMETADATA1\n").unwrap();
        assert_ne!(a.path(), b.path());
        let p_a = a.path().to_path_buf();
        let p_b = b.path().to_path_buf();
        assert!(p_a.is_file() && p_b.is_file());
        drop(a);
        drop(b);
        assert!(!p_a.exists() && !p_b.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
