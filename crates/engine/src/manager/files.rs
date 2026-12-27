//! Filesystem moves, target updates, finalization, and temporary-file cleanup.

use super::*;

static STAGING_SEQ: AtomicU64 = AtomicU64::new(0);

fn paths_refer_to_same_file(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(ca), Ok(cb)) => ca == cb,
        _ => false,
    }
}

fn is_cross_device_error(e: &std::io::Error) -> bool {
    if e.kind() == std::io::ErrorKind::CrossesDevices {
        return true;
    }
    #[cfg(windows)]
    if e.raw_os_error() == Some(17) {
        return true; // ERROR_NOT_SAME_DEVICE
    }
    #[cfg(unix)]
    if e.raw_os_error() == Some(18) {
        return true; // EXDEV
    }
    false
}

/// Atomically move `from` to `to`, failing without overwriting if `to` already exists.
fn rename_no_replace(from: &Path, to: &Path) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Storage::FileSystem::MoveFileExW;
        let src: Vec<u16> = from.as_os_str().encode_wide().chain(Some(0)).collect();
        let dst: Vec<u16> = to.as_os_str().encode_wide().chain(Some(0)).collect();
        // MOVEFILE_REPLACE_EXISTING = 1; passing 0 fails atomically if dst exists
        // and fails with ERROR_NOT_SAME_DEVICE (17) across volumes.
        let ok = unsafe { MoveFileExW(src.as_ptr(), dst.as_ptr(), 0) };
        if ok == 0 {
            Err(std::io::Error::last_os_error())
        } else {
            Ok(())
        }
    }
    #[cfg(not(windows))]
    {
        if from.is_dir() {
            if to.exists() {
                return Err(std::io::Error::new(std::io::ErrorKind::AlreadyExists, "destination already exists"));
            }
            return std::fs::rename(from, to);
        }
        std::fs::hard_link(from, to)?;
        std::fs::remove_file(from)?;
        Ok(())
    }
}

fn create_unique_staging_file(dir: &Path, base_name: &str) -> std::io::Result<(PathBuf, std::fs::File)> {
    let pid = std::process::id();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    for _ in 0..64 {
        let seq = STAGING_SEQ.fetch_add(1, Ordering::Relaxed);
        let candidate = dir.join(format!(".{base_name}.ezoo-move-{pid}-{nanos}-{seq}.tmp"));
        match std::fs::OpenOptions::new().write(true).create_new(true).open(&candidate) {
            Ok(f) => return Ok((candidate, f)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(std::io::Error::new(std::io::ErrorKind::AlreadyExists, "could not allocate unique staging file"))
}

fn remove_file_retry(path: &Path) -> std::io::Result<()> {
    crate::fileio::set_hidden(path, false);
    for _ in 0..10 {
        match std::fs::remove_file(path) {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) if cfg!(windows) && matches!(e.raw_os_error(), Some(5 | 32 | 33)) => {
                std::thread::sleep(Duration::from_millis(100));
            }
            Err(e) => return Err(e),
        }
    }
    std::fs::remove_file(path)
}

pub(crate) fn move_path_safely(
    from: &Path,
    new_path: &Path,
    replace: bool,
    force_cross_device: bool,
    before_promote: Option<&dyn Fn(&Path)>,
) -> anyhow::Result<()> {
    if paths_refer_to_same_file(from, new_path) {
        return Ok(());
    }
    if !from.exists() {
        return Err(std::io::Error::from(std::io::ErrorKind::NotFound).into());
    }
    if new_path.exists() && !replace {
        anyhow::bail!("a file with this name is already in that folder: {}", new_path.display());
    }
    let dir = new_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(dir)?;

    let fast_err = if force_cross_device {
        Some(std::io::Error::other("forced cross-device test"))
    } else {
        let res = if replace {
            std::fs::rename(from, new_path)
        } else {
            rename_no_replace(from, new_path)
        };
        match res {
            Ok(()) => return Ok(()),
            Err(e) => Some(e),
        }
    };

    if let Some(err) = fast_err {
        if !force_cross_device && !is_cross_device_error(&err) {
            return Err(err.into());
        }
    }

    // Cross-device fallback: copy to a uniquely created staging file on the
    // destination filesystem, verify length, promote atomically, then remove source.
    let base_name = new_path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".into());
    let expected_len = std::fs::metadata(from)?.len();
    let (tmp, mut dst) = create_unique_staging_file(dir, &base_name)?;
    let copy_res = (|| -> std::io::Result<()> {
        let mut src = std::fs::File::open(from)?;
        let copied = std::io::copy(&mut src, &mut dst)?;
        use std::io::Write;
        dst.flush()?;
        dst.sync_all()?;
        drop(src);
        if copied != expected_len {
            return Err(std::io::Error::other("the copy is not complete"));
        }
        Ok(())
    })();
    drop(dst);
    if copy_res.is_ok() {
        let on_disk_ok = std::fs::metadata(&tmp).map(|m| m.len() == expected_len).unwrap_or(false);
        if !on_disk_ok {
            let _ = std::fs::remove_file(&tmp);
            anyhow::bail!("the file could not be moved: staging verification failed");
        }
    } else if let Err(e) = copy_res {
        let _ = std::fs::remove_file(&tmp);
        return Err(anyhow!("the file could not be moved: {e}"));
    }

    if let Some(hook) = before_promote {
        hook(&tmp);
    }

    let promote = if replace {
        std::fs::rename(&tmp, new_path)
    } else {
        rename_no_replace(&tmp, new_path)
    };
    if let Err(e) = promote {
        let _ = std::fs::remove_file(&tmp);
        return Err(anyhow!("the file could not be moved: {e}"));
    }

    if let Err(rm_err) = remove_file_retry(from) {
        if !replace {
            if let Err(rollback_err) = std::fs::remove_file(new_path) {
                anyhow::bail!(
                    "the file was copied to {}, but removing the original failed ({rm_err}); rollback also failed ({rollback_err})",
                    new_path.display()
                );
            }
        }
        anyhow::bail!("the file was moved, but removing the original {} failed: {rm_err}", from.display());
    }
    Ok(())
}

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
        move_path_safely(&from, new_path, replace, false, None)?;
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
    /// or the temporary file moves along transactionally).
    pub fn change_target(&self, id: DownloadId, dir: &Path, name: &str) -> anyhow::Result<()> {
        let mut inner = self.inner.lock_ok();
        let e = inner.entries.get_mut(&id).ok_or_else(|| anyhow!("download not found"))?;
        if e.task.is_some() {
            anyhow::bail!("stop the download first");
        }
        if e.rec.status == Status::Completed {
            anyhow::bail!("use Move / Rename for finished files");
        }
        let mut next = e.rec.clone();
        next.save_dir = dir.to_path_buf();
        next.file_name = filename::sanitize(name);
        next.auto_name = false;
        next.category = self.settings.read_ok().category_of(&next.file_name, &next.url);

        let pairs: Vec<(PathBuf, PathBuf)> = e
            .rec
            .temp_paths()
            .into_iter()
            .zip(next.temp_paths())
            .filter(|(from, to)| from.exists() && !paths_refer_to_same_file(from, to))
            .collect();

        // Check destination collisions before modifying any filesystem state.
        let from_set: Vec<&PathBuf> = pairs.iter().map(|(f, _)| f).collect();
        for (_, to) in &pairs {
            if to.exists() && !from_set.iter().any(|f| paths_refer_to_same_file(f, to)) {
                anyhow::bail!("a temporary file already exists at {}", to.display());
            }
        }

        std::fs::create_dir_all(dir)?;
        let mut moved: Vec<(PathBuf, PathBuf)> = Vec::new();
        for (from, to) in pairs {
            if let Err(err) = rename_no_replace(&from, &to) {
                let mut rollback_errs = Vec::new();
                for (orig, dest) in moved.into_iter().rev() {
                    if let Err(re) = rename_no_replace(&dest, &orig) {
                        rollback_errs.push(format!("{} -> {}: {re}", dest.display(), orig.display()));
                    }
                }
                if rollback_errs.is_empty() {
                    anyhow::bail!("could not move the partly downloaded data: {err}");
                }
                anyhow::bail!(
                    "could not move the partly downloaded data ({err}); rollback also failed: {}",
                    rollback_errs.join("; ")
                );
            }
            moved.push((from, to));
        }

        e.rec = next;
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
    pub(super) async fn finish_file(
        &self,
        id: DownloadId,
        rec: &DownloadRecord,
        progress: &Arc<Progress>,
        cancel: &CancellationToken,
        checksum_verified: bool,
    ) -> anyhow::Result<()> {
        progress.assembling.store(true, Ordering::Relaxed);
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
        if !checksum_verified {
            if let Some(want) = want
                .as_deref()
                .filter(|_| rec.kind == DownloadKind::Http && rec.clip.is_none())
                .and_then(crate::checksum::Expected::parse)
            {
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
        }
        if let Err(e) = std::fs::create_dir_all(&save_dir) {
            progress.set_step(None);
            return Err(e.into());
        }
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
            let expected_len = std::fs::metadata(&part).map(|m| m.len()).ok();
            let (from, to, p2, c2) = (part.clone(), target.clone(), progress.clone(), cancel.clone());
            let copied = tokio::task::spawn_blocking(move || copy_watched(&from, &to, &|f| p2.step_at(f), &c2)).await?;
            if let Err(e) = copied {
                let _ = std::fs::remove_file(&target);
                progress.set_step(None);
                return Err(e);
            }
            if let Some(exp) = expected_len {
                let got = std::fs::metadata(&target).map(|m| m.len()).unwrap_or(0);
                if got != exp {
                    let _ = std::fs::remove_file(&target);
                    progress.set_step(None);
                    anyhow::bail!("copied file size mismatch ({got} instead of {exp} bytes)");
                }
            }
            let t2 = target.clone();
            tokio::task::spawn_blocking(move || std::fs::OpenOptions::new().write(true).open(&t2).and_then(|f| f.sync_all())).await?.ok();
            let p_rm = part.clone();
            tokio::task::spawn_blocking(move || remove_file_retry(&p_rm)).await.ok();
        }
        crate::fileio::set_hidden(&target, false);
        progress.set_step(None);
        if !target.is_file() {
            anyhow::bail!("finished file is missing at {}", target.display());
        }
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
            crate::fileio::set_hidden(&p, false);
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

/// Runs of at least 64 KiB of zero bytes in the file: [start, end), reporting progress and honoring cancellation.
pub(super) fn find_holes_watched(path: &Path, on: &dyn Fn(f64), stop: &dyn Fn() -> bool) -> anyhow::Result<Vec<(u64, u64)>> {
    const MIN_HOLE: u64 = 64 * 1024;
    use std::io::Read;
    let Ok(mut f) = std::fs::File::open(path) else { return Ok(Vec::new()) };
    let total = f.metadata().map(|m| m.len()).unwrap_or(0).max(1);
    let mut buf = vec![0u8; 1 << 20];
    let (mut at, mut run_start): (u64, Option<u64>) = (0, None);
    let mut holes = Vec::new();
    loop {
        if stop() {
            return Err(Cancelled.into());
        }
        let n = match f.read(&mut buf) {
            Ok(0) => break,
            Err(e) => return Err(e.into()),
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
        on(at as f64 / total as f64);
    }
    if let Some(s) = run_start {
        if at - s >= MIN_HOLE {
            holes.push((s, at));
        }
    }
    Ok(holes)
}

#[cfg(test)]
pub(super) fn find_holes(path: &Path) -> Vec<(u64, u64)> {
    find_holes_watched(path, &|_| {}, &|| false).unwrap_or_default()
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

#[cfg(test)]
mod move_tests {
    use super::{find_holes_watched, move_path_safely, Cancelled};
    use std::sync::atomic::{AtomicBool, Ordering};

    #[test]
    fn move_path_safely_covers_collisions_cross_device_and_equivalent_paths() {
        let root = std::env::temp_dir().join(format!("ezoo-movetest-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let src_dir = root.join("src");
        let dst_dir = root.join("dst");
        std::fs::create_dir_all(&src_dir).unwrap();
        std::fs::create_dir_all(&dst_dir).unwrap();

        // 1. Equivalent path returns Ok(()) without touching the file
        let f1 = src_dir.join("a.bin");
        std::fs::write(&f1, b"payload-a").unwrap();
        move_path_safely(&f1, &src_dir.join(".").join("a.bin"), false, false, None).unwrap();
        assert_eq!(std::fs::read(&f1).unwrap(), b"payload-a");

        // 2. Existing destination with replace=false preserves both files
        let existing = dst_dir.join("target.bin");
        std::fs::write(&existing, b"keep-existing").unwrap();
        assert!(move_path_safely(&f1, &existing, false, false, None).is_err());
        assert_eq!(std::fs::read(&existing).unwrap(), b"keep-existing");
        assert_eq!(std::fs::read(&f1).unwrap(), b"payload-a");

        // 3. Same-disk non-cross-device error (e.g. destination is an existing directory)
        // returns an error without creating staging files
        assert!(move_path_safely(&f1, &dst_dir, true, false, None).is_err());
        let stray_tmp: Vec<_> = std::fs::read_dir(&dst_dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains("ezoo-move"))
            .collect();
        assert!(stray_tmp.is_empty());

        // 4. Simulated cross-device move with a pre-existing predictable staging file:
        // unrelated `.target2.bin.ezoo-move` is preserved untouched.
        let predictable = dst_dir.join(".target2.bin.ezoo-move");
        std::fs::write(&predictable, b"unrelated-user-file").unwrap();
        let target2 = dst_dir.join("target2.bin");
        move_path_safely(&f1, &target2, false, true, None).unwrap();
        assert_eq!(std::fs::read(&target2).unwrap(), b"payload-a");
        assert!(!f1.exists());
        assert_eq!(std::fs::read(&predictable).unwrap(), b"unrelated-user-file");

        // 5. Simulated cross-device move where a destination file appears concurrently
        // right before promote (replace=false): fails cleanly and preserves both.
        let f2 = src_dir.join("b.bin");
        std::fs::write(&f2, b"payload-b").unwrap();
        let race_target = dst_dir.join("raced.bin");
        let rt_clone = race_target.clone();
        let hook = move |_tmp: &std::path::Path| {
            std::fs::write(&rt_clone, b"winner").unwrap();
        };
        assert!(move_path_safely(&f2, &race_target, false, true, Some(&hook)).is_err());
        assert_eq!(std::fs::read(&race_target).unwrap(), b"winner");
        assert_eq!(std::fs::read(&f2).unwrap(), b"payload-b");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn find_holes_watched_reports_progress_and_honors_cancel() {
        let dir = std::env::temp_dir().join(format!("ezoo-holeswatch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("arch.7z.sgpart");
        let mut data = vec![0x5Au8; 2_500_000];
        data[1_000_000..1_200_000].fill(0);
        std::fs::write(&p, &data).unwrap();

        let last = std::cell::Cell::new(0.0f64);
        let holes = find_holes_watched(&p, &|f| last.set(f), &|| false).unwrap();
        assert_eq!(holes, vec![(1_000_000, 1_200_000)]);
        assert!((last.get() - 1.0).abs() < 1e-6, "progress should reach 1.0, got {}", last.get());

        let stop = AtomicBool::new(false);
        let err = find_holes_watched(&p, &|_| stop.store(true, Ordering::Relaxed), &|| {
            stop.load(Ordering::Relaxed)
        })
        .unwrap_err();
        assert!(err.is::<Cancelled>(), "expected Cancelled, got {err:#}");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
