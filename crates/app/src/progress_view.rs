//! Main download list refresh, progress/details windows, torrent tab, tray tooltip, and graphs.

use crate::add_dialog::early_download;
use crate::i18n::{t, tf};
use crate::ui_helpers::{
    completion_from, completion_index, err_text, fmt_time, kind_for, kind_of_category,
    saved_size, set_theme_of, state_of, Look,
};
use crate::{
    i18n, open_window, tray, winfx, CatRow, DetailsDialog, DownloadRow, Manager, PieceRun,
    ProgressWin, QueueRow, SegView, TFileRow, TPeerRow, Theme, Ui,
};
use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;
use swiftget_engine::config::MAIN_QUEUE;
use swiftget_engine::{fmt_duration, fmt_size, DownloadKind, DownloadView, Settings, Status};

fn row_of(v: &DownloadView, sel: bool) -> DownloadRow {
    let pct = v.progress();
    let size = match v.total_size {
        Some(t) => fmt_size(t),
        None if v.downloaded > 0 => fmt_size(v.downloaded),
        None => String::new(),
    };
    let status = match v.status {
        _ if v.waiting => t("Waiting for connection…"),
        // after the data: joining, moving... with how far it is
        _ if v.step.is_some() => v.step.map(|(st, f)| format!("{} {:.0}%", step_text(st), f * 100.0)).unwrap_or_default(),
        Status::Downloading if v.kind == DownloadKind::Torrent && v.total_size.is_none() => t("Getting the file list…"),
        Status::Downloading | Status::Paused if v.total_size.is_some() => format!("{:.2}%", pct * 100.0),
        Status::Downloading if v.parts_total > 0 => tf("{}/{} parts", &[&v.parts_done, &v.parts_total]),
        Status::Downloading => fmt_size(v.downloaded),
        Status::Paused => String::new(),
        Status::Assembling => t("Merging…"),
        Status::Failed => t("Error"),
        other => t(other.label()),
    };
    let speed = if v.status.is_running() && v.speed > 0.0 {
        format!("{}/s", fmt_size(v.speed as u64))
    } else {
        String::new()
    };
    let description = match (&v.error, &v.description, v.kind) {
        (Some(e), _, _) if v.status == Status::Failed => err_text(e),
        (_, Some(d), _) => d.clone(),
        (_, _, DownloadKind::Dash) => tf("{}: video + audio", &[&t(&v.category)]),
        (_, _, DownloadKind::Hls) => tf("{}: stream", &[&t(&v.category)]),
        (_, _, DownloadKind::Torrent) if v.status.is_running() => tf("Torrent: {} peers", &[&v.active_connections]),
        (_, _, DownloadKind::Torrent) => t("Torrent"),
        _ => t(&v.category),
    };
    DownloadRow {
        id: v.id as i32,
        name: v.file_name.clone().into(),
        name_rtl: i18n::rtl_text(&v.file_name),
        kind: if v.kind == DownloadKind::Torrent { "torrent" } else { kind_for(&v.file_name) }.into(),
        category: v.category.clone().into(),
        queue: v.queue.map(|q| q.to_string()).unwrap_or_default().into(),
        size: size.into(),
        status: status.into(),
        progress: pct,
        eta: v.eta_secs.map(fmt_duration).unwrap_or_default().into(),
        speed: speed.into(),
        last_try: fmt_time(v.finished_at.or(v.last_try).unwrap_or(v.added_at)).into(),
        description: description.into(),
        state: state_of(v.status),
        added: fmt_time(v.added_at).into(),
        sel,
        save_to: v.save_path.parent().map(|p| p.display().to_string()).unwrap_or_default().into(),
        referer: v.referer().to_string().into(),
        parent: v.parent_page.clone().unwrap_or_default().into(),
    }
}

/// Does a download belong to the sidebar item that is selected?
fn in_view(v: &DownloadView, view: &str, settings: &Settings) -> bool {
    match view {
        "all" => true,
        "unfinished" => v.status != Status::Completed,
        "finished" => v.status == Status::Completed,
        other => {
            if let Some(c) = other.strip_prefix("cat:") {
                v.category == c
            } else if let Some(c) = other.strip_prefix("unf:") {
                v.category == c && v.status != Status::Completed
            } else if let Some(c) = other.strip_prefix("fin:") {
                v.category == c && v.status == Status::Completed
            } else if let Some(q) = other.strip_prefix("queue:") {
                // a queue shows what is still to come when auto-remove is enabled;
                // a finished download stays in "All" and "Finished"
                let qid = q.parse::<u64>().ok();
                let hide_completed = qid.and_then(|id| settings.queue(id)).map(|d| d.remove_completed).unwrap_or(true);
                qid.is_some() && v.queue == qid && (!hide_completed || v.status != Status::Completed)
            } else {
                true
            }
        }
    }
}

pub(crate) fn update_model<T: Clone + PartialEq + 'static>(model: &VecModel<T>, rows: Vec<T>) {
    if model.row_count() == rows.len() {
        for (i, r) in rows.into_iter().enumerate() {
            if model.row_data(i).as_ref() != Some(&r) {
                model.set_row_data(i, r);
            }
        }
    } else {
        model.set_vec(rows);
    }
}

pub(crate) fn refresh(ui: &Ui) {
    let Some(w) = ui.ctx.main.upgrade() else { return };
    let mut views = ui.ctx.mgr.snapshot();
    // not in the list before Start is pressed in "Download File Info"
    if let Some(early) = early_download(&ui.ctx) {
        views.retain(|v| v.id != early);
    }
    let settings = ui.ctx.mgr.settings();
    let view = w.get_view().to_string();
    let search = w.get_search().to_lowercase();

    // the queue the toolbar's Start/Stop Queue work on
    let current_queue = view
        .strip_prefix("queue:")
        .and_then(|q| q.parse::<u64>().ok())
        .filter(|q| settings.queue(*q).is_some())
        .unwrap_or(MAIN_QUEUE);
    w.set_current_queue(current_queue as i32);

    // sorting (header click / View > Arrange files)
    let order = |v: &DownloadView| state_of(v.status);
    match settings.sort_by.as_str() {
        "name" => views.sort_by_key(|v| v.file_name.to_lowercase()),
        "size" => views.sort_by_key(|v| v.total_size.unwrap_or(v.downloaded)),
        "status" => views.sort_by_key(|v| (order(v), v.id)),
        "eta" => views.sort_by_key(|v| (v.eta_secs.unwrap_or(u64::MAX), v.id)),
        "speed" => views.sort_by_key(|v| (v.speed as u64, v.id)),
        "desc" => views.sort_by_key(|v| (v.description.clone().unwrap_or_default().to_lowercase(), v.id)),
        "saveto" => views.sort_by_key(|v| (v.save_path.parent().map(|p| p.to_path_buf()), v.id)),
        "referer" => views.sort_by_key(|v| (v.referer().to_lowercase(), v.id)),
        "parent" => views.sort_by_key(|v| (v.parent_page.clone().unwrap_or_default().to_lowercase(), v.id)),
        "added" => views.sort_by_key(|v| (v.added_at, v.id)),
        _ => views.sort_by_key(|v| (v.finished_at.or(v.last_try).unwrap_or(v.added_at), v.id)),
    }
    if settings.sort_desc {
        views.reverse();
    }

    let new_rows: Vec<DownloadRow> = views
        .iter()
        .filter(|v| in_view(v, &view, &settings))
        .filter(|v| {
            search.is_empty()
                || v.file_name.to_lowercase().contains(&search)
                || v.url.to_lowercase().contains(&search)
                || v.description.as_deref().unwrap_or("").to_lowercase().contains(&search)
        })
        .map(|v| row_of(v, false))
        .collect();
    // the selection: drop rows that are gone, mark the rest
    let mut new_rows = new_rows;
    {
        let mut sel = ui.sel.borrow_mut();
        sel.ids.retain(|id| views.iter().any(|v| v.id == *id));
        let focus = w.get_selected_id();
        if sel.ids.is_empty() && focus >= 0 && views.iter().any(|v| v.id as i32 == focus) {
            sel.ids.push(focus as u64);
        }
        for r in new_rows.iter_mut() {
            r.sel = sel.ids.contains(&(r.id as u64));
        }
        let chosen: Vec<&DownloadView> = views.iter().filter(|v| sel.ids.contains(&v.id)).collect();
        w.set_sel_count(chosen.len() as i32);
        w.set_can_resume(chosen.iter().any(|v| matches!(v.status, Status::Paused | Status::Failed)));
        w.set_can_stop(chosen.iter().any(|v| v.status == Status::Queued || v.status.is_running()));
    }
    update_model(&ui.rows, new_rows);

    // sidebar: categories (General last) with their counts
    let count = |f: &dyn Fn(&DownloadView) -> bool| {
        let n = views.iter().filter(|v| f(v)).count();
        if n > 0 {
            SharedString::from(n.to_string())
        } else {
            SharedString::new()
        }
    };
    let builtin: Vec<String> = settings.categories.iter().filter(|c| c.builtin).map(|c| c.name.clone()).collect();
    let cat_rows: Vec<CatRow> = settings
        .category_names()
        .into_iter()
        .map(|name| CatRow {
            label: t(&name).into(),
            kind: kind_of_category(&name).into(),
            count: count(&|v| v.category == name),
            unfinished: count(&|v| v.category == name && v.status != Status::Completed),
            finished: count(&|v| v.category == name && v.status == Status::Completed),
            builtin: name == "General" || builtin.contains(&name),
            name: name.into(),
        })
        .collect();
    update_model(&ui.cats, cat_rows);
    w.set_count_all(count(&|_| true));
    w.set_count_unfinished(count(&|v| v.status != Status::Completed));
    w.set_count_finished(count(&|v| v.status == Status::Completed));

    let queue_rows: Vec<QueueRow> = settings
        .queues
        .iter()
        .map(|q| QueueRow {
            id: q.id as i32,
            name: q.name.clone().into(),
            count: views
                .iter()
                .filter(|v| v.queue == Some(q.id) && (!q.remove_completed || v.status != Status::Completed))
                .count() as i32,
            running: views.iter().any(|v| v.queue == Some(q.id) && v.status.is_running()),
        })
        .collect();
    update_model(&ui.queues, queue_rows);

    let sel = w.get_selected_id();
    let sel_state = views
        .iter()
        .find(|v| v.id as i32 == sel)
        .map(|v| state_of(v.status))
        .unwrap_or(-1);
    if sel_state == -1 && sel >= 0 {
        w.set_selected_id(-1);
        ui.sel.borrow_mut().ids.clear();
    }
    w.set_selected_state(sel_state);

    let running = views.iter().filter(|v| v.status.is_running()).count();
    let speed: f64 = views.iter().map(|v| v.speed).sum();
    let text = if running > 0 {
        tf("{} downloading  ·  {}/s", &[&running, &fmt_size(speed as u64)])
    } else {
        tf("Ready  ·  {} files in the list", &[&views.len()])
    };
    w.set_status_text(text.into());
    w.set_limiter_on(settings.speed_limit_on);
    let limiter_text = if settings.speed_limit_on {
        tf("Speed limiter: on ({} KB/s)", &[&settings.speed_limit_kb])
    } else {
        t("Speed limiter: off")
    };
    w.set_limiter_text(limiter_text.into());
    w.set_all_done(completion_index(ui.ctx.mgr.when_all_done()));
}

// ---------------------------------------------------------------- progress windows

pub(crate) fn open_progress(ui: &Ui, id: u64) {
    let Some(v) = ui.ctx.mgr.get(id) else { return };
    if let Some((d, segs)) = ui.progress.borrow().get(&id) {
        // back from next to the clock
        tray::remove_download(id);
        fill_details(d, segs, &v);
        open_window!(d);
        d.window().set_minimized(false);
        return;
    }
    let Ok(d) = DetailsDialog::new() else { return };
    let settings = ui.ctx.mgr.settings();
    set_theme_of(d.global::<Theme>(), &Look::of(&settings));
    // the details (connections) only when the user chose to see them; the
    // window opens as wide / tall as it was last time
    d.set_show_details(settings.progress_details);
    {
        let saved = saved_size(&ui.ctx.mgr, "progress");
        // the 3D looks show the ring and the cards: a little wider
        let least = if settings.theme >= 9 { 600.0 } else { 440.0 };
        let width = saved.map(|s| s.0).unwrap_or(500.0).max(least);
        let small = d.get_content_height();
        let height = if settings.progress_details { saved.map(|s| s.1).unwrap_or(0.0).max(small) } else { small };
        d.window().set_size(slint::LogicalSize::new(width, height.max(120.0)));
    }
    // the tabs' controls are set once, so typing in them isn't overwritten
    d.set_limit_on(v.speed_limit_kb.is_some());
    d.set_limit_kb(v.speed_limit_kb.unwrap_or(500).min(1_000_000) as i32);
    d.set_when_done(completion_index(v.on_complete));
    d.set_complete_dialog(settings.show_complete_dialog);
    d.set_force_close(settings.force_shutdown);
    {
        let (mgr, w) = (ui.ctx.mgr.clone(), d.as_weak());
        d.on_limit_changed(move || {
            if let Some(d) = w.upgrade() {
                let kb = d.get_limit_kb().max(1) as u64;
                mgr.set_download_limit(id, d.get_limit_on().then_some(kb));
            }
        });
    }
    {
        let (mgr, w) = (ui.ctx.mgr.clone(), d.as_weak());
        d.on_completion_changed(move || {
            if let Some(d) = w.upgrade() {
                mgr.set_on_complete(id, completion_from(d.get_when_done()));
                let mut s = mgr.settings();
                if s.show_complete_dialog != d.get_complete_dialog() || s.force_shutdown != d.get_force_close() {
                    s.show_complete_dialog = d.get_complete_dialog();
                    s.force_shutdown = d.get_force_close();
                    let _ = mgr.set_settings(s);
                }
            }
        });
    }
    {
        let mgr = ui.ctx.mgr.clone();
        d.on_pause(move || mgr.pause(id));
    }
    {
        let mgr = ui.ctx.mgr.clone();
        d.on_resume(move || mgr.start(id));
    }
    {
        // "Cancel": stop the download and close the window
        let (mgr, map) = (ui.ctx.mgr.clone(), ui.progress.clone());
        d.on_cancel_download(move || {
            mgr.pause(id);
            close_progress(&map, id);
        });
    }
    {
        let map = ui.progress.clone();
        d.on_close_window(move || close_progress(&map, id));
    }
    {
        // "Hide next to the clock": the window goes, a small icon with the
        // progress comes next to the clock, the download goes on
        let (map, mgr, w) = (ui.progress.clone(), ui.ctx.mgr.clone(), d.as_weak());
        d.on_hide_to_tray(move || {
            let Some(d) = w.upgrade() else { return };
            let (tip, progress) = mgr.get(id).map(|v| tray_tip(&v)).unwrap_or_default();
            if tray::show_download(id, &tip, progress, (&t("Show download progress"), &t("Stop download"))) {
                let _ = d.hide();
            } else {
                // no icon could be made: at least out of the way
                d.window().set_minimized(true);
            }
            let _ = &map;
        });
    }
    {
        // "Hide details": the window gets small; "Show details": back to
        // the height it had
        // the choice is kept for the next windows
        let (w, mgr) = (d.as_weak(), ui.ctx.mgr.clone());
        d.on_details_toggled(move || {
            let (w, mgr) = (w.clone(), mgr.clone());
            let mut st = mgr.settings();
            if let Some(d) = w.upgrade() {
                if st.progress_details != d.get_show_details() {
                    st.progress_details = d.get_show_details();
                    let _ = mgr.set_settings(st);
                }
            }
            slint::Timer::single_shot(Duration::from_millis(1), move || {
                let Some(d) = w.upgrade() else { return };
                let scale = d.window().scale_factor();
                let now = d.window().size().to_logical(scale);
                let height = if d.get_show_details() {
                    let before = saved_size(&mgr, "progress").map(|s| s.1).unwrap_or(0.0);
                    before.max(d.get_content_height())
                } else {
                    d.get_content_height()
                };
                d.window().set_size(slint::LogicalSize::new(now.width, height.max(120.0)));
            });
        });
    }
    {
        // Alt+F4: the same
        let (map, mgr) = (ui.progress.clone(), ui.ctx.mgr.clone());
        d.window().on_close_requested(move || {
            stop_and_close(&map, &mgr, id);
            slint::CloseRequestResponse::HideWindow
        });
    }
    let segs = Rc::new(VecModel::<SegView>::default());
    d.set_segs(ModelRc::from(segs.clone()));
    if v.kind == DownloadKind::Torrent {
        wire_torrent_tab(ui, &d, id, &v);
    }
    fill_details(&d, &segs, &v);
    open_window!(d);
    ui.progress.borrow_mut().insert(id, (d, segs));
}

/// The "Torrent" tab of a torrent's window: its files (each can be left out
/// while it runs), people, trackers (one can be added), its pieces, check
/// again, its magnet link.
fn wire_torrent_tab(ui: &Ui, d: &DetailsDialog, id: u64, v: &DownloadView) {
    d.set_is_torrent(true);
    d.set_t_files(ModelRc::new(VecModel::<TFileRow>::default()));
    d.set_t_peers(ModelRc::new(VecModel::<TPeerRow>::default()));
    d.set_t_trackers(ModelRc::new(VecModel::<SharedString>::default()));
    d.set_t_pieces(ModelRc::new(VecModel::<PieceRun>::default()));
    d.set_t_first_last(ui.ctx.mgr.torrent_first_last(id));
    let _ = v;
    {
        let (mgr, w) = (ui.ctx.mgr.clone(), d.as_weak());
        d.on_t_file_toggled(move |i| {
            let Some(d) = w.upgrade() else { return };
            let files = d.get_t_files();
            let Some(m) = files.as_any().downcast_ref::<VecModel<TFileRow>>() else { return };
            let Some(mut row) = m.row_data(i as usize) else { return };
            row.selected = !row.selected;
            m.set_row_data(i as usize, row);
            let rows: Vec<TFileRow> = m.iter().collect();
            if !rows.iter().any(|r| r.selected) {
                // at least one file
                if let Some(mut r) = m.row_data(i as usize) {
                    r.selected = true;
                    m.set_row_data(i as usize, r);
                }
                d.set_t_note(t("Check at least one file").into());
                return;
            }
            let select = (!rows.iter().all(|r| r.selected))
                .then(|| rows.iter().filter(|r| r.selected).map(|r| r.index.to_string()).collect::<Vec<_>>().join(","));
            mgr.set_torrent_files(id, select);
            d.set_t_note(t("The torrent goes on with the files checked.").into());
        });
    }
    {
        let (mgr, w) = (ui.ctx.mgr.clone(), d.as_weak());
        d.on_t_add_tracker(move || {
            let Some(d) = w.upgrade() else { return };
            let tr = d.get_t_new_tracker().trim().to_string();
            if mgr.add_torrent_tracker(id, &tr) {
                d.set_t_new_tracker(SharedString::new());
                d.set_t_note(t("Tracker added.").into());
            } else {
                d.set_t_note(t("This is not a tracker address (udp://, http:// or https://).").into());
            }
        });
    }
    {
        let (mgr, w) = (ui.ctx.mgr.clone(), d.as_weak());
        d.on_t_first_last_changed(move || {
            if let Some(d) = w.upgrade() {
                mgr.set_torrent_first_last(id, d.get_t_first_last());
            }
        });
    }
    {
        let (mgr, w) = (ui.ctx.mgr.clone(), d.as_weak());
        d.on_t_recheck(move || {
            mgr.recheck_torrent(id);
            if let Some(d) = w.upgrade() {
                d.set_t_note(t("Every piece on the disk is checked again, then it goes on.").into());
            }
        });
    }
    {
        let (mgr, w) = (ui.ctx.mgr.clone(), d.as_weak());
        d.on_t_copy_magnet(move || {
            let Some(d) = w.upgrade() else { return };
            match mgr.magnet_link(id) {
                Some(m) => {
                    if let Ok(mut c) = arboard::Clipboard::new() {
                        let _ = c.set_text(m);
                    }
                    d.set_t_note(t("The magnet link was copied.").into());
                }
                None => d.set_t_note(t("The magnet link could not be made.").into()),
            }
        });
    }
}

/// The Torrent tab's lists, as the torrent is now (rows changed in place,
/// so the lists keep where they were scrolled to).
fn fill_torrent_tab(d: &DetailsDialog, mgr: &Manager, v: &DownloadView) {
    let Some(live) = mgr.torrent_live(v.id) else { return };
    fn put<T: Clone + PartialEq + 'static>(model: ModelRc<T>, rows: Vec<T>) {
        let Some(m) = model.as_any().downcast_ref::<VecModel<T>>() else { return };
        if m.row_count() != rows.len() {
            m.set_vec(rows);
            return;
        }
        for (i, r) in rows.into_iter().enumerate() {
            if m.row_data(i).as_ref() != Some(&r) {
                m.set_row_data(i, r);
            }
        }
    }
    let base = v.save_path.clone();
    let files: Vec<TFileRow> = live
        .files
        .iter()
        .map(|f| TFileRow {
            index: f.index as i32,
            name: f.path.strip_prefix(base.parent().unwrap_or(&base)).unwrap_or(&f.path).display().to_string().into(),
            size: fmt_size(f.size).into(),
            done: if f.size > 0 { (f.done.min(f.size) as f64 / f.size as f64) as f32 } else { 0.0 },
            selected: f.selected,
        })
        .collect();
    put(d.get_t_files(), files);
    let peers: Vec<TPeerRow> = live
        .peers
        .iter()
        .map(|p| TPeerRow {
            address: p.address.clone().into(),
            down: format!("{}/s", fmt_size(p.down)).into(),
            up: format!("{}/s", fmt_size(p.up)).into(),
            // (not known of every person: not shown)
            have: if p.have < 0.0 { SharedString::new() } else { format!("{:.0}%", p.have * 100.0).into() },
            seeder: p.seeder,
        })
        .collect();
    put(d.get_t_peers(), peers);
    put(d.get_t_trackers(), live.trackers.iter().map(|t| SharedString::from(t.as_str())).collect());
    put(d.get_t_pieces(), live.pieces.iter().map(|(a, b, h)| PieceRun { from: *a, to: *b, here: *h }).collect());
    let ratio = if v.downloaded > 0 { live.uploaded as f64 / v.downloaded as f64 } else { 0.0 };
    d.set_t_summary(tf("Sent to others: {} (ratio {})", &[&fmt_size(live.uploaded), &format!("{ratio:.2}")]).into());
}

/// The X of a download's window: the download stops (it can be resumed).
fn stop_and_close(map: &Rc<RefCell<HashMap<u64, ProgressWin>>>, mgr: &Arc<Manager>, id: u64) {
    if mgr.get(id).is_some_and(|v| v.status != Status::Completed) {
        mgr.pause(id);
    }
    close_progress(map, id);
}

/// The hint and the bar of a hidden download's icon next to the clock.
fn tray_tip(v: &DownloadView) -> (String, Option<f32>) {
    let progress = v.total_size.filter(|t| *t > 0).map(|_| v.progress());
    let mut tip = match progress {
        Some(p) => format!("{:.0}%  {}", p * 100.0, v.file_name),
        None => format!("{}  {}", fmt_size(v.downloaded), v.file_name),
    };
    if v.waiting {
        tip.push_str(&format!("\n{}", t("Waiting for connection…")));
    } else if v.status.is_running() && v.speed > 0.0 {
        tip.push_str(&format!("\n{}/s", fmt_size(v.speed as u64)));
    } else if v.status == Status::Paused {
        tip.push_str(&format!("\n{}", t("Paused")));
    }
    (tip, progress)
}

fn close_progress(map: &Rc<RefCell<HashMap<u64, ProgressWin>>>, id: u64) {
    tray::remove_download(id);
    if let Some((d, _)) = map.borrow().get(&id) {
        let _ = d.hide();
    }
    let map = map.clone();
    slint::Timer::single_shot(Duration::from_millis(1), move || {
        map.borrow_mut().remove(&id);
    });
}

#[cfg(test)]
mod drawing_tests {
    #[test]
    fn ring_and_speed() {
        assert_eq!(super::ring_path(0.0), "");
        assert_eq!(super::ring_path(0.5), "M 50 7 A 43 43 0 0 1 50.00 93.00");
        assert!(super::ring_path(0.75).starts_with("M 50 7 A 43 43 0 1 1 7.00"));
        let (line, area) = super::speed_paths([0.0, 10.0].into_iter());
        assert!(line.starts_with("M 196.6 29.0 L 200.0 3.0"), "{line}");
        assert!(area.ends_with("L 200 30 L 196.6 30 Z"));
        assert_eq!(super::speed_paths([5.0].into_iter()).0, "");
    }
}

pub(crate) fn update_progress_windows(ui: &Ui) {
    let ids: Vec<u64> = ui.progress.borrow().keys().copied().collect();
    SPEEDS.with(|m| m.borrow_mut().retain(|id, _| ids.contains(id)));
    for id in ids {
        match ui.ctx.mgr.get(id) {
            // finished: the "complete" window takes over
            Some(v) if v.status == Status::Completed => close_progress(&ui.progress, id),
            Some(v) => {
                let (tip, progress) = tray_tip(&v);
                tray::update_download(id, &tip, progress);
                if let Some((d, segs)) = ui.progress.borrow().get(&id) {
                    fill_details(d, segs, &v);
                    if v.kind == DownloadKind::Torrent {
                        fill_torrent_tab(d, &ui.ctx.mgr, &v);
                    }
                    // also on the window's taskbar button (seen when it is minimized)
                    winfx::taskbar_progress(d.window(), taskbar_state(&v));
                }
            }
            None => close_progress(&ui.progress, id),
        }
    }
}

/// The progress of `v` as the taskbar shows it.
pub(crate) fn taskbar_state(v: &DownloadView) -> winfx::TaskbarProgress {
    use winfx::TaskbarProgress as P;
    let amount = match v.total_size {
        Some(t) if t > 0 => Some((v.downloaded.min(t), t)),
        _ if v.parts_total > 0 => Some((v.parts_done.min(v.parts_total) as u64, v.parts_total as u64)),
        _ => None,
    };
    match (v.status, amount) {
        // waiting for the internet: yellow, like paused
        (_, Some((d, t))) if v.waiting => P::Paused(d, t),
        (Status::Failed, Some((d, t))) => P::Error(d, t),
        (Status::Failed, None) => P::Error(1, 1),
        (Status::Paused | Status::Queued, Some((d, t))) => P::Paused(d, t),
        (Status::Paused | Status::Queued, None) => P::Off,
        (_, Some((d, t))) => P::Normal(d, t),
        (_, None) => P::Busy,
    }
}

/// What a download does after its data is all here (its second bar).
fn step_text(st: swiftget_engine::Step) -> String {
    use swiftget_engine::Step;
    t(match st {
        Step::Join => "Joining the picture and the sound",
        Step::ToMp4 => "Making the MP4 file",
        Step::ToMp3 => "Making the MP3 file",
        Step::Move => "Moving the file to its folder",
        Step::Cut => "Cutting the part",
        Step::Check => "Checking the file",
    })
}

/// The progress ring of the download window (a circle of radius 43 in a
/// 100 x 100 box, from the top, clockwise).
fn ring_path(p: f64) -> String {
    let p = p.clamp(0.0, 1.0);
    if p <= 0.001 {
        return String::new();
    }
    if p >= 0.999 {
        return "M 50 7 A 43 43 0 1 1 50 93 A 43 43 0 1 1 50 7".into();
    }
    let a = p * std::f64::consts::TAU;
    let (x, y) = (50.0 + 43.0 * a.sin(), 50.0 - 43.0 * a.cos());
    format!("M 50 7 A 43 43 0 {} 1 {x:.2} {y:.2}", u8::from(p > 0.5))
}

thread_local! {
    // the speeds of the last minute of each open download window
    static SPEEDS: RefCell<HashMap<u64, std::collections::VecDeque<f64>>> = RefCell::new(HashMap::new());
}
const SPEED_SAMPLES: usize = 60;

/// The speed of the last minute as a line and the area under it (200 x 30).
fn speed_drawing(id: u64, speed: f64) -> (String, String) {
    SPEEDS.with(|m| {
        let mut m = m.borrow_mut();
        let q = m.entry(id).or_default();
        q.push_back(speed.max(0.0));
        while q.len() > SPEED_SAMPLES {
            q.pop_front();
        }
        speed_paths(q.iter().copied())
    })
}

fn speed_paths(values: impl Iterator<Item = f64>) -> (String, String) {
    let v: Vec<f64> = values.collect();
    if v.len() < 2 {
        return (String::new(), String::new());
    }
    let top = v.iter().copied().fold(0.0, f64::max).max(1.0);
    let step = 200.0 / (SPEED_SAMPLES - 1) as f64;
    // the newest on the right
    let x0 = 200.0 - step * (v.len() - 1) as f64;
    let pts: Vec<(f64, f64)> = v.iter().enumerate().map(|(i, s)| (x0 + step * i as f64, 29.0 - 26.0 * s / top)).collect();
    let mut line = format!("M {:.1} {:.1}", pts[0].0, pts[0].1);
    for (x, y) in &pts[1..] {
        line += &format!(" L {x:.1} {y:.1}");
    }
    let area = format!("{line} L 200 30 L {:.1} 30 Z", pts[0].0);
    (line, area)
}

fn fill_details(d: &DetailsDialog, model: &VecModel<SegView>, v: &DownloadView) {
    let pct = v.progress();
    d.set_name(v.file_name.clone().into());
    d.set_kind(if v.kind == DownloadKind::Torrent { "torrent" } else { kind_for(&v.file_name) }.into());
    d.set_percent(format!("{:.0}%", pct * 100.0).into());
    d.set_url(v.url.clone().into());
    let status = match v.status {
        _ if v.waiting => t("No internet connection - it will continue by itself when it is back…"),
        // a torrent: who it downloads from
        Status::Downloading | Status::Connecting if v.kind == DownloadKind::Torrent => {
            if v.active_connections == 0 {
                t("Looking for people who share this torrent…")
            } else {
                tf(
                    "Downloading from {} people ({} of them have the whole file)",
                    &[&v.active_connections.to_string(), &v.seeders.to_string()],
                )
            }
        }
        Status::Downloading => t("Receiving data…"),
        Status::Assembling => t("Joining the parts…"),
        Status::Failed => t("Error"),
        other => t(other.label()),
    };
    d.set_status(status.into());
    d.set_size(v.total_size.map(fmt_size).unwrap_or_else(|| t("Unknown")).into());
    let done = if v.parts_total > 0 && v.total_size.is_none() {
        format!("{} ({}/{} parts)", fmt_size(v.downloaded), v.parts_done, v.parts_total)
    } else {
        format!("{} ({:.2} %)", fmt_size(v.downloaded), pct * 100.0)
    };
    d.set_downloaded(done.into());
    let speed = if v.speed > 0.0 { format!("{}/s", fmt_size(v.speed as u64)) } else { "—".into() };
    d.set_speed(speed.into());
    d.set_eta(v.eta_secs.map(fmt_duration).unwrap_or_else(|| "—".into()).into());
    d.set_resumable(t(if v.resumable { "Yes" } else { "No" }).into());
    d.set_resumable_ok(v.resumable);
    d.set_error(err_text(v.error.as_deref().unwrap_or_default()).into());
    d.set_progress(pct);
    // the 3D looks draw these
    d.set_ring_path(ring_path(pct as f64).into());
    let (line, area) = speed_drawing(v.id, v.speed);
    d.set_speed_line(line.into());
    d.set_speed_area(area.into());
    match v.step {
        Some((st, f)) => {
            d.set_step(format!("{}: {:.0}%", step_text(st), f * 100.0).into());
            d.set_step_progress(f);
            d.set_status(tf("{}…", &[&step_text(st)]).into());
        }
        None => {
            d.set_step(SharedString::new());
            d.set_step_progress(0.0);
        }
    }
    d.set_state(state_of(v.status));

    // connections, in file order
    let base = v
        .segments
        .iter()
        .filter(|s| s.2 != u64::MAX)
        .map(|s| s.2)
        .max()
        .unwrap_or(0);
    let mut segs: Vec<(u64, u64, u64, bool)> = v.segments.clone();
    segs.sort_by_key(|s| s.0);
    let rows: Vec<SegView> = if base == 0 {
        Vec::new()
    } else {
        segs.iter()
            .enumerate()
            .map(|(i, (start, pos, end, active))| SegView {
                start: *start as f32 / base as f32,
                done: *pos as f32 / base as f32,
                number: (i + 1).to_string().into(),
                downloaded: fmt_size(pos.saturating_sub(*start)).into(),
                info: if pos >= end {
                    t("Finished").into()
                } else if *active && v.status.is_running() {
                    t("Receiving data…").into()
                } else {
                    t("Waiting").into()
                },
                busy: pos < end && *active && v.status.is_running(),
            })
            .collect()
    };
    update_model(model, rows);
}

