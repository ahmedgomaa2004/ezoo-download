//! Download queues, scheduling, quotas, and background tick loop.

use super::*;
use super::runner::{RETRY_WAIT, TRYING_AGAIN};

impl Manager {
    /// Files of a queue in their download order.
    pub fn queue_files(&self, queue: u64) -> Vec<DownloadView> {
        let inner = self.inner.lock_ok();
        let mut v: Vec<DownloadView> =
            inner.entries.values().filter(|e| e.rec.queue == Some(queue)).map(make_view).collect();
        v.sort_by_key(|x| (x.queue_pos, x.id));
        v
    }

    /// Move a file up (-1) or down (+1) inside its queue.
    pub fn move_in_queue(&self, id: DownloadId, delta: i32) {
        let mut inner = self.inner.lock_ok();
        let Some(q) = inner.entries.get(&id).and_then(|e| e.rec.queue) else { return };
        let mut order: Vec<(u64, DownloadId)> = inner
            .entries
            .values()
            .filter(|e| e.rec.queue == Some(q))
            .map(|e| (e.rec.queue_pos, e.rec.id))
            .collect();
        order.sort();
        let Some(i) = order.iter().position(|(_, x)| *x == id) else { return };
        let j = i as i64 + delta as i64;
        if j < 0 || j >= order.len() as i64 {
            return;
        }
        order.swap(i, j as usize);
        // renumber so positions are unique
        for (n, (_, x)) in order.iter().enumerate() {
            if let Some(e) = inner.entries.get_mut(x) {
                e.rec.queue_pos = n as u64 + 1;
            }
        }
        inner.dirty = true;
    }


    // ---------------------------------------------------------------- internals

    /// Launch waiting downloads while there are free slots: no global limit
    /// unless set in options, and each queue runs its own number of files at
    /// a time (1 = one after another).
    pub(super) fn pump(self: &Arc<Self>) {
        let settings = self.settings.read_ok().clone();
        let mut launch = Vec::new();
        {
            let mut inner = self.inner.lock_ok();
            if inner.quota_blocked {
                return;
            }
            let mut running = inner.entries.values().filter(|e| e.task.is_some()).count();
            let mut per_queue: HashMap<u64, usize> = HashMap::new();
            for e in inner.entries.values().filter(|e| e.task.is_some()) {
                if let Some(q) = e.rec.queue {
                    *per_queue.entry(q).or_default() += 1;
                }
            }
            // queue files go in their queue order
            let mut order: Vec<(u64, DownloadId)> = inner
                .entries
                .values()
                .filter(|e| e.rec.status == Status::Queued && e.task.is_none())
                .map(|e| (if e.rec.queue.is_some() { e.rec.queue_pos } else { e.rec.id }, e.rec.id))
                .collect();
            order.sort();
            let mut waiting = false;
            for (_, id) in order {
                let Some(e) = inner.entries.get_mut(&id) else { continue };
                // tried again by the queue: not at once (the same trouble,
                // a site that wants a pause), a little later
                if e.rec.retry_count > 0
                    && e.rec.error.as_deref().is_some_and(|x| x.ends_with(TRYING_AGAIN))
                    && e.rec.last_try.is_some_and(|t| Utc::now().signed_duration_since(t) < chrono::Duration::from_std(RETRY_WAIT).unwrap_or_default())
                {
                    waiting = true;
                    continue;
                }
                // its data is all here (only the joining / moving is left,
                // after the program was closed): it does not wait for a free place
                let ready = {
                    let segs = e.segs.lock_ok();
                    let audio = e.audio_segs.lock_ok();
                    e.rec.kind != DownloadKind::Torrent
                        && e.rec.clip.is_none()
                        && !segs.is_empty()
                        && segments::all_finished(&segs)
                        && (e.rec.kind != DownloadKind::Dash || (!audio.is_empty() && segments::all_finished(&audio)))
                };
                if !ready && settings.max_active > 0 && running >= settings.max_active as usize {
                    continue;
                }
                if e.rec.status != Status::Queued || e.task.is_some() {
                    continue;
                }
                if let Some(q) = e.rec.queue {
                    let limit = settings.queue(q).map(|d| d.max_parallel).unwrap_or(1);
                    let now = per_queue.get(&q).copied().unwrap_or(0);
                    if limit > 0 && now >= limit as usize {
                        continue;
                    }
                    *per_queue.entry(q).or_default() += 1;
                }
                let token = CancellationToken::new();
                e.task = Some(token.clone());
                e.rec.status = Status::Connecting;
                e.rec.last_try = Some(Utc::now());
                e.progress.assembling.store(false, Ordering::Relaxed);
                launch.push((id, token));
                running += 1;
            }
            inner.retry_waiting = waiting;
        }
        for (id, token) in launch {
            let m = self.clone();
            self.rt.spawn(async move { m.run_entry(id, token).await });
        }
    }

    // ---------------------------------------------------------------- queues

    /// Start every unfinished download in a queue (they run one after another,
    /// or as many at a time as the queue allows).
    pub fn start_queue(self: &Arc<Self>, queue: u64) {
        {
            let mut inner = self.inner.lock_ok();
            let mut any = false;
            for e in inner.entries.values_mut() {
                if e.rec.queue == Some(queue) && matches!(e.rec.status, Status::Paused | Status::Failed) {
                    e.rec.status = Status::Queued;
                    e.rec.error = None;
                    e.rec.retry_count = 0;
                }
                any |= e.rec.queue == Some(queue) && (e.rec.status == Status::Queued || e.task.is_some());
            }
            if any {
                inner.queue_armed.insert(queue);
                inner.events.push(Event::QueueStarted(queue));
            }
            inner.dirty = true;
        }
        self.pump();
    }

    /// Is any file of this queue running or waiting?
    pub fn queue_running(&self, queue: u64) -> bool {
        let inner = self.inner.lock_ok();
        inner
            .entries
            .values()
            .any(|e| e.rec.queue == Some(queue) && (e.task.is_some() || e.rec.status == Status::Queued))
    }

    pub fn stop_queue(&self, queue: u64) {
        let mut inner = self.inner.lock_ok();
        inner.queue_armed.remove(&queue);
        for e in inner.entries.values_mut() {
            if e.rec.queue != Some(queue) {
                continue;
            }
            if e.rec.status.is_running() || e.rec.status == Status::Queued {
                e.rec.status = Status::Paused;
            }
            if let Some(t) = &e.task {
                t.cancel();
            }
        }
        inner.dirty = true;
    }

    /// Put a download into a queue (None = take it out of any queue).
    pub fn set_queue(self: &Arc<Self>, id: DownloadId, queue: Option<u64>) {
        {
            let mut inner = self.inner.lock_ok();
            let last = inner
                .entries
                .values()
                .filter(|e| queue.is_some() && e.rec.queue == queue)
                .map(|e| e.rec.queue_pos)
                .max()
                .unwrap_or(0);
            if let Some(e) = inner.entries.get_mut(&id) {
                if e.rec.queue != queue {
                    e.rec.queue = queue;
                    // goes to the end of its new queue
                    e.rec.queue_pos = last.max(e.rec.id) + 1;
                }
            }
            inner.dirty = true;
        }
        self.pump();
    }

    /// Create a queue and return its id.
    pub fn add_queue(self: &Arc<Self>, name: &str, max_parallel: u32, folder: Option<PathBuf>) -> anyhow::Result<u64> {
        let mut s = self.settings();
        let id = s.queues.iter().map(|q| q.id).max().unwrap_or(MAIN_QUEUE) + 1;
        s.queues.push(QueueDef::new(id, name.trim(), max_parallel, folder));
        self.set_settings(s)?;
        Ok(id)
    }

    pub fn update_queue(self: &Arc<Self>, def: QueueDef) -> anyhow::Result<()> {
        let mut s = self.settings();
        if let Some(q) = s.queues.iter_mut().find(|q| q.id == def.id) {
            *q = def;
        }
        self.set_settings(s)
    }

    /// Delete a queue; its downloads move to the main queue.
    pub fn delete_queue(self: &Arc<Self>, id: u64) -> anyhow::Result<()> {
        if id == MAIN_QUEUE {
            anyhow::bail!("the main queue can't be deleted");
        }
        {
            let mut inner = self.inner.lock_ok();
            for e in inner.entries.values_mut() {
                if e.rec.queue == Some(id) {
                    e.rec.queue = Some(MAIN_QUEUE);
                }
            }
            inner.dirty = true;
        }
        let mut s = self.settings();
        s.queues.retain(|q| q.id != id);
        self.set_settings(s)
    }


    /// Once a second: the limit for "only while the computer is used".
    pub(super) fn follow_use(&self) {
        let s = self.settings.read_ok();
        if !s.limit_only_active || !s.speed_limit_on {
            return;
        }
        let limit = limit_for(&s, system::idle_secs());
        drop(s);
        if self.limit_now.swap(limit, Ordering::Relaxed) != limit {
            self.shared.limiter.set_rate(limit);
        }
    }

    /// The computer is woken for the next start of a queue that asks for it
    /// (a minute before it). Set again when the time changes.
    pub(super) fn arm_wake(&self, queues: &[QueueDef]) {
        let now = chrono::Local::now();
        let next = queues
            .iter()
            .filter(|q| q.schedule.wake)
            .filter_map(|q| q.schedule.next_start(now))
            .min()
            .map(|t| t.with_timezone(&Utc) - chrono::Duration::seconds(60));
        let mut w = self.waker.lock_ok();
        match next {
            None => *w = None,
            Some(t) if w.as_ref().map(|(at, _)| *at) != Some(t.timestamp()) => {
                *w = system::Waker::at(t).map(|h| (t.timestamp(), h));
            }
            Some(_) => {}
        }
    }

    pub(super) fn tick(self: &Arc<Self>) {
        if self.ticks.fetch_add(1, Ordering::Relaxed).is_multiple_of(5) {
            self.follow_use();
        }
        // a queue file waits to be tried again: its time may have come
        let again = self.inner.lock_ok().retry_waiting;
        if again {
            self.pump();
        }
        let to_save = {
            let mut inner = self.inner.lock_ok();
            let now = Instant::now();
            let mut any_running = false;
            let mut fresh_bytes = 0u64;
            for e in inner.entries.values_mut() {
                let bytes = e.progress.bytes.load(Ordering::Relaxed);
                if e.task.is_some() && bytes > e.quota_prev {
                    fresh_bytes += bytes - e.quota_prev;
                }
                e.quota_prev = bytes;
                let m = &mut e.speed;
                if e.task.is_none() {
                    m.samples.clear();
                    m.value = 0.0;
                    m.steady = 0.0;
                    continue;
                }
                any_running = true;
                // a restart/resume can make the counter jump back: start over
                if m.samples.back().map(|(_, b)| bytes < *b).unwrap_or(false) {
                    m.samples.clear();
                }
                m.samples.push_back((now, bytes));
                while m.samples.len() > 2 && now.duration_since(m.samples[0].0) > Duration::from_millis(2000) {
                    m.samples.pop_front();
                }
                if let (Some(first), Some(last)) = (m.samples.front(), m.samples.back()) {
                    let dt = last.0.duration_since(first.0).as_secs_f64();
                    if dt > 0.15 {
                        let rate = (last.1 - first.1) as f64 / dt;
                        // light smoothing on top of the 2 s window
                        m.value = if m.value == 0.0 { rate } else { m.value * 0.5 + rate * 0.5 };
                        m.steady = if m.steady == 0.0 { rate } else { m.steady * 0.98 + rate * 0.02 };
                    }
                }
            }
            self.track_quota(&mut inner, now, fresh_bytes);
            // changes to the list: after 3 s; only progress of running
            // downloads: every 10 s (resume works from there anyway)
            let since = now.duration_since(inner.last_save);
            let due = (inner.dirty && since > Duration::from_secs(3)) || (any_running && since > Duration::from_secs(10));
            if due {
                inner.dirty = false;
                inner.last_save = now;
                Some(collect_records(&inner))
            } else {
                None
            }
        };
        if let Some(map) = http_download::take_learned_changes() {
            if let Ok(text) = serde_json::to_string_pretty(&map) {
                let _ = std::fs::write(self.data_dir.join("server-limits.json"), text);
            }
        }
        if let Some(records) = to_save {
            let _ = store::save_downloads(&self.data_dir.join("downloads.json"), &records);
        }
        self.pump();
        self.check_schedule();
        self.check_all_done();
    }

    /// Options > Connection > "Download no more than X MB every Y hours".
    fn track_quota(&self, inner: &mut Inner, now: Instant, fresh: u64) {
        let s = self.settings.read_ok();
        if !s.quota_on || s.quota_mb == 0 {
            inner.quota_log.clear();
            if inner.quota_blocked {
                inner.quota_blocked = false;
            }
            return;
        }
        let window = Duration::from_secs(s.quota_hours.max(1) as u64 * 3600);
        let limit = s.quota_mb * 1024 * 1024;
        drop(s);
        if fresh > 0 {
            match inner.quota_log.back_mut() {
                // one entry per minute is enough
                Some((t, b)) if now.duration_since(*t) < Duration::from_secs(60) => *b += fresh,
                _ => inner.quota_log.push_back((now, fresh)),
            }
        }
        while inner.quota_log.front().map(|(t, _)| now.duration_since(*t) > window).unwrap_or(false) {
            inner.quota_log.pop_front();
        }
        let used: u64 = inner.quota_log.iter().map(|(_, b)| *b).sum();
        if used >= limit && !inner.quota_blocked {
            inner.quota_blocked = true;
            let mut stopped = Vec::new();
            for e in inner.entries.values_mut() {
                if e.task.is_some() || e.rec.status == Status::Queued {
                    if let Some(t) = &e.task {
                        t.cancel();
                    }
                    e.rec.status = Status::Paused;
                    e.rec.error = Some("download limit reached (Options > Connection)".into());
                    stopped.push(e.rec.id);
                }
            }
            inner.quota_paused.extend(stopped);
            inner.events.push(Event::QuotaReached);
            inner.dirty = true;
        } else if used < limit && inner.quota_blocked {
            inner.quota_blocked = false;
            for id in std::mem::take(&mut inner.quota_paused) {
                if let Some(e) = inner.entries.get_mut(&id) {
                    if e.rec.status == Status::Paused {
                        e.rec.status = Status::Queued;
                        e.rec.error = None;
                    }
                }
            }
            inner.dirty = true;
        }
    }

    /// Bytes downloaded inside the current quota window (for Options).
    pub fn quota_used(&self) -> u64 {
        self.inner.lock_ok().quota_log.iter().map(|(_, b)| *b).sum()
    }

    /// Downloads > "When all downloads finish": fire once everything that was
    /// running or waiting is done.
    fn check_all_done(self: &Arc<Self>) {
        let action = {
            let mut inner = self.inner.lock_ok();
            if inner.when_all_done == AfterDone::Nothing {
                return;
            }
            let busy = inner
                .entries
                .values()
                .any(|e| e.task.is_some() || e.rec.status == Status::Queued);
            if busy {
                inner.all_done_seen_active = true;
                return;
            }
            if !inner.all_done_seen_active {
                return;
            }
            inner.all_done_seen_active = false;
            std::mem::take(&mut inner.when_all_done)
        };
        self.after_done(action);
    }

    /// Every queue's own schedule (start / stop times, days, once on a date),
    /// and its "when done" action once all its files are finished.
    fn check_schedule(self: &Arc<Self>) {
        let queues = self.settings.read_ok().queues.clone();
        let now = chrono::Local::now();
        let key = (now.ordinal(), now.hour(), now.minute());
        let day = now.weekday().num_days_from_monday() as usize;
        let today = now.format("%Y-%m-%d").to_string();
        let new_minute = {
            let mut inner = self.inner.lock_ok();
            if inner.sched_minute == Some(key) {
                false
            } else {
                inner.sched_minute = Some(key);
                true
            }
        };
        if new_minute {
            self.arm_wake(&queues);
            let hm = Some((now.hour(), now.minute()));
            for q in &queues {
                let sc = &q.schedule;
                let day_ok = if sc.once { sc.once_date.trim() == today } else { sc.days[day] };
                if sc.start_enabled && day_ok && parse_hhmm(&sc.start_time) == hm {
                    self.start_queue(q.id);
                }
                if sc.stop_enabled && parse_hhmm(&sc.stop_time) == hm {
                    self.stop_queue(q.id);
                }
            }
        }
        // queues that finished all their files
        let mut done = Vec::new();
        {
            let mut inner = self.inner.lock_ok();
            let armed: Vec<u64> = inner.queue_armed.iter().copied().collect();
            for q in armed {
                let busy = inner
                    .entries
                    .values()
                    .any(|e| e.rec.queue == Some(q) && (e.task.is_some() || e.rec.status == Status::Queued));
                if !busy {
                    inner.queue_armed.remove(&q);
                    inner.events.push(Event::QueueDone(q));
                    done.push(q);
                }
            }
        }
        for q in done {
            if let Some(def) = queues.iter().find(|d| d.id == q) {
                self.after_done(def.after_done);
            }
        }
    }

    /// Exit at once; shut down / sleep / hibernate go through the app's
    /// countdown window (it calls `system::power` when the time is up).
    pub(super) fn after_done(&self, action: AfterDone) {
        match action {
            AfterDone::Nothing => {}
            AfterDone::Exit => self.inner.lock_ok().exit_requested = true,
            AfterDone::Sleep | AfterDone::Shutdown | AfterDone::Hibernate => {
                self.inner.lock_ok().power_request = Some(action);
            }
        }
    }
}
