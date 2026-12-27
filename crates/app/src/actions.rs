//! Download row context menu, actions, confirmation dialogs, reveal, and playback.

use crate::add_dialog::{show_progress_for_start, with_extension_of};
use crate::i18n::{t, tf};
use crate::main_window::targets;
use crate::progress_view::refresh;
use crate::ui_helpers::{ask, kind_for, message, set_theme_of, state_of, Look};
use crate::{
    clipui, extra, i18n, open_window, preview, torrent_ui, winfx, winmenu, ConfirmDialog, Ctx,
    Theme, Ui,
};
use slint::{ComponentHandle, Model, Timer};
use std::cell::RefCell;
use std::path::Path;
use std::rc::Rc;
use std::time::Duration;
use swiftget_engine::{DownloadKind, DownloadView, Status};

/// The right-click menu of a download, as a Windows menu: the same lines as
/// the program's own one, those that can't be used now greyed out.
pub(crate) fn row_menu(ui: &Ui, id: i32) {
    use winmenu::Item;
    let Some(main) = ui.ctx.main.upgrade() else { return };
    let Some(v) = ui.ctx.mgr.get(id as u64) else { return };
    let n = targets(ui, id as u64).len();
    let state = state_of(v.status);
    let done = state == 3;
    let media = matches!(kind_for(&v.file_name), "video" | "audio");
    const ACTIONS: [&str; 14] =
        ["", "openwith", "preview", "clip", "folder", "resume", "stop", "restart", "refresh", "move", "copy", "sha256", "properties", "delete"];
    let mut items = Vec::new();
    if n > 1 {
        items.push(Item::new(900, tf("{} downloads selected", &[&n]), false));
    }
    items.push(Item { bold: true, ..Item::new(100, if done { t("Open") } else { t("Show download progress") }, true) });
    items.push(Item::new(1, t("Open with…"), done));
    if !done && media {
        items.push(Item::new(2, t("Play while downloading"), true));
    }
    if media && n <= 1 {
        items.push(Item::new(3, t("Download a part of it…"), true));
    }
    items.push(Item::new(4, t("Open folder"), true));
    items.push(Item::separator());
    items.push(Item::new(5, t("Resume download"), state == 2 || state == 4 || n > 1));
    items.push(Item::new(6, t("Stop download"), state == 0 || state == 1 || n > 1));
    items.push(Item::new(7, t("Redownload"), true));
    items.push(Item::new(8, t("Refresh download address…"), !done));
    items.push(Item::new(9, t("Move / Rename…"), true));
    items.push(Item::separator());
    let mut queues: Vec<Item> = (0..ui.queues.row_count())
        .filter_map(|i| ui.queues.row_data(i))
        .map(|q| Item { checked: v.queue == Some(q.id as u64), ..Item::new(1000 + q.id.max(0) as u32, q.name.to_string(), true) })
        .collect();
    queues.push(Item::separator());
    queues.push(Item::new(999, t("Delete from queue"), v.queue.is_some()));
    items.push(Item { sub: queues, ..Item::new(0, t("Move to queue"), true) });
    items.push(Item::separator());
    items.push(Item::new(10, t("Copy address"), true));
    items.push(Item::new(11, t("Check file (SHA-256)"), done));
    items.push(Item::new(12, t("Properties"), true));
    items.push(Item::separator());
    items.push(Item::new(13, t("Remove"), true));
    items.push(Item::separator());
    items.push(Item::new(901, t("Select all"), true));
    let dark = main.global::<Theme>().get_dark();
    let picked = winmenu::popup(main.window(), &items, dark, i18n::is_rtl());
    // A click that closed the menu may reach the list a moment later without
    // its release: the list would think the button is held. Once Windows says
    // it is not, the list lets go of it.
    for wait in [150, 450] {
        let weak = ui.ctx.main.clone();
        slint::Timer::single_shot(Duration::from_millis(wait), move || {
            if let Some(m) = weak.upgrade() {
                if !winfx::left_button_down() {
                    let _ = m.window().dispatch_event_with_result(slint::platform::WindowEvent::PointerExited);
                }
            }
        });
    }
    let Some(picked) = picked else { return };
    match picked {
        100 => main.invoke_row_activated(id),
        901 => main.invoke_select_all(),
        999 => main.invoke_row_to_queue(id, -1),
        q if q >= 1000 => main.invoke_row_to_queue(id, (q - 1000) as i32),
        a if (a as usize) < ACTIONS.len() && a > 0 => main.invoke_row_action(id, ACTIONS[a as usize].into()),
        _ => {}
    }
}

pub(crate) fn row_action(ui: &Ui, id: u64, action: &str) {
    let Some(v) = ui.ctx.mgr.get(id) else { return };
    match action {
        "open" => {
            open_download(&v.save_path);
        }
        "folder" => reveal_in_folder(&v),
        "openwith" => open_with(&v.save_path),
        "preview" => play_while_downloading(ui, id),
        // the page of the video (its links expire), else its address
        "clip" => clipui::open(ui, Some(v.parent_page.clone().filter(|p| p.starts_with("http")).unwrap_or_else(|| v.url.clone()))),
        "resume" => {
            ui.ctx.mgr.start(id);
            show_progress_for_start(ui, id);
        }
        "stop" => ui.ctx.mgr.pause(id),
        "restart" => {
            if ask(&tf("Download “{}” again from the beginning?", &[&v.file_name])) {
                ui.ctx.mgr.restart(id);
            }
        }
        "refresh" => extra::open_refresh(ui, id),
        "copy" => {
            if let Ok(mut c) = arboard::Clipboard::new() {
                let _ = c.set_text(v.url.clone());
            }
        }
        "move" => {
            if v.status == Status::Completed {
                let mut dlg = crate::winfx::file_box().set_file_name(&v.file_name);
                if let Some(dir) = v.save_path.parent() {
                    dlg = dlg.set_directory(dir);
                }
                if let Some(to) = dlg.save_file() {
                    let to = {
                        let n = to.file_name().map(|n| with_extension_of(&n.to_string_lossy(), &v.file_name)).unwrap_or_default();
                        to.with_file_name(n)
                    };
                    // on its own thread: a move to another disk is a copy
                    let mgr = ui.ctx.mgr.clone();
                    std::thread::spawn(move || {
                        // the save window asked already before a file was replaced
                        if let Err(e) = mgr.move_file(id, &to, true) {
                            let text = tf("Could not move the file:\n\n{}", &[&format!("{e:#}")]);
                            let _ = slint::invoke_from_event_loop(move || message(&text));
                        }
                    });
                }
            } else {
                extra::open_properties(ui, id);
            }
        }
        "sha256" => {
            let path = v.save_path.clone();
            let name = v.file_name.clone();
            std::thread::spawn(move || {
                let text = match sha256_of(&path) {
                    Ok(hash) => {
                        let shown = tf("SHA-256 of {}:\n\n{}\n\n(copied to the clipboard)", &[&name, &hash]);
                        if let Ok(mut c) = arboard::Clipboard::new() {
                            let _ = c.set_text(hash);
                        }
                        shown
                    }
                    Err(e) => tf("Could not read the file: {}", &[&e]),
                };
                let _ = slint::invoke_from_event_loop(move || message(&text));
            });
        }
        "properties" => extra::open_properties(ui, id),
        "delete" => delete_download(&ui.ctx, id),
        _ => {}
    }
}

fn sha256_of(path: &Path) -> std::io::Result<String> {
    use sha2::{Digest, Sha256};
    use std::io::Read;
    let mut f = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

/// "Open with…": Windows' own list of programs for the file. On a thread
/// of its own: the windows never wait for it.
pub(crate) fn open_with(path: &Path) {
    let path = path.to_path_buf();
    #[cfg(windows)]
    std::thread::spawn(move || {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::UI::Shell::{SHOpenWithDialog, OAIF_ALLOW_REGISTRATION, OAIF_EXEC, OPENASINFO};
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
        let info = OPENASINFO {
            pcszFile: wide.as_ptr(),
            pcszClass: std::ptr::null(),
            oaifInFlags: OAIF_ALLOW_REGISTRATION | OAIF_EXEC,
        };
        // SAFETY: `wide` is a NUL-terminated path that outlives the call
        let hr = unsafe { SHOpenWithDialog(std::ptr::null_mut(), &info) };
        if hr < 0 {
            // an older Windows: the classic way
            let _ = std::process::Command::new(swiftget_engine::system::windows_tool("rundll32.exe"))
                .arg("shell32.dll,OpenAs_RunDLL")
                .arg(&path)
                .spawn();
        }
    });
    #[cfg(not(windows))]
    {
        let _ = open::that_detached(path);
    }
}

/// Delete one download, or several with one question.
pub(crate) fn delete_downloads(ui: &Ui, ids: Vec<u64>) {
    match ids.len() {
        0 => {}
        1 => delete_download(&ui.ctx, ids[0]),
        n => {
            let ui2 = ui.clone();
            let text = tf("Remove these {} downloads from the download list?", &[&n]);
            ask_remove(&ui.ctx, &t("Delete downloads"), &text, move |delete_files| {
                if delete_files {
                    for id in &ids {
                        ui2.ctx.mgr.remove(*id, true);
                    }
                } else {
                    // the list only (parts of unfinished downloads are cleaned up)
                    ui2.ctx.mgr.remove_many(&ids);
                }
                ui2.sel.borrow_mut().ids.clear();
                if let Some(w) = ui2.ctx.main.upgrade() {
                    w.set_selected_id(-1);
                }
                refresh(&ui2);
            });
        }
    }
}

fn delete_download(ctx: &Ctx, id: u64) {
    let Some(v) = ctx.mgr.get(id) else { return };
    let text = if v.status == Status::Completed {
        tf("Remove “{}” from the download list?", &[&v.file_name])
    } else {
        tf("Delete the unfinished download “{}”?\nThe partly downloaded data will be removed.", &[&v.file_name])
    };
    let ctx2 = ctx.clone();
    ask_remove(ctx, &t("Delete download"), &text, move |delete_files| {
        // its progress window goes away with it
        ctx2.mgr.remove(id, delete_files);
        if let Some(w) = ctx2.main.upgrade() {
            if w.get_selected_id() == id as i32 {
                w.set_selected_id(-1);
            }
        }
    });
}

/// Removing downloads from the list: the question (with "delete the files
/// from the disk too" and "don't show this again"), or straight away when
/// the user said not to ask. `remove` gets whether files go too.
fn ask_remove(ctx: &Ctx, title: &str, text: &str, remove: impl FnOnce(bool) + 'static) {
    let s = ctx.mgr.settings();
    if !s.ask_before_remove {
        // without the question only the list entries go: files are never
        // deleted from the disk without the user seeing it right then
        remove(false);
        return;
    }
    let mgr = ctx.mgr.clone();
    confirm_with(ctx, title, text, Some(s.remove_deletes_files), move |delete_files, dont_ask| {
        let mut s = mgr.settings();
        if s.remove_deletes_files != delete_files || s.ask_before_remove == dont_ask {
            s.remove_deletes_files = delete_files;
            s.ask_before_remove = !dont_ask;
            let _ = mgr.set_settings(s);
        }
        remove(delete_files);
    });
}

thread_local! {
    // the question windows that are open now
    static CONFIRMS: RefCell<Vec<ConfirmDialog>> = const { RefCell::new(Vec::new()) };
}

/// What runs when a question is answered with OK.
type OnOk = Box<dyn FnOnce(bool, bool)>;

/// A yes / no question in a window of our own: it is shown in front of the
/// download windows and the program goes on working while it waits (a
/// Windows message box could end up behind them and seem to freeze it all).
/// `on_ok` runs when OK is pressed.
pub(crate) fn confirm(ctx: &Ctx, title: &str, text: &str, on_ok: impl FnOnce() + 'static) {
    confirm_with(ctx, title, text, None, move |_, _| on_ok());
}

/// The same; `delete_files`: a question about removing downloads, with its
/// two check boxes (this one ticked as given). `on_ok` gets both of them.
fn confirm_with(ctx: &Ctx, title: &str, text: &str, delete_files: Option<bool>, on_ok: impl FnOnce(bool, bool) + 'static) {
    let Ok(d) = ConfirmDialog::new() else {
        if ask(text) {
            on_ok(false, false);
        }
        return;
    };
    set_theme_of(d.global::<Theme>(), &Look::of(&ctx.mgr.settings()));
    d.set_heading(title.into());
    d.set_text(text.into());
    d.set_removing(delete_files.is_some());
    d.set_delete_files(delete_files.unwrap_or(false));
    let pending: Rc<RefCell<Option<OnOk>>> = Rc::new(RefCell::new(Some(Box::new(on_ok))));
    let close = |d: &ConfirmDialog| {
        let _ = d.hide();
        // dropped after this event is over
        Timer::single_shot(Duration::from_millis(1), || {
            CONFIRMS.with(|c| c.borrow_mut().retain(|x| x.window().is_visible()));
        });
    };
    {
        let (w, pending) = (d.as_weak(), pending.clone());
        d.on_answered(move |ok| {
            let Some(d) = w.upgrade() else { return };
            close(&d);
            let f = pending.borrow_mut().take();
            if ok {
                if let Some(f) = f {
                    f(d.get_delete_files(), d.get_dont_ask());
                }
            }
        });
    }
    {
        let w = d.as_weak();
        d.window().on_close_requested(move || {
            if let Some(d) = w.upgrade() {
                close(&d);
            }
            slint::CloseRequestResponse::HideWindow
        });
    }
    open_window!(d);
    CONFIRMS.with(|c| c.borrow_mut().push(d));
}

pub(crate) fn reveal_in_folder(v: &DownloadView) {
    let dir = v.save_path.parent().map(|p| p.to_path_buf()).unwrap_or_default();
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        if v.status == Status::Completed && v.save_path.exists() {
            let _ = std::process::Command::new(swiftget_engine::system::windows_tool("explorer.exe"))
                .raw_arg(format!("/select,\"{}\"", v.save_path.display()))
                .spawn();
            return;
        }
    }
    let _ = std::fs::create_dir_all(&dir);
    let _ = open::that_detached(&dir);
}


/// Open what is already downloaded of a video / song in the player.
pub(crate) fn play_while_downloading(ui: &Ui, id: u64) {
    let Some(v) = ui.ctx.mgr.get(id) else { return };
    let kind = kind_for(&v.file_name);
    if kind != "video" && kind != "audio" {
        return message(&t("Only videos and sound files can be played while they download."));
    }
    match ui.ctx.mgr.preview_source(id) {
        None if v.kind == DownloadKind::Hls => {
            message(&t("This video comes in many small pieces that are joined at the end: it can be played when the download is done."))
        }
        None => message(&t("Nothing to play yet: wait until a part of the file is downloaded, then try again.")),
        Some(swiftget_engine::PreviewSource::File { path, .. }) => {
            if let Err(e) = preview::play(&path, &v.file_name) {
                message(&tf("Could not open the player: {}", &[&e]));
            }
        }
        Some(swiftget_engine::PreviewSource::Pair { video, video_ready, audio, audio_ready }) => {
            preview::play_pair(video, video_ready, audio.map(|a| (a, audio_ready)), &v.file_name, |err| {
                if let Some(e) = err {
                    let _ = slint::invoke_from_event_loop(move || message(&tf("Could not open the player: {}", &[&e])));
                }
            });
        }
    }
}

/// Open a finished download. A .torrent file opens in our own torrent
/// window (what it shares is the real download).
pub(crate) fn open_download(path: &std::path::Path) {
    if path.extension().map(|e| e.eq_ignore_ascii_case("torrent")).unwrap_or(false) && path.is_file() {
        torrent_ui::open_source(&path.display().to_string());
    } else {
        // the program that opens it may take its time (or Windows asks which
        // one to use): the windows don't wait for it
        let _ = open::that_detached(path);
    }
}

