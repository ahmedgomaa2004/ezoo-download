//! UI formatting, modal guards, theme/layout helpers, language/restart, and error messages.

use crate::i18n::{t, tf};
use crate::main_window::ABOUT;
use crate::progress_view::refresh;
use crate::{api, i18n, to_front, winfx, winmenu, ColDef, Cols, Ctx, Theme, Ui, APP};
use slint::{ComponentHandle, Model, ModelRc, SharedString, Timer, VecModel};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use swiftget_engine::{filename, AfterDone, Manager, Settings, Status};

// ===================================================================== helpers

thread_local! {
    /// a Windows message box is open: its own message loop runs our timers,
    /// and a list refresh in the middle of the click that opened it could
    /// hang the program; the timers wait until it is closed
    static MODAL: Cell<bool> = const { Cell::new(false) };
}

pub(crate) fn modal_open() -> bool {
    MODAL.with(|m| m.get())
}

/// Marks a message box as open for as long as it lives.
pub(crate) struct ModalGuard(bool);

impl ModalGuard {
    pub(crate) fn new() -> ModalGuard {
        api::UI_WAITS.store(true, std::sync::atomic::Ordering::Relaxed);
        ModalGuard(MODAL.with(|m| m.replace(true)))
    }
}

impl Drop for ModalGuard {
    fn drop(&mut self) {
        let before = self.0;
        MODAL.with(|m| m.set(before));
        api::UI_WAITS.store(before, std::sync::atomic::Ordering::Relaxed);
        // waiting for the box was no hang
        api::UI_ALIVE.store(api::now_secs(), std::sync::atomic::Ordering::Relaxed);
    }
}

pub(crate) fn message(text: &str) {
    let _g = ModalGuard::new();
    crate::winfx::msg_box().set_title(APP).set_description(breakable(text)).show();
}

/// A text that can be wrapped anywhere it is long: words longer than 32
/// letters (addresses, paths, error codes) get places to break (an invisible
/// space), so a window with it never gets wider than the screen.
pub(crate) fn breakable(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 16);
    let mut run = 0;
    for c in text.chars() {
        if c.is_whitespace() {
            run = 0;
        } else {
            run += 1;
            if run > 32 {
                out.push('\u{200B}');
                run = 1;
            }
        }
        out.push(c);
    }
    out
}


pub(crate) fn ask(text: &str) -> bool {
    use rfd::{MessageButtons, MessageDialogResult};
    let _g = ModalGuard::new();
    matches!(
        crate::winfx::msg_box().set_title(APP).set_description(text).set_buttons(MessageButtons::YesNo).show(),
        MessageDialogResult::Yes
    )
}

pub(crate) fn is_http_url(t: &str) -> Option<String> {
    let t = t.trim();
    is_download_address(t).then(|| t.to_string()).filter(|s| !s.contains(char::is_whitespace))
}

/// An address the program downloads from: http(s), or a file on an FTP server.
pub(crate) fn is_download_address(t: &str) -> bool {
    let l = t.trim_start().to_ascii_lowercase();
    ["http://", "https://", "ftp://", "ftps://"].iter().any(|p| l.starts_with(p))
}

/// Every http(s) link in a block of text, one per line or separated by spaces.
pub(crate) fn extract_links(text: &str) -> Vec<String> {
    text.split_whitespace()
        .map(|l| l.trim_matches(|c| c == '"' || c == '\'' || c == '<' || c == '>' || c == ','))
        .filter(|l| is_download_address(l) && url::Url::parse(l).is_ok())
        .map(|l| l.to_string())
        .collect()
}

/// File-type icon for a file name.
pub(crate) fn kind_for(name: &str) -> &'static str {
    match filename::extension(name).as_str() {
        "mp4" | "mkv" | "avi" | "mov" | "wmv" | "flv" | "webm" | "m4v" | "ts" | "3gp" | "mpg" | "mpeg" | "vob"
        | "rm" | "rmvb" | "ogv" | "asf" => "video",
        "mp3" | "wav" | "flac" | "aac" | "ogg" | "m4a" | "wma" | "opus" | "mid" | "mka" => "audio",
        "zip" | "rar" | "7z" | "tar" | "gz" | "tgz" | "bz2" | "xz" | "zst" | "cab" | "arj" | "lzh" => "archive",
        "iso" | "img" | "dmg" => "disc",
        "pdf" => "pdf",
        "doc" | "docx" | "odt" | "rtf" | "epub" => "doc",
        "xls" | "xlsx" | "csv" | "ods" => "sheet",
        "ppt" | "pptx" | "odp" | "pps" => "slides",
        "txt" | "md" | "log" | "json" | "xml" => "text",
        "exe" | "msi" | "msix" | "appx" | "bat" | "jar" | "deb" | "rpm" => "exe",
        "apk" | "xapk" => "apk",
        "torrent" => "torrent",
        "jpg" | "jpeg" | "png" | "gif" | "webp" | "bmp" | "svg" | "tif" | "tiff" | "heic" | "ico" | "psd" => "image",
        _ => "general",
    }
}

/// Sidebar icon of a category.
pub(crate) fn kind_of_category(name: &str) -> &'static str {
    match name {
        "Compressed" => "archive",
        "Documents" => "doc",
        "Music" => "audio",
        "Programs" => "exe",
        "Video" => "video",
        "Images" => "image",
        "General" => "general",
        _ => "folder",
    }
}

pub(crate) fn queue_names(s: &Settings) -> ModelRc<SharedString> {
    let names: Vec<SharedString> = s.queues.iter().map(|q| q.name.clone().into()).collect();
    ModelRc::new(VecModel::from(names))
}


pub(crate) fn bring_to_front(ctx: &Ctx) {
    if let Some(w) = ctx.main.upgrade() {
        // the main window keeps its maximize button (open_window! is for the others)
        let was_open = w.window().is_visible();
        if !was_open {
            winfx::send_away(w.window());
        }
        let _ = w.show();
        if !was_open {
            winfx::place(w.as_weak(), true);
        }
        to_front!(w);
    }
}

// ------------------------------------------------------------ window sizes
// The size the user gave a window is kept (Options don't have it: it is
// dragged), and the window opens with it next time.

thread_local! {
    // the size each window had at the last look (saved once it stays the same)
    static SEEN_SIZE: RefCell<HashMap<String, (f32, f32)>> = RefCell::new(HashMap::new());
}

/// The size a window had when the program was used last.
pub(crate) fn saved_size(mgr: &Manager, key: &str) -> Option<(f32, f32)> {
    mgr.settings()
        .window_sizes
        .get(key)
        .copied()
        .filter(|&(w, h)| (200.0..10000.0).contains(&w) && (80.0..10000.0).contains(&h))
}

/// The size of `w` now, in the units the windows are made with.
fn size_now(w: &slint::Window) -> Option<(f32, f32)> {
    if !w.is_visible() || w.is_minimized() || w.is_maximized() {
        return None;
    }
    let s = w.size().to_logical(w.scale_factor());
    Some((s.width.round(), s.height.round()))
}

/// Called about once a second: a size that stayed the same since the last
/// look and is new is saved (not while the edge is still being dragged).
pub(crate) fn follow_size(mgr: &Arc<Manager>, key: &str, size: Option<(f32, f32)>) {
    let Some(size) = size else { return };
    let steady = SEEN_SIZE.with(|m| m.borrow_mut().insert(key.to_string(), size) == Some(size));
    if steady && mgr.settings().window_sizes.get(key) != Some(&size) {
        let mut s = mgr.settings();
        s.window_sizes.insert(key.to_string(), size);
        let _ = mgr.set_settings(s);
    }
}

/// The sizes of the main window and the progress windows, once a second.
pub(crate) fn follow_sizes(ui: &Ui) {
    if let Some(m) = ui.ctx.main.upgrade() {
        follow_size(&ui.ctx.mgr, "main", size_now(m.window()));
    }
    for (d, _) in ui.progress.borrow().values() {
        // the height counts only with the details shown (without them the
        // window is as small as it can be)
        if let Some((w, h)) = size_now(d.window()) {
            let h = if d.get_show_details() {
                h
            } else {
                saved_size(&ui.ctx.mgr, "progress").map(|s| s.1).unwrap_or(0.0)
            };
            follow_size(&ui.ctx.mgr, "progress", Some((w, h)));
        }
    }
}

/// Switch the whole program to another language right away.
pub(crate) fn set_language(ui: &Ui, lang: &str) {
    i18n::apply(lang);
    if let Some(m) = ui.ctx.main.upgrade() {
        m.set_language(lang.into());
    }
    // every window reads from the side of the language
    apply_look(ui, &Look::of(&ui.ctx.mgr.settings()));
    refresh(ui);
}

/// Set when the program should open again after it closes (the windows
/// change their reading direction).
pub(crate) static RESTART: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The language was changed by the user: when the windows now read from the
/// other side, the program opens again so everything starts that way.
pub(crate) fn change_language(ui: &Ui, lang: &str) {
    let was_rtl = i18n::is_rtl();
    set_language(ui, lang);
    if was_rtl != i18n::is_rtl() {
        // after the menu / Options window is gone
        Timer::single_shot(Duration::from_millis(200), move || {
            if ask(&t("Ezoo Download will restart now to show its windows in the direction of the new language. Downloads continue after it opens.\n\nRestart now?")) {
                RESTART.store(true, std::sync::atomic::Ordering::SeqCst);
                let _ = slint::quit_event_loop();
            }
        });
    }
}

/// A setting needs a new start: asked (after the window that changed it
/// is gone); yes = everything is saved, it closes and opens again.
pub(crate) fn ask_restart(text: String) {
    Timer::single_shot(Duration::from_millis(200), move || {
        if ask(&text) {
            RESTART.store(true, std::sync::atomic::Ordering::SeqCst);
            let _ = slint::quit_event_loop();
        }
    });
}

/// Open the program again (after it saved everything and closed).
pub(crate) fn restart_now() {
    let Ok(exe) = std::env::current_exe() else { return };
    let mut cmd = std::process::Command::new(exe);
    cmd.arg("--restarted");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // DETACHED_PROCESS: not tied to this one
        cmd.creation_flags(0x0000_0008);
    }
    let _ = cmd.spawn();
}

/// Fonts of Options > Appearance > Font ("" = Windows' own).
pub(crate) const FONTS: [&str; 7] = ["", "Tahoma", "Arial", "Calibri", "Verdana", "Times New Roman", "Courier New"];

/// Everything that decides how the windows look.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Look {
    pub mode: i32,
    /// 0.8 ..= 1.5
    pub scale: f32,
    pub family: String,
    /// picture behind the main window ("" = none)
    pub background: String,
    /// 0.1 ..= 0.8: how much of the picture shows through
    pub strength: f32,
}

impl Look {
    pub(crate) fn of(s: &Settings) -> Look {
        Look {
            mode: s.theme.min(12) as i32,
            scale: s.font_scale.clamp(80, 150) as f32 / 100.0,
            family: if FONTS.contains(&s.font_family.as_str()) { s.font_family.clone() } else { String::new() },
            background: s.background_image.clone(),
            strength: s.background_strength.clamp(10, 80) as f32 / 100.0,
        }
    }
}

thread_local! {
    // the picture behind the main window, loaded once per file
    static BACKGROUND: RefCell<(String, Option<slint::Image>)> = const { RefCell::new((String::new(), None)) };
}

/// The picture of `path` (a png / jpg the user chose); None when it can't be read.
fn background_image(path: &str) -> Option<slint::Image> {
    if path.trim().is_empty() {
        return None;
    }
    BACKGROUND.with(|b| {
        let mut b = b.borrow_mut();
        if b.0 != path {
            // a picture is at most a few MB; anything huge is not loaded
            let ok = std::fs::metadata(path).map(|m| m.is_file() && m.len() <= 40 << 20).unwrap_or(false);
            *b = (path.to_string(), if ok { slint::Image::load_from_path(Path::new(path)).ok() } else { None });
        }
        b.1.clone()
    })
}

/// Set the theme on every open window (each window has its own copy).
pub(crate) fn apply_theme(ui: &Ui, mode: i32) {
    let mut look = Look::of(&ui.ctx.mgr.settings());
    look.mode = mode;
    apply_look(ui, &look);
}

pub(crate) fn set_theme_of(t: Theme<'_>, look: &Look) {
    t.set_rtl(i18n::is_rtl());
    t.set_mode(look.mode);
    t.set_font_scale(look.scale);
    t.set_font_family(look.family.clone().into());
}

/// Show `look` on every window right away.
pub(crate) fn apply_look(ui: &Ui, look: &Look) {
    macro_rules! set {
        ($($w:expr),*) => { $( if let Some(w) = $w.upgrade() { set_theme_of(w.global::<Theme>(), look); } )* };
    }
    set!(
        ui.ctx.main,
        ui.ctx.add,
        ui.batch,
        ui.settings_dlg,
        ui.complete,
        ui.columns,
        ui.category,
        ui.find,
        ui.props,
        ui.dup,
        ui.countdown,
        ui.sched,
        ui.grabber,
        ui.tips,
        ui.refresh_dlg,
        ui.playlist,
        ui.torrent,
        ui.browsers,
        ui.updater
    );
    ABOUT.with(|a| {
        if let Some(d) = a.borrow().as_ref().and_then(|w| w.upgrade()) {
            set_theme_of(d.global::<Theme>(), look);
        }
    });
    for (d, _) in ui.progress.borrow().values() {
        set_theme_of(d.global::<Theme>(), look);
    }
    // the program's Windows menus too (the menu bar's lists, the tray menu,
    // the list's right-click menu): dark with a dark look
    if let Some(m) = ui.ctx.main.upgrade() {
        winmenu::set_dark_menus(m.global::<Theme>().get_dark());
    }
    // the main window only: the picture behind it
    if let Some(m) = ui.ctx.main.upgrade() {
        match background_image(&look.background) {
            Some(img) => {
                m.set_bg_image(img);
                m.set_has_bg_image(true);
                m.global::<Theme>().set_glass(look.strength);
            }
            None => {
                m.set_has_bg_image(false);
                m.global::<Theme>().set_glass(0.0);
            }
        }
    }
}

pub(crate) fn cols_from(s: &Settings) -> Cols {
    let c = |k: &str| s.column_visible(k);
    Cols {
        q: c("q"),
        size: c("size"),
        status: c("status"),
        eta: c("eta"),
        speed: c("speed"),
        last: c("last"),
        desc: c("desc"),
        added: c("added"),
        saveto: c("saveto"),
        referer: c("referer"),
        parent: c("parent"),
    }
}

/// Which column a point `x` of the header is over (the header starts with
/// 6 px of padding and the 32 px file type column).
pub(crate) fn column_at(widths: &[f32], x: f32) -> usize {
    let mut left = 6.0 + 32.0;
    for (i, w) in widths.iter().enumerate() {
        if x < left + w {
            return i;
        }
        left += w;
    }
    widths.len().saturating_sub(1)
}

/// Keep the header's column order and widths in the settings.
pub(crate) fn save_columns(ui: &Ui) {
    let cols: Vec<ColDef> = (0..ui.columns_model.row_count()).filter_map(|i| ui.columns_model.row_data(i)).collect();
    let mut s = ui.ctx.mgr.settings();
    let mut order: Vec<String> = cols.iter().map(|c| c.key.to_string()).collect();
    // hidden columns keep their place at the end
    let rest: Vec<String> =
        s.column_order.iter().cloned().chain(swiftget_engine::config::ALL_COLUMNS.iter().map(|k| k.to_string())).collect();
    for k in rest {
        if !order.contains(&k) {
            order.push(k);
        }
    }
    s.column_order = order;
    for c in &cols {
        s.column_widths.insert(c.key.to_string(), c.width.round().clamp(36.0, 2000.0) as u32);
    }
    let _ = ui.ctx.mgr.set_settings(s);
}

/// Look of the main window from the settings (columns, toolbar, sorting).
pub(crate) fn apply_view_settings(ui: &Ui, s: &Settings) {
    if let Some(m) = ui.ctx.main.upgrade() {
        m.set_hide_categories(s.hide_categories);
        m.set_sort_by(s.sort_by.clone().into());
        m.set_sort_desc(s.sort_desc);
        m.set_cols(cols_from(s));
        let defs: Vec<ColDef> =
            s.column_layout().into_iter().map(|(key, w)| ColDef { key: key.into(), width: w as f32 }).collect();
        ui.columns_model.set_vec(defs);
        m.set_toolbar_small(s.toolbar_small);
    }
}


pub(crate) fn state_of(s: Status) -> i32 {
    match s {
        Status::Queued => 0,
        Status::Connecting | Status::Downloading | Status::Assembling => 1,
        Status::Paused => 2,
        Status::Completed => 3,
        Status::Failed => 4,
    }
}

/// Order of the progress window's "when it completes" list:
/// nothing, shut down, sleep, exit, hibernate.
pub(crate) fn completion_index(a: AfterDone) -> i32 {
    match a {
        AfterDone::Nothing => 0,
        AfterDone::Shutdown => 1,
        AfterDone::Sleep => 2,
        AfterDone::Exit => 3,
        AfterDone::Hibernate => 4,
    }
}

pub(crate) fn completion_from(i: i32) -> AfterDone {
    match i {
        1 => AfterDone::Shutdown,
        2 => AfterDone::Sleep,
        3 => AfterDone::Exit,
        4 => AfterDone::Hibernate,
        _ => AfterDone::Nothing,
    }
}

/// Downloads > When all downloads finish (same numbers as the progress window).
pub(crate) fn menu_done_from(i: i32) -> AfterDone {
    completion_from(i)
}

pub(crate) fn fmt_time(t: chrono::DateTime<chrono::Utc>) -> String {
    t.with_timezone(&chrono::Local).format("%b %d %H:%M").to_string()
}


/// An error of the engine in words the user understands, in their language.
/// Windows 7 / 8 / 8.1 without the Universal C Runtime: video downloads
/// (yt-dlp, run by Python) need it.
#[cfg(feature = "legacy")]
const UCRT_NEEDED: &str = "Downloading videos on this Windows needs an update from Microsoft (KB2999226, the Universal C Runtime). Ezoo Download offers it now: click Yes in its window (or install it from Windows Update).";

/// Windows 7 / 8 / 8.1 without the Universal C Runtime: a few seconds after
/// the start, the program offers Microsoft's own update for this Windows
/// (at most once a week when the user says No), and again, once a run, as
/// soon as a video needs it. Windows asks before it installs it.
#[cfg(feature = "legacy")]
static UCRT: std::sync::OnceLock<(tokio::runtime::Handle, swiftget_engine::reqwest::Client, std::path::PathBuf)> = std::sync::OnceLock::new();
#[cfg(feature = "legacy")]
static UCRT_ASKED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

#[cfg(feature = "legacy")]
pub(crate) fn offer_ucrt(rt: tokio::runtime::Handle, client: swiftget_engine::reqwest::Client, data_dir: std::path::PathBuf) {
    use swiftget_engine::tools::legacy;
    let stamp = data_dir.join("ucrt-offered");
    let _ = UCRT.set((rt, client, data_dir));
    if !legacy::ucrt_missing() {
        return;
    }
    let recent = std::fs::metadata(&stamp)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.elapsed().ok())
        .is_some_and(|age| age < std::time::Duration::from_secs(7 * 24 * 3600));
    if recent {
        return;
    }
    slint::Timer::single_shot(std::time::Duration::from_secs(6), ask_ucrt);
}

/// A video needs the runtime now: ask (once a run), on the UI thread.
#[cfg(feature = "legacy")]
fn offer_ucrt_now() {
    let _ = slint::invoke_from_event_loop(|| slint::Timer::single_shot(std::time::Duration::from_millis(300), ask_ucrt));
}

#[cfg(feature = "legacy")]
fn ask_ucrt() {
    use std::sync::atomic::Ordering;
    use swiftget_engine::tools::legacy;
    if UCRT_ASKED.swap(true, Ordering::SeqCst) || !legacy::ucrt_missing() {
        return;
    }
    let Some((rt, client, data_dir)) = UCRT.get().cloned() else { return };
    let _ = std::fs::write(data_dir.join("ucrt-offered"), b"asked");
    if !ask(&t("Downloading videos on this Windows needs an update from Microsoft (KB2999226, the Universal C Runtime).\n\nDownload it from Microsoft and open it now? Windows asks before it installs it.")) {
        return;
    }
    let dir = data_dir.join("updates");
    rt.spawn(async move {
        let r = legacy::ucrt_update(&client, &dir).await;
        let _ = slint::invoke_from_event_loop(move || match r {
            Ok(msu) => {
                if open::that_detached(&msu).is_err() {
                    message(&tf("Open this file to install the update: {}", &[&msu.display().to_string()]));
                }
            }
            Err(e) => message(&tf("The update could not be downloaded ({}). Install KB2999226 from Windows Update.", &[&e.to_string()])),
        });
    });
}

pub(crate) fn err_text(e: &str) -> String {
    #[cfg(feature = "legacy")]
    if e.contains("yt-dlp") && swiftget_engine::tools::legacy::ucrt_missing() {
        offer_ucrt_now();
        return t(UCRT_NEEDED);
    }
    if e.contains(swiftget_engine::ytdlp::TOO_MANY) {
        t("YouTube is refusing subtitles for a moment (too many requests). Try again in a few minutes.")
    } else if e.contains("needs a login or an age check") {
        t("This video needs a login or an age check. Open it once in the browser where you are signed in (with the Ezoo Download extension), then try again.")
    } else if e.contains("BitLocker") || e.contains("-2144272384") {
        t("The drive of the download folder is locked by BitLocker. Unlock it in Windows, or choose another folder (right-click the download > Properties).")
    } else if e.contains("is already registered") {
        t("This torrent is already running (it may still be sharing its files). Wait a little, or exit Ezoo Download and open it again.")
    } else if let Some(rest) = e.split("the link stopped working - getting a new one in ").nth(1) {
        let secs = rest.split(' ').next().unwrap_or("?");
        tf("The link stopped working. A new one is fetched in {} s and checked before the download goes on.", &[&secs])
    } else if let Some(rest) = e.split("the server can't resume, starting again in ").nth(1) {
        let secs = rest.split(' ').next().unwrap_or("?");
        tf("The server had trouble and can't resume this file, so it starts again from the beginning in {} s.", &[&secs])
    } else if e.contains(swiftget_engine::http::CAPTCHA) {
        t("The site asks to confirm you are not a robot. Open the link in the browser, confirm there, then click Resume.")
    } else if e.contains(swiftget_engine::TORRENT_DRY_TEXT) {
        t("Connected to people who send nothing yet (they don't have the missing pieces, or they are busy). Ezoo Download keeps looking for others who have the file.")
    } else if e.contains("server answered HTTP 403") || e.contains("server answered HTTP 401") {
        t("The server refused Ezoo Download (it lets only the browser in). The link was opened in the browser, which hands it back with the site's sign-in; if the site still refuses, the browser downloads it itself.")
    } else if e.contains("DRM") {
        t("This video is protected by its site (DRM): no download program can save it. It can only be watched on the site.")
    } else if e.contains("nobody shares this torrent right now") {
        t("Nobody shares this torrent right now. It keeps looking and starts by itself as soon as someone does. If it stays like this, the torrent has no sharers left, or your internet provider or firewall blocks torrents.")
    } else if e.contains("ffmpeg.exe is missing") {
        t("ffmpeg.exe (it joins the video and the sound) is missing and could not be downloaded again. Allow it in your antivirus or install Ezoo Download again, then click Resume: nothing downloaded is lost.")
    } else if let Some(rest) = e.split("Not enough free space on the disk ").nth(1) {
        // "C:: the file needs 148 GB more, only 83 GB free."
        let (disk, rest) = rest.split_once(": the file needs ").unwrap_or(("", rest));
        let (need, free) = rest.split_once(" more, only ").unwrap_or((rest, ""));
        let free = free.trim_end_matches(" free.");
        tf(
            "Not enough free space on the disk {}: the file needs {} more, only {} is free. Choose a folder on another disk (right-click the download > Move / Rename), or free some space, then click Resume.",
            &[&disk, &need, &free],
        )
    } else if e.contains("the site gave a list of pieces of a video stream") || e.contains("the site gave a web page, not the video") {
        t("The site gave a page instead of the video (it protects its videos, or the link expired), so no broken file was kept. Play the video on its page and use the Ezoo Download button that appears on it.")
    } else if e.contains("the downloaded data is gone") {
        t("The downloaded data is gone: its temporary file was removed while it downloaded (an antivirus or a cleaning program?). Click Redownload; if it happens again, allow the download folder in the antivirus.")
    } else if e.contains("ffmpeg could not cut the part") {
        t("The part could not be cut. Try the quick cut, or another quality.")
    } else if e.contains("the part asked for is after the end of the video") {
        t("The part you chose is after the end of the video.")
    } else if e.contains("the new link is not the same file") {
        t("The new link gives another file, so nothing more was written. Right-click the download and use \"Refresh download address\".")
    } else if e.contains("the link has expired or the file was removed") {
        t("The link has expired or the file was removed. Right-click the download and use \"Refresh download address\".")
    } else if e.contains("the downloaded file is damaged: its checksum") {
        t("The downloaded file is damaged: its checksum is not the one it should have. Click Redownload.")
    } else if e.contains(swiftget_engine::http_download::FILE_CHANGED) {
        t("The file on the server changed since the download began, so its parts would not fit together. Click Redownload.")
    } else if e.contains("the link opens one web page after another") {
        t("The link opens one web page after another, not a file. Open it in the browser and download it from there.")
    } else if e.contains("file names that lead out of its folder") {
        t("This torrent has file names that lead out of its folder, so it was stopped to keep your other files safe.")
    } else {
        e.to_string()
    }
}


#[cfg(test)]
mod tests {
    #[test]
    fn header_points_to_columns() {
        let w = [280.0, 30.0, 82.0];
        assert_eq!(super::column_at(&w, 10.0), 0);
        assert_eq!(super::column_at(&w, 38.0 + 279.0), 0);
        assert_eq!(super::column_at(&w, 38.0 + 281.0), 1);
        assert_eq!(super::column_at(&w, 5000.0), 2);
    }

}
