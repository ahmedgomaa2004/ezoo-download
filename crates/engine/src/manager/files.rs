//! Filesystem moves, target updates, finalization, and temporary-file cleanup.

use super::*;

impl Manager {
    /// Move / rename a finished file ("Save as" for downloads that are done).
    /// `replace`: the user agreed to replace a file of that name there.
    pub fn move_file(&self, id: DownloadId, new_path: &Path, replace: bool) -> anyhow::Result<()> {
        // the list is not held while the file moves: a copy to another disk
        // can take minutes and everything else must go on meanwhile
        let from = {
            let inner = self.inner.lock_ok();
            let e = inner.entries.get(&id).ok_or_else(|| anyhow!("download not found"))?;
            if e.rec.status != Status::Completed {
                anyhow::bail!("only finished downloads can be moved");
            }
            e.rec.target_path()
        };
        if from == new_path {
            return Ok(());
        }
        // a file of that name there already is replaced only when the user said so
        if new_path.exists() && !replace {
            anyhow::bail!("a file with this name is already in that folder: {}", new_path.display());
        }
        if let Some(dir) = new_path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        if let Err(e) = std::fs::rename(&from, new_path) {
            if !from.exists() {
                return Err(e.into());
            }
            // another drive: a copy under a passing name first, then the real
            // name, and only then the old file goes
            let tmp = new_path.with_file_name(format!(
                ".{}.ezoo-move",
                new_path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
            ));
            let copied = std::fs::copy(&from, &tmp).and_then(|n| {
                let same = std::fs::metadata(&from).map(|m| m.len() == n).unwrap_or(false);
                if same {
                    Ok(())
                } else {
                    Err(std::io::Error::other("the copy is not complete"))
                }
            });
            if let Err(e) = copied.and_then(|_| {
                if new_path.exists() && !replace {
                    return Err(std::io::Error::other("a file with this name appeared in that folder"));
                }
                std::fs::rename(&tmp, new_path)
            }) {
                let _ = std::fs::remove_file(&tmp);
                return Err(anyhow!("the file could not be moved: {e}"));
            }
            let _ = std::fs::remove_file(&from);
        }
        let mut inner = self.inner.lock_ok();
        if let Some(e) = inner.entries.get_mut(&id) {
            e.rec.save_dir = new_path.parent().map(|p| p.to_path_buf()).unwrap_or_default();
            if let Some(n) = new_path.file_name() {
                e.rec.file_name = n.to_string_lossy().into_owned();
            }
            e.rec.category = self.settings.read_ok().category_of(&e.rec.file_name, &e.rec.url);
        }
        inner.dirty = true;
        Ok(())
    }


    /// Unfinished download: save to another folder / name (nothing written yet,
    /// or the temporary file moves along).
    pub fn change_target(&self, id: DownloadId, dir: &Path, name: &str) -> anyhow::Result<()> {
        let mut inner = self.inner.lock_ok();
        let e = inner.entries.get_mut(&id).ok_or_else(|| anyhow!("download not found"))?;
        if e.task.is_some() {
            anyhow::bail!("stop the download first");
        }
        if e.rec.status == Status::Completed {
            anyhow::bail!("use Move / Rename for finished files");
        }
        let old = e.rec.clone();
        std::fs::create_dir_all(dir)?;
        e.rec.save_dir = dir.to_path_buf();
        e.rec.file_name = filename::sanitize(name);
        e.rec.auto_name = false;
        for (from, to) in old.temp_paths().into_iter().zip(e.rec.temp_paths()) {
            if from.exists() && from != to && std::fs::rename(&from, &to).is_err() {
                e.rec.save_dir = old.save_dir.clone();
                e.rec.file_name = old.file_name.clone();
                anyhow::bail!("could not move the partly downloaded data");
            }
        }
        inner.dirty = true;
        Ok(())
    }


    pub fn retarget(
        self: &Arc<Self>,
        id: DownloadId,
        dir: &Path,
        name: &str,
        description: Option<String>,
        auth: Option<(String, String)>,
    ) -> anyhow::Result<()> {
        let mut moves: Vec<(PathBuf, PathBuf)> = Vec::new();
        let mut first_dir = None;
        let mut first_stem = String::new();
        let (done, running) = {
            let mut inner = self.inner.lock_ok();
            let e = inner.entries.get_mut(&id).ok_or_else(|| anyhow!("download not found"))?;
            e.rec.description = description.filter(|d| !d.trim().is_empty());
            if auth.is_some() || e.rec.headers.auth.is_some() {
                e.rec.headers.auth = auth.filter(|(u, _)| !u.trim().is_empty());
            }
            let done = e.rec.status == Status::Completed;
            if !done {
                let name = filename::sanitize(name);
                if dir != e.rec.save_dir || name != e.rec.file_name {
                    std::fs::create_dir_all(dir)?;
                    // it may be downloading already (in the folder first
                    // chosen): its temporary files go with it to the new
                    // folder (they stayed behind: the first folder's disk
                    // had to have room for all of it, and the file was
                    // copied over at the end), unless the user has a
                    // temporary folder of their own
                    let before = e.rec.temp_paths();
                    let own_temp = e.rec.temp_dir.as_ref().is_some_and(|t| !t.as_os_str().is_empty() && *t != e.rec.save_dir);
                    first_dir = Some(e.rec.work_dir());
                    first_stem = e.rec.temp_stem();
                    e.rec.save_dir = dir.to_path_buf();
                    e.rec.file_name = name;
                    e.rec.category = self.settings.read_ok().category_of(&e.rec.file_name, &e.rec.url);
                    if e.rec.work_stem.is_some() && !own_temp {
                        e.rec.temp_dir = Some(dir.to_path_buf());
                    }
                    let after = e.rec.temp_paths();
                    if e.rec.kind != DownloadKind::Torrent {
                        moves = before.into_iter().zip(after).filter(|(a, b)| a != b && a.exists()).collect();
                    }
                }
            }
            inner.dirty = true;
            (done, inner.entries.get(&id).map(|e| e.task.is_some()).unwrap_or(false))
        };
        // finished already (small file): move the file itself (over a file
        // of that name only when the user said to replace it)
        if done {
            let target = dir.join(filename::sanitize(name));
            let current = self.get(id).map(|v| v.save_path).unwrap_or_default();
            let replace = self.inner.lock_ok().entries.get(&id).is_some_and(|e| e.rec.replace_file);
            if target != current {
                self.move_file(id, &target, replace)?;
            }
            self.update(id, |x| x.replace_file = false);
            return Ok(());
        }
        if moves.is_empty() {
            return Ok(());
        }
        // the files are closed first: it stops for a moment
        if running {
            if let Some(t) = self.inner.lock_ok().entries.get(&id).and_then(|e| e.task.clone()) {
                t.cancel();
            }
            for _ in 0..250 {
                if self.inner.lock_ok().entries.get(&id).map(|e| e.task.is_none()).unwrap_or(true) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        let mut stayed = false;
        for (from, to) in &moves {
            if std::fs::rename(from, to).is_ok() {
                continue;
            }
            // another disk: a small start is copied, a big one stays where it
            // is (copied once, when it is finished)
            let small = from.is_file() && std::fs::metadata(from).map(|m| m.len() <= 512 << 20).unwrap_or(false);
            if small && std::fs::copy(from, to).is_ok() {
                let _ = std::fs::remove_file(from);
            } else {
                let _ = std::fs::remove_file(to);
                stayed = true;
                break;
            }
        }
        if stayed {
            // everything back where it was, the temporary files stay there
            for (from, to) in &moves {
                if to.exists() && !from.exists() {
                    let _ = std::fs::rename(to, from);
                }
            }
            // the same files as before: their folder and their name
            let back = first_dir.clone();
            self.update(id, move |x| {
                x.temp_dir = back;
                x.work_stem = Some(first_stem);
            });
        }
        if running {
            self.start(id);
        }
        Ok(())
    }


    /// `.sgpart` -> real name (pick a new name if that one got taken meanwhile).
    /// To a folder on another disk it is copied, with its own bar.
    pub(super) async fn finish_file(&self, id: DownloadId, rec: &DownloadRecord, progress: &Arc<Progress>, cancel: &CancellationToken) -> anyhow::Result<()> {
        // name and folder may have changed while it was downloading
        let (save_dir, file_name) = {
            let inner = self.inner.lock_ok();
            inner
                .entries
                .get(&id)
                .map(|e| (e.rec.save_dir.clone(), e.rec.file_name.clone()))
                .unwrap_or_else(|| (rec.save_dir.clone(), rec.file_name.clone()))
        };
        let part = rec.part_path();
        if !part.exists() {
            progress.set_step(None);
            anyhow::bail!(
                "the downloaded data is gone: its temporary file \"{}\" was removed while it downloaded (an antivirus or a cleaning program?)",
                part.display()
            );
        }
        // a "video" of a few bytes: the site gave a page or a list instead
        // of the video (sites that protect their videos); never shown as done
        if let Some(why) = not_the_media(&part, &file_name) {
            progress.set_step(None);
            anyhow::bail!("{why}");
        }
        // the checksum it must have (the user's, or the server's)
        let want = {
            let inner = self.inner.lock_ok();
            inner.entries.get(&id).and_then(|e| e.rec.checksum.clone()).or_else(|| rec.checksum.clone())
        };
        if let Some(want) = want.as_deref().filter(|_| rec.kind == DownloadKind::Http && rec.clip.is_none()).and_then(crate::checksum::Expected::parse) {
            progress.set_step(Some(Step::Check));
            let (p2, pr, c2, w2) = (part.clone(), progress.clone(), cancel.clone(), want.clone());
            let same = tokio::task::spawn_blocking(move || crate::checksum::matches(&p2, &w2, &|f| pr.step_at(f), &|| c2.is_cancelled())).await?;
            progress.set_step(None);
            if cancel.is_cancelled() {
                return Err(Cancelled.into());
            }
            if !same? {
                anyhow::bail!(
                    "the downloaded file is damaged: its checksum ({}) is not the one it should have - download it again",
                    want.algo.name()
                );
            }
        }
        let _ = std::fs::create_dir_all(&save_dir);
        // every byte on the disk before the file is called done (Windows may
        // still hold some in memory: a shutdown right after would lose them)
        let p2 = part.clone();
        tokio::task::spawn_blocking(move || std::fs::OpenOptions::new().write(true).open(&p2).and_then(|f| f.sync_all())).await?.ok();
        let replace = self.inner.lock_ok().entries.get(&id).map(|e| e.rec.replace_file).unwrap_or(rec.replace_file);
        let (p2, d2, n2) = (part.clone(), save_dir.clone(), file_name.clone());
        let (target, moved) = tokio::task::spawn_blocking(move || move_into_place(&p2, &d2, &n2, replace)).await?;
        if let Some(name) = target.file_name().and_then(|n| n.to_str()).filter(|n| *n != file_name) {
            let name = name.to_string();
            self.update(id, move |x| x.file_name = name);
        }
        if replace {
            self.update(id, |x| x.replace_file = false);
        }
        if !moved {
            // temporary folder on another disk: copied (its own bar), then removed
            progress.set_step(Some(Step::Move));
            let (from, to, p2, c2) = (part.clone(), target.clone(), progress.clone(), cancel.clone());
            let copied = tokio::task::spawn_blocking(move || copy_watched(&from, &to, &|f| p2.step_at(f), &c2)).await?;
            if let Err(e) = copied {
                let _ = std::fs::remove_file(&target);
                progress.set_step(None);
                return Err(e);
            }
            let t2 = target.clone();
            tokio::task::spawn_blocking(move || std::fs::OpenOptions::new().write(true).open(&t2).and_then(|f| f.sync_all())).await?.ok();
            let _ = std::fs::remove_file(&part);
        }
        progress.set_step(None);
        let settings = self.settings();
        if settings.set_file_date {
            if let Some(t) = rec.server_time {
                system::set_file_time(&target, t);
            }
        }
        if settings.virus_scan {
            system::virus_scan(&settings.virus_program, &settings.virus_args, &target);
        }
        Ok(())
    }

}

/// `path` is in `dir` (or below it), with no ".." that could lead out.
pub(super) fn inside(path: &Path, dir: &Path) -> bool {
    path.starts_with(dir)
        && path != dir
        && !path.components().any(|c| matches!(c, std::path::Component::ParentDir | std::path::Component::CurDir))
}

/// The files of a torrent, then its folders if they are empty now.
pub(super) fn remove_torrent_data(rec: &DownloadRecord) -> bool {
    let mut ok = true;
    // only inside its own folder: a strange name can't reach anything else
    let files: Vec<PathBuf> = rec.torrent_data_paths().into_iter().filter(|f| inside(f, &rec.save_dir)).collect();
    for f in &files {
        if f.is_file() {
            ok &= std::fs::remove_file(f).is_ok();
        }
    }
    let top = rec.target_path();
    if !inside(&top, &rec.save_dir) {
        return ok;
    }
    let mut dirs: Vec<PathBuf> = files.iter().filter_map(|f| f.parent().map(Path::to_path_buf)).filter(|d| d.starts_with(&top)).collect();
    dirs.sort_by_key(|d| std::cmp::Reverse(d.components().count()));
    dirs.dedup();
    for d in dirs.iter().chain(std::iter::once(&top)) {
        let _ = std::fs::remove_dir(d); // only when empty
    }
    ok
}

/// Delete every temporary file of a download. Returns false if something
/// could not be removed (still open), so the caller can retry.
/// Every file another download of the list uses (its temporary files and
/// its file), but those of `except`.
pub(super) fn paths_in_use_but(inner: &Inner, except: DownloadId) -> HashSet<PathBuf> {
    let mut set = HashSet::new();
    for e in inner.entries.values().filter(|e| e.rec.id != except) {
        if e.rec.kind != DownloadKind::Torrent {
            set.extend(e.rec.temp_paths());
        }
        set.insert(e.rec.target_path());
    }
    set
}


pub(super) fn file_identity(p: &Path) -> Option<(u64, Option<std::time::SystemTime>)> {
    let m = std::fs::metadata(p).ok().filter(|m| m.is_file())?;
    Some((m.len(), m.modified().ok()))
}

/// The temporary files of `rec` go, never one that a download still in
/// the list uses (a download removed while a new one of the same file
/// started took that one's file away: it went on into nothing).
pub(super) fn remove_temp_files(rec: &DownloadRecord, in_use: &HashSet<PathBuf>) -> bool {
    let mut ok = true;
    if rec.kind == DownloadKind::Torrent && rec.status != Status::Completed {
        // what an unfinished torrent got so far is its partial data
        ok &= remove_torrent_data(rec);
    }
    for p in rec.temp_paths().into_iter().filter(|p| !in_use.contains(p)) {
        if p.is_dir() {
            ok &= std::fs::remove_dir_all(&p).is_ok();
        } else if p.exists() {
            ok &= std::fs::remove_file(&p).is_ok();
        }
    }
    ok
}


/// Copy `from` to `to` (another disk), telling how far it is; stops at once
/// when `cancel` fires.
pub(super) fn copy_watched(from: &Path, to: &Path, on: &dyn Fn(f64), cancel: &CancellationToken) -> anyhow::Result<()> {
    use std::io::{Read, Write};
    let total = std::fs::metadata(from)?.len().max(1);
    let mut src = std::fs::File::open(from)?;
    let mut dst = std::io::BufWriter::with_capacity(4 << 20, std::fs::File::create(to)?);
    let mut buf = vec![0u8; 4 << 20];
    let mut done = 0u64;
    loop {
        if cancel.is_cancelled() {
            return Err(Cancelled.into());
        }
        let n = src.read(&mut buf)?;
        if n == 0 {
            break;
        }
        dst.write_all(&buf[..n])?;
        done += n as u64;
        on(done as f64 / total as f64);
    }
    dst.flush()?;
    Ok(())
}

/// Where a part of a video comes from.

/// The finished file put in its place under `name` in `dir`, or a free
/// numbered name: a file that appeared there meanwhile is never replaced.
/// An antivirus or indexer that holds the new file for a moment does not
/// fail the download: it is tried again for a few seconds. (where, moved?)
/// Not moved: another disk (it is copied then).
pub(super) fn move_into_place(part: &Path, dir: &Path, name: &str, replace: bool) -> (PathBuf, bool) {
    // the name to use: a numbered one when a file has it already, unless
    // the user said that file is to be replaced
    let pick = || if !replace && dir.join(name).exists() { dir.join(filename::unique_name(dir, name)) } else { dir.join(name) };
    let mut wait = 100;
    for _ in 0..12 {
        let target = pick();
        if replace && target.is_file() {
            // the old file goes now that the new one is complete (a file
            // that is read-only or in use stays, and the move below says so)
            let _ = std::fs::remove_file(&target);
        }
        match std::fs::rename(part, &target) {
            Ok(()) => return (target, true),
            // held by another program for a moment (access denied, in use)
            Err(e) if cfg!(windows) && matches!(e.raw_os_error(), Some(5 | 32 | 33)) && part.exists() => {
                std::thread::sleep(Duration::from_millis(wait));
                wait = (wait * 2).min(1000);
            }
            Err(_) => return (target, false),
        }
    }
    (pick(), false)
}

/// Packed files: their bytes look random, long runs of zero bytes never
/// happen in them.
pub(super) fn is_packed(file_name: &str) -> bool {
    matches!(
        filename::extension(file_name).as_str(),
        "rar" | "zip" | "7z" | "gz" | "tgz" | "xz" | "txz" | "bz2" | "zst" | "lz" | "lzma" | "cab"
    ) || file_name.to_ascii_lowercase().contains(".part") && file_name.to_ascii_lowercase().ends_with(".rar")
}

/// Runs of at least 64 KiB of zero bytes in the file: [start, end).
pub(super) fn find_holes(path: &Path) -> Vec<(u64, u64)> {
    const MIN_HOLE: u64 = 64 * 1024;
    use std::io::Read;
    let Ok(mut f) = std::fs::File::open(path) else { return Vec::new() };
    let mut buf = vec![0u8; 1 << 20];
    let (mut at, mut run_start): (u64, Option<u64>) = (0, None);
    let mut holes = Vec::new();
    loop {
        let n = match f.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        let chunk = &buf[..n];
        // a whole buffer of zeros is checked fast
        if chunk.iter().all(|b| *b == 0) {
            run_start.get_or_insert(at);
        } else {
            for (i, b) in chunk.iter().enumerate() {
                let pos = at + i as u64;
                if *b == 0 {
                    run_start.get_or_insert(pos);
                } else if let Some(s) = run_start.take() {
                    if pos - s >= MIN_HOLE {
                        holes.push((s, pos));
                    }
                }
            }
        }
        at += n as u64;
    }
    if let Some(s) = run_start {
        if at - s >= MIN_HOLE {
            holes.push((s, at));
        }
    }
    holes
}

/// A table where only the holes are left to get.
pub(super) fn segments_for_holes(total: u64, holes: &[(u64, u64)]) -> Vec<segments::Segment> {
    let mut out = Vec::new();
    let mut at = 0;
    for &(a, b) in holes {
        if a > at {
            out.push(segments::Segment { pos: a, ..segments::Segment::new(at, a) });
        }
        out.push(segments::Segment::new(a, b));
        at = b;
    }
    if at < total {
        out.push(segments::Segment { pos: total, ..segments::Segment::new(at, total) });
    }
    out
}

/// A video or song file that is not one: a small file whose start is a web
/// page or a stream's list of pieces. The reason, for the user.
pub(super) fn not_the_media(part: &Path, file_name: &str) -> Option<String> {
    let media = matches!(
        filename::extension(file_name).as_str(),
        "mp4" | "mkv" | "webm" | "mov" | "avi" | "flv" | "m4v" | "mp3" | "m4a" | "aac" | "ogg" | "opus" | "wav" | "ts"
    );
    let len = std::fs::metadata(part).ok()?.len();
    if !media || len == 0 || len > 512 * 1024 {
        return None;
    }
    let mut head = vec![0u8; 512.min(len as usize)];
    use std::io::Read;
    std::fs::File::open(part).ok()?.read_exact(&mut head).ok()?;
    let text = String::from_utf8_lossy(&head).trim_start_matches('\u{feff}').trim_start().to_ascii_lowercase();
    if text.starts_with("#extm3u") {
        return Some("the site gave a list of pieces of a video stream, not the video (it cannot be saved as one file this way): play the video on its page and use the add-in's button there".into());
    }
    if text.starts_with("<!doctype") || text.starts_with("<html") || text.starts_with("<?xml") || text.starts_with("{\"") {
        return Some("the site gave a web page, not the video (the site protects its videos, or the link has expired): play the video on its page and use the add-in's button there".into());
    }
    None
}


#[cfg(test)]
mod inside_tests {
    use super::{inside, song_title};
    #[test]
    fn mp3_titles() {
        assert_eq!(song_title("My Song [mp3].mp3"), "My Song");
        assert_eq!(song_title("Live [2024] mix.mp3"), "Live [2024] mix");
        assert_eq!(song_title("plain.mp3"), "plain");
    }
    use std::path::Path;
    #[test]
    fn nothing_outside_the_folder() {
        let d = Path::new("/d/Video");
        assert!(inside(Path::new("/d/Video/pack/a.bin"), d));
        assert!(!inside(Path::new("/d/Video/../x.bin"), d));
        assert!(!inside(Path::new("/d/Video"), d));
        assert!(!inside(Path::new("/d/Other/a.bin"), d));
    }
}


#[cfg(test)]
mod media_tests {
    use super::{find_holes, is_packed, not_the_media, segments_for_holes};

    #[test]
    fn empty_parts_of_a_packed_file_are_found() {
        let dir = std::env::temp_dir().join(format!("ezoo-holes-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("a.rar.sgpart");
        let mut data: Vec<u8> = (0..3_000_000u32).map(|i| (i.wrapping_mul(2654435761) >> 13) as u8 | 1).collect();
        for b in &mut data[1_000_123..1_300_000] {
            *b = 0;
        }
        // a few zeros in a row are normal
        for b in &mut data[2_000_000..2_000_100] {
            *b = 0;
        }
        std::fs::write(&p, &data).unwrap();
        assert_eq!(find_holes(&p), vec![(1_000_123, 1_300_000)]);
        assert!(is_packed("big.part01.rar") && is_packed("x.ZIP") && !is_packed("disk.iso"));
        let t = segments_for_holes(3_000_000, &[(1_000_123, 1_300_000)]);
        assert_eq!(super::segments::downloaded(&t), 3_000_000 - (1_300_000 - 1_000_123));
        assert_eq!(t.iter().map(|s| s.end - s.start).sum::<u64>(), 3_000_000);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_page_is_not_a_video() {
        let dir = std::env::temp_dir().join(format!("ezoo-notmedia-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("x.sgpart");
        std::fs::write(&p, b"<!DOCTYPE html><html><body>no</body></html>").unwrap();
        assert!(not_the_media(&p, "film.mp4").unwrap().contains("web page"));
        assert_eq!(not_the_media(&p, "notes.html"), None);
        std::fs::write(&p, b"#EXTM3U\n#EXT-X-VERSION:3\n").unwrap();
        assert!(not_the_media(&p, "film.mp4").unwrap().contains("stream"));
        std::fs::write(&p, [0u8, 0, 0, 0x20, b'f', b't', b'y', b'p']).unwrap();
        assert_eq!(not_the_media(&p, "film.mp4"), None);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
