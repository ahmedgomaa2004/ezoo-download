//! Main window event wiring, selection, tray actions, engine events, API, and CLI handling.

use crate::actions::{confirm, delete_downloads, open_download, row_action, row_menu};
use crate::add_dialog::{
    early_download, open_add_dialog, open_batch, show_progress_for_start,
};
use crate::i18n::{t, tf};
use crate::progress_view::{open_progress, refresh};
use crate::ui_helpers::{
    apply_theme, ask, bring_to_front, change_language, column_at, err_text, is_http_url,
    menu_done_from, message, modal_open, save_columns,
};
use crate::{
    api, browser, cli, clipboard, clipui, extra, grab, note, open_window, options,
    playlist, preview, scheduler, sound, torrent_ui, tray, update, winfx, winmenu,
    AboutDialog, Ui, VideoExtra, APP,
};
use slint::{ComponentHandle, Model, Timer, Weak};
use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;
use swiftget_engine::filename;
use swiftget_engine::{
    default_data_dir, DownloadKind, Event, NewDownload, RequestHeaders, Status,
};

// ===================================================================== main window

pub(crate) fn wire_main(ui: &Ui) {
    let Some(main) = ui.ctx.main.upgrade() else { return };
    let mgr = ui.ctx.mgr.clone();
    {
        let ctx = ui.ctx.clone();
        main.on_add_url(move || {
            let url = arboard::Clipboard::new()
                .ok()
                .and_then(|mut c| c.get_text().ok())
                .and_then(|t| clipboard::downloadable_url(&t).or_else(|| is_http_url(&t)))
                .unwrap_or_default();
            open_add_dialog(&ctx, url, RequestHeaders::default(), None, VideoExtra::default());
        });
    }
    {
        let ui = ui.clone();
        main.on_add_batch(move || open_batch(&ui, String::new()));
    }
    {
        let ui = ui.clone();
        main.on_add_batch_clipboard(move || {
            let text = arboard::Clipboard::new().ok().and_then(|mut c| c.get_text().ok()).unwrap_or_default();
            open_batch(&ui, text);
        });
    }
    {
        let ui = ui.clone();
        main.on_resume(move |id| {
            let targets = targets(&ui, id as u64);
            for &t in &targets {
                ui.ctx.mgr.start(t);
            }
            if targets.len() <= 8 {
                for &t in &targets {
                    show_progress_for_start(&ui, t);
                }
            }
            refresh(&ui);
        });
    }
    {
        let ui = ui.clone();
        main.on_pause(move |id| {
            for t in targets(&ui, id as u64) {
                ui.ctx.mgr.pause(t);
            }
            refresh(&ui);
        });
    }
    {
        let mgr = mgr.clone();
        main.on_resume_all(move || mgr.start_all());
    }
    {
        let mgr = mgr.clone();
        main.on_stop_all(move || mgr.pause_all());
    }
    {
        let ui = ui.clone();
        main.on_delete(move |id| {
            // not inside the key press / click itself: the message box runs
            // its own message loop (holding Delete down asked many times)
            if modal_open() {
                return;
            }
            let ids = targets(&ui, id as u64);
            let ui = ui.clone();
            Timer::single_shot(Duration::from_millis(1), move || {
                if !modal_open() {
                    delete_downloads(&ui, ids);
                    refresh(&ui);
                }
            });
        });
    }
    {
        let ui = ui.clone();
        main.on_delete_completed(move || {
            let ui2 = ui.clone();
            confirm(&ui.ctx, APP, &t("Remove every finished download from the list?\n(The files stay on the disk.)"), move || {
                ui2.ctx.mgr.remove_completed();
                refresh(&ui2);
            });
        });
    }
    {
        let ui = ui.clone();
        main.on_view_changed(move |_| refresh(&ui));
    }
    {
        let ui = ui.clone();
        main.on_search_changed(move || refresh(&ui));
    }
    {
        let ui = ui.clone();
        main.on_open_settings(move |tab| options::open(&ui, tab));
    }
    {
        let ui = ui.clone();
        main.on_open_limiter(move || options::open(&ui, 8));
    }
    {
        let ui = ui.clone();
        main.on_open_scheduler(move || scheduler::open(&ui, None));
    }
    {
        let ui = ui.clone();
        main.on_toggle_limiter(move || toggle_limiter(&ui));
    }
    {
        let ui = ui.clone();
        main.on_sort(move |key| {
            let mut s = ui.ctx.mgr.settings();
            if s.sort_by == key.as_str() {
                s.sort_desc = !s.sort_desc;
            } else {
                s.sort_by = key.to_string();
                s.sort_desc = matches!(key.as_str(), "date" | "size" | "added");
            }
            if let Some(m) = ui.ctx.main.upgrade() {
                m.set_sort_by(s.sort_by.clone().into());
                m.set_sort_desc(s.sort_desc);
            }
            let _ = ui.ctx.mgr.set_settings(s);
            refresh(&ui);
        });
    }
    {
        let ui = ui.clone();
        main.on_set_theme(move |m| {
            let mut s = ui.ctx.mgr.settings();
            s.theme = m.clamp(0, 12) as u32;
            let _ = ui.ctx.mgr.set_settings(s);
            apply_theme(&ui, m);
        });
    }
    {
        let ui = ui.clone();
        main.on_set_language(move |lang| {
            let mut s = ui.ctx.mgr.settings();
            s.language = lang.to_string();
            let _ = ui.ctx.mgr.set_settings(s);
            change_language(&ui, &lang);
        });
    }
    {
        let ui = ui.clone();
        main.on_toggle_categories(move || {
            let mut s = ui.ctx.mgr.settings();
            s.hide_categories = !s.hide_categories;
            if let Some(m) = ui.ctx.main.upgrade() {
                m.set_hide_categories(s.hide_categories);
            }
            let _ = ui.ctx.mgr.set_settings(s);
        });
    }
    {
        let ui = ui.clone();
        main.on_set_toolbar_small(move |small| {
            let mut s = ui.ctx.mgr.settings();
            s.toolbar_small = small;
            if let Some(m) = ui.ctx.main.upgrade() {
                m.set_toolbar_small(small);
            }
            let _ = ui.ctx.mgr.set_settings(s);
        });
    }
    {
        let ui = ui.clone();
        main.on_start_queue(move |q| {
            ui.ctx.mgr.start_queue(q as u64);
            refresh(&ui);
        });
    }
    {
        let ui = ui.clone();
        main.on_stop_queue(move |q| {
            ui.ctx.mgr.stop_queue(q as u64);
            refresh(&ui);
        });
    }
    {
        let ui = ui.clone();
        main.on_new_queue(move || scheduler::new_queue(&ui));
    }
    {
        let ui = ui.clone();
        main.on_edit_queue(move |q| scheduler::open(&ui, Some(q as u64)));
    }
    {
        let ui = ui.clone();
        main.on_delete_queue(move |q| scheduler::delete_queue(&ui, q as u64));
    }
    {
        let ui = ui.clone();
        main.on_row_activated(move |id| {
            let Some(v) = ui.ctx.mgr.get(id as u64) else { return };
            if ui.ctx.mgr.settings().double_click == 1 {
                extra::open_properties(&ui, v.id);
            } else if v.status == Status::Completed {
                open_download(&v.save_path);
            } else {
                open_progress(&ui, v.id);
            }
        });
    }
    {
        let ui = ui.clone();
        main.on_row_action(move |id, action| {
            let targets = targets(&ui, id as u64);
            match action.as_str() {
                // these work on every selected download
                "resume" | "stop" | "restart" | "delete" | "copy" if targets.len() > 1 => {
                    multi_action(&ui, &targets, action.as_str())
                }
                a => row_action(&ui, id as u64, a),
            }
            refresh(&ui);
        });
    }
    {
        let ui = ui.clone();
        main.on_row_to_queue(move |id, q| {
            for t in targets(&ui, id as u64) {
                ui.ctx.mgr.set_queue(t, (q > 0).then_some(q as u64));
            }
            refresh(&ui);
        });
    }
    {
        let ui = ui.clone();
        main.on_move_selection(move |step, shift| {
            let order = visible_ids(&ui);
            let Some(m) = ui.ctx.main.upgrade() else { return };
            if order.is_empty() {
                return;
            }
            let at = order.iter().position(|i| *i as i32 == m.get_selected_id());
            let next = match (step, at) {
                (s, _) if s <= -2 => 0,
                (s, _) if s >= 2 => order.len() - 1,
                (s, None) if s < 0 => 0,
                (_, None) => order.len() - 1,
                (s, Some(i)) => (i as i64 + s as i64).clamp(0, order.len() as i64 - 1) as usize,
            };
            row_clicked(&ui, order[next], false, shift);
            refresh(&ui);
        });
    }
    main.on_show_shortcuts(|| message(&t(SHORTCUTS)));
    {
        let ui = ui.clone();
        main.on_row_clicked(move |id, ctrl, shift| {
            // Ctrl / Shift as Windows has them now (a menu or another window
            // may have kept the program from seeing one let go)
            let (ctrl, shift) = winfx::ctrl_shift_held().unwrap_or((ctrl, shift));
            row_clicked(&ui, id as u64, ctrl, shift);
            refresh(&ui);
        });
    }
    {
        let ui = ui.clone();
        main.on_row_right(move |id| {
            if !ui.sel.borrow().ids.contains(&(id as u64)) {
                select_single(&ui, id as u64);
            }
            if let Some(m) = ui.ctx.main.upgrade() {
                m.set_selected_id(id);
            }
            refresh(&ui);
        });
    }
    main.set_native_menu(winmenu::available());
    {
        let ui = ui.clone();
        main.on_row_menu(move |id| {
            // the newly selected row is drawn first (a Windows menu stops
            // the drawing of the program while it is open), then the menu
            let ui = ui.clone();
            if let Some(m) = ui.ctx.main.upgrade() {
                m.window().request_redraw();
            }
            slint::Timer::single_shot(Duration::from_millis(60), move || row_menu(&ui, id));
        });
    }
    {
        let ui = ui.clone();
        main.on_row_drag(move |id, offset| {
            // only while the left button is really held: Windows may keep the
            // release of a click that closed a menu, and the list must not
            // select rows when the mouse just moves
            if !winfx::left_button_down() {
                return;
            }
            // select with the mouse: from the row where the drag started
            let order = visible_ids(&ui);
            let Some(start) = order.iter().position(|x| *x == id as u64) else { return };
            let end = (start as i64 + offset as i64).clamp(0, order.len() as i64 - 1) as usize;
            let mut sel = ui.sel.borrow_mut();
            sel.ids = order[start.min(end)..=start.max(end)].to_vec();
            sel.anchor = Some(id as u64);
            drop(sel);
            refresh(&ui);
        });
    }
    {
        // the header: drag an edge to resize a column (live), let go to keep it
        let ui = ui.clone();
        main.on_column_resized(move |i, w| {
            if let Some(mut c) = ui.columns_model.row_data(i.max(0) as usize) {
                c.width = w.clamp(36.0, 2000.0);
                ui.columns_model.set_row_data(i as usize, c);
            }
        });
    }
    {
        let ui = ui.clone();
        main.on_columns_changed(move || save_columns(&ui));
    }
    {
        // the header: a title dragged onto another place moves the column there
        let ui = ui.clone();
        main.on_column_dropped(move |from, x| {
            let widths: Vec<f32> = (0..ui.columns_model.row_count()).filter_map(|i| ui.columns_model.row_data(i)).map(|c| c.width).collect();
            let to = column_at(&widths, x);
            let from = from.max(0) as usize;
            if from < widths.len() && to != from {
                if let Some(c) = ui.columns_model.row_data(from) {
                    ui.columns_model.remove(from);
                    ui.columns_model.insert(to.min(ui.columns_model.row_count()), c);
                    save_columns(&ui);
                }
            }
        });
    }
    {
        let ui = ui.clone();
        main.on_row_drag_out(move |id| {
            if !winfx::left_button_down() {
                return;
            }
            // a finished file pulled out of the list: Windows takes it from here
            let Some(v) = ui.ctx.mgr.get(id as u64) else { return };
            if v.status != Status::Completed || !v.save_path.is_file() {
                return;
            }
            let Some(m) = ui.ctx.main.upgrade() else { return };
            winfx::drag_file_out(m.window(), &v.save_path);
            // moved away (dropped in a folder of the same drive): the row shows it
            if !v.save_path.exists() {
                refresh(&ui);
            }
            // the mouse was let go outside the list: the row must know too
            m.window().dispatch_event(slint::platform::WindowEvent::PointerReleased {
                position: slint::LogicalPosition::new(0.0, 0.0),
                button: slint::platform::PointerEventButton::Left,
            });
            m.window().dispatch_event(slint::platform::WindowEvent::PointerExited);
        });
    }
    {
        let ui = ui.clone();
        main.on_select_all(move || {
            let ids = visible_ids(&ui);
            let mut sel = ui.sel.borrow_mut();
            sel.anchor = ids.first().copied();
            sel.ids = ids;
            drop(sel);
            refresh(&ui);
        });
    }
    {
        let mgr = mgr.clone();
        main.on_open_download_folder(move || {
            let dir = mgr.settings().download_dir;
            let _ = std::fs::create_dir_all(&dir);
            let _ = open::that_detached(&dir);
        });
    }
    {
        let mgr = mgr.clone();
        main.on_export_list(move |kind| extra::export_list(&mgr, kind.as_str()));
    }
    {
        let ui = ui.clone();
        main.on_import_list(move |kind| extra::import_list(&ui, kind.as_str()));
    }
    {
        let ui = ui.clone();
        main.on_set_all_done(move |i| {
            ui.ctx.mgr.set_when_all_done(menu_done_from(i));
            if let Some(m) = ui.ctx.main.upgrade() {
                m.set_all_done(i);
            }
        });
    }
    {
        let ui = ui.clone();
        main.on_open_columns(move || extra::open_columns(&ui));
    }
    {
        let ui = ui.clone();
        main.on_add_category(move || extra::open_category(&ui, None));
    }
    {
        let ui = ui.clone();
        main.on_category_props(move |name| extra::open_category(&ui, Some(name.to_string())));
    }
    {
        let ui = ui.clone();
        main.on_delete_category(move |name| extra::delete_category(&ui, name.as_str()));
    }
    {
        let ui = ui.clone();
        main.on_find(move || extra::open_find(&ui));
    }
    {
        let ui = ui.clone();
        main.on_find_next(move || extra::find_next(&ui));
    }
    {
        let ui = ui.clone();
        main.on_grabber(move || grab::open_grabber(&ui));
    }
    {
        let ui = ui.clone();
        main.on_clip_part(move || clipui::open(&ui, None));
    }
    {
        let ui = ui.clone();
        main.on_tips(move || extra::show_tip(&ui, true));
    }
    {
        let ui = ui.clone();
        main.on_playlist(move || playlist::open(&ui));
    }
    {
        let ui = ui.clone();
        main.on_torrent(move || torrent_ui::open(&ui, None));
    }
    {
        let ui = ui.clone();
        main.on_browsers(move || browser::open(&ui));
    }
    let (tools_client, tools_rt, tools_dir) = (mgr.client(), ui.ctx.rt.clone(), default_data_dir());
    main.on_update_tools(move || {
        // ffmpeg too, right now (removing the stamps makes it check)
        let _ = std::fs::remove_file(tools_dir.join("ffmpeg-checked"));
        tools_rt.spawn(swiftget_engine::tools::update_all(tools_client.clone(), tools_dir.clone()));
        std::thread::spawn(|| {
            let text = match swiftget_engine::ytdlp::update_now() {
                Ok(out) => tf(
                    "Ezoo Download {}\n\nThe video downloader (yt-dlp) is up to date.\n\n{}",
                    &[&env!("CARGO_PKG_VERSION"), &out],
                ),
                Err(e) => tf("Could not update yt-dlp:\n\n{}", &[&format!("{e:#}")]),
            };
            let _ = slint::invoke_from_event_loop(move || message(&text));
        });
    });
    {
        let ui2 = ui.clone();
        main.on_check_app_update(move || update::check_now(&ui2));
    }
    if let Some(d) = ui.updater.upgrade() {
        let w = d.as_weak();
        d.on_close_window(move || {
            if let Some(d) = w.upgrade() {
                let _ = d.hide();
            }
        });
    }
    main.on_about(about);
    main.on_quit(|| {
        let _ = slint::quit_event_loop();
    });
}

/// The keys of the list (F1 shows them).
pub(crate) const SHORTCUTS: &str = "Keyboard shortcuts\n\n\
Ctrl+N or Ctrl+V: add a download (a copied address)\n\
Ctrl+B: add several addresses\n\
Enter: open the download (its window, or the file)\n\
Alt+Enter: properties\n\
F2: rename / move the file\n\
Ctrl+R: resume\n\
Ctrl+S: stop\n\
Ctrl+O: open the file\n\
Ctrl+E: open its folder\n\
Ctrl+C: copy the address\n\
Delete: delete\n\
Up / Down, Home / End: move in the list (with Shift: select)\n\
Ctrl+A: select all\n\
Ctrl+F, F3: find, find the next";

/// Ids in the order the list shows them.
fn visible_ids(ui: &Ui) -> Vec<u64> {
    (0..ui.rows.row_count()).filter_map(|i| ui.rows.row_data(i)).map(|r| r.id as u64).collect()
}

pub(crate) fn select_single(ui: &Ui, id: u64) {
    let mut sel = ui.sel.borrow_mut();
    sel.ids = vec![id];
    sel.anchor = Some(id);
    drop(sel);
    if let Some(m) = ui.ctx.main.upgrade() {
        m.set_selected_id(id as i32);
    }
}

/// Click on a row: alone, Ctrl = add / remove, Shift = range from the last click.
fn row_clicked(ui: &Ui, id: u64, ctrl: bool, shift: bool) {
    if let Some(m) = ui.ctx.main.upgrade() {
        m.set_selected_id(id as i32);
    }
    let order = visible_ids(ui);
    let mut sel = ui.sel.borrow_mut();
    if shift {
        let anchor = sel.anchor.filter(|a| order.contains(a)).unwrap_or(id);
        let (a, b) = (
            order.iter().position(|x| *x == anchor).unwrap_or(0),
            order.iter().position(|x| *x == id).unwrap_or(0),
        );
        let range: Vec<u64> = order[a.min(b)..=a.max(b)].to_vec();
        if ctrl {
            for r in range {
                if !sel.ids.contains(&r) {
                    sel.ids.push(r);
                }
            }
        } else {
            sel.ids = range;
        }
    } else if ctrl {
        if let Some(p) = sel.ids.iter().position(|x| *x == id) {
            sel.ids.remove(p);
        } else {
            sel.ids.push(id);
        }
        sel.anchor = Some(id);
    } else {
        sel.ids = vec![id];
        sel.anchor = Some(id);
    }
}

/// The downloads an action works on: the whole selection when the clicked
/// one is part of it, otherwise only that one.
pub(crate) fn targets(ui: &Ui, id: u64) -> Vec<u64> {
    let sel = ui.sel.borrow();
    if id as i64 >= 0 && sel.ids.contains(&id) && sel.ids.len() > 1 {
        let order = visible_ids(ui);
        let mut v: Vec<u64> = order.into_iter().filter(|x| sel.ids.contains(x)).collect();
        if v.is_empty() {
            v = sel.ids.clone();
        }
        v
    } else if (id as i64) >= 0 {
        vec![id]
    } else {
        Vec::new()
    }
}

/// Resume / stop / redownload / delete / copy several downloads at once.
pub(crate) fn multi_action(ui: &Ui, ids: &[u64], action: &str) {
    match action {
        "resume" => {
            for &i in ids.iter() {
                ui.ctx.mgr.start(i);
            }
            // a progress window for each (not for a long list at once)
            if ids.len() <= 8 {
                for &i in ids.iter() {
                    show_progress_for_start(ui, i);
                }
            }
        }
        "stop" => ids.iter().for_each(|&i| ui.ctx.mgr.pause(i)),
        "restart" => {
            if ask(&tf("Download these {} files again from the beginning?", &[&ids.len()])) {
                ids.iter().for_each(|&i| ui.ctx.mgr.restart(i));
            }
        }
        "delete" => {
            if modal_open() {
                return;
            }
            let (ui, ids) = (ui.clone(), ids.to_vec());
            Timer::single_shot(Duration::from_millis(1), move || {
                if !modal_open() {
                    delete_downloads(&ui, ids);
                    refresh(&ui);
                }
            });
        }
        "copy" => {
            let text: Vec<String> = ids.iter().filter_map(|&i| ui.ctx.mgr.get(i)).map(|v| v.url).collect();
            if let Ok(mut c) = arboard::Clipboard::new() {
                let _ = c.set_text(text.join("\r\n"));
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relay_refused_respects_opt_in_and_filters() {
        assert!(!should_relay_refused(false, DownloadKind::Http, 0, Some("HTTP 403"), "https://a/f.zip", false));
        assert!(should_relay_refused(true, DownloadKind::Http, 0, Some("HTTP 403 Forbidden"), "https://a/f.zip", false));
        assert!(should_relay_refused(true, DownloadKind::Http, 0, Some("HTTP 401 Unauthorized"), "http://a/f.zip", false));
        assert!(!should_relay_refused(true, DownloadKind::Http, 1024, Some("HTTP 403"), "https://a/f.zip", false));
        assert!(!should_relay_refused(true, DownloadKind::Http, 0, Some("HTTP 404"), "https://a/f.zip", false));
        assert!(!should_relay_refused(true, DownloadKind::Hls, 0, Some("HTTP 403"), "https://a/f.m3u8", false));
        assert!(!should_relay_refused(true, DownloadKind::Http, 0, Some("HTTP 403"), "https://a/v.mp4", true));
    }
}

pub(crate) fn about() {
    ABOUT.with(|a| {
        if let Some(d) = a.borrow().as_ref().and_then(|w| w.upgrade()) {
            d.set_version(env!("CARGO_PKG_VERSION").into());
            open_window!(d);
        }
    });
}

thread_local! {
    pub(crate) static ABOUT: RefCell<Option<Weak<AboutDialog>>> = const { RefCell::new(None) };
}

pub(crate) fn tray_action(ui: &Ui, action: tray::TrayAction) {
    use tray::TrayAction as T;
    // a click waits a moment: the second click of a double click is not
    // taken for "go away"
    thread_local! {
        static CLICKS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
        static SHOWN_AT: std::cell::Cell<Option<std::time::Instant>> = const { std::cell::Cell::new(None) };
    }
    match action {
        T::Show => {
            CLICKS.with(|c| c.set(c.get() + 1));
            SHOWN_AT.with(|t| t.set(Some(std::time::Instant::now())));
            bring_to_front(&ui.ctx);
        }
        T::Toggle => {
            // the last click of a double click (Windows may send it after the double click)
            if SHOWN_AT.with(|t| t.get()).is_some_and(|t| t.elapsed() < Duration::from_millis(600)) {
                return;
            }
            let n = CLICKS.with(|c| {
                c.set(c.get() + 1);
                c.get()
            });
            let ui = ui.clone();
            Timer::single_shot(Duration::from_millis(320), move || {
                if CLICKS.with(|c| c.get()) != n {
                    return;
                }
                let Some(w) = ui.ctx.main.upgrade() else { return };
                let shown = w.window().is_visible() && !w.window().is_minimized();
                if shown {
                    // open already: to the tray (or the taskbar)
                    if ui.ctx.mgr.settings().close_to_tray {
                        let _ = w.hide();
                    } else {
                        w.window().set_minimized(true);
                    }
                } else {
                    w.window().set_minimized(false);
                    bring_to_front(&ui.ctx);
                }
            });
        }
        T::AddUrl => {
            bring_to_front(&ui.ctx);
            open_add_dialog(&ui.ctx, String::new(), RequestHeaders::default(), None, VideoExtra::default());
        }
        T::ResumeAll => ui.ctx.mgr.start_all(),
        T::StopAll => ui.ctx.mgr.pause_all(),
        T::ToggleLimiter => toggle_limiter(ui),
        T::Scheduler => scheduler::open(ui, None),
        T::Options => options::open(ui, 0),
        T::About => about(),
        T::Exit => {
            let _ = slint::quit_event_loop();
        }
    }
}

pub(crate) fn toggle_limiter(ui: &Ui) {
    let mut s = ui.ctx.mgr.settings();
    s.speed_limit_on = !s.speed_limit_on;
    if s.speed_limit_kb == 0 {
        s.speed_limit_kb = 500;
    }
    let _ = ui.ctx.mgr.set_settings(s);
    refresh(ui);
}

/// Sounds and messages for what the download engine reports.
pub(crate) fn handle_events(ui: &Ui) {
    let events = ui.ctx.mgr.take_events();
    if events.is_empty() {
        return;
    }
    let s = ui.ctx.mgr.settings();
    let early = early_download(&ui.ctx);
    // a finished file: the preview names of it are not needed any more
    preview::clean_up();
    for ev in events {
        // refused at once (the site lets only the browser in): the browser
        // is asked for it, with the site's sign-in, and gives it back
        if let Event::Failed(id) = ev {
            if relay_refused(ui, id) {
                continue;
            }
        }
        match ev {
            Event::Completed(id) | Event::Failed(id) if Some(id) == early => {}
            Event::Completed(_) if s.sounds_on => sound::play(&s.sound_complete),
            Event::Failed(_) if s.sounds_on => sound::play(&s.sound_failed),
            Event::QueueStarted(_) if s.sounds_on => sound::play(&s.sound_queue_start),
            Event::QueueDone(_) if s.sounds_on => sound::play(&s.sound_queue_done),
            Event::QuotaReached if s.quota_warn => message(&tf(
                "The download limit of {} MB every {} hours was reached, so the downloads were stopped.\nThey continue by themselves when the limit allows it again (Options > Connection).",
                &[&s.quota_mb, &s.quota_hours],
            )),
            Event::OpenFile(id) => {
                if let Some(v) = ui.ctx.mgr.get(id) {
                    open_download(&v.save_path);
                }
            }
            _ => {}
        }
    }
}

thread_local! {
    static LAST_API_ADD: RefCell<Option<(String, std::time::Instant)>> = const { RefCell::new(None) };
    // downloads the server refused (403 / 401) handed to the browser:
    // address -> (download, when, times)
    static RELAYED: RefCell<HashMap<String, (u64, std::time::Instant, u32)>> = RefCell::new(HashMap::new());
}

fn should_relay_refused(
    enabled: bool,
    kind: DownloadKind,
    downloaded: u64,
    error: Option<&str>,
    url: &str,
    has_source_key: bool,
) -> bool {
    if !enabled || kind != DownloadKind::Http || downloaded > 0 || !url.starts_with("http") || has_source_key {
        return false;
    }
    let err = error.unwrap_or_default();
    err.contains("HTTP 403") || err.contains("HTTP 401")
}

/// The server refused a download before its first byte (HTTP 403 / 401):
/// many sites let only the browser in (its sign-in, its exact request).
/// Only runs when the user opted in via Options > Downloads (`open_refused_in_browser`,
/// off by default per issue #76 so batch failures never flood browser tabs).
fn relay_refused(ui: &Ui, id: u64) -> bool {
    if !ui.ctx.mgr.settings().open_refused_in_browser {
        return false;
    }
    let Some(v) = ui.ctx.mgr.get(id) else { return false };
    if !should_relay_refused(true, v.kind, v.downloaded, v.error.as_deref(), &v.url, v.source_key.is_some()) {
        return false;
    }
    let times = RELAYED.with(|r| {
        let mut r = r.borrow_mut();
        r.retain(|_, (_, at, _)| at.elapsed() < Duration::from_secs(1800));
        let e = r.entry(v.url.clone()).or_insert((id, std::time::Instant::now(), 0));
        e.0 = id;
        e.1 = std::time::Instant::now();
        e.2 += 1;
        e.2
    });
    if times > 2 {
        return false;
    }
    if times == 2 {
        // refused with the browser's own request too: the browser downloads it
        api::leave_to_browser(&v.url);
        note(&format!("download {id}: refused again, left to the browser"));
    } else {
        note(&format!("download {id}: refused by the server, asking the browser"));
    }
    let _ = open::that_detached(&v.url);
    true
}

/// The add-in sent a download we asked the browser for: it belongs to the
/// refused one, which goes on with the browser's request.
fn relayed_download(url: &str) -> Option<u64> {
    RELAYED.with(|r| {
        r.borrow()
            .get(url)
            .filter(|(_, at, times)| *times == 1 && at.elapsed() < Duration::from_secs(300))
            .map(|(id, _, _)| *id)
    })
}

/// A request from the browser extension.
pub(crate) fn handle_api(ui: &Ui, event: api::ApiEvent) {
    match event {
        api::ApiEvent::Show => bring_to_front(&ui.ctx),
        api::ApiEvent::Subtitles(ask, answer) => {
            // into the folder of the videos, named after the video
            let s = ui.ctx.mgr.settings();
            let dir = s.dir_for(&s.category_of("video.mp4", ""));
            let title = if ask.title.trim().is_empty() { "subtitles".to_string() } else { ask.title.trim().chars().take(150).collect() };
            let srt = ask.format != "vtt";
            std::thread::spawn(move || {
                let body = match swiftget_engine::ytdlp::fetch_subtitle_tracks(&ask.url, &dir, &title, &ask.langs, srt) {
                    Ok(got) => serde_json::json!({
                        "ok": true,
                        "count": got.files.len(),
                        "folder": dir.display().to_string(),
                        // languages YouTube refused for now: said, with when to try again
                        "note": if got.missing.is_empty() {
                            String::new()
                        } else if got.refused {
                            tf("Some languages were refused for now (too many requests): {}. Try them again in a few minutes.", &[&got.missing.join(", ")])
                        } else {
                            String::new()
                        },
                    }),
                    Err(e) => serde_json::json!({ "ok": false, "error": err_text(&format!("{e:#}")) }),
                };
                let _ = answer.send(body.to_string());
            });
        }
        api::ApiEvent::Pair(answer) => {
            bring_to_front(&ui.ctx);
            confirm(
                &ui.ctx,
                &t("Connect a browser?"),
                &t("A browser add-in asks to connect to Ezoo Download (to send it the downloads and videos of the browser).\n\nSay yes only if you just installed or updated the Ezoo Download add-in in your browser."),
                move || {
                    let _ = answer.send(true);
                },
            );
        }
        api::ApiEvent::OldFirefoxAddon => {
            note("the Firefox add-on is older than the program");
            confirm(
                &ui.ctx,
                &t("Update the Firefox add-on"),
                &t("The Ezoo Download add-on in Firefox is an older version than the program, so videos and downloads may not work in Firefox.\n\nClick OK: Firefox opens the new add-on. Then click \"Add\" in the message Firefox shows."),
                {
                    let ui = ui.clone();
                    move || browser::update_firefox_addon(&ui)
                },
            );
        }
        api::ApiEvent::Quit => {
            note("closed for the setup");
            let _ = slint::quit_event_loop();
        }
        api::ApiEvent::OpenTorrent(s) => torrent_ui::open_source(&s),
        api::ApiEvent::Cli(ask) => cli_download(ui, ask),
        api::ApiEvent::Playlist(url) => playlist::open_url(ui, &url),
        api::ApiEvent::Links(l) => grab::open_links(ui, l),
        api::ApiEvent::Add(req) => {
            // the same address again within a few seconds (an older browser
            // add-in could send a download over and over): show nothing new
            let repeat = LAST_API_ADD.with(|l| {
                let mut l = l.borrow_mut();
                let now = std::time::Instant::now();
                let same = l.as_ref().map(|(u, at)| *u == req.url && now.duration_since(*at) < Duration::from_secs(10)).unwrap_or(false);
                *l = Some((req.url.clone(), now));
                same
            });
            if repeat {
                return;
            }
            let mut headers = RequestHeaders {
                referer: req.referrer,
                cookies: req.cookies,
                user_agent: req.user_agent,
                extra: Vec::new(),
                auth: None,
                post: req.post.filter(|p| !p.is_empty() && p.len() <= 1 << 20),
                post_type: req.post_type,
            };
            if let Some(list) = &req.headers {
                swiftget_engine::ytdlp::apply_headers(&mut headers, list);
            }
            // a torrent's magnet link from a page: the torrent window asks first
            if swiftget_engine::torrent::is_magnet(&req.url) {
                torrent_ui::open_source(&req.url);
                return;
            }
            // a .torrent file's link: straight to the torrent window too
            if torrent_ui::looks_like_torrent(&req.url, req.file_name.as_deref()) {
                torrent_ui::fetch_and_open(&ui.ctx, req.url, headers, req.file_name);
                return;
            }
            // a refused download we asked the browser for: it goes on with the
            // browser's own request (headers, sign-in)
            if let Some(id) = relayed_download(&req.url).filter(|id| ui.ctx.mgr.get(*id).is_some()) {
                ui.ctx.mgr.set_url(id, &req.url, Some(headers));
                ui.ctx.mgr.start(id);
                refresh(ui);
                return;
            }
            // "Refresh download address": this is the new link we waited for
            if let Some(id) = ui.refresh_id.get() {
                if req.audio_url.is_none() {
                    extra::refresh_received(ui, id, &req.url, headers);
                    return;
                }
            }
            // a part of a video (the add-in's "Download a part"): straight to the list
            if let Some(c) = req.clip.as_ref().and_then(|c| swiftget_engine::Clip::new(c.start, c.end, c.exact)) {
                let key = req.source_key.clone().unwrap_or_default();
                let name = req.file_name.clone().unwrap_or_else(|| "video.mp4".into());
                let (stem, ext) = filename::split_ext(&name);
                clipui::add_part(
                    ui,
                    NewDownload {
                        url: req.url,
                        file_name: Some(clipui::part_name(stem, &ext.to_ascii_lowercase(), &key)),
                        headers,
                        audio_url: req.audio_url,
                        source_page: req.source_page,
                        source_key: req.source_key,
                        clip: Some(c),
                        start: true,
                        ..Default::default()
                    },
                );
                return;
            }
            let extra = VideoExtra {
                audio_url: req.audio_url,
                source_page: req.source_page,
                source_key: req.source_key,
                subs: req.subs.filter(|s| s.len() < 2000),
                chapters: swiftget_engine::sanitize_chapters(req.chapters),
            };
            let s = ui.ctx.mgr.settings();
            if !s.show_start_dialog && ui.ctx.mgr.find_url(&req.url).is_none() {
                // straight to the list, without the "Download File Info" window
                let id = ui.ctx.mgr.add(NewDownload {
                    url: req.url,
                    file_name: req.file_name,
                    headers,
                    audio_url: extra.audio_url,
                    source_page: extra.source_page,
                    source_key: extra.source_key,
                    subs: extra.subs,
                    chapters: extra.chapters,
                    start: true,
                    ..Default::default()
                });
                show_progress_for_start(ui, id);
                refresh(ui);
                return;
            }
            open_add_dialog(&ui.ctx, req.url, headers, req.file_name, extra);
        }
    }
}

/// A download (or "start the queue") from the command line.
pub(crate) fn cli_download(ui: &Ui, ask: cli::CliAsk) {
    if let Some(url) = ask.url.clone() {
        let folder = ask.folder.as_ref().map(PathBuf::from).filter(|f| f.is_absolute());
        if let Some(f) = &folder {
            let _ = std::fs::create_dir_all(f);
        }
        if ask.quiet || ask.later {
            let id = ui.ctx.mgr.add(NewDownload {
                url,
                file_name: ask.name.clone(),
                save_dir: folder,
                queue: ask.later.then_some(swiftget_engine::config::MAIN_QUEUE),
                start: !ask.later,
                ..Default::default()
            });
            if !ask.later {
                show_progress_for_start(ui, id);
            }
            refresh(ui);
        } else {
            open_add_dialog(&ui.ctx, url, RequestHeaders::default(), ask.name.clone(), VideoExtra::default());
            // the folder asked for, with the name the window shows
            if let (Some(f), Some(d)) = (folder, ui.ctx.add.upgrade()) {
                let shown = d.get_save_as().to_string();
                let name = ask.name.clone().or_else(|| Path::new(&shown).file_name().map(|n| n.to_string_lossy().into_owned())).unwrap_or_default();
                if !name.is_empty() {
                    d.set_save_as(f.join(name).display().to_string().into());
                }
            }
        }
    }
    if ask.start_queue {
        ui.ctx.mgr.start_queue(swiftget_engine::config::MAIN_QUEUE);
        refresh(ui);
    }
}

