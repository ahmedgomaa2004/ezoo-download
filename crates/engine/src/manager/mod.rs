//! The download manager: owns every download, runs the queue, the scheduler,
//! speed measurement and persistence. The UI only talks to this type.

use crate::sync::{LockOk, RwOk};
use crate::http::SendOrdered;
use crate::config::{parse_hhmm, AfterDone, QueueDef, Settings, MAIN_QUEUE};
use crate::{clip, clipserve};
use crate::filename;
use crate::hls::{self, HlsJob};
use crate::http::{self, build_client_with, Progress, ProxyConfig, Shared};
use crate::http_download::{self, Cancelled, SegTable};
use crate::limiter::SpeedLimiter;
use crate::model::*;
use crate::mux;
use crate::ytdlp;
use crate::torrent;
use crate::bt;
use crate::segments;
use crate::store;
use crate::system;
use anyhow::anyhow;
use chrono::{Datelike, Timelike, Utc};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};
use tokio::runtime::Handle;
use tokio_util::sync::CancellationToken;

mod files;
mod queues;
mod runner;
mod torrent_ops;

use files::{
    file_identity, find_holes_watched, inside, is_packed, paths_in_use_but, remove_temp_files,
    remove_torrent_data, segments_for_holes,
};
use runner::{cut_source, ClipWork};
pub use torrent_ops::TORRENT_DRY_TEXT;

pub(super) struct Entry {
    pub(super) rec: DownloadRecord,
    pub(super) segs: SegTable,
    /// Dash downloads only: segment table of the audio stream
    pub(super) audio_segs: SegTable,
    /// this download's own speed limit (on top of the global one)
    pub(super) limiter: Arc<SpeedLimiter>,
    pub(super) progress: Arc<Progress>,
    /// `Some` while a task is working on this download
    pub(super) task: Option<CancellationToken>,
    pub(super) speed: SpeedMeter,
    /// bytes counted for the download quota so far
    pub(super) quota_prev: u64,
}

/// Things that happened, for sounds and messages in the app.
#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    Completed(DownloadId),
    Failed(DownloadId),
    QueueStarted(u64),
    QueueDone(u64),
    /// Options > Connection > download limit reached; downloads were stopped
    QuotaReached,
    /// the queue wants this finished file opened
    OpenFile(DownloadId),
}

#[derive(Default)]
pub(super) struct SpeedMeter {
    /// (time, bytes) samples of the last ~2 seconds
    samples: std::collections::VecDeque<(Instant, u64)>,
    value: f64,
    /// the speed over the last ~10 seconds: the time left follows it, so it
    /// stays steady (and still shows when the speed drops for a moment)
    steady: f64,
}

pub(super) struct Inner {
    pub(super) entries: BTreeMap<DownloadId, Entry>,
    /// a queue file that failed waits a little before it is tried again
    retry_waiting: bool,
    pub(super) next_id: DownloadId,
    pub(super) dirty: bool,
    pub(super) last_save: Instant,
    sched_minute: Option<(u32, u32, u32)>,
    pub(super) completed: Vec<DownloadId>,
    pub(super) exit_requested: bool,
    pub(super) when_all_done: AfterDone,
    all_done_seen_active: bool,
    pub(super) events: Vec<Event>,
    /// shut down / sleep / hibernate waiting for the countdown window
    pub(super) power_request: Option<AfterDone>,
    /// (time, bytes) of the download quota window
    quota_log: VecDeque<(Instant, u64)>,
    /// stopped because of the quota; started again when it allows
    pub(super) quota_paused: Vec<DownloadId>,
    quota_blocked: bool,
    /// queues started (by hand or by their schedule) whose "when done" is armed
    queue_armed: HashSet<u64>,
}

pub struct Manager {
    pub(super) inner: Mutex<Inner>,
    pub(super) settings: RwLock<Settings>,
    pub(super) shared: Arc<Shared>,
    proxy: Mutex<ProxyConfig>,
    pub(super) rt: Handle,
    pub(super) data_dir: PathBuf,
    /// the hidden torrent program (started when the first torrent runs)
    pub(super) torrents: Arc<bt::Torrents>,
    /// downloads whose link stopped working: the next start gets a new link
    /// and goes on only when it is the same file (size, ranges)
    relink: Mutex<HashSet<DownloadId>>,
    /// what running torrents show in their window (files, people, pieces)
    pub(super) torrent_live: Mutex<HashMap<DownloadId, TorrentLive>>,
    /// the computer is woken for the next scheduled start (when, the timer)
    waker: Mutex<Option<(i64, system::Waker)>>,
    /// the limit the downloads have now (the speed limit, or none while
    /// nobody uses the computer)
    pub(super) limit_now: std::sync::atomic::AtomicU64,
    ticks: std::sync::atomic::AtomicU64,
}

/// What a running torrent shows in its window.
#[derive(Debug, Clone, Default)]
pub struct TorrentLive {
    pub files: Vec<torrent::FileState>,
    pub peers: Vec<torrent::Peer>,
    pub trackers: Vec<String>,
    /// which parts of it are here: (from, to, here), 0..1
    pub pieces: Vec<(f32, f32, bool)>,
    pub uploaded: u64,
}

/// A minute without the mouse or the keyboard: nobody uses the computer.
pub(super) const IDLE_AFTER: u64 = 60;

/// The limit for all downloads now: the speed limit of Options, or none
/// while nobody uses the computer (when Options say so).
pub(super) fn limit_for(s: &Settings, idle: Option<u64>) -> u64 {
    if s.limit_only_active && idle.is_some_and(|i| i >= IDLE_AFTER) {
        0
    } else {
        s.effective_limit()
    }
}

/// Default place for settings.json and downloads.json
/// (%APPDATA%\Ezoo\EzooDownload\data on Windows). The list and settings of
/// the earlier "SwiftGet" name are carried over the first time.
pub fn default_data_dir() -> PathBuf {
    let dir = directories::ProjectDirs::from("com", "Ezoo", "EzooDownload")
        .map(|p| p.data_dir().to_path_buf())
        .unwrap_or_else(|| PathBuf::from("ezoo-data"));
    if !dir.exists() {
        if let Some(old) = directories::ProjectDirs::from("com", "SwiftGet", "SwiftGet").map(|p| p.data_dir().to_path_buf()) {
            if old.exists() {
                let _ = std::fs::create_dir_all(&dir);
                for f in ["settings.json", "downloads.json"] {
                    let _ = std::fs::copy(old.join(f), dir.join(f));
                }
            }
        }
    }
    dir
}

/// The new link of a download whose old link stopped working gives the same
/// file: as big as before, a web page it is not, and it takes part requests.
pub(super) fn same_file(p: &ProbeResult, size: Option<u64>) -> anyhow::Result<()> {
    if p.is_web_page() || !p.resumable || size.is_none() || p.total_size != size {
        anyhow::bail!(
            "the new link is not the same file ({} instead of {}) - nothing was written; use \"Refresh download address\"",
            p.total_size.map(|n| n.to_string()).unwrap_or_else(|| "unknown size".into()),
            size.map(|n| n.to_string()).unwrap_or_else(|| "unknown".into())
        );
    }
    Ok(())
}

impl Manager {
    pub fn new(rt: Handle, data_dir: PathBuf) -> anyhow::Result<Arc<Manager>> {
        std::fs::create_dir_all(&data_dir)?;
        let settings = Settings::load(&data_dir.join("settings.json"));
        ytdlp::set_mp3_kbps(settings.mp3_kbps);
        // sites that allowed only a few connections ("too many requests")
        if let Ok(text) = std::fs::read_to_string(data_dir.join("server-limits.json")) {
            // {"site": [connections, when]}
            if let Ok(map) = serde_json::from_str(&text) {
                http_download::set_learned(map);
            }
        }
        settings.create_folders();
        let proxy = ProxyConfig::from_settings(&settings);
        // a broken manual proxy must not keep the app from starting
        let client = build_client_with(&proxy).or_else(|_| build_client_with(&ProxyConfig { mode: 1, ..Default::default() }))?;
        let shared = Arc::new(Shared::new(client, SpeedLimiter::new(settings.effective_limit())));

        let mut entries = BTreeMap::new();
        let mut next_id = 1;
        for mut rec in store::load_downloads(&data_dir.join("downloads.json")) {
            if !matches!(rec.status, Status::Completed | Status::Failed | Status::Paused) {
                rec.status = Status::Paused;
            }
            let progress = Arc::new(Progress::default());
            let bytes = if rec.kind != DownloadKind::Hls && !rec.segments.is_empty() {
                segments::downloaded(&rec.segments) + segments::downloaded(&rec.audio_segments)
            } else {
                rec.downloaded
            };
            progress.bytes.store(bytes, Ordering::Relaxed);
            progress.parts_total.store(rec.parts_total, Ordering::Relaxed);
            progress.parts_done.store(rec.parts_done, Ordering::Relaxed);
            next_id = next_id.max(rec.id + 1);
            entries.insert(
                rec.id,
                Entry {
                    segs: Arc::new(Mutex::new(rec.segments.clone())),
                    audio_segs: Arc::new(Mutex::new(rec.audio_segments.clone())),
                    limiter: Arc::new(SpeedLimiter::new(rec.speed_limit_kb.unwrap_or(0) * 1024)),
                    rec,
                    progress,
                    task: None,
                    speed: SpeedMeter::default(),
                    quota_prev: 0,
                },
            );
        }
        let startup_queues: Vec<u64> =
            settings.queues.iter().filter(|q| q.schedule.on_startup).map(|q| q.id).collect();

        let mgr = Arc::new(Manager {
            inner: Mutex::new(Inner {
                entries,
                next_id,
                dirty: false,
                last_save: Instant::now(),
                sched_minute: None,
                completed: Vec::new(),
                exit_requested: false,
                when_all_done: AfterDone::Nothing,
                all_done_seen_active: false,
                events: Vec::new(),
                power_request: None,
                quota_log: VecDeque::new(),
                quota_paused: Vec::new(),
                quota_blocked: false,
                retry_waiting: false,
                queue_armed: HashSet::new(),
            }),
            settings: RwLock::new(settings),
            shared,
            proxy: Mutex::new(proxy),
            rt: rt.clone(),
            torrents: Arc::new(bt::Torrents::new(&data_dir.join("torrents"))),
            data_dir,
            relink: Mutex::new(HashSet::new()),
            waker: Mutex::new(None),
            torrent_live: Mutex::new(HashMap::new()),
            limit_now: std::sync::atomic::AtomicU64::new(u64::MAX),
            ticks: std::sync::atomic::AtomicU64::new(0),
        });

        for q in startup_queues {
            mgr.start_queue(q);
        }
        let m = mgr.clone();
        rt.spawn(async move {
            let mut every = tokio::time::interval(Duration::from_millis(200));
            loop {
                every.tick().await;
                m.tick();
            }
        });
        Ok(mgr)
    }

    // ---------------------------------------------------------------- settings

    pub fn settings(&self) -> Settings {
        self.settings.read_ok().clone()
    }

    pub fn set_settings(self: &Arc<Self>, s: Settings) -> anyhow::Result<()> {
        let before = self.settings.read_ok().connections();
        if s.connections() != before {
            // Options > connections: every download that is not finished takes
            // the new number, a running one at once (no restart)
            let mut inner = self.inner.lock_ok();
            for e in inner.entries.values_mut() {
                if e.rec.status == Status::Completed || e.rec.kind == DownloadKind::Torrent {
                    continue;
                }
                let n = s.connections_for(&e.rec.url, s.connections());
                e.rec.connections = n;
                e.progress.want_connections.store(n, Ordering::Relaxed);
                // the user's own number: not raised again by itself
                e.progress.lowered_at.store(0, Ordering::Relaxed);
            }
            inner.dirty = true;
        }
        let limit = limit_for(&s, system::idle_secs());
        self.limit_now.store(limit, Ordering::Relaxed);
        self.shared.limiter.set_rate(limit);
        ytdlp::set_mp3_kbps(s.mp3_kbps);
        let proxy = ProxyConfig::from_settings(&s);
        if *self.proxy.lock_ok() != proxy {
            self.shared.set_client(build_client_with(&proxy)?);
            *self.proxy.lock_ok() = proxy;
        }
        s.save(&self.data_dir.join("settings.json"))?;
        s.create_folders();
        *self.settings.write_ok() = s;
        self.pump();
        Ok(())
    }

    pub fn runtime(&self) -> &Handle {
        &self.rt
    }

    // ---------------------------------------------------------------- actions

    /// Look at a URL without downloading it (for the "add" dialog).
    pub async fn probe(&self, url: &str, headers: &RequestHeaders) -> anyhow::Result<ProbeResult> {
        let (ua, headers) = {
            let s = self.settings.read_ok();
            (s.user_agent.clone(), with_login(&s, url, headers))
        };
        if crate::ftp::is_ftp(url) {
            return ftp_probe(url, &headers).await;
        }
        http::probe(&self.shared.client(), url, &headers, &ua).await
    }

    /// The HTTP client (with the proxy settings), for the site grabber.

    pub fn client(&self) -> reqwest::Client {
        self.shared.client()
    }

    pub fn add(self: &Arc<Self>, mut req: NewDownload) -> DownloadId {
        // an FTP address with its login in it: the login is kept apart (and
        // encrypted), the address without it
        if crate::ftp::is_ftp(&req.url) {
            if let Some(login) = crate::ftp::Site::login_in(&req.url) {
                if req.headers.auth.is_none() {
                    req.headers.auth = Some(login);
                }
                req.url = crate::ftp::Site::without_password(&req.url);
            }
        }
        let settings = self.settings();
        let probe = req.probe.clone();
        let auto_name = req.file_name.as_deref().map(|s| s.trim().is_empty()).unwrap_or(true) && req.probe.is_none();
        let wanted = req
            .file_name
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .map(filename::sanitize)
            .or_else(|| probe.as_ref().map(|p| p.file_name.clone()))
            .or_else(|| filename::from_url(&req.url).map(|n| filename::sanitize(&n)))
            .unwrap_or_else(|| "download".into());
        // torrents: the name they share under, the category of their biggest file
        let is_torrent = torrent::is_torrent_source(&req.url);
        let torrent_info = (is_torrent && !torrent::is_magnet(&req.url))
            .then(|| std::fs::read(&req.url).ok().and_then(|d| torrent::parse_torrent(&d).ok()))
            .flatten();
        let wanted = if is_torrent && req.file_name.as_deref().map(|s| s.trim().is_empty()).unwrap_or(true) {
            torrent_info
                .as_ref()
                .map(|i| i.name.clone())
                .or_else(|| torrent::magnet_name(&req.url))
                .map(|n| filename::sanitize(&n))
                .unwrap_or_else(|| "torrent".into())
        } else {
            wanted
        };
        let category = match torrent_info.as_ref().and_then(|i| i.files.iter().max_by_key(|f| f.size)) {
            Some(big) => settings.category_of(&big.path, ""),
            None => settings.category_of(&wanted, &req.url),
        };
        let queue_folder = req
            .queue
            .and_then(|q| settings.queue(q))
            .and_then(|q| q.folder.clone())
            .filter(|d| !d.as_os_str().is_empty());
        let dir = req
            .save_dir
            .clone()
            .filter(|d| !d.as_os_str().is_empty())
            .or(queue_folder)
            .unwrap_or_else(|| settings.dir_for(&category));
        let _ = std::fs::create_dir_all(&dir);

        let audio_url = req.audio_url.clone().filter(|u| !u.trim().is_empty());
        let kind = if is_torrent {
            DownloadKind::Torrent
        } else if audio_url.is_some() {
            DownloadKind::Dash
        } else {
            probe.as_ref().map(|p| p.kind).unwrap_or_else(|| {
            if req.url.to_ascii_lowercase().split('?').next().unwrap_or("").ends_with(".m3u8") {
                DownloadKind::Hls
            } else {
                DownloadKind::Http
            }
        })
        };

        // a part of a video: its name says which part
        let clip = req.clip.filter(|_| !is_torrent);
        let wanted = match &clip {
            Some(c) => DownloadRecord::clip_name(&wanted, c),
            None => wanted,
        };
        let mut inner = self.inner.lock_ok();
        // a torrent keeps its own name: that is the folder / file it makes
        // "Replace it": the same name (the file there goes once this one is
        // complete), unless another unfinished download takes that name
        let replace = req.replace && !is_torrent && !name_in_use(&inner, &dir, &wanted);
        let file_name = if is_torrent || replace { wanted.clone() } else { free_name(&inner, &dir, &wanted) };
        let id = inner.next_id;
        inner.next_id += 1;
        // our own copy of the .torrent file (the one given may be deleted)
        let mut url = req.url.clone();
        if is_torrent && !torrent::is_magnet(&url) {
            let keep = self.data_dir.join("torrents").join(format!("{id}.torrent"));
            if std::fs::create_dir_all(keep.parent().unwrap_or(&self.data_dir)).is_ok() && std::fs::copy(&url, &keep).is_ok() {
                url = keep.to_string_lossy().into_owned();
            }
        }
        let early = req.early;
        let rec = DownloadRecord {
            id,
            url,
            final_url: probe.as_ref().map(|p| p.final_url.clone()),
            file_name,
            save_dir: dir,
            kind,
            // for Dash the real total (video + audio) is known once it starts
            total_size: match kind {
                DownloadKind::Dash => None,
                DownloadKind::Torrent => torrent_info.as_ref().map(|i| i.total),
                _ => probe.as_ref().and_then(|p| p.total_size),
            },
            resumable: probe.as_ref().map(|p| p.resumable).unwrap_or(false),
            segments: Vec::new(),
            audio_url,
            audio_segments: Vec::new(),
            video_size: None,
            source_page: req.source_page.clone(),
            source_key: req.source_key.clone(),
            queue: req.queue,
            auto_name,
            description: req.description.clone().filter(|d| !d.trim().is_empty()),
            group: req.group,
            speed_limit_kb: None,
            on_complete: AfterDone::Nothing,
            downloaded: 0,
            parts_total: 0,
            parts_done: 0,
            status: if req.start { Status::Queued } else { Status::Paused },
            error: None,
            headers: req.headers,
            connections: req.connections.unwrap_or(settings.connections()).clamp(1, 64),
            category,
            added_at: Utc::now(),
            finished_at: None,
            temp_dir: settings
                .temp_dir
                .clone()
                .filter(|t| !t.as_os_str().is_empty() && std::fs::create_dir_all(t).is_ok()),
            queue_pos: id,
            last_try: None,
            server_time: probe.as_ref().and_then(|p| p.last_modified),
            etag: probe.as_ref().and_then(|p| p.etag.clone()),
            retry_count: 0,
            pick_quality: req.pick_quality.clone(),
            work_stem: None,
            torrent_select: req.torrent_select.clone().filter(|s| !s.trim().is_empty()),
            torrent_files: Vec::new(),
            torrent_trackers: Vec::new(),
            torrent_first_last: false,
            torrent_recheck: false,
            clip,
            checksum: req
                .checksum
                .as_deref()
                .and_then(crate::checksum::Expected::parse)
                .or_else(|| probe.as_ref().and_then(|p| p.digest.as_deref()).and_then(crate::checksum::Expected::parse))
                .map(|e| e.text()),
            replace_file: replace,
            subs: req.subs.clone().filter(|s| !s.trim().is_empty()),
            chapters: crate::model::sanitize_chapters(req.chapters.clone()),
        };
        let mut rec = rec;
        if early {
            // parts get a fixed name in a fixed folder: name and folder can still change
            rec.work_stem = Some(format!(".ezoo-{id}"));
            if rec.temp_dir.is_none() {
                rec.temp_dir = Some(rec.save_dir.clone());
            }
            rec.auto_name = false;
        }
        inner.entries.insert(
            id,
            Entry {
                rec,
                segs: Arc::new(Mutex::new(Vec::new())),
                audio_segs: Arc::new(Mutex::new(Vec::new())),
                limiter: Arc::new(SpeedLimiter::new(0)),
                progress: Arc::new(Progress::default()),
                task: None,
                speed: SpeedMeter::default(),
                quota_prev: 0,
            },
        );
        inner.dirty = true;
        drop(inner);
        self.pump();
        id
    }

    /// Resume / start one download (it waits in the queue if too many run).
    pub fn start(self: &Arc<Self>, id: DownloadId) {
        {
            let mut inner = self.inner.lock_ok();
            if let Some(e) = inner.entries.get_mut(&id) {
                if matches!(e.rec.status, Status::Paused | Status::Failed) {
                    e.rec.status = Status::Queued;
                    e.rec.error = None;
                }
            }
            inner.dirty = true;
        }
        self.pump();
    }

    pub fn pause(&self, id: DownloadId) {
        let mut inner = self.inner.lock_ok();
        if let Some(e) = inner.entries.get_mut(&id) {
            if e.rec.status.is_running() || e.rec.status == Status::Queued {
                e.rec.status = Status::Paused;
            }
            if let Some(t) = &e.task {
                t.cancel();
            }
        }
        inner.dirty = true;
    }

    /// True while a background download task is still active for `id`
    /// (including briefly while winding down after `pause`).
    pub fn is_task_running(&self, id: DownloadId) -> bool {
        self.inner.lock_ok().entries.get(&id).is_some_and(|e| e.task.is_some())
    }

    pub fn start_all(self: &Arc<Self>) {
        {
            let mut inner = self.inner.lock_ok();
            for e in inner.entries.values_mut() {
                if matches!(e.rec.status, Status::Paused | Status::Failed) {
                    e.rec.status = Status::Queued;
                    e.rec.error = None;
                }
            }
            inner.dirty = true;
        }
        self.pump();
    }

    pub fn pause_all(&self) {
        let mut inner = self.inner.lock_ok();
        for e in inner.entries.values_mut() {
            if e.rec.status.is_running() || e.rec.status == Status::Queued {
                e.rec.status = Status::Paused;
            }
            if let Some(t) = &e.task {
                t.cancel();
            }
        }
        inner.dirty = true;
    }

    /// Remove from the list. Partial data is always deleted; the finished
    /// file only when `delete_file` is true.
    pub fn remove(self: &Arc<Self>, id: DownloadId, delete_file: bool) {
        let entry = {
            let mut inner = self.inner.lock_ok();
            inner.dirty = true;
            inner.entries.remove(&id)
        };
        let Some(entry) = entry else { return };
        let was_running = entry.task.is_some();
        if let Some(t) = &entry.task {
            t.cancel();
        }
        let rec = entry.rec;
        let data_dir = self.data_dir.clone();
        let me = self.clone();
        self.torrent_live.lock_ok().remove(&id);
        let hash = (rec.kind == DownloadKind::Torrent).then(|| bt::hash_of(&rec.url)).flatten();
        // the finished file as it is now: only that file is deleted (a new
        // download of the same name may put its own file there meanwhile)
        let file_then = (delete_file && rec.status == Status::Completed && rec.kind != DownloadKind::Torrent)
            .then(|| file_identity(&rec.target_path()))
            .flatten();
        let temp_done = if !was_running && rec.kind != DownloadKind::Torrent {
            remove_temp_files(&rec, &me.paths_in_use())
        } else {
            false
        };
        if temp_done && file_then.is_none() && !was_running && rec.kind != DownloadKind::Torrent {
            return;
        }
        self.rt.spawn(async move {
            // a torrent is let go of (it stops sharing, its files are closed)
            if let Some(h) = hash {
                me.torrents.forget(&h).await;
            }
            // give running connections a moment to close their file handles
            if was_running || rec.kind == DownloadKind::Torrent {
                tokio::time::sleep(Duration::from_millis(800)).await;
            }
            // (a torrent's last round may have filled it again meanwhile)
            me.torrent_live.lock_ok().remove(&id);
            for _ in 0..5 {
                let mut ok = remove_temp_files(&rec, &me.paths_in_use());
                if delete_file && rec.status == Status::Completed && rec.kind == DownloadKind::Torrent {
                    ok &= remove_torrent_data(&rec);
                } else if let Some(then) = &file_then {
                    let target = rec.target_path();
                    // still the same file, and no download of the list uses its place
                    if file_identity(&target).as_ref() == Some(then) && !me.paths_in_use().contains(&target) {
                        ok &= std::fs::remove_file(&target).is_ok();
                    }
                }
                // our copy of its .torrent file
                if rec.kind == DownloadKind::Torrent && rec.url.ends_with(".torrent") && Path::new(&rec.url).starts_with(&data_dir) {
                    let _ = std::fs::remove_file(&rec.url);
                }
                if ok {
                    break;
                }
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        });
    }

    /// Remove many downloads from the list at once (files stay on the disk,
    /// unfinished parts are cleaned up): one lock, one background clean-up.
    pub fn remove_many(self: &Arc<Self>, ids: &[DownloadId]) {
        let gone: Vec<Entry> = {
            let mut inner = self.inner.lock_ok();
            inner.dirty = true;
            ids.iter().filter_map(|id| inner.entries.remove(id)).collect()
        };
        if gone.is_empty() {
            return;
        }
        let mut stopped = Vec::new();
        let mut running = Vec::new();
        let mut hashes = Vec::new();
        for e in gone {
            let active = e.task.is_some();
            if let Some(t) = &e.task {
                t.cancel();
            }
            self.torrent_live.lock_ok().remove(&e.rec.id);
            if e.rec.kind == DownloadKind::Torrent {
                hashes.extend(bt::hash_of(&e.rec.url));
            }
            if e.rec.status != Status::Completed {
                if active || e.rec.kind == DownloadKind::Torrent {
                    running.push(e.rec);
                } else {
                    stopped.push(e.rec);
                }
            }
        }
        let in_use_now = self.paths_in_use();
        let mut recs = running;
        for rec in stopped {
            if !remove_temp_files(&rec, &in_use_now) {
                recs.push(rec);
            }
        }
        if recs.is_empty() && hashes.is_empty() {
            return;
        }
        let me = self.clone();
        self.rt.spawn(async move {
            for h in hashes {
                me.torrents.forget(&h).await;
            }
            tokio::time::sleep(Duration::from_millis(800)).await;
            for _ in 0..5 {
                let mut left = Vec::new();
                let in_use = me.paths_in_use();
                for rec in recs {
                    if !remove_temp_files(&rec, &in_use) {
                        left.push(rec);
                    }
                }
                if left.is_empty() {
                    break;
                }
                recs = left;
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        });
    }

    /// Take a download back completely: stop it and delete everything it
    /// wrote (parts, temporary files and the finished file), as if it had
    /// never started. Used when "Download File Info" is cancelled.
    pub fn discard(self: &Arc<Self>, id: DownloadId) {
        let entry = {
            let mut inner = self.inner.lock_ok();
            inner.dirty = true;
            inner.entries.remove(&id)
        };
        let Some(entry) = entry else { return };
        if let Some(t) = &entry.task {
            t.cancel();
        }
        let rec = entry.rec;
        let me = self.clone();
        self.rt.spawn(async move {
            tokio::time::sleep(Duration::from_millis(800)).await;
            // the file got its name when it was added (a free one), so
            // whatever is there now was written by this download
            for _ in 0..8 {
                let in_use = me.paths_in_use();
                let mut ok = remove_temp_files(&rec, &in_use);
                let target = rec.target_path();
                if target.exists() && !in_use.contains(&target) {
                    ok &= std::fs::remove_file(&target).is_ok();
                }
                if ok {
                    break;
                }
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        });
    }

    /// Put every download back into the category its file type says
    /// (after categories were added, changed or deleted).
    pub fn recategorize(&self) {
        let s = self.settings();
        let names = s.category_names();
        let mut inner = self.inner.lock_ok();
        for e in inner.entries.values_mut() {
            let wanted = s.category_of(&e.rec.file_name, &e.rec.url);
            if !names.contains(&e.rec.category) || wanted != "General" {
                e.rec.category = wanted;
            }
        }
        inner.dirty = true;
    }

    /// "Refresh download address": continue an unfinished download from a
    /// new link (the old one expired).
    pub fn set_url(self: &Arc<Self>, id: DownloadId, url: &str, headers: Option<RequestHeaders>) {
        let mut inner = self.inner.lock_ok();
        if let Some(e) = inner.entries.get_mut(&id) {
            if let Some(t) = &e.task {
                t.cancel();
            }
            e.rec.url = url.to_string();
            e.rec.final_url = None;
            if let Some(h) = headers {
                let auth = e.rec.headers.auth.clone();
                e.rec.headers = h;
                if e.rec.headers.auth.is_none() {
                    e.rec.headers.auth = auth;
                }
            }
            if e.rec.status == Status::Failed {
                e.rec.status = Status::Paused;
                e.rec.error = None;
            }
        }
        inner.dirty = true;
    }

    /// Changes from the File Properties window.
    pub fn update_details(&self, id: DownloadId, d: DetailsEdit) -> anyhow::Result<()> {
        let mut inner = self.inner.lock_ok();
        let e = inner.entries.get_mut(&id).ok_or_else(|| anyhow!("download not found"))?;
        if let Some(u) = d.url.filter(|u| !u.trim().is_empty() && *u != e.rec.url) {
            if e.rec.status == Status::Completed {
                anyhow::bail!("the address of a finished download can't be changed");
            }
            e.rec.url = u.trim().to_string();
            e.rec.final_url = None;
        }
        e.rec.headers.referer = d.referer.filter(|r| !r.trim().is_empty());
        e.rec.description = d.description.filter(|r| !r.trim().is_empty());
        if let Some(c) = d.checksum {
            e.rec.checksum = crate::checksum::Expected::parse(&c).map(|x| x.text());
        }
        e.rec.headers.auth = d.auth.filter(|(u, _)| !u.trim().is_empty());
        inner.dirty = true;
        Ok(())
    }

    /// The "Download File Info" window was confirmed for a download that
    /// already started in the background: give it the final folder, name,
    /// note and login. Works while it downloads.

    /// The checksum the finished file must have (None: none of the user's).
    pub fn set_checksum(&self, id: DownloadId, checksum: Option<String>) {
        self.update(id, move |r| {
            if checksum.is_some() {
                r.checksum = checksum;
            }
        });
    }

    /// The file already at the download's place is to be replaced by it
    /// once it is complete ("Replace it"; call before `retarget`).
    pub fn set_replace(&self, id: DownloadId, replace: bool) {
        self.update(id, move |x| x.replace_file = replace);
    }

    /// Sounds, messages: what happened since the last call.
    pub fn take_events(&self) -> Vec<Event> {
        std::mem::take(&mut self.inner.lock_ok().events)
    }

    /// Shut down / sleep / hibernate asked for (the app shows a countdown first).
    /// A new number for downloads added together (a playlist, a batch).
    pub fn new_group(&self) -> u64 {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let base = Utc::now().timestamp_millis().max(1) as u64;
        base.wrapping_mul(1000) + NEXT.fetch_add(1, Ordering::Relaxed) % 1000
    }

    /// How the downloads added together with others are doing: (all,
    /// finished, failed, still running or waiting).
    pub fn group_state(&self, group: u64) -> (usize, usize, usize, bool) {
        let inner = self.inner.lock_ok();
        let mut s = (0, 0, 0, false);
        for e in inner.entries.values().filter(|e| e.rec.group == Some(group)) {
            s.0 += 1;
            match e.rec.status {
                Status::Completed => s.1 += 1,
                Status::Failed => s.2 += 1,
                _ => {}
            }
            if e.task.is_some() || e.rec.status == Status::Queued {
                s.3 = true;
            }
        }
        s
    }

    /// A download still putting its file together (joining its parts,
    /// converting, checking it, moving it into its folder): its name. The
    /// computer is not shut down while there is one.
    pub fn finishing(&self) -> Option<String> {
        let inner = self.inner.lock_ok();
        inner
            .entries
            .values()
            .find(|e| e.task.is_some() && (e.progress.assembling.load(Ordering::Relaxed) || e.progress.step.load(Ordering::Relaxed) != 0))
            .map(|e| e.rec.file_name.clone())
    }

    pub fn take_power_request(&self) -> Option<AfterDone> {
        self.inner.lock_ok().power_request.take()
    }

    /// Speed limit for one download (None = no limit). Takes effect at once.
    pub fn set_download_limit(&self, id: DownloadId, kb: Option<u64>) {
        let mut inner = self.inner.lock_ok();
        if let Some(e) = inner.entries.get_mut(&id) {
            e.rec.speed_limit_kb = kb.filter(|k| *k > 0);
            e.limiter.set_rate(e.rec.speed_limit_kb.unwrap_or(0) * 1024);
        }
        inner.dirty = true;
    }

    /// What to do when this download finishes (shut down, sleep...).
    pub fn set_on_complete(&self, id: DownloadId, action: AfterDone) {
        let mut inner = self.inner.lock_ok();
        if let Some(e) = inner.entries.get_mut(&id) {
            e.rec.on_complete = action;
        }
        inner.dirty = true;
    }

    /// What to do once every running and waiting download has finished.
    pub fn set_when_all_done(&self, action: AfterDone) {
        let mut inner = self.inner.lock_ok();
        inner.when_all_done = action;
        inner.all_done_seen_active = false;
    }

    pub fn when_all_done(&self) -> AfterDone {
        self.inner.lock_ok().when_all_done
    }

    /// Every address in the list (for "Export").
    pub fn all_urls(&self) -> Vec<String> {
        let inner = self.inner.lock_ok();
        inner
            .entries
            .values()
            .map(|e| e.rec.source_page.clone().unwrap_or_else(|| e.rec.url.clone()))
            .collect()
    }

    /// Is this address already in the list? Returns its id.
    pub fn find_url(&self, url: &str) -> Option<DownloadId> {
        let inner = self.inner.lock_ok();
        inner
            .entries
            .values()
            .find(|e| e.rec.url == url || e.rec.source_page.as_deref() == Some(url))
            .map(|e| e.rec.id)
    }

    pub fn remove_completed(&self) {
        let mut inner = self.inner.lock_ok();
        inner.entries.retain(|_, e| e.rec.status != Status::Completed);
        inner.dirty = true;
    }

    /// Start a failed/finished download again from zero.
    pub fn restart(self: &Arc<Self>, id: DownloadId) {
        {
            let mut inner = self.inner.lock_ok();
            let Some(e) = inner.entries.get_mut(&id) else { return };
            if e.task.is_some() {
                return;
            }
            let rec = e.rec.clone();
            let in_use = paths_in_use_but(&inner, id);
            remove_temp_files(&rec, &in_use);
            let Some(e) = inner.entries.get_mut(&id) else { return };
            e.segs.lock_ok().clear();
            e.audio_segs.lock_ok().clear();
            e.progress.bytes.store(0, Ordering::Relaxed);
            e.progress.parts_done.store(0, Ordering::Relaxed);
            e.rec.downloaded = 0;
            e.rec.parts_done = 0;
            e.rec.status = Status::Queued;
            e.rec.error = None;
            inner.dirty = true;
        }
        self.pump();
    }

    // ---------------------------------------------------------------- queries

    /// Every download, for the list (without the part tables: the list does
    /// not show them, and copying them several times a second costs).
    pub fn snapshot(&self) -> Vec<DownloadView> {
        let inner = self.inner.lock_ok();
        inner.entries.values().map(|e| view_of(e, false)).collect()
    }

    /// One download (cheap: used many times a second by progress windows).
    /// What can be watched / listened to of a download that is still
    /// running: the part of each file from its start with no gap (players
    /// stop at the first gap). `None`: nothing yet, or a kind that can't be
    /// played before it is done (streams joined at the end, torrents).
    pub fn preview_source(&self, id: DownloadId) -> Option<PreviewSource> {
        let inner = self.inner.lock_ok();
        let e = inner.entries.get(&id)?;
        if e.rec.status == Status::Completed {
            return None;
        }
        match e.rec.kind {
            DownloadKind::Http => {
                let segs = e.segs.lock_ok().clone();
                let ready = if segs.is_empty() { e.progress.bytes.load(Ordering::Relaxed) } else { ready_from_start(&segs) };
                let path = e.rec.part_path();
                (ready > 0 && path.exists()).then_some(PreviewSource::File { path, ready })
            }
            // picture and sound come as two files (YouTube): both are needed
            DownloadKind::Dash => {
                let (video, audio) = (e.rec.video_part_path(), e.rec.audio_part_path());
                let video_ready = ready_from_start(&e.segs.lock_ok());
                let audio_ready = ready_from_start(&e.audio_segs.lock_ok());
                (video_ready > 0 && video.exists()).then(|| PreviewSource::Pair {
                    video,
                    video_ready,
                    audio: (audio_ready > 0 && audio.exists()).then_some(audio),
                    audio_ready,
                })
            }
            DownloadKind::Hls | DownloadKind::Torrent => None,
        }
    }

    pub fn get(&self, id: DownloadId) -> Option<DownloadView> {
        self.inner.lock_ok().entries.get(&id).map(make_view)
    }

    /// Downloads that finished since the last call (for the "complete" popup).
    pub fn take_completed(&self) -> Vec<DownloadId> {
        std::mem::take(&mut self.inner.lock_ok().completed)
    }

    /// The scheduler asked the app to close.
    pub fn take_exit_request(&self) -> bool {
        std::mem::take(&mut self.inner.lock_ok().exit_requested)
    }

    /// Stop everything and write the state to disk (call before exiting).
    pub fn shutdown(&self) {
        let records = {
            let mut inner = self.inner.lock_ok();
            for e in inner.entries.values_mut() {
                if let Some(t) = &e.task {
                    t.cancel();
                }
                if e.rec.status.is_running() || e.rec.status == Status::Queued {
                    e.rec.status = Status::Paused;
                }
            }
            collect_records(&inner)
        };
        let _ = store::save_downloads(&self.data_dir.join("downloads.json"), &records);
    }

    /// It can go on from where it stopped (a later try keeps what it has).
    pub(super) fn resumable(&self, id: DownloadId) -> bool {
        let inner = self.inner.lock_ok();
        inner.entries.get(&id).map(|e| e.rec.resumable || e.rec.kind != DownloadKind::Http || e.rec.clip.is_some()).unwrap_or(false)
    }

    pub(super) fn update(&self, id: DownloadId, f: impl FnOnce(&mut DownloadRecord)) {
        let mut inner = self.inner.lock_ok();
        if let Some(e) = inner.entries.get_mut(&id) {
            f(&mut e.rec);
        }
        inner.dirty = true;
    }

    // ---------------------------------------------------------------- helpers
}


/// The name an MP3 file shows: its file name without the quality part.
pub(super) fn song_title(file_name: &str) -> String {
    let (stem, _) = filename::split_ext(file_name);
    let t = stem.trim();
    match t.rfind(" [") {
        Some(i) if t.ends_with(']') => t[..i].trim().to_string(),
        _ => t.to_string(),
    }
}

/// Bytes from the start of a file with no gap.
pub(super) fn ready_from_start(segs: &[segments::Segment]) -> u64 {
    let mut ready = 0u64;
    let mut sorted: Vec<_> = segs.iter().map(|s| (s.start, s.pos)).collect();
    sorted.sort();
    for (start, pos) in sorted {
        if start > ready {
            break;
        }
        ready = ready.max(pos);
    }
    ready
}

/// What a running download offers to play (see `Manager::preview_source`).
#[derive(Debug, Clone, PartialEq)]
pub enum PreviewSource {
    /// one file that grows
    File { path: PathBuf, ready: u64 },
    /// a picture file and a sound file (no sound yet: `audio` is `None`)
    Pair { video: PathBuf, video_ready: u64, audio: Option<PathBuf>, audio_ready: u64 },
}


impl Manager {
    /// Every file a download of the list uses now.
    pub(super) fn paths_in_use(&self) -> HashSet<PathBuf> {
        paths_in_use_but(&self.inner.lock_ok(), DownloadId::MAX)
    }
}

/// Size and time of change of a file: a different file at the same place
/// (made later) has others.

pub(super) fn make_view(e: &Entry) -> DownloadView {
    view_of(e, true)
}

pub(super) fn view_of(e: &Entry, with_parts: bool) -> DownloadView {
    let bytes = e.progress.bytes.load(Ordering::Relaxed);
    let mut status = e.rec.status;
    if status == Status::Downloading && e.progress.assembling.load(Ordering::Relaxed) {
        status = Status::Assembling;
    }
    let downloaded = if status == Status::Completed {
        e.rec.total_size.unwrap_or(bytes.max(e.rec.downloaded))
    } else {
        bytes
    };
    let speed = if status.is_running() { e.speed.value } else { 0.0 };
    // the time left: from the steady speed (the speed of this very moment
    // jumps, and a short stop made it disappear)
    let steady = if status.is_running() { e.speed.steady } else { 0.0 };
    let pace = if steady > 1.0 { steady } else { speed };
    let eta_secs = match e.rec.total_size {
        Some(t) if pace > 1.0 => Some((t.saturating_sub(downloaded) as f64 / pace) as u64),
        _ => None,
    };
    let segments = if status == Status::Completed || !with_parts {
        Vec::new()
    } else {
        e.segs.lock_ok().iter().map(|s| (s.start, s.pos, s.end, s.active)).collect()
    };
    DownloadView {
        id: e.rec.id,
        url: e.rec.url.clone(),
        file_name: e.rec.file_name.clone(),
        save_path: e.rec.target_path(),
        category: e.rec.category.clone(),
        kind: e.rec.kind,
        status,
        error: e.rec.error.clone(),
        total_size: e.rec.total_size,
        downloaded,
        speed,
        eta_secs,
        active_connections: e.progress.connections.load(Ordering::Relaxed),
        seeders: e.progress.seeders.load(Ordering::Relaxed),
        waiting: status.is_running()
            && e.progress.waiting.load(Ordering::Relaxed)
            && e.progress.connections.load(Ordering::Relaxed) == 0,
        resumable: e.rec.resumable,
        parts_total: e.progress.parts_total.load(Ordering::Relaxed),
        parts_done: e.progress.parts_done.load(Ordering::Relaxed),
        segments,
        queue: e.rec.queue,
        finished_at: e.rec.finished_at,
        description: e.rec.description.clone(),
        group: e.rec.group,
        checksum: e.rec.checksum.clone(),
        speed_limit_kb: e.rec.speed_limit_kb,
        on_complete: e.rec.on_complete,
        added_at: e.rec.added_at,
        last_try: e.rec.last_try,
        headers: e.rec.headers.clone(),
        parent_page: e.rec.source_page.clone().or_else(|| e.rec.headers.referer.clone()),
        queue_pos: e.rec.queue_pos,
        source_key: e.rec.source_key.clone(),
        step: Step::from_code(e.progress.step.load(Ordering::Relaxed))
            .filter(|_| status.is_running())
            .map(|st| (st, e.progress.step_done.load(Ordering::Relaxed) as f32 / 1000.0)),
    }
}


#[derive(Debug, Clone)]
pub struct ClipSource {
    pub url: String,
    /// the sound apart (video pages)
    pub audio_url: Option<String>,
    pub headers: RequestHeaders,
    /// a stream (.m3u8): its parts are fetched, not read by ffmpeg
    pub hls: bool,
}


impl Manager {
    /// "Preview" of a part before it is downloaded: the part, cut the quick
    /// way into a file of its own (only the part is fetched), for a player.
    /// `then` gets the file. The returned token stops it.
    pub fn preview_part(
        self: &Arc<Self>,
        src: ClipSource,
        c: Clip,
        sound_only: bool,
        then: impl FnOnce(Result<PathBuf, String>) + Send + 'static,
    ) -> CancellationToken {
        let cancel = CancellationToken::new();
        let token = cancel.clone();
        let me = self.clone();
        self.rt.spawn(async move {
            let dir = me.data_dir.join("preview");
            // one preview at a time: the last ones go
            let _ = std::fs::remove_dir_all(&dir);
            let _ = std::fs::create_dir_all(&dir);
            let n = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0);
            let (out, ext) = if sound_only { (clip::Output::Mp3(128, None), "mp3") } else { (clip::Output::Video, "mp4") };
            let output = dir.join(format!("part-{n}.{ext}"));
            let settings = me.settings();
            let work = ClipWork {
                joined: dir.join("joined.tmp"),
                parts: dir.join("parts"),
                connections: settings.connections().clamp(1, 8),
                retries: settings.retries,
                user_agent: settings.user_agent.clone(),
            };
            let quick = Clip { exact: false, ..c };
            let r = cut_source(
                me.shared.clone(),
                &src,
                quick,
                &out,
                &output,
                &work,
                Arc::new(SpeedLimiter::new(0)),
                Arc::new(Progress::default()),
                &cancel,
            )
            .await;
            let _ = std::fs::remove_dir_all(dir.join("parts"));
            then(r.map(|_| output).map_err(|e| format!("{e:#}")));
        });
        token
    }
}

/// Editable fields of the File Properties window.
#[derive(Debug, Clone, Default)]
pub struct DetailsEdit {
    pub url: Option<String>,
    pub referer: Option<String>,
    pub description: Option<String>,
    pub auth: Option<(String, String)>,
    /// the checksum the file must have ("": none; None: unchanged)
    pub checksum: Option<String>,
}

/// The download's headers plus a saved site login, if it has none of its own.
pub(super) fn with_login(s: &Settings, url: &str, h: &RequestHeaders) -> RequestHeaders {
    let mut h = h.clone();
    if h.auth.is_none() {
        h.auth = s.login_for(url);
    }
    h
}

/// What an FTP server says about the file, as a look at an http address
/// says it.
pub(super) async fn ftp_probe(url: &str, headers: &RequestHeaders) -> anyhow::Result<ProbeResult> {
    let auth = headers.auth.clone().or_else(|| crate::ftp::Site::login_in(url));
    let look = crate::ftp::look(url, auth.as_ref()).await?;
    Ok(ProbeResult {
        final_url: crate::ftp::Site::without_password(url),
        file_name: crate::ftp::file_name(url),
        total_size: look.size,
        resumable: look.rest && look.size.is_some(),
        content_type: None,
        kind: DownloadKind::Http,
        last_modified: look.modified,
        etag: None,
        headers_used: None,
        digest: None,
    })
}


pub(super) fn collect_records(inner: &Inner) -> Vec<DownloadRecord> {
    inner
        .entries
        .values()
        .map(|e| {
            let mut r = e.rec.clone();
            if r.status != Status::Completed {
                // only what is surely on the disk (a power cut loses the rest)
                r.segments = segments::as_on_disk(&e.segs.lock_ok());
                r.audio_segments = segments::as_on_disk(&e.audio_segs.lock_ok());
                r.downloaded = e.progress.bytes.load(Ordering::Relaxed);
                r.parts_total = e.progress.parts_total.load(Ordering::Relaxed);
                r.parts_done = e.progress.parts_done.load(Ordering::Relaxed);
            }
            r
        })
        .collect()
}

/// The file name of a playlist video: the name the playlist gave it, or,
/// when it gave none ("video"), its own `title` after the "07 - " number.
pub(super) fn playlist_stem(current: &str, title: &str) -> String {
    let title = title.trim();
    let digits = current.chars().take_while(|c| c.is_ascii_digit()).count();
    let number = if digits > 0 && current[digits..].starts_with(" - ") { &current[..digits + 3] } else { "" };
    let named = current[number.len()..].trim();
    if title.is_empty() || !(named.is_empty() || named.eq_ignore_ascii_case("video")) {
        return current.to_string();
    }
    format!("{number}{title}")
}

/// Another unfinished download is to be saved as `dir`/`name`.
pub(super) fn name_in_use(inner: &Inner, dir: &Path, name: &str) -> bool {
    inner
        .entries
        .values()
        .any(|e| e.rec.status != Status::Completed && e.rec.save_dir == dir && e.rec.file_name == name)
}

/// A name that is free on disk and not used by another unfinished download.
pub(super) fn free_name(inner: &Inner, dir: &Path, wanted: &str) -> String {
    let used = |n: &str| name_in_use(inner, dir, n);
    let first = filename::unique_name(dir, wanted);
    if !used(&first) {
        return first;
    }
    let (stem, ext) = filename::split_ext(wanted);
    for i in 1..10_000 {
        let candidate = if ext.is_empty() {
            format!("{stem} ({i})")
        } else {
            format!("{stem} ({i}).{ext}")
        };
        if !used(&candidate) && filename::unique_name(dir, &candidate) == candidate {
            return candidate;
        }
    }
    first
}

#[cfg(test)]
mod name_tests {
    use super::playlist_stem;

    #[test]
    fn playlist_videos_keep_the_name_of_the_list() {
        // the list showed it in the user's language: that name stays
        assert_eq!(playlist_stem("07 - طريقة عمل الأرز", "How to cook rice"), "07 - طريقة عمل الأرز");
        assert_eq!(playlist_stem("2024 plans", "Plans"), "2024 plans");
        assert_eq!(playlist_stem("07 - Old", "  "), "07 - Old");
        // no name in the list: the video's own
        assert_eq!(playlist_stem("07 - video", "طريقة عمل الأرز"), "07 - طريقة عمل الأرز");
        assert_eq!(playlist_stem("video", "Plans"), "Plans");
    }
}

#[cfg(test)]

mod use_tests {
    use super::*;

    #[test]
    fn the_limit_only_while_the_computer_is_used() {
        let mut s = Settings { speed_limit_on: true, speed_limit_kb: 100, ..Default::default() };
        assert_eq!(limit_for(&s, Some(500)), 100 * 1024, "always, unless asked");
        s.limit_only_active = true;
        assert_eq!(limit_for(&s, Some(5)), 100 * 1024, "someone is at the computer");
        assert_eq!(limit_for(&s, Some(IDLE_AFTER)), 0, "nobody: full speed");
        assert_eq!(limit_for(&s, None), 100 * 1024, "not known: the limit");
    }
}
