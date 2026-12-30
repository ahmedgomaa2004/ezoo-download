//! Add-download, batch-download, duplicate, and download-complete dialogs.

use crate::actions::{open_download, open_with, reveal_in_folder};
use crate::i18n::{t, tf};
use crate::progress_view::{open_progress, refresh};
use crate::ui_helpers::{extract_links, is_download_address, kind_for, message, queue_names};
use crate::{
    api, extra, open_window, sound, to_front, torrent_ui, winfx, AddDialog, BatchDialog, Ctx,
    PendingAdd, PendingOpen, Ui, VideoExtra,
};
use slint::{ComponentHandle, ModelRc, SharedString, Timer, VecModel};
use std::path::{Path, PathBuf};
use std::time::Duration;
use swiftget_engine::config::MAIN_QUEUE;
use swiftget_engine::filename;
use swiftget_engine::sync::LockOk;
use swiftget_engine::{fmt_size, DownloadKind, DownloadView, NewDownload, RequestHeaders, Status};

// ===================================================================== download file info

pub(crate) fn wire_add(ui: &Ui) {
    let Some(add) = ui.ctx.add.upgrade() else { return };
    {
        let ctx = ui.ctx.clone();
        add.on_check_url(move || {
            if let Some(d) = ctx.add.upgrade() {
                let url = d.get_url().trim().to_string();
                // another address: the download started for the old one stops
                if url != ctx.add_state.lock_ok().origin_url {
                    cancel_early(&ctx);
                }
                if swiftget_engine::torrent::is_magnet(&url) {
                    // typed / pasted a magnet link: that is the torrent window's job
                    let _ = d.hide();
                    torrent_ui::open_source(&url);
                    return;
                }
                if !url.is_empty() {
                    start_probe(&ctx, url);
                }
            }
        });
    }
    {
        let ctx = ui.ctx.clone();
        add.on_category_changed(move |i| {
            let Some(d) = ctx.add.upgrade() else { return };
            let cat = ctx
                .add_state
                .lock()
                .unwrap()
                .categories
                .get(i.max(0) as usize)
                .cloned()
                .unwrap_or_else(|| "General".into());
            let current = PathBuf::from(d.get_save_as().as_str());
            let name = current
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| "download".into());
            let s = ctx.mgr.settings();
            let path = s.dir_for(&cat).join(&name).display().to_string();
            d.set_save_as(path.clone().into());
            d.set_category_name(t(&cat).into());
            d.set_remember_path(s.category_dirs.contains_key(&cat));
            ctx.add_state.lock_ok().auto_path = path;
        });
    }
    {
        let w = add.as_weak();
        add.on_browse(move || {
            let Some(d) = w.upgrade() else { return };
            let current = PathBuf::from(d.get_save_as().as_str());
            let mut dlg = crate::winfx::file_box();
            if let Some(dir) = current.parent().filter(|p| p.exists()) {
                dlg = dlg.set_directory(dir);
            }
            if let Some(name) = current.file_name() {
                dlg = dlg.set_file_name(name.to_string_lossy());
            }
            // Windows adds the file's own extension when a name is typed without it
            if let Some(ext) = current.extension().map(|e| e.to_string_lossy().into_owned()).filter(|e| !e.is_empty()) {
                dlg = dlg.add_filter(ext.to_ascii_uppercase(), &[ext.as_str()]).add_filter("*", &["*"]);
            }
            if let Some(p) = dlg.save_file() {
                let suggested = current.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                let name = p.file_name().map(|n| with_extension_of(&n.to_string_lossy(), &suggested)).unwrap_or_default();
                let p = p.with_file_name(name);
                d.set_save_as(p.display().to_string().into());
            }
        });
    }
    {
        let ui = ui.clone();
        add.on_start_now(move || confirm_add(&ui, true, None));
    }
    // the file name alone, and "Save As" with another name
    add.on_name_of(|path| {
        let p = path.trim();
        let cut = p.rfind(['\\', '/']).map(|i| i + 1).unwrap_or(0);
        p[cut..].into()
    });
    add.on_with_name(|path, name| {
        let p = path.trim();
        let cut = p.rfind(['\\', '/']).map(|i| i + 1).unwrap_or(0);
        let clean = strip_forbidden_filename_chars(&name);
        format!("{}{}", &p[..cut], clean).into()
    });
    {
        let ui = ui.clone();
        add.on_replace_taken(move || {
            let start = ui.ctx.add.upgrade().map(|d| d.get_taken_start()).unwrap_or(true);
            confirm_add(&ui, start, Some(FileThere::Replace));
        });
    }
    {
        let ui = ui.clone();
        add.on_number_taken(move || {
            let start = ui.ctx.add.upgrade().map(|d| d.get_taken_start()).unwrap_or(true);
            confirm_add(&ui, start, Some(FileThere::Number));
        });
    }
    {
        // the server refused us: give the address back to the browser
        let ctx = ui.ctx.clone();
        add.on_use_browser(move || {
            let Some(d) = ctx.add.upgrade() else { return };
            let url = d.get_url().trim().to_string();
            ctx.add_state.lock_ok().probe_seq += 1;
            cancel_early(&ctx);
            let _ = d.hide();
            if url.starts_with("http://") || url.starts_with("https://") {
                api::leave_to_browser(&url);
                let _ = open::that_detached(&url);
            }
            open_next(&ctx);
        });
    }
    {
        let ui = ui.clone();
        add.on_later(move || confirm_add(&ui, false, None));
    }
    {
        let ctx = ui.ctx.clone();
        add.on_cancel(move || {
            ctx.add_state.lock_ok().probe_seq += 1; // ignore a check still running
            forget_look(&ctx);
            cancel_early(&ctx);
            if let Some(d) = ctx.add.upgrade() {
                let _ = d.hide();
            }
            open_next(&ctx);
        });
    }
    {
        let ctx = ui.ctx.clone();
        add.window().on_close_requested(move || {
            ctx.add_state.lock_ok().probe_seq += 1;
            forget_look(&ctx);
            cancel_early(&ctx);
            open_next(&ctx);
            slint::CloseRequestResponse::HideWindow
        });
    }
}

// ===================================================================== batch

pub(crate) fn wire_batch(ui: &Ui) {
    let Some(batch) = ui.batch.upgrade() else { return };
    {
        let w = batch.as_weak();
        batch.on_paste(move || {
            let Some(d) = w.upgrade() else { return };
            if let Some(text) = arboard::Clipboard::new().ok().and_then(|mut c| c.get_text().ok()) {
                let mut links = d.get_links().to_string();
                if !links.is_empty() && !links.ends_with('\n') {
                    links.push('\n');
                }
                links.push_str(text.trim());
                d.set_links(links.into());
            }
        });
    }
    {
        let (w, mgr) = (batch.as_weak(), ui.ctx.mgr.clone());
        batch.on_browse(move || {
            let Some(d) = w.upgrade() else { return };
            if let Some(dir) = crate::winfx::file_box().set_directory(mgr.settings().download_dir).pick_folder() {
                d.set_folder(dir.display().to_string().into());
            }
        });
    }
    {
        let w = batch.as_weak();
        batch.on_pattern_changed(move || {
            let Some(d) = w.upgrade() else { return };
            d.set_preview(batch_preview(&d).into());
        });
    }
    {
        let ui = ui.clone();
        batch.on_ok(move || {
            let Some(d) = ui.batch.upgrade() else { return };
            let (links, auth) = if d.get_mode() == 1 {
                match pattern_links(&d) {
                    Ok(l) => {
                        let user = d.get_user().trim().to_string();
                        (l, (!user.is_empty()).then(|| (user, d.get_password().to_string())))
                    }
                    Err(e) => {
                        d.set_message(e.into());
                        return;
                    }
                }
            } else {
                (extract_links(&d.get_links()), None)
            };
            if links.is_empty() {
                d.set_message(t("No valid http:// or https:// links").into());
                return;
            }
            let s = ui.ctx.mgr.settings();
            let queue = s.queues.get(d.get_queue_index().max(0) as usize).map(|q| q.id).unwrap_or(MAIN_QUEUE);
            let folder = d.get_folder().trim().to_string();
            let group = Some(ui.ctx.mgr.new_group());
            for url in links {
                ui.ctx.mgr.add(NewDownload {
                    url,
                    save_dir: (!folder.is_empty()).then(|| PathBuf::from(&folder)),
                    headers: RequestHeaders { auth: auth.clone(), ..Default::default() },
                    queue: Some(queue),
                    group,
                    start: false,
                    ..Default::default()
                });
            }
            if d.get_start_now() {
                ui.ctx.mgr.start_queue(queue);
            }
            if let Some(m) = ui.ctx.main.upgrade() {
                m.set_view(format!("queue:{queue}").into());
            }
            let _ = d.hide();
            refresh(&ui);
        });
    }
    {
        let w = batch.as_weak();
        batch.on_cancel(move || {
            if let Some(d) = w.upgrade() {
                let _ = d.hide();
            }
        });
    }
}

/// "img*.jpg" + from/to -> the list of addresses (numbers or letters).
fn expand_pattern(pattern: &str, letters: bool, from: &str, to: &str, size: usize) -> Result<Vec<String>, String> {
    let pattern = pattern.trim();
    if !(pattern.starts_with("http://") || pattern.starts_with("https://")) {
        return Err(t("The address must start with http:// or https://"));
    }
    if !pattern.contains('*') {
        return Err(t("Put a * in the address where the number goes"));
    }
    let mut out = Vec::new();
    if letters {
        let a = from.trim().chars().next().filter(|c| c.is_ascii_alphabetic()).ok_or_else(|| t("From must be a letter"))?;
        let b = to.trim().chars().next().filter(|c| c.is_ascii_alphabetic()).ok_or_else(|| t("To must be a letter"))?;
        let (a, b) = (a as u8, b as u8);
        if a > b {
            return Err(t("From must come before To"));
        }
        for c in a..=b {
            out.push(pattern.replace('*', &(c as char).to_string()));
        }
    } else {
        let a: u64 = from.trim().parse().map_err(|_| t("From must be a number"))?;
        let b: u64 = to.trim().parse().map_err(|_| t("To must be a number"))?;
        if a > b {
            return Err(t("From must be smaller than To"));
        }
        if b - a >= 10_000 {
            return Err(t("That's more than 10000 files"));
        }
        for n in a..=b {
            out.push(pattern.replace('*', &format!("{n:0size$}")));
        }
    }
    Ok(out)
}

fn pattern_links(d: &BatchDialog) -> Result<Vec<String>, String> {
    expand_pattern(
        &d.get_pattern(),
        d.get_letters(),
        &d.get_from_text(),
        &d.get_to_text(),
        d.get_wildcard_size().clamp(1, 10) as usize,
    )
}

fn batch_preview(d: &BatchDialog) -> String {
    match pattern_links(d) {
        Ok(l) if l.is_empty() => String::new(),
        Ok(l) => {
            let mut s = tf("{} files\n\nFirst:  {}", &[&l.len(), &l[0]]);
            if l.len() > 1 {
                s.push_str(&tf("\nSecond:  {}", &[&l[1]]));
            }
            if l.len() > 2 {
                s.push_str(&tf("\nLast:  {}", &[&l[l.len() - 1]]));
            }
            s
        }
        Err(e) => e,
    }
}

// ===================================================================== download complete

pub(crate) fn wire_complete(ui: &Ui) {
    let Some(complete) = ui.complete.upgrade() else { return };
    {
        let ui = ui.clone();
        complete.on_open_file(move || {
            if let Some(dir) = ui.complete_folder.borrow().clone() {
                open_download(&dir);
            } else if let Some(v) = ui.complete_id.get().and_then(|i| ui.ctx.mgr.get(i)) {
                open_download(&v.save_path);
            }
            close_complete(&ui);
        });
    }
    {
        let ui = ui.clone();
        complete.on_open_with(move || {
            if let Some(v) = ui.complete_id.get().and_then(|i| ui.ctx.mgr.get(i)) {
                open_with(&v.save_path);
            }
            close_complete(&ui);
        });
    }
    {
        let ui = ui.clone();
        complete.on_open_folder(move || {
            if let Some(dir) = ui.complete_folder.borrow().clone() {
                open_download(&dir);
            } else if let Some(v) = ui.complete_id.get().and_then(|i| ui.ctx.mgr.get(i)) {
                reveal_in_folder(&v);
            }
            close_complete(&ui);
        });
    }
    {
        let ui = ui.clone();
        complete.on_close_window(move || close_complete(&ui));
    }
    {
        let ui = ui.clone();
        complete.on_drag_out(move || {
            // the finished file pulled out of the window: Windows takes it from here
            let Some(v) = ui.complete_id.get().and_then(|i| ui.ctx.mgr.get(i)) else { return };
            let Some(d) = ui.complete.upgrade() else { return };
            if !v.save_path.is_file() {
                return;
            }
            winfx::drag_file_out(d.window(), &v.save_path);
            // the mouse was let go outside the window: the icon must know too
            d.window().dispatch_event(slint::platform::WindowEvent::PointerReleased {
                position: slint::LogicalPosition::new(0.0, 0.0),
                button: slint::platform::PointerEventButton::Left,
            });
            d.window().dispatch_event(slint::platform::WindowEvent::PointerExited);
            // moved away (dropped in a folder of the same drive): refresh the list
            // and close this dialog so Open / Open folder don't point to a gone path
            if !v.save_path.exists() {
                refresh(&ui);
                close_complete(&ui);
            }
        });
    }
}

/// A playlist (or files added together) all done: one window for all.
pub(crate) fn show_group_complete(ui: &Ui, group: u64, all: usize, done: usize, failed: usize) {
    let Some(d) = ui.complete.upgrade() else { return };
    let views: Vec<DownloadView> = ui.ctx.mgr.snapshot().into_iter().filter(|v| v.group == Some(group)).collect();
    let Some(first) = views.iter().find(|v| v.status == Status::Completed).or(views.first()).cloned() else { return };
    // the folder they went to (the one most of them share)
    let folder = first.save_path.parent().map(Path::to_path_buf).unwrap_or_default();
    let bytes: u64 = views.iter().filter(|v| v.status == Status::Completed).filter_map(|v| v.total_size).sum();
    ui.complete_id.set(None);
    *ui.complete_folder.borrow_mut() = Some(folder.clone());
    let title = first.description.clone().filter(|t| !t.trim().is_empty()).unwrap_or_else(|| tf("{} files", &[&all]));
    d.set_name(title.into());
    d.set_url(if failed > 0 { tf("{} finished, {} could not be downloaded", &[&done, &failed]) } else { tf("All {} finished", &[&done]) }.into());
    d.set_size(fmt_size(bytes).into());
    d.set_path(folder.display().to_string().into());
    d.set_kind(kind_for(&first.file_name).into());
    d.set_ext(SharedString::new());
    d.set_dont_show(false);
    open_window!(d);
}

pub(crate) fn show_complete(ui: &Ui, id: u64) {
    if let (Some(v), Some(d)) = (ui.ctx.mgr.get(id), ui.complete.upgrade()) {
        *ui.complete_folder.borrow_mut() = None;
        ui.complete_id.set(Some(id));
        d.set_name(v.file_name.clone().into());
        d.set_url(v.url.clone().into());
        d.set_size(v.total_size.map(fmt_size).unwrap_or_default().into());
        d.set_path(v.save_path.display().to_string().into());
        d.set_kind(kind_for(&v.file_name).into());
        d.set_ext(filename::extension(&v.file_name).to_uppercase().into());
        d.set_dont_show(false);
        open_window!(d);
    }
}


/// "A file of this name is in the folder": what the user chose in the
/// window ("Download File Info" shows the choice in itself: a message box
/// over it, opened from its button, left it not answering on some computers).
#[derive(Clone, Copy, PartialEq)]
enum FileThere {
    Replace,
    Number,
}


pub(crate) fn open_batch(ui: &Ui, text: String) {
    let Some(d) = ui.batch.upgrade() else { return };
    let s = ui.ctx.mgr.settings();
    d.set_queue_names(queue_names(&s));
    let current = ui.ctx.main.upgrade().map(|m| m.get_current_queue() as u64).unwrap_or(MAIN_QUEUE);
    d.set_queue_index(s.queues.iter().position(|q| q.id == current).unwrap_or(0) as i32);
    d.set_links(extract_links(&text).join("\n").into());
    d.set_mode(0);
    d.set_folder(SharedString::new());
    d.set_start_now(true);
    d.set_message(SharedString::new());
    d.set_preview(SharedString::new());
    open_window!(d);
}

fn close_complete(ui: &Ui) {
    if let Some(d) = ui.complete.upgrade() {
        if d.get_dont_show() {
            let mut s = ui.ctx.mgr.settings();
            s.show_complete_dialog = false;
            let _ = ui.ctx.mgr.set_settings(s);
        }
        let _ = d.hide();
    }
}

/// Fill "Download File Info" with a name: category, Save As, icon.
fn show_name_in_dialog(ctx: &Ctx, d: &AddDialog, name: &str, url: &str) -> String {
    let s = ctx.mgr.settings();
    let cat = s.category_of(name, url);
    let path = s.dir_for(&cat).join(name).display().to_string();
    d.set_save_as(path.clone().into());
    let cats = ctx.add_state.lock_ok().categories.clone();
    d.set_category_index(cats.iter().position(|c| *c == cat).unwrap_or(0) as i32);
    d.set_category_name(t(&cat).into());
    // a category with a remembered folder: the box stays ticked (shows it is
    // remembered; untick it to forget)
    d.set_remember_path(s.category_dirs.contains_key(&cat));
    d.set_kind(kind_for(name).into());
    d.set_ext(filename::extension(name).to_uppercase().into());
    path
}

pub(crate) fn open_add_dialog(ctx: &Ctx, url: String, headers: RequestHeaders, name_hint: Option<String>, extra: VideoExtra) {
    // a magnet link: the torrent window
    if swiftget_engine::torrent::is_magnet(&url) {
        torrent_ui::open_source(&url);
        return;
    }
    let Some(d) = ctx.add.upgrade() else { return };
    let s = ctx.mgr.settings();
    if d.window().is_visible() {
        let mut st = ctx.add_state.lock_ok();
        // the same link again (a page can send it twice): nothing new to show;
        // another link waits until this one is started or cancelled
        if !url.is_empty() && st.origin_url != url && !st.waiting.iter().any(|p| p.url == url) {
            st.waiting.push_back(PendingOpen { url, headers, name_hint, extra });
        }
        drop(st);
        to_front!(d);
        return;
    }
    // nothing may be left over from an earlier window
    cancel_early(ctx);
    // General first, like the classic list
    let mut cats = vec!["General".to_string()];
    cats.extend(s.categories.iter().map(|c| c.name.clone()));
    let names: Vec<SharedString> = cats.iter().map(|c| t(c).into()).collect();
    d.set_category_names(ModelRc::new(VecModel::from(names)));
    ctx.add_state.lock_ok().categories = cats;
    let name = name_hint
        .clone()
        .filter(|n| !n.trim().is_empty())
        .map(|n| filename::sanitize(&n))
        .or_else(|| filename::from_url(&url).map(|n| filename::sanitize(&n)))
        .unwrap_or_else(|| "download".into());
    let path = show_name_in_dialog(ctx, &d, &name, &url);
    let login = headers.auth.clone().or_else(|| s.login_for(&url));
    {
        let mut st = ctx.add_state.lock_ok();
        st.headers = headers;
        st.extra = extra;
        st.origin_url = url.clone();
        st.probe = None;
        st.probe_url.clear();
        // a name from the browser is final; one guessed from the URL is not
        st.auto_path = if name_hint.is_some() { String::new() } else { path };
        st.probe_seq += 1;
    }
    d.set_url(url.clone().into());
    d.set_description(SharedString::new());
    d.set_checksum(SharedString::new());
    d.set_size_text(SharedString::new());
    d.set_connections(s.connections() as i32);
    d.set_queue_names(queue_names(&s));
    d.set_queue_index(0);
    d.set_use_login(login.is_some());
    d.set_user(login.as_ref().map(|l| l.0.clone()).unwrap_or_default().into());
    d.set_password(login.map(|l| l.1).unwrap_or_default().into());
    let has_live_existing = !url.is_empty()
        && ctx
            .mgr
            .find_url(&url)
            .and_then(|id| ctx.mgr.get(id))
            .is_some_and(|v| v.status != Status::Completed || v.save_path.exists());
    d.set_warning(
        if has_live_existing {
            t("This address is already in the download list.")
        } else {
            String::new()
        }
        .into(),
    );
    d.set_info(t("Paste a link and press Check").into());
    d.set_taken_name(SharedString::new());
    d.set_can_use_browser(false);
    d.set_info_error(false);
    d.set_probing(false);
    open_window!(d);
    // it already downloads while the window is open
    if !url.is_empty() && s.start_while_info && ctx.mgr.find_url(&url).is_none() {
        let path = PathBuf::from(d.get_save_as().as_str());
        let st = ctx.add_state.lock_ok();
        let req = NewDownload {
            url: url.clone(),
            file_name: path.file_name().map(|n| n.to_string_lossy().into_owned()),
            save_dir: path.parent().map(Path::to_path_buf),
            headers: st.headers.clone(),
            audio_url: st.extra.audio_url.clone(),
            source_page: st.extra.source_page.clone(),
            source_key: st.extra.source_key.clone(),
            subs: st.extra.subs.clone(),
            chapters: st.extra.chapters.clone(),
            early: true,
            start: true,
            ..Default::default()
        };
        drop(st);
        let id = ctx.mgr.add(req);
        ctx.add_state.lock_ok().early_id = Some(id);
    }
    if !url.is_empty() {
        start_probe(ctx, url);
    }
}

/// "Cancel" in Download File Info: the download that started meanwhile goes
/// away completely, with its temporary files and the file itself.
pub(crate) fn cancel_early(ctx: &Ctx) {
    if let Some(id) = ctx.add_state.lock_ok().early_id.take() {
        ctx.mgr.discard(id);
    }
}

/// The window is free again: show the next link that came in meanwhile.
fn open_next(ctx: &Ctx) {
    let next = ctx.add_state.lock_ok().waiting.pop_front();
    if let Some(p) = next {
        let ctx = ctx.clone();
        Timer::single_shot(Duration::from_millis(300), move || {
            open_add_dialog(&ctx, p.url, p.headers, p.name_hint, p.extra);
        });
    }
}

/// The window was closed without downloading: the server's answer kept for
/// the download is let go (its connection is not held any longer).
fn forget_look(ctx: &Ctx) {
    let url = ctx.add_state.lock_ok().origin_url.clone();
    if !url.is_empty() {
        swiftget_engine::http::drop_kept(&url);
    }
}

/// The download started in the background for the open window, if any.
pub(crate) fn early_download(ctx: &Ctx) -> Option<u64> {
    ctx.add_state.lock_ok().early_id
}

/// Ask the server about the file in the background, then show the result.
fn start_probe(ctx: &Ctx, url: String) {
    let Some(d) = ctx.add.upgrade() else { return };
    let (seq, mut headers, audio_url) = {
        let mut st = ctx.add_state.lock_ok();
        st.probe_seq += 1;
        st.probe = None;
        let audio = st.extra.audio_url.clone().filter(|_| st.origin_url == url);
        (st.probe_seq, st.headers.clone(), audio)
    };
    if d.get_use_login() && !d.get_user().trim().is_empty() {
        headers.auth = Some((d.get_user().trim().to_string(), d.get_password().to_string()));
    }
    d.set_probing(true);
    d.set_info_error(false);
    let ctx2 = ctx.clone();
    ctx.rt.spawn(async move {
        // picture and sound come apart: both sizes, so the window shows the
        // whole size (as the browser add-in does)
        let (result, audio_size) = match &audio_url {
            Some(a) => {
                let (v, s) = tokio::join!(ctx2.mgr.probe(&url, &headers), ctx2.mgr.probe(a, &headers));
                (v, s.ok().and_then(|p| p.total_size))
            }
            None => (ctx2.mgr.probe(&url, &headers).await, None),
        };
        let _ = slint::invoke_from_event_loop(move || {
            let Some(d) = ctx2.add.upgrade() else { return };
            let mut st = ctx2.add_state.lock_ok();
            if st.probe_seq != seq {
                return; // the window was reused for something else meanwhile
            }
            d.set_probing(false);
            match result {
                Ok(p) => {
                    if d.get_save_as().as_str() == st.auto_path && !st.auto_path.is_empty() {
                        drop(st);
                        let path = show_name_in_dialog(&ctx2, &d, &p.file_name, &url);
                        st = ctx2.add_state.lock_ok();
                        st.auto_path = path;
                    }
                    let has_audio = st.extra.audio_url.is_some() && st.origin_url == url;
                    let size = p.total_size.map(fmt_size).unwrap_or_else(|| t("Unknown size"));
                    let size_text = match (has_audio, p.total_size, audio_size) {
                        (true, Some(v), Some(a)) => {
                            format!("{}\n{}\n{}", fmt_size(v + a), tf("picture {}", &[&fmt_size(v)]), tf("sound {}", &[&fmt_size(a)]))
                        }
                        (true, _, _) => format!("{size}\n{}", t("+ audio")),
                        _ => size,
                    };
                    d.set_size_text(size_text.into());
                    let kind = match (p.kind, p.resumable) {
                        _ if has_audio => "Video + audio, joined after download",
                        (DownloadKind::Hls, _) => "Video stream (HLS)",
                        (_, true) => "Resume supported",
                        (_, false) => "No resume support",
                    };
                    d.set_can_use_browser(false);
                    d.set_info(format!("{}  ·  {}", t(kind), p.content_type.clone().unwrap_or_default()).into());
                    d.set_info_error(false);
                    if p.is_web_page() {
                        d.set_warning(
                            t("This address opens a web page, not a file. The link may have expired or need a login.")
                                .into(),
                        );
                    }
                    st.probe_url = url;
                    st.probe = Some(p);
                }
                Err(e) => {
                    let text = format!("{e:#}");
                    // refused (often a site that only serves its own browser
                    // session): the browser can still take it
                    d.set_can_use_browser(["HTTP 403", "HTTP 406", "HTTP 429"].iter().any(|c| text.contains(c)));
                    d.set_info(text.into());
                    d.set_info_error(true);
                }
            }
        });
    });
}

/// Add the download from the "Download File Info" window. `there`: what
/// to do with a file of the same name in the folder (asked in the window
/// first, when there is one).
fn confirm_add(ui: &Ui, start: bool, there: Option<FileThere>) {
    let ctx = &ui.ctx;
    let Some(d) = ctx.add.upgrade() else { return };
    let url = d.get_url().trim().to_string();
    if !is_download_address(&url) || url::Url::parse(&url).is_err() {
        d.set_info(t("Please enter a valid http://, https:// or ftp:// address").into());
        d.set_info_error(true);
        return;
    }
    // the checksum the file must have: one that is none is said at once
    let checksum_text = d.get_checksum().trim().to_string();
    let checksum = swiftget_engine::checksum::Expected::parse(&checksum_text).map(|e| e.text());
    if !checksum_text.is_empty() && checksum.is_none() {
        d.set_info(t("This is not a checksum: paste its MD5, SHA-1, SHA-256, SHA-384 or SHA-512 value").into());
        d.set_info_error(true);
        return;
    }
    let save_as = PathBuf::from(d.get_save_as().trim());
    // the name as the program suggested it (its extension is the real one)
    let suggested = {
        let st = ctx.add_state.lock_ok();
        let early = st.early_id.and_then(|id| ctx.mgr.get(id)).map(|v| v.file_name);
        let auto = Path::new(&st.auto_path).file_name().map(|n| n.to_string_lossy().into_owned());
        early.or(auto).or_else(|| st.probe.as_ref().map(|p| p.file_name.clone())).unwrap_or_default()
    };
    let name = save_as
        .file_name()
        .and_then(|n| clean_typed_name(&n.to_string_lossy(), &suggested));
    let dir = save_as.parent().map(Path::to_path_buf).filter(|p| !p.as_os_str().is_empty());
    // a file of that name is in the folder already: the user says what to do
    // (before, a number was put to the name without a word). The file the
    // download that started with the window made itself is no other file:
    // asked about it, "Replace" deleted the download's own file.
    let own_early = {
        let st = ctx.add_state.lock_ok();
        st.early_id.and_then(|id| ctx.mgr.get(id)).map(|v| v.save_path)
    };
    let mut replace = false;
    let name = match (&dir, name) {
        (Some(dir), Some(n)) if dir.join(&n).is_file() && own_early.as_deref() != Some(dir.join(&n).as_path()) => match there {
            None => {
                d.set_taken_start(start);
                d.set_taken_name(n.into());
                return;
            }
            Some(FileThere::Replace) => {
                // the old file stays until the new one is complete
                replace = true;
                Some(n)
            }
            Some(FileThere::Number) => {
                let numbered = filename::unique_name(dir, &n);
                d.set_save_as(dir.join(&numbered).display().to_string().into());
                Some(numbered)
            }
        },
        (_, n) => n,
    };
    d.set_taken_name(SharedString::new());
    let key = ctx
        .add_state
        .lock()
        .unwrap()
        .categories
        .get(d.get_category_index().max(0) as usize)
        .cloned()
        .unwrap_or_else(|| "General".into());
    {
        // ticked: this folder is the category's from now on; unticked where
        // one was remembered: forgotten (the usual folder again)
        let mut s = ctx.mgr.settings();
        let changed = match (&dir, d.get_remember_path()) {
            (Some(dir), true) => s.category_dirs.insert(key.clone(), dir.clone()).as_ref() != Some(dir),
            (_, false) => s.category_dirs.remove(&key).is_some(),
            _ => false,
        };
        if changed {
            let _ = ctx.mgr.set_settings(s);
        }
    }
    let settings = ctx.mgr.settings();
    let req = {
        let mut st = ctx.add_state.lock_ok();
        st.probe_seq += 1;
        let probe = if st.probe_url == url { st.probe.clone() } else { None };
        // the video extras belong to the original link only
        let extra = if st.origin_url == url { st.extra.clone() } else { VideoExtra::default() };
        // "Download Later" puts it in the chosen queue
        let queue = if start {
            None
        } else {
            settings.queues.get(d.get_queue_index().max(0) as usize).map(|q| q.id)
        };
        let description = d.get_description().trim().to_string();
        let mut headers = st.headers.clone();
        headers.auth = (d.get_use_login() && !d.get_user().trim().is_empty())
            .then(|| (d.get_user().trim().to_string(), d.get_password().to_string()));
        NewDownload {
            url: url.clone(),
            file_name: name,
            save_dir: dir,
            headers,
            connections: Some(d.get_connections().max(1) as u32),
            probe,
            audio_url: extra.audio_url,
            source_page: extra.source_page,
            source_key: extra.source_key,
            subs: extra.subs,
            chapters: extra.chapters,
            queue,
            description: (!description.is_empty()).then_some(description),
            pick_quality: None,
            group: None,
            early: false,
            start,
            torrent_select: None,
            clip: None,
            checksum: checksum.clone(),
            replace,
        }
    };
    let _ = d.hide();
    open_next(ctx);
    let early = ctx.add_state.lock_ok().early_id.take();
    if let Some(id) = early {
        if ctx.mgr.get(id).map(|v| v.url == url || v.parent_page.as_deref() == Some(url.as_str())).unwrap_or(false)
            || ctx.add_state.lock_ok().origin_url == url
        {
            let dir = req.save_dir.clone().unwrap_or_else(|| settings.dir_for("General"));
            let name = req.file_name.clone().unwrap_or_default();
            ctx.mgr.set_replace(id, req.replace);
            if let Err(e) = ctx.mgr.retarget(id, &dir, &name, req.description.clone(), req.headers.auth.clone()) {
                message(&tf("Could not change where it is saved: {}", &[&format!("{e:#}")]));
            }
            if checksum.is_some() {
                ctx.mgr.set_checksum(id, checksum.clone());
            }
            if start {
                if ctx.mgr.get(id).map(|v| v.status == Status::Failed || v.status == Status::Paused).unwrap_or(false) {
                    ctx.mgr.start(id);
                }
                // finished while the window was open: "Download complete"
                // now; still running: its progress window
                if ctx.mgr.get(id).map(|v| v.status == Status::Completed).unwrap_or(false) {
                    if settings.sounds_on {
                        sound::play(&settings.sound_complete);
                    }
                    if settings.show_complete_dialog {
                        show_complete(ui, id);
                    }
                } else {
                    show_progress_for_start(ui, id);
                }
            } else {
                // Download Later: stop it and put it in the queue
                ctx.mgr.pause(id);
                if let Some(q) = req.queue {
                    ctx.mgr.set_queue(id, Some(q));
                }
            }
            refresh(ui);
            return;
        }
        ctx.mgr.remove(id, false);
    }
    match ctx.mgr.find_url(&url) {
        Some(existing) => {
            let resolution = match ctx.mgr.get(existing) {
                Some(v) => decide_duplicate(v.status, v.save_path.exists(), settings.duplicate_action),
                None => DuplicateResolution::RedownloadStale,
            };
            match resolution {
                DuplicateResolution::RedownloadStale => {
                    ctx.mgr.remove(existing, false);
                    finish_add(ui, req);
                }
                DuplicateResolution::AskUser => {
                    extra::ask_duplicate(ui, PendingAdd { req, existing });
                }
                DuplicateResolution::ApplyAction(choice) => {
                    apply_duplicate(ui, PendingAdd { req, existing }, choice);
                }
            }
        }
        None => {
            finish_add(ui, req);
        }
    }
}

/// How to handle adding a URL that already exists in the download list (#85).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DuplicateResolution {
    /// Existing completed entry's file is missing from disk: drop the stale
    /// record and re-download cleanly under the original name.
    RedownloadStale,
    /// Prompt the user with DuplicateDialog.
    AskUser,
    /// Apply the configured duplicate action (1 = numbered, 2 = replace, 3 = show/resume).
    ApplyAction(u32),
}

pub(crate) fn decide_duplicate(existing_status: Status, file_exists_on_disk: bool, duplicate_action: u32) -> DuplicateResolution {
    if existing_status == Status::Completed && !file_exists_on_disk {
        return DuplicateResolution::RedownloadStale;
    }
    if duplicate_action == 0 {
        DuplicateResolution::AskUser
    } else {
        DuplicateResolution::ApplyAction(duplicate_action)
    }
}

/// A name typed without its extension ("My video") gets the one of the
/// file (".mp4"), so Windows knows how to open it.
pub(crate) fn with_extension_of(name: &str, suggested: &str) -> String {
    let name = name.trim();
    let ext = Path::new(suggested).extension().map(|e| e.to_string_lossy().into_owned()).unwrap_or_default();
    let has_ext = Path::new(name)
        .extension()
        .map(|e| !e.is_empty() && e.len() <= 5 && e.to_string_lossy().chars().all(|c| c.is_ascii_alphanumeric()))
        .unwrap_or(false);
    if has_ext || ext.is_empty() || name.is_empty() {
        name.to_string()
    } else {
        format!("{name}.{ext}")
    }
}

/// Really add it; open its progress window when it starts.
pub(crate) fn finish_add(ui: &Ui, req: NewDownload) -> u64 {
    let start = req.start;
    let id = ui.ctx.mgr.add(req);
    if start {
        show_progress_for_start(ui, id);
    }
    refresh(ui);
    id
}

/// What to do with a link that is already in the list: 1 add numbered,
/// 2 replace the old one, 3 show / resume the old one.
pub(crate) fn apply_duplicate(ui: &Ui, p: PendingAdd, choice: u32) {
    match choice {
        2 => {
            ui.ctx.mgr.remove(p.existing, true);
            // the old file goes away a moment later; wait for it
            let ui2 = ui.clone();
            Timer::single_shot(Duration::from_millis(1500), move || {
                finish_add(&ui2, p.req);
            });
        }
        3 => match ui.ctx.mgr.get(p.existing) {
            Some(v) if v.status == Status::Completed && v.save_path.exists() => show_complete(ui, v.id),
            Some(v) if v.status == Status::Completed => {
                // Completed file was deleted from disk (#85): drop stale record and re-download.
                ui.ctx.mgr.remove(v.id, false);
                finish_add(ui, p.req);
            }
            Some(v) => {
                ui.ctx.mgr.start(v.id);
                open_progress(ui, v.id);
            }
            None => {
                finish_add(ui, p.req);
            }
        },
        _ => {
            finish_add(ui, p.req);
        }
    }
}

/// Progress window for a download that was just started (Options > Downloads).
pub(crate) fn show_progress_for_start(ui: &Ui, id: u64) {
    match ui.ctx.mgr.settings().progress_mode {
        0 => open_progress(ui, id),
        1 => {
            open_progress(ui, id);
            if let Some((d, _)) = ui.progress.borrow().get(&id) {
                d.window().set_minimized(true);
            }
        }
        _ => {}
    }
}

/// Strip characters disallowed in Windows file names while editing, keeping
/// spaces, dots, and Unicode characters intact.
pub(crate) fn strip_forbidden_filename_chars(name: &str) -> String {
    name.chars()
        .filter(|&c| !matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') && (c as u32) >= 32)
        .collect()
}

/// Clean a user-typed file name before queuing: remove forbidden characters,
/// preserve the suggested extension if none was typed, and apply Windows
/// filename sanitization (`CON`/`NUL`, trailing dots, max length).
pub(crate) fn clean_typed_name(typed: &str, suggested: &str) -> Option<String> {
    let stripped = strip_forbidden_filename_chars(typed);
    let trimmed = stripped.trim().trim_end_matches('.');
    if trimmed.is_empty() {
        return None;
    }
    let with_ext = with_extension_of(trimmed, suggested);
    Some(filename::sanitize(&with_ext))
}

#[cfg(test)]
mod tests {
    use super::expand_pattern;
    #[test]
    fn batch_patterns() {
        let l = expand_pattern("https://example.com/img*.jpg", false, "8", "10", 2).unwrap();
        assert_eq!(l, vec!["https://example.com/img08.jpg", "https://example.com/img09.jpg", "https://example.com/img10.jpg"]);
        let l = expand_pattern("https://example.com/*.pdf", true, "a", "c", 1).unwrap();
        assert_eq!(l.len(), 3);
        assert!(expand_pattern("https://example.com/x.pdf", false, "1", "2", 1).is_err());
    }
}

#[cfg(test)]
mod name_tests {
    use super::{clean_typed_name, strip_forbidden_filename_chars, with_extension_of};
    #[test]
    fn typed_names_keep_the_extension() {
        assert_eq!(with_extension_of("My video", "Title [1080p].mp4"), "My video.mp4");
        assert_eq!(with_extension_of("My video.mkv", "Title.mp4"), "My video.mkv");
        assert_eq!(with_extension_of("Ep. 12 final", "a.rar"), "Ep. 12 final.rar");
        assert_eq!(with_extension_of("setup", ""), "setup");
        assert_eq!(with_extension_of("v1.2", "x.zip"), "v1.2");
    }

    #[test]
    fn forbidden_filename_chars_are_stripped() {
        assert_eq!(strip_forbidden_filename_chars("a<b>c:d\"e/f\\g|h?i*j\x07"), "abcdefghij");
        assert_eq!(strip_forbidden_filename_chars("الحلقة: الأولى?.mp4"), "الحلقة الأولى.mp4");
        assert_eq!(clean_typed_name("My: Video?* <HD>", "orig.mp4").as_deref(), Some("My Video HD.mp4"));
        assert_eq!(clean_typed_name("Episode: 12|Part*2.mkv", "orig.mp4").as_deref(), Some("Episode 12Part2.mkv"));
        assert_eq!(clean_typed_name("CON", "").as_deref(), Some("_CON"));
        assert_eq!(clean_typed_name(":::   ...", "orig.mp4"), None);
    }

    #[test]
    fn stale_completed_duplicate_redownloads_cleanly() {
        use super::{decide_duplicate, DuplicateResolution};
        use swiftget_engine::Status;
        // Completed entry whose file was deleted from disk (#85) always re-downloads cleanly
        assert_eq!(decide_duplicate(Status::Completed, false, 0), DuplicateResolution::RedownloadStale);
        assert_eq!(decide_duplicate(Status::Completed, false, 1), DuplicateResolution::RedownloadStale);
        assert_eq!(decide_duplicate(Status::Completed, false, 3), DuplicateResolution::RedownloadStale);
        // Completed entry whose file still exists follows configured duplicate action
        assert_eq!(decide_duplicate(Status::Completed, true, 0), DuplicateResolution::AskUser);
        assert_eq!(decide_duplicate(Status::Completed, true, 3), DuplicateResolution::ApplyAction(3));
        // Paused / failed / downloading entries (no final file on disk yet) still prompt or apply action
        assert_eq!(decide_duplicate(Status::Paused, false, 0), DuplicateResolution::AskUser);
        assert_eq!(decide_duplicate(Status::Downloading, false, 3), DuplicateResolution::ApplyAction(3));
        assert_eq!(decide_duplicate(Status::Failed, false, 2), DuplicateResolution::ApplyAction(2));
    }
}
