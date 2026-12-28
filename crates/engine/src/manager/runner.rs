//! Task execution pipelines for HTTP/HLS, FTP, DASH, clips, and link refresh.

use super::*;
use crate::http_download::HttpJob;

/// After the error of a queue file that is tried again.
pub(super) const TRYING_AGAIN: &str = " (trying again)";
/// How long a failed queue file waits before it is tried again.
#[cfg(not(test))]
pub(super) const RETRY_WAIT: Duration = Duration::from_secs(20);
#[cfg(test)]
pub(super) const RETRY_WAIT: Duration = Duration::from_millis(300);

impl Manager {
    pub(super) async fn run_entry(self: Arc<Self>, id: DownloadId, cancel: CancellationToken) {
        let progress = self.inner.lock_ok().entries.get(&id).map(|e| e.progress.clone());
        let mut tries = 0u32;
        // server trouble: tries without anything new downloaded in between
        let mut stuck = 0u32;
        // new links fetched because the old one stopped working
        let mut relinks = 0u32;
        // the bytes when a new link was fetched last: a link that worked a
        // while again starts the count anew (a long download whose link
        // expires every few hours is not given up after 6)
        let mut relink_bytes = 0u64;
        // a download without resume started again from the beginning
        let mut restarts = 0u32;
        let mut last_bytes = progress.as_ref().map(|p| p.bytes.load(Ordering::Relaxed)).unwrap_or(0);
        let result = loop {
            let r = self.run_download(id, cancel.clone()).await;
            match (&r, &progress) {
                // no internet when starting (or the whole transfer broke off):
                // wait in place and try again until it is back or the user stops it
                (Err(e), Some(p)) if !cancel.is_cancelled() && !e.is::<Cancelled>() && http::is_network_error(e) => {
                    tries += 1;
                    p.waiting.store(true, Ordering::Relaxed);
                    tokio::select! {
                        _ = tokio::time::sleep(http::reconnect_delay(tries)) => {}
                        _ = cancel.cancelled() => break Err(Cancelled.into()),
                    }
                }
                // a busy server, a transfer that broke off (big files): it
                // goes on by itself later, from where it was. Given up only
                // when many tries in a row brought nothing new (hours).
                // the link stopped working (expired): a new one, checked before
                // anything more is written; given up after 6 tries
                // (a download that got nothing yet: 2 tries, it may never have worked)
                (Err(e), Some(p))
                    if !cancel.is_cancelled()
                        && !e.is::<Cancelled>()
                        && http::is_link_gone(e)
                        && relinks < if p.bytes.load(Ordering::Relaxed) > 0 { 6 } else { 2 } =>
                {
                    let now = p.bytes.load(Ordering::Relaxed);
                    if relinks > 0 && now > relink_bytes {
                        relinks = 0;
                    }
                    relink_bytes = now;
                    relinks += 1;
                    self.relink.lock_ok().insert(id);
                    let wait = http::relink_delay(relinks);
                    let note = format!("the link stopped working - getting a new one in {} s (try {relinks})", wait.as_secs());
                    self.update(id, move |x| x.error = Some(note));
                    tokio::select! {
                        _ = tokio::time::sleep(wait) => {}
                        _ = cancel.cancelled() => break Err(Cancelled.into()),
                    }
                }
                (Err(e), Some(p)) if !cancel.is_cancelled() && !e.is::<Cancelled>() && http::is_passing_error(e) && self.resumable(id) => {
                    let now = p.bytes.load(Ordering::Relaxed);
                    stuck = if now > last_bytes { 1 } else { stuck + 1 };
                    last_bytes = now;
                    // about an hour of tries that brought nothing
                    if stuck > 60 {
                        break r;
                    }
                    let wait = http::retry_delay(stuck);
                    let note = format!("{e:#} - trying again in {} s", wait.as_secs());
                    self.update(id, move |x| x.error = Some(note));
                    tokio::select! {
                        _ = tokio::time::sleep(wait) => {}
                        _ = cancel.cancelled() => break Err(Cancelled.into()),
                    }
                }
                // a server that can't resume (no byte ranges) had trouble: it
                // starts again from the beginning by itself, a few times
                (Err(e), Some(_)) if !cancel.is_cancelled() && !e.is::<Cancelled>() && http::is_passing_error(e) && restarts < 3 => {
                    restarts += 1;
                    let wait = http::retry_delay(restarts);
                    let note = format!("{e:#} - the server can't resume, starting again in {} s (try {restarts})", wait.as_secs());
                    self.update(id, move |x| x.error = Some(note));
                    tokio::select! {
                        _ = tokio::time::sleep(wait) => {}
                        _ = cancel.cancelled() => break Err(Cancelled.into()),
                    }
                }
                _ => break r,
            }
        };
        if let Some(p) = &progress {
            p.waiting.store(false, Ordering::Relaxed);
        }
        self.relink.lock_ok().remove(&id);
        {
            let mut inner = self.inner.lock_ok();
            let mut finished = false;
            let mut failed = false;
            let mut open_file = false;
            let mut mark: Option<(PathBuf, String, Option<String>)> = None;
            let mut action = AfterDone::Nothing;
            let settings = self.settings();
            if let Some(e) = inner.entries.get_mut(&id) {
                e.task = None;
                e.rec.segments = e.segs.lock_ok().clone();
                e.rec.audio_segments = e.audio_segs.lock_ok().clone();
                e.rec.downloaded = e.progress.bytes.load(Ordering::Relaxed);
                e.rec.parts_total = e.progress.parts_total.load(Ordering::Relaxed);
                e.rec.parts_done = e.progress.parts_done.load(Ordering::Relaxed);
                e.progress.assembling.store(false, Ordering::Relaxed);
                match result {
                    Ok(()) => {
                        e.rec.status = Status::Completed;
                        e.rec.error = None;
                        e.rec.finished_at = Some(Utc::now());
                        e.rec.segments.clear();
                        e.rec.audio_segments.clear();
                        if e.rec.total_size.is_none() {
                            e.rec.total_size = Some(e.rec.downloaded);
                        }
                        e.segs.lock_ok().clear();
                        e.audio_segs.lock_ok().clear();
                        finished = true;
                        mark = Some((
                            e.rec.target_path(),
                            e.rec.final_url.clone().unwrap_or_else(|| e.rec.url.clone()),
                            e.rec.headers.referer.clone(),
                        ));
                        action = std::mem::take(&mut e.rec.on_complete);
                        let queue_def = e.rec.queue.and_then(|q| settings.queue(q));
                        open_file = queue_def.map(|q| q.open_when_done).unwrap_or(false);
                        if queue_def.map(|q| q.remove_completed).unwrap_or(false) {
                            e.rec.queue = None;
                        }
                    }
                    Err(err) if cancel.is_cancelled() || err.is::<Cancelled>() => {
                        if e.rec.status.is_running() {
                            e.rec.status = Status::Paused;
                        }
                    }
                    Err(err) => {
                        // the queue tries a failed file again a few times
                        let retries = e.rec.queue.and_then(|q| settings.queue(q)).map(|q| q.retries).unwrap_or(0);
                        if e.rec.retry_count < retries {
                            e.rec.retry_count += 1;
                            e.rec.status = Status::Queued;
                            e.rec.error = Some(format!("{err:#}{TRYING_AGAIN}"));
                        } else {
                            e.rec.status = Status::Failed;
                            e.rec.error = Some(format!("{err:#}"));
                            failed = true;
                        }
                    }
                }
            }
            // subtitles chosen for this very video (the add-in's "With subtitles")
            let own_subs = if finished { inner.entries.get(&id).and_then(|e| e.rec.subs.clone().map(|s| (e.rec.clone(), s))) } else { None };
            if let Some((rec, subs)) = own_subs {
                if let Some(page) = rec.source_page.clone() {
                    let (fmt, langs) = subs.split_once(':').unwrap_or(("srt", subs.as_str()));
                    let codes: Vec<String> = langs.split(',').map(str::to_string).collect();
                    let srt = fmt != "vtt";
                    let (stem, _) = filename::split_ext(&rec.file_name);
                    let (stem, dir) = (stem.to_string(), rec.save_dir.clone());
                    self.rt.spawn_blocking(move || {
                        let _ = ytdlp::fetch_subtitle_tracks(&page, &dir, &stem, &codes, srt);
                    });
                }
            } else if finished && settings.subtitles && !settings.subtitle_langs.trim().is_empty() {
                // a site's video: its subtitles next to it (when there are any)
                if let Some(e) = inner.entries.get(&id) {
                    if let (Some(page), DownloadKind::Dash | DownloadKind::Http | DownloadKind::Hls) = (e.rec.source_page.clone(), e.rec.kind) {
                        let (dir, langs) = (e.rec.save_dir.clone(), settings.subtitle_langs.clone());
                        let (stem, _) = filename::split_ext(&e.rec.file_name);
                        let stem = stem.to_string();
                        if !matches!(filename::extension(&e.rec.file_name).as_str(), "mp3" | "m4a" | "opus" | "ogg") {
                            self.rt.spawn_blocking(move || {
                                let _ = ytdlp::fetch_subtitles(&page, &dir, &stem, &langs);
                            });
                        }
                    }
                }
            }
            if finished {
                // before anything can open it: the file comes from the internet
                if let Some((path, host, referrer)) = &mark {
                    system::mark_from_internet(path, host, referrer.as_deref());
                }
                inner.completed.push(id);
                inner.events.push(Event::Completed(id));
                if open_file {
                    inner.events.push(Event::OpenFile(id));
                }
            }
            if failed {
                inner.events.push(Event::Failed(id));
            }
            inner.dirty = true;
            drop(inner);
            if action != AfterDone::Nothing {
                self.after_done(action);
            }
        }
        self.pump();
    }


    async fn run_download(self: &Arc<Self>, id: DownloadId, cancel: CancellationToken) -> anyhow::Result<()> {
        let settings = self.settings();
        let (mut rec, segs, audio_segs, progress, limiter) = {
            let inner = self.inner.lock_ok();
            let e = inner.entries.get(&id).ok_or_else(|| anyhow!("download was removed"))?;
            (e.rec.clone(), e.segs.clone(), e.audio_segs.clone(), e.progress.clone(), e.limiter.clone())
        };
        if let Some(q) = rec.pick_quality.clone() {
            self.resolve_pick(id, &mut rec, &q, &cancel).await?;
        }
        rec.headers = with_login(&settings, &rec.url, &rec.headers);
        rec.connections = settings.connections_for(&rec.url, rec.connections);
        if rec.clip.is_some() && rec.kind != DownloadKind::Torrent {
            return self.run_clip(id, rec, progress, limiter, cancel, &settings).await;
        }
        if rec.kind == DownloadKind::Dash {
            return self.run_dash(id, rec, segs, audio_segs, progress, limiter, cancel, &settings).await;
        }
        if rec.kind == DownloadKind::Torrent {
            return self.run_torrent(id, rec, progress, cancel, &settings).await;
        }
        if crate::ftp::is_ftp(&rec.url) {
            return self.run_ftp(id, rec, segs, progress, limiter, cancel, &settings).await;
        }
        self.refresh_source(id, &mut rec, &cancel).await?;

        // Fresh look at the server every time: links behind redirects often
        // expire, and the file may have changed since we paused.
        let client = self.shared.client();
        // nothing on the disk yet: the answer the look got a moment ago (kept
        // open) is where the file comes from, not a new request
        let fresh = rec.downloaded == 0 && segs.lock_ok().is_empty() && !self.relink.lock_ok().contains(&id);
        let kept = if fresh { http::take_kept(&rec.url) } else { None };
        if kept.is_none() {
            http::drop_kept(&rec.url);
        }
        let (p, mut opening) = match kept {
            Some((p, answer)) => (p, Some(answer)),
            None => {
                let p = tokio::select! {
                    r = http::probe(&client, &rec.url, &rec.headers, &settings.user_agent) => r?,
                    _ = cancel.cancelled() => return Err(Cancelled.into()),
                };
                // the look itself kept its answer: taken too
                let answer = if fresh { http::take_kept(&rec.url).map(|(_, a)| a) } else { http::drop_kept(&rec.url); None };
                (p, answer)
            }
        };
        let (had_partial, have) = {
            let table = segs.lock_ok();
            let h = segments::downloaded(&table);
            (!table.is_empty() && h > 0, h)
        };
        let check_name = if rec.auto_name && !had_partial && rec.downloaded == 0 {
            &p.file_name
        } else {
            &rec.file_name
        };
        if is_unexpected_page_for(&p, check_name) {
            anyhow::bail!(
                "the address opens a web page, not a file (the link may have expired - use \"Refresh download address\")"
            );
        }
        // a new link after the old one stopped working: only the same file
        // (same size, parts can be asked for) goes on from where it was
        if self.relink.lock_ok().contains(&id) && !segs.lock_ok().is_empty() {
            same_file(&p, rec.total_size)?;
            self.relink.lock_ok().remove(&id);
        }
        let same_place = rec.final_url.as_deref() == Some(p.final_url.as_str());
        let etag_changed = rec.etag.is_some() && p.etag.is_some() && rec.etag != p.etag;
        let time_changed = rec.server_time.is_some() && p.last_modified.is_some() && rec.server_time != p.last_modified;
        let validator_changed = (same_place && etag_changed)
            || ((rec.etag.is_none() || p.etag.is_none()) && time_changed);
        if had_partial {
            match rec.total_size {
                Some(old_size) => {
                    let is_error_body = is_unexpected_error_body_for(&p, &rec.file_name)
                        && (p.total_size != Some(old_size) || !p.resumable);
                    let lost_resume_small = rec.resumable && !p.resumable && p.total_size != Some(old_size);
                    let size_mismatch = p.total_size != Some(old_size)
                        && (p.total_size.is_none_or(|n| n < have) || !(validator_changed && p.resumable));
                    if is_error_body || lost_resume_small || size_mismatch {
                        anyhow::bail!(
                            "the server returned a different response ({} instead of {old_size} bytes) - your partial download was kept; use \"Refresh download address\" to resume",
                            p.total_size.map(|n| n.to_string()).unwrap_or_else(|| "unknown size".into())
                        );
                    }
                }
                None => {
                    let is_error_body = is_unexpected_error_body_for(&p, &rec.file_name);
                    let smaller_than_have = p.total_size.is_some_and(|n| n < have);
                    if is_error_body || smaller_than_have {
                        anyhow::bail!(
                            "the server returned a different response ({} instead of at least {have} bytes) - your partial download was kept; use \"Refresh download address\" to resume",
                            p.total_size.map(|n| n.to_string()).unwrap_or_else(|| "unknown size".into())
                        );
                    }
                    // Non-error binary responses (unknown size or >= have) are allowed
                    // through to restart cleanly because non-resumable streams cannot
                    // resume mid-stream once the real file returns.
                }
            }
        }
        let reset = {
            let mut table = segs.lock_ok();
            let changed = rec.total_size.is_some() && p.total_size != rec.total_size;
            let other_version = !table.is_empty() && validator_changed;
            if changed || other_version || !p.resumable {
                table.clear();
                true
            } else {
                false
            }
        };
        if reset {
            rec.etag = p.etag.clone();
            rec.server_time = p.last_modified;
        } else {
            rec.etag = p.etag.clone().or(rec.etag.take());
            rec.server_time = p.last_modified.or(rec.server_time);
        }
        if rec.checksum.is_none() {
            rec.checksum = p.digest.as_deref().and_then(crate::checksum::Expected::parse).map(|e| e.text());
        }
        // the server only took the request without the browser's cookies /
        // referrer: the download asks the same way
        if let Some(h) = &p.headers_used {
            let auth = rec.headers.auth.clone();
            rec.headers = h.clone();
            rec.headers.auth = auth;
        }
        rec.final_url = Some(p.final_url.clone());
        rec.total_size = p.total_size;
        rec.resumable = p.resumable;
        rec.kind = p.kind;
        rec.connections = settings.connections_for(&p.final_url, rec.connections);
        // where it was to go when this start began (the user may choose
        // another name / folder meanwhile, in "Download File Info")
        let (was_dir, was_name) = (rec.save_dir.clone(), rec.file_name.clone());
        // added without a name (batch, clipboard): use the server's real name
        // and the matching category folder before the first byte is written
        if rec.auto_name && segs.lock_ok().is_empty() && rec.downloaded == 0 && p.file_name != rec.file_name {
            let new_cat = settings.category_of(&p.file_name, &rec.url);
            let dir = if rec.save_dir == settings.dir_for(&rec.category) {
                settings.dir_for(&new_cat)
            } else {
                rec.save_dir.clone()
            };
            let _ = std::fs::create_dir_all(&dir);
            let name = free_name(&self.inner.lock_ok(), &dir, &p.file_name);
            rec.file_name = name;
            rec.save_dir = dir;
            rec.category = new_cat;
        }
        rec.auto_name = false;
        {
            let r = rec.clone();
            self.update(id, move |x| {
                x.final_url = r.final_url;
                x.total_size = r.total_size;
                x.resumable = r.resumable;
                x.kind = r.kind;
                // only when nobody changed them in the meantime
                if x.save_dir == was_dir && x.file_name == was_name {
                    x.file_name = r.file_name;
                    x.save_dir = r.save_dir;
                    x.category = r.category;
                }
                x.auto_name = false;
                x.server_time = r.server_time;
                x.etag = r.etag;
                if x.checksum.is_none() {
                    x.checksum = r.checksum;
                }
                if x.status == Status::Connecting {
                    x.status = Status::Downloading;
                }
            });
        }
        if let Some(total) = rec.total_size {
            let have = segments::downloaded(&segs.lock_ok());
            system::check_room(&rec.work_dir(), total.saturating_sub(have), Some(total)).map_err(|m| anyhow!(m))?;
            if rec.work_dir() != rec.save_dir {
                // the finished file is copied over to the other disk
                system::check_room(&rec.save_dir, total, Some(total)).map_err(|m| anyhow!(m))?;
            }
        }

        let part = rec.part_path();
        let mut checksum_verified = false;
        match rec.kind {
            DownloadKind::Http => {
                let validator = rec
                    .etag
                    .clone()
                    .or_else(|| rec.server_time.map(http::format_http_date));
                let job = HttpJob {
                    url: rec.request_url().to_string(),
                    headers: rec.headers.clone(),
                    user_agent: settings.user_agent.clone(),
                    total_size: rec.total_size,
                    resumable: rec.resumable,
                    part_path: part.clone(),
                    connections: rec.connections,
                    min_split: settings.min_split(),
                    retries: settings.retries,
                    progress_base: 0,
                    max_request: http_download::max_request_for(rec.request_url()),
                    limiter: limiter.clone(),
                    check: http_download::FileCheck::new(validator, opening.take()),
                };
                http_download::run(self.shared.clone(), job.clone(), segs.clone(), progress.clone(), cancel.clone()).await?;
                // a packed file (RAR, ZIP, 7z...) never has long runs of empty
                // bytes: when a checksum is available, verify it once here with
                // UI progress; only scan for zero-run holes if the checksum is
                // absent or fails (preventing redundant 2x-3x full-file scans).
                if let (true, Some(total)) = (rec.resumable && is_packed(&rec.file_name), rec.total_size) {
                    let want = {
                        let inner = self.inner.lock_ok();
                        inner
                            .entries
                            .get(&id)
                            .and_then(|e| e.rec.checksum.clone())
                            .or_else(|| rec.checksum.clone())
                    };
                    let want = want
                        .as_deref()
                        .filter(|_| rec.clip.is_none())
                        .and_then(crate::checksum::Expected::parse);

                    progress.assembling.store(true, Ordering::Relaxed);
                    progress.set_step(Some(Step::Check));
                    if let Some(want) = want {
                        let (p2, pr, c2, w2) = (part.clone(), progress.clone(), cancel.clone(), want);
                        let same = tokio::task::spawn_blocking(move || {
                            crate::checksum::matches(&p2, &w2, &|f| pr.step_at(f), &|| c2.is_cancelled())
                        })
                        .await?;
                        if cancel.is_cancelled() {
                            progress.set_step(None);
                            progress.assembling.store(false, Ordering::Relaxed);
                            return Err(Cancelled.into());
                        }
                        if same.unwrap_or(false) {
                            checksum_verified = true;
                        }
                    }
                    if !checksum_verified {
                        let (p2, pr, c2) = (part.clone(), progress.clone(), cancel.clone());
                        let holes = tokio::task::spawn_blocking(move || {
                            find_holes_watched(&p2, &|f| pr.step_at(f), &|| c2.is_cancelled())
                        })
                        .await?;
                        if cancel.is_cancelled() {
                            progress.set_step(None);
                            progress.assembling.store(false, Ordering::Relaxed);
                            return Err(Cancelled.into());
                        }
                        let holes = match holes {
                            Ok(h) => h,
                            Err(e) if e.is::<Cancelled>() => {
                                progress.set_step(None);
                                progress.assembling.store(false, Ordering::Relaxed);
                                return Err(e);
                            }
                            Err(_) => Vec::new(),
                        };
                        if !holes.is_empty() {
                            progress.set_step(None);
                            progress.assembling.store(false, Ordering::Relaxed);
                            let missing: u64 = holes.iter().map(|(a, b)| b - a).sum();
                            eprintln!("{}: {} empty parts ({missing} bytes): fetched again", rec.file_name, holes.len());
                            *segs.lock_ok() = segments_for_holes(total, &holes);
                            progress.bytes.fetch_sub(missing.min(progress.bytes.load(Ordering::Relaxed)), Ordering::Relaxed);
                            http_download::run(self.shared.clone(), job, segs, progress.clone(), cancel.clone()).await?;
                        }
                    }
                    progress.set_step(None);
                }
            }
            DownloadKind::Hls => {
                let job = HlsJob {
                    url: rec.request_url().to_string(),
                    headers: rec.headers.clone(),
                    user_agent: settings.user_agent.clone(),
                    output: part.clone(),
                    temp_dir: rec.hls_temp_dir(),
                    connections: rec.connections,
                    retries: settings.retries,
                    limiter: limiter.clone(),
                    clip: None,
                };
                hls::run(self.shared.clone(), job, progress.clone(), cancel.clone()).await?;
            }
            DownloadKind::Dash => unreachable!("handled by run_dash"),
            DownloadKind::Torrent => unreachable!("handled by run_torrent"),
        }
        if rec.source_key.as_deref() == Some(ytdlp::MP3_KEY) {
            // "Audio · MP3": the sound is here, now make the MP3 file
            progress.assembling.store(true, Ordering::Relaxed);
            let (input, tmp) = (part.clone(), part.with_extension("mp3tmp"));
            let t2 = tmp.clone();
            let title = song_title(&rec.file_name);
            let kbps = ytdlp::mp3_kbps();
            // ffmpeg missing: fetched again first
            crate::tools::restore_ffmpeg(&self.client()).await;
            progress.set_step(Some(Step::ToMp3));
            let (p2, c2) = (progress.clone(), cancel.clone());
            let made = tokio::task::spawn_blocking(move || mux::to_mp3_watched(&input, &t2, kbps, Some(&title), &|f| p2.step_at(f), Some(&c2))).await?;
            if made.is_err() {
                progress.set_step(None);
            }
            made?;
            std::fs::rename(&tmp, &part)?;
        }
        let ext = filename::extension(&rec.file_name);
        if rec.kind == DownloadKind::Hls
            && (ext == "ts" || (ext == "mp4" && is_mpegts_file(&part)))
            && mux::find_ffmpeg().is_some()
        {
            // a joined stream: an ordinary MP4 plays everywhere and can be
            // wound forward; if that fails the file stays as it is
            progress.assembling.store(true, Ordering::Relaxed);
            let (input, tmp) = (part.clone(), part.with_extension("mp4tmp"));
            let t2 = tmp.clone();
            // ffmpeg missing: fetched again first
            crate::tools::restore_ffmpeg(&self.client()).await;
            progress.set_step(Some(Step::ToMp4));
            let (p2, c2) = (progress.clone(), cancel.clone());
            let chapters = rec.chapters.clone();
            let r = tokio::task::spawn_blocking(move || mux::ts_to_mp4_with_chapters(&input, &t2, &chapters, &|f| p2.step_at(f), Some(&c2))).await;
            if cancel.is_cancelled() {
                progress.set_step(None);
                return Err(Cancelled.into());
            }
            let made = r.map(|r| r.is_ok()).unwrap_or(false);
            if made && std::fs::rename(&tmp, &part).is_ok() {
                if ext == "ts" {
                    let (stem, _) = filename::split_ext(&rec.file_name);
                    let mp4 = format!("{stem}.mp4");
                    let name = if rec.replace_file { mp4 } else { filename::unique_name(&rec.save_dir, &mp4) };
                    self.update(id, move |x| x.file_name = name);
                }
            } else {
                let _ = std::fs::remove_file(&tmp);
            }
        }
        if rec.kind == DownloadKind::Http
            && !rec.chapters.is_empty()
            && rec.source_key.as_deref() != Some(ytdlp::MP3_KEY)
            && matches!(filename::extension(&rec.file_name).as_str(), "mp4" | "mkv" | "webm" | "mov" | "m4v")
            && mux::find_ffmpeg().is_some()
        {
            // single-file video with chapter markers: copy-remux chapters in
            // without re-encoding; failure is non-fatal so the download stays
            progress.assembling.store(true, Ordering::Relaxed);
            let (input, tmp) = (part.clone(), part.with_extension("chtmp"));
            let (t2, name, chapters) = (tmp.clone(), rec.file_name.clone(), rec.chapters.clone());
            progress.set_step(Some(Step::Join));
            let (p2, c2) = (progress.clone(), cancel.clone());
            let r = tokio::task::spawn_blocking(move || mux::embed_chapters(&input, &t2, &name, &chapters, &|f| p2.step_at(f), Some(&c2))).await;
            if cancel.is_cancelled() {
                progress.set_step(None);
                let _ = std::fs::remove_file(&tmp);
                return Err(Cancelled.into());
            }
            let made = r.map(|r| r.is_ok()).unwrap_or(false) && std::fs::metadata(&tmp).map(|m| m.len() > 0).unwrap_or(false);
            if made {
                let _ = std::fs::rename(&tmp, &part);
            } else {
                let _ = std::fs::remove_file(&tmp);
            }
            progress.set_step(None);
        }
        self.finish_file(id, &rec, &progress, &cancel, checksum_verified).await
    }

    /// A file on an FTP server: its size and date asked (a changed file is
    /// begun again), then fetched in parts when the server allows.
    #[allow(clippy::too_many_arguments)]
    async fn run_ftp(
        self: &Arc<Self>,
        id: DownloadId,
        mut rec: DownloadRecord,
        segs: SegTable,
        progress: Arc<Progress>,
        limiter: Arc<SpeedLimiter>,
        cancel: CancellationToken,
        settings: &Settings,
    ) -> anyhow::Result<()> {
        let auth = rec.headers.auth.clone();
        let look = tokio::select! {
            r = crate::ftp::look(&rec.url, auth.as_ref()) => r?,
            _ = cancel.cancelled() => return Err(Cancelled.into()),
        };
        {
            let mut table = segs.lock_ok();
            let changed = rec.total_size.is_some() && look.size != rec.total_size;
            let other_version = !table.is_empty() && rec.server_time.is_some() && look.modified.is_some() && rec.server_time != look.modified;
            if changed || other_version || !look.rest {
                table.clear();
            }
        }
        rec.total_size = look.size;
        rec.resumable = look.rest && look.size.is_some();
        rec.server_time = look.modified.or(rec.server_time);
        rec.final_url = Some(rec.url.clone());
        {
            let r = rec.clone();
            self.update(id, move |x| {
                x.total_size = r.total_size;
                x.resumable = r.resumable;
                x.server_time = r.server_time;
                x.final_url = r.final_url;
                if x.status == Status::Connecting {
                    x.status = Status::Downloading;
                }
            });
        }
        if let Some(total) = rec.total_size {
            let have = segments::downloaded(&segs.lock_ok());
            system::check_room(&rec.work_dir(), total.saturating_sub(have), Some(total)).map_err(|m| anyhow!(m))?;
        }
        let job = crate::ftp::FtpJob {
            url: rec.url.clone(),
            auth,
            path: look.path,
            total_size: rec.total_size,
            rest: look.rest,
            part_path: rec.part_path(),
            connections: rec.connections,
            min_split: settings.min_split(),
            retries: settings.retries,
            limiter,
        };
        crate::ftp::run(self.shared.clone(), job, segs, progress.clone(), cancel.clone()).await?;
        self.finish_file(id, &rec, &progress, &cancel, false).await
    }

    /// "Download a part of a video": only the part is fetched (the parts of
    /// a stream that play then, or what ffmpeg reads of the video through
    /// our own address), then cut on the time asked.
    async fn run_clip(
        self: &Arc<Self>,
        id: DownloadId,
        mut rec: DownloadRecord,
        progress: Arc<Progress>,
        limiter: Arc<SpeedLimiter>,
        cancel: CancellationToken,
        settings: &Settings,
    ) -> anyhow::Result<()> {
        let c = rec.clip.ok_or_else(|| anyhow!("no part chosen"))?;
        self.update(id, |x| {
            if x.status == Status::Connecting {
                x.status = Status::Downloading;
            }
        });
        let mp3 = (rec.source_key.as_deref() == Some(ytdlp::MP3_KEY)).then(|| (ytdlp::mp3_kbps(), song_title(&rec.file_name)));
        let out = clip::Output::for_name(&rec.file_name, mp3);
        let part = rec.part_path();
        let _ = std::fs::create_dir_all(rec.work_dir());
        if rec.kind != DownloadKind::Hls {
            // old links of a video page are asked for again
            self.refresh_source(id, &mut rec, &cancel).await?;
        }
        let src = ClipSource {
            url: rec.request_url().to_string(),
            audio_url: rec.audio_url.clone(),
            headers: rec.headers.clone(),
            hls: rec.kind == DownloadKind::Hls,
        };
        let work = ClipWork {
            joined: rec.video_part_path(),
            parts: rec.hls_temp_dir(),
            connections: rec.connections,
            retries: settings.retries,
            user_agent: settings.user_agent.clone(),
        };
        let result = cut_source(self.shared.clone(), &src, c, &out, &part, &work, limiter, progress.clone(), &cancel).await;
        let done = result?;
        if done == clip::Done::QuickInstead {
            self.update(id, |x| {
                let note = "The exact cut is not possible for this video's kind of picture: it was cut the quick way.";
                x.description = Some(match x.description.take().filter(|d| !d.trim().is_empty()) {
                    Some(d) => format!("{d}\n{note}"),
                    None => note.to_string(),
                });
            });
        }
        progress.assembling.store(false, Ordering::Relaxed);
        self.finish_file(id, &rec, &progress, &cancel, false).await
    }


    /// A playlist video added as its page: ask yt-dlp for its links now and
    /// take the wanted quality.
    async fn resolve_pick(
        &self,
        id: DownloadId,
        rec: &mut DownloadRecord,
        quality: &str,
        cancel: &CancellationToken,
    ) -> anyhow::Result<()> {
        let page = rec.source_page.clone().unwrap_or_else(|| rec.url.clone());
        let p2 = page.clone();
        let job = tokio::task::spawn_blocking(move || ytdlp::resolve(&p2, None));
        let info = tokio::select! {
            r = job => r??,
            _ = cancel.cancelled() => return Err(Cancelled.into()),
        };
        let opt = ytdlp::pick_option(&info.options, quality)
            .ok_or_else(|| anyhow!("no downloadable video was found on this page"))?;
        rec.url = opt.video_url.clone();
        rec.final_url = None;
        rec.audio_url = opt.audio_url.clone();
        rec.kind = if opt.audio_url.is_some() { DownloadKind::Dash } else { DownloadKind::Http };
        rec.source_page = Some(page.clone());
        rec.source_key = Some(opt.key.clone());
        rec.chapters = info.chapters.clone();
        ytdlp::apply_headers(&mut rec.headers, &opt.headers);
        // The name shown in the playlist window stays (it is in the user's
        // language); only a list that gave no name takes the video's own
        // title, keeping the "07 - " number of the playlist. The real
        // container decides the extension.
        let (stem, ext) = filename::split_ext(&rec.file_name);
        let stem = playlist_stem(stem, &info.title);
        if !ext.eq_ignore_ascii_case(&opt.ext) || stem != filename::split_ext(&rec.file_name).0 {
            let wanted = filename::sanitize(&format!("{stem}.{}", opt.ext));
            rec.file_name = free_name(&self.inner.lock_ok(), &rec.save_dir, &wanted);
        }
        rec.pick_quality = None;
        rec.category = self.settings.read_ok().category_of(&rec.file_name, &page);
        let r = rec.clone();
        self.update(id, move |x| {
            x.url = r.url;
            x.final_url = None;
            x.audio_url = r.audio_url;
            x.kind = r.kind;
            x.source_page = r.source_page;
            x.source_key = r.source_key;
            x.chapters = r.chapters;
            x.headers = r.headers;
            x.file_name = r.file_name;
            x.category = r.category;
            x.pick_quality = None;
        });
        Ok(())
    }

    /// YouTube links expire after a few hours. When this download came from a
    /// YouTube page and is being resumed (or waited a while), ask yt-dlp for
    /// fresh links of the same quality. Failure is not fatal: we try the old ones.
    async fn refresh_source(
        &self,
        id: DownloadId,
        rec: &mut DownloadRecord,
        cancel: &CancellationToken,
    ) -> anyhow::Result<()> {
        let (Some(page), Some(key)) = (rec.source_page.clone(), rec.source_key.clone()) else {
            return Ok(());
        };
        let started = !rec.segments.is_empty() || rec.downloaded > 0;
        let old = Utc::now().signed_duration_since(rec.added_at) > chrono::Duration::minutes(30);
        if !started && !old {
            return Ok(());
        }
        let job = tokio::task::spawn_blocking(move || ytdlp::resolve_key(&page, &key));
        let fresh = tokio::select! {
            r = job => r,
            _ = cancel.cancelled() => return Err(Cancelled.into()),
        };
        if let Ok(Ok(opt)) = fresh {
            rec.url = opt.video_url.clone();
            rec.final_url = None;
            rec.audio_url = opt.audio_url.clone();
            ytdlp::apply_headers(&mut rec.headers, &opt.headers);
            let r = rec.clone();
            self.update(id, move |x| {
                x.url = r.url;
                x.final_url = None;
                x.audio_url = r.audio_url;
                x.headers = r.headers;
            });
        }
        Ok(())
    }


    /// YouTube style download: video-only + audio-only streams, each with
    /// many connections, then merged by ffmpeg into one file.
    #[allow(clippy::too_many_arguments)]
    async fn run_dash(
        self: &Arc<Self>,
        id: DownloadId,
        mut rec: DownloadRecord,
        segs: SegTable,
        audio_segs: SegTable,
        progress: Arc<Progress>,
        limiter: Arc<SpeedLimiter>,
        cancel: CancellationToken,
        settings: &Settings,
    ) -> anyhow::Result<()> {
        let audio_url = rec
            .audio_url
            .clone()
            .ok_or_else(|| anyhow!("this download has no audio stream"))?;
        if hls::is_hls_url(&rec.url) || hls::is_hls_url(&audio_url) {
            let (v_hls, a_hls) = (hls::is_hls_url(&rec.url), hls::is_hls_url(&audio_url));
            return self
                .run_hls_dash(id, rec, audio_url, v_hls, a_hls, segs, audio_segs, progress, limiter, cancel, settings)
                .await;
        }
        let finished = |t: &SegTable| {
            let t = t.lock_ok();
            !t.is_empty() && segments::all_finished(&t)
        };
        // both parts already on disk (e.g. ffmpeg was missing last time):
        // skip the network completely, the links may have expired by now
        let both_done = finished(&segs)
            && finished(&audio_segs)
            && rec.video_part_path().exists()
            && rec.audio_part_path().exists();

        if !both_done {
            self.refresh_source(id, &mut rec, &cancel).await?;
            let audio_url = rec.audio_url.clone().unwrap_or(audio_url);
            let ua = settings.user_agent.clone();
            let client = self.shared.client();
            let probes = async {
                tokio::try_join!(
                    http::probe(&client, &rec.url, &rec.headers, &ua),
                    http::probe(&client, &audio_url, &rec.headers, &ua),
                )
            };
            let (vp, ap) = tokio::select! {
                r = probes => r?,
                _ = cancel.cancelled() => return Err(Cancelled.into()),
            };
            if vp.kind == DownloadKind::Hls || ap.kind == DownloadKind::Hls {
                rec.url = vp.final_url.clone();
                let a_url = ap.final_url.clone();
                return self
                    .run_hls_dash(
                        id,
                        rec,
                        a_url,
                        vp.kind == DownloadKind::Hls,
                        ap.kind == DownloadKind::Hls,
                        segs,
                        audio_segs,
                        progress,
                        limiter,
                        cancel,
                        settings,
                    )
                    .await;
            }
            let old_audio = rec.total_size.zip(rec.video_size).map(|(t, v)| t.saturating_sub(v));
            if self.relink.lock_ok().contains(&id) {
                if !segs.lock_ok().is_empty() {
                    same_file(&vp, rec.video_size)?;
                }
                if !audio_segs.lock_ok().is_empty() {
                    same_file(&ap, old_audio)?;
                }
                self.relink.lock_ok().remove(&id);
            }
            if vp.total_size != rec.video_size || !vp.resumable {
                segs.lock_ok().clear();
            }
            if ap.total_size != old_audio || !ap.resumable {
                audio_segs.lock_ok().clear();
            }
            rec.video_size = vp.total_size;
            rec.total_size = vp.total_size.zip(ap.total_size).map(|(v, a)| v + a);
            rec.resumable = vp.resumable && ap.resumable;
            rec.final_url = Some(vp.final_url.clone());
            if let Some(total) = rec.total_size {
                let have = segments::downloaded(&segs.lock_ok()) + segments::downloaded(&audio_segs.lock_ok());
                // video + audio parts, then the merged file next to them
                system::check_room(&rec.work_dir(), (total * 2).saturating_sub(have), Some(total)).map_err(|m| anyhow!(m))?;
            }
            {
                let r = rec.clone();
                self.update(id, move |x| {
                    x.final_url = r.final_url;
                    x.total_size = r.total_size;
                    x.video_size = r.video_size;
                    x.resumable = r.resumable;
                    if x.status == Status::Connecting {
                        x.status = Status::Downloading;
                    }
                });
            }

            let video_validator = vp.etag.clone().or_else(|| vp.last_modified.map(http::format_http_date));
            let audio_validator = ap.etag.clone().or_else(|| ap.last_modified.map(http::format_http_date));
            let video_job = HttpJob {
                url: vp.final_url.clone(),
                headers: rec.headers.clone(),
                user_agent: ua.clone(),
                total_size: vp.total_size,
                resumable: vp.resumable,
                part_path: rec.video_part_path(),
                connections: rec.connections,
                min_split: settings.min_split(),
                retries: settings.retries,
                progress_base: 0,
                max_request: http_download::max_request_for(&vp.final_url),
                limiter: limiter.clone(),
                check: http_download::FileCheck::new(video_validator, None),
            };
            http_download::run(self.shared.clone(), video_job.clone(), segs.clone(), progress.clone(), cancel.clone())
                .await?;
            let video_bytes = vp.total_size.unwrap_or_else(|| progress.bytes.load(Ordering::Relaxed));
            let audio_job = HttpJob {
                url: ap.final_url.clone(),
                total_size: ap.total_size,
                resumable: ap.resumable,
                part_path: rec.audio_part_path(),
                progress_base: video_bytes,
                max_request: http_download::max_request_for(&ap.final_url),
                check: http_download::FileCheck::new(audio_validator, None),
                ..video_job
            };
            http_download::run(self.shared.clone(), audio_job, audio_segs.clone(), progress.clone(), cancel.clone())
                .await?;
        } else {
            self.update(id, |x| {
                if x.status == Status::Connecting {
                    x.status = Status::Downloading;
                }
            });
        }

        // merge
        progress.assembling.store(true, Ordering::Relaxed);
        let (video, audio, output, name) = (
            rec.video_part_path(),
            rec.audio_part_path(),
            rec.part_path(),
            rec.file_name.clone(),
        );
        // ffmpeg missing: fetched again first
        crate::tools::restore_ffmpeg(&self.client()).await;
        progress.set_step(Some(Step::Join));
        let (p2, c2) = (progress.clone(), cancel.clone());
        let chapters = rec.chapters.clone();
        let joined = tokio::task::spawn_blocking(move || mux::merge_with_chapters(&video, &audio, &output, &name, &chapters, &|f| p2.step_at(f), Some(&c2))).await?;
        if joined.is_err() {
            progress.set_step(None);
        }
        joined?;
        let _ = std::fs::remove_file(rec.video_part_path());
        let _ = std::fs::remove_file(rec.audio_part_path());
        self.finish_file(id, &rec, &progress, &cancel, false).await
    }

    /// Separate-audio HLS download (video HLS + audio HLS, or mixed HLS/HTTP):
    /// downloads both tracks into temporary part files, merges them with ffmpeg
    /// into the target container (e.g. MP4) with chapters, and cleans up temps.
    #[allow(clippy::too_many_arguments)]
    async fn run_hls_dash(
        self: &Arc<Self>,
        id: DownloadId,
        rec: DownloadRecord,
        audio_url: String,
        video_is_hls: bool,
        audio_is_hls: bool,
        segs: SegTable,
        audio_segs: SegTable,
        progress: Arc<Progress>,
        limiter: Arc<SpeedLimiter>,
        cancel: CancellationToken,
        settings: &Settings,
    ) -> anyhow::Result<()> {
        let _ = std::fs::create_dir_all(rec.work_dir());
        self.update(id, |x| {
            if x.status == Status::Connecting {
                x.status = Status::Downloading;
            }
        });

        let video_part = rec.video_part_path();
        let audio_part = rec.audio_part_path();
        let video_temp_dir = rec.hls_temp_dir();
        let audio_temp_dir = rec.hls_audio_temp_dir();
        let ua = settings.user_agent.clone();

        let video_already_done = video_is_hls
            && std::fs::metadata(&video_part).map(|m| m.len() > 0).unwrap_or(false)
            && !video_temp_dir.exists();
        if !video_already_done {
            if video_is_hls {
                let vjob = HlsJob {
                    url: rec.request_url().to_string(),
                    headers: rec.headers.clone(),
                    user_agent: ua.clone(),
                    output: video_part.clone(),
                    temp_dir: video_temp_dir.clone(),
                    connections: rec.connections,
                    retries: settings.retries,
                    limiter: limiter.clone(),
                    clip: None,
                };
                hls::run(self.shared.clone(), vjob, progress.clone(), cancel.clone()).await?;
            } else {
                let client = self.shared.client();
                let vp = tokio::select! {
                    r = http::probe(&client, &rec.url, &rec.headers, &ua) => r?,
                    _ = cancel.cancelled() => return Err(Cancelled.into()),
                };
                let video_validator = vp.etag.clone().or_else(|| vp.last_modified.map(http::format_http_date));
                let vjob = HttpJob {
                    url: vp.final_url.clone(),
                    headers: rec.headers.clone(),
                    user_agent: ua.clone(),
                    total_size: vp.total_size,
                    resumable: vp.resumable,
                    part_path: video_part.clone(),
                    connections: rec.connections,
                    min_split: settings.min_split(),
                    retries: settings.retries,
                    progress_base: 0,
                    max_request: http_download::max_request_for(&vp.final_url),
                    limiter: limiter.clone(),
                    check: http_download::FileCheck::new(video_validator, None),
                };
                http_download::run(self.shared.clone(), vjob, segs, progress.clone(), cancel.clone()).await?;
            }
        }
        let video_bytes = std::fs::metadata(&video_part)
            .map(|m| m.len())
            .unwrap_or_else(|_| progress.bytes.load(Ordering::Relaxed));
        progress.bytes.store(video_bytes, Ordering::Relaxed);

        let audio_already_done = audio_is_hls
            && std::fs::metadata(&audio_part).map(|m| m.len() > 0).unwrap_or(false)
            && !audio_temp_dir.exists();
        if !audio_already_done {
            if audio_is_hls {
                let audio_prog = Arc::new(Progress::default());
                let (main_p, sub_p) = (progress.clone(), audio_prog.clone());
                let mirror = tokio::spawn(async move {
                    let mut iv = tokio::time::interval(Duration::from_millis(150));
                    loop {
                        iv.tick().await;
                        main_p
                            .bytes
                            .store(video_bytes.saturating_add(sub_p.bytes.load(Ordering::Relaxed)), Ordering::Relaxed);
                        main_p
                            .connections
                            .store(sub_p.connections.load(Ordering::Relaxed), Ordering::Relaxed);
                    }
                });
                let ajob = HlsJob {
                    url: audio_url,
                    headers: rec.headers.clone(),
                    user_agent: ua.clone(),
                    output: audio_part.clone(),
                    temp_dir: audio_temp_dir.clone(),
                    connections: rec.connections,
                    retries: settings.retries,
                    limiter: limiter.clone(),
                    clip: None,
                };
                let res = hls::run(self.shared.clone(), ajob, audio_prog.clone(), cancel.clone()).await;
                mirror.abort();
                progress.connections.store(0, Ordering::Relaxed);
                res?;
            } else {
                let client = self.shared.client();
                let ap = tokio::select! {
                    r = http::probe(&client, &audio_url, &rec.headers, &ua) => r?,
                    _ = cancel.cancelled() => return Err(Cancelled.into()),
                };
                let audio_validator = ap.etag.clone().or_else(|| ap.last_modified.map(http::format_http_date));
                let ajob = HttpJob {
                    url: ap.final_url.clone(),
                    headers: rec.headers.clone(),
                    user_agent: ua,
                    total_size: ap.total_size,
                    resumable: ap.resumable,
                    part_path: audio_part.clone(),
                    connections: rec.connections,
                    min_split: settings.min_split(),
                    retries: settings.retries,
                    progress_base: video_bytes,
                    max_request: http_download::max_request_for(&ap.final_url),
                    limiter,
                    check: http_download::FileCheck::new(audio_validator, None),
                };
                http_download::run(self.shared.clone(), ajob, audio_segs, progress.clone(), cancel.clone()).await?;
            }
        }
        let audio_bytes = std::fs::metadata(&audio_part).map(|m| m.len()).unwrap_or(0);
        progress.bytes.store(video_bytes.saturating_add(audio_bytes), Ordering::Relaxed);

        // Merge separate video + audio into final container (e.g. MP4)
        progress.assembling.store(true, Ordering::Relaxed);
        let (output, name, chapters) = (rec.part_path(), rec.file_name.clone(), rec.chapters.clone());
        crate::tools::restore_ffmpeg(&self.client()).await;
        progress.set_step(Some(Step::Join));
        let (p2, c2) = (progress.clone(), cancel.clone());
        let (vp_path, ap_path) = (video_part.clone(), audio_part.clone());
        let joined = tokio::task::spawn_blocking(move || {
            mux::merge_with_chapters(&vp_path, &ap_path, &output, &name, &chapters, &|f| p2.step_at(f), Some(&c2))
        })
        .await?;
        if joined.is_err() {
            progress.set_step(None);
        }
        joined?;
        let _ = std::fs::remove_file(&video_part);
        let _ = std::fs::remove_file(&audio_part);
        let _ = std::fs::remove_dir_all(&video_temp_dir);
        let _ = std::fs::remove_dir_all(&audio_temp_dir);
        self.finish_file(id, &rec, &progress, &cancel, false).await
    }

}

/// Sniff whether a local file begins with MPEG-TS packet sync bytes (`0x47`
/// every 188 bytes) so `.mp4`-named TS streams are remuxed while fMP4 stays as-is.
fn is_mpegts_file(path: &Path) -> bool {
    use std::io::Read;
    let Ok(mut f) = std::fs::File::open(path) else {
        return false;
    };
    let mut buf = [0u8; 376];
    let Ok(n) = f.read(&mut buf) else {
        return false;
    };
    if n >= 376 {
        buf[0] == 0x47 && buf[188] == 0x47
    } else if n >= 188 {
        buf[0] == 0x47
    } else {
        false
    }
}

/// Where the work of a cut goes (streams).
pub(super) struct ClipWork {
    pub(super) joined: PathBuf,
    pub(super) parts: PathBuf,
    pub(super) connections: u32,
    pub(super) retries: u32,
    pub(super) user_agent: String,
}

/// Only `c` of `src` into `output` (see `run_clip`).
#[allow(clippy::too_many_arguments)]
pub(super) async fn cut_source(
    shared: Arc<Shared>,
    src: &ClipSource,
    c: Clip,
    out: &clip::Output,
    output: &Path,
    work: &ClipWork,
    limiter: Arc<SpeedLimiter>,
    progress: Arc<Progress>,
    cancel: &CancellationToken,
) -> anyhow::Result<clip::Done> {
    // ffmpeg missing: fetched again first
    crate::tools::restore_ffmpeg(&shared.client()).await;
    let ffmpeg = mux::find_ffmpeg().ok_or_else(|| anyhow!("{}", mux::MISSING))?;
    let mut tickets = Vec::new();
    // a stream behind an address that does not say so (".m3u8")
    let mut hls = src.hls;
    if !hls && src.audio_url.is_none() {
        let client = shared.client();
        let p = tokio::select! {
            r = http::probe(&client, &src.url, &src.headers, &work.user_agent) => r.ok(),
            _ = cancel.cancelled() => return Err(Cancelled.into()),
        };
        hls = p.map(|p| p.kind == DownloadKind::Hls).unwrap_or(false);
    }
    let (inputs, from) = if hls {
        let job = HlsJob {
            url: src.url.clone(),
            headers: src.headers.clone(),
            user_agent: work.user_agent.clone(),
            output: work.joined.clone(),
            temp_dir: work.parts.clone(),
            connections: work.connections,
            retries: work.retries,
            limiter,
            clip: Some((c.start, c.end)),
        };
        let first_at = hls::run(shared.clone(), job, progress.clone(), cancel.clone()).await?;
        progress.assembling.store(true, Ordering::Relaxed);
        progress.set_step(Some(Step::Cut));
        (vec![work.joined.to_string_lossy().into_owned()], (c.start - first_at).max(0.0))
    } else {
        let mut inputs = Vec::new();
        for url in std::iter::once(src.url.clone()).chain(src.audio_url.clone()) {
            let s = clipserve::Source { url, headers: src.headers.clone(), user_agent: work.user_agent.clone() };
            let t = clipserve::open(shared.clone(), s, progress.clone()).await?;
            inputs.push(t.url.clone());
            tickets.push(t);
        }
        progress.parts_total.store(1000, Ordering::Relaxed);
        progress.parts_done.store(0, Ordering::Relaxed);
        progress.connections.store(inputs.len() as u32, Ordering::Relaxed);
        (inputs, c.start)
    };
    let remote = !hls;
    let p2 = progress.clone();
    let result = clip::cut(
        &ffmpeg,
        &inputs,
        from,
        c.len(),
        c.exact,
        out,
        output,
        move |f| {
            if remote {
                p2.parts_done.store((f * 1000.0) as u32, Ordering::Relaxed);
            } else {
                p2.step_at(f);
            }
        },
        cancel,
    )
    .await;
    drop(tickets);
    progress.connections.store(0, Ordering::Relaxed);
    progress.set_step(None);
    if hls && result.is_ok() {
        let _ = std::fs::remove_file(&work.joined);
    }
    result
}

fn is_unexpected_page_for(p: &ProbeResult, saved_file_name: &str) -> bool {
    let ct = p.content_type.as_deref().unwrap_or("").to_ascii_lowercase();
    let ext = filename::extension(saved_file_name);
    p.is_web_page() || (ct.starts_with("text/html") && !matches!(ext.as_str(), "htm" | "html" | "mht" | "mhtml"))
}

fn is_unexpected_error_body_for(p: &ProbeResult, saved_file_name: &str) -> bool {
    let ct = p.content_type.as_deref().unwrap_or("").to_ascii_lowercase();
    let ext = filename::extension(saved_file_name);
    (ct.starts_with("text/plain") && !matches!(ext.as_str(), "txt" | "log" | "csv" | "md" | "srt" | "vtt"))
        || (ct.starts_with("application/json") && ext != "json")
        || ((ct.starts_with("application/xml") || ct.starts_with("text/xml")) && ext != "xml")
}

