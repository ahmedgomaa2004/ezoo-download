// Ezoo Download — desktop app.
// No console window in release builds on Windows.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

slint::include_modules!();

mod api;
mod assoc;
mod winmenu;
mod nativehost;
mod autostart;
mod winreg;
mod browser;
mod cli;
mod clipboard;
mod clipui;
mod extra;
mod grab;
mod i18n;
mod options;
mod playlist;
mod preview;
mod torrent_ui;
mod scheduler;
mod sound;
mod tray;
mod update;
mod winfx;
mod actions;
mod add_dialog;
mod main_window;
mod progress_view;
mod ui_helpers;

pub(crate) use actions::open_download;
use add_dialog::{cancel_early, show_group_complete, wire_add, wire_batch, wire_complete};
pub(crate) use add_dialog::{
    apply_duplicate, early_download, open_add_dialog, show_complete, show_progress_for_start,
    with_extension_of,
};
use main_window::{cli_download, handle_api, handle_events, tray_action, wire_main, ABOUT};
pub(crate) use main_window::select_single;
#[cfg(test)]
pub(crate) use main_window::SHORTCUTS;
use progress_view::update_progress_windows;
pub(crate) use progress_view::{open_progress, refresh, update_model};
#[cfg(feature = "legacy")]
use ui_helpers::offer_ucrt;
use ui_helpers::{follow_sizes, modal_open, restart_now, RESTART};
pub(crate) use ui_helpers::{
    apply_look, apply_theme, apply_view_settings, ask, ask_restart, breakable, bring_to_front,
    change_language, cols_from, err_text, fmt_time, is_download_address, kind_for, message,
    queue_names, saved_size, set_language, set_theme_of, Look, FONTS,
};

use slint::{ComponentHandle, Model, ModelRc, SharedString, Timer, TimerMode, VecModel, Weak};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use swiftget_engine::config::MAIN_QUEUE;
use swiftget_engine::filename;
use swiftget_engine::{
    default_data_dir, fmt_size, AfterDone, DownloadKind, Manager, NewDownload,
    ProbeResult, RequestHeaders, Settings, Status,
};

pub(crate) const APP: &str = "Ezoo Download";

/// What the browser extension sends along with a video link.
#[derive(Default, Clone)]
pub(crate) struct VideoExtra {
    /// audio stream merged with the video after download
    pub(crate) audio_url: Option<String>,
    /// page + quality key, used to renew expired links
    pub(crate) source_page: Option<String>,
    pub(crate) source_key: Option<String>,
    /// "With subtitles": the subtitles to fetch next to it ("srt:ar")
    pub(crate) subs: Option<String>,
    /// chapter markers to embed when muxing/finalizing
    pub(crate) chapters: Vec<swiftget_engine::Chapter>,
}

/// State of the "Download File Info" window (shared with background threads).
#[derive(Default)]
pub(crate) struct AddState {
    pub(crate) headers: RequestHeaders,
    pub(crate) extra: VideoExtra,
    /// the URL the window was opened with (video extras only apply to it)
    pub(crate) origin_url: String,
    pub(crate) probe: Option<ProbeResult>,
    pub(crate) probe_url: String,
    pub(crate) probe_seq: u64,
    /// last "Save As" we filled in ourselves (so we don't overwrite the user's)
    pub(crate) auto_path: String,
    /// category names in the window's list (General first)
    pub(crate) categories: Vec<String>,
    /// download already running in the background for this window; it is
    /// not in the list (and not "complete") until Start is pressed
    pub(crate) early_id: Option<u64>,
    /// links that came in while the window was busy with another one
    pub(crate) waiting: std::collections::VecDeque<PendingOpen>,
}

/// A "Download File Info" request waiting for the window.
pub(crate) struct PendingOpen {
    pub(crate) url: String,
    pub(crate) headers: RequestHeaders,
    pub(crate) name_hint: Option<String>,
    pub(crate) extra: VideoExtra,
}

/// Everything background threads need. All fields are Send.
#[derive(Clone)]
pub(crate) struct Ctx {
    pub(crate) mgr: Arc<Manager>,
    pub(crate) rt: tokio::runtime::Handle,
    pub(crate) main: Weak<MainWindow>,
    pub(crate) add: Weak<AddDialog>,
    pub(crate) add_state: Arc<Mutex<AddState>>,
}

/// A progress window and its connections list (updated in place, so it
/// doesn't flicker when refreshed 10 times a second).
pub(crate) type ProgressWin = (DetailsDialog, Rc<VecModel<SegView>>);

/// A download waiting for the answer of the "Duplicate download link" window.
pub(crate) struct PendingAdd {
    pub(crate) req: NewDownload,
    pub(crate) existing: u64,
}

/// Downloads selected in the list (Ctrl / Shift click, Ctrl+A).
#[derive(Default)]
pub(crate) struct Selection {
    pub(crate) ids: Vec<u64>,
    /// where a Shift click range starts
    pub(crate) anchor: Option<u64>,
}

/// Things that only live on the UI thread.
#[derive(Clone)]
pub(crate) struct Ui {
    pub(crate) ctx: Ctx,
    pub(crate) rows: Rc<VecModel<DownloadRow>>,
    pub(crate) queues: Rc<VecModel<QueueRow>>,
    pub(crate) cats: Rc<VecModel<CatRow>>,
    /// one progress window per download
    pub(crate) progress: Rc<RefCell<HashMap<u64, ProgressWin>>>,
    pub(crate) batch: Weak<BatchDialog>,
    pub(crate) settings_dlg: Weak<SettingsDialog>,
    pub(crate) complete: Weak<CompleteDialog>,
    pub(crate) complete_id: Rc<Cell<Option<u64>>>,
    /// the window shows a whole playlist / batch: its folder
    pub(crate) complete_folder: Rc<RefCell<Option<PathBuf>>>,
    /// playlists and batches with a file finished: one window when all are
    pub(crate) groups_waiting: Rc<RefCell<std::collections::HashSet<u64>>>,
    pub(crate) columns: Weak<ColumnsDialog>,
    pub(crate) category: Weak<CategoryDialog>,
    /// category being edited (None = a new one)
    pub(crate) editing_category: Rc<RefCell<Option<String>>>,
    pub(crate) find: Weak<FindDialog>,
    pub(crate) props: Weak<PropertiesDialog>,
    pub(crate) props_id: Rc<Cell<Option<u64>>>,
    pub(crate) dup: Weak<DuplicateDialog>,
    pub(crate) pending: Rc<RefCell<Option<PendingAdd>>>,
    pub(crate) countdown: Weak<CountdownDialog>,
    /// (action, seconds left)
    pub(crate) power: Rc<RefCell<Option<(AfterDone, i32)>>>,
    pub(crate) sched: Weak<SchedulerDialog>,
    pub(crate) sched_state: Rc<RefCell<scheduler::SchedState>>,
    pub(crate) grabber: Weak<GrabberDialog>,
    pub(crate) grab_state: Rc<RefCell<grab::GrabUi>>,
    pub(crate) tips: Weak<TipDialog>,
    pub(crate) refresh_dlg: Weak<RefreshDialog>,
    /// download waiting for a new address from the browser
    pub(crate) refresh_id: Rc<Cell<Option<u64>>>,
    pub(crate) options_lists: Rc<RefCell<options::Lists>>,
    pub(crate) sel: Rc<RefCell<Selection>>,
    pub(crate) playlist: Weak<PlaylistDialog>,
    pub(crate) playlist_rows: Rc<VecModel<LinkRow>>,
    pub(crate) torrent: Weak<TorrentDialog>,
    pub(crate) torrent_rows: Rc<VecModel<LinkRow>>,
    pub(crate) browsers: Weak<BrowserDialog>,
    pub(crate) updater: Weak<UpdateDialog>,
    /// the download list's columns (order + widths) as the header shows them
    pub(crate) columns_model: Rc<VecModel<ColDef>>,
    pub(crate) browser_list: Rc<RefCell<Vec<browser::Browser>>>,
}

/// One line in a small log next to the downloads list (data\events.log):
/// when the program started, closed, updated itself, could not start...
/// what someone asking for help can send.
pub(crate) fn note(what: &str) {
    let dir = default_data_dir();
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join("events.log");
    if std::fs::metadata(&path).map(|m| m.len() > 128 * 1024).unwrap_or(false) {
        let _ = std::fs::rename(&path, path.with_extension("old.log"));
    }
    let line = format!("{} {} {}\n", chrono::Local::now().format("%Y-%m-%d %H:%M:%S"), env!("CARGO_PKG_VERSION"), what);
    use std::io::Write;
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
        let _ = f.write_all(line.as_bytes());
    }
}

/// A crash leaves a note (what and where, no personal data) in crash.log in
/// the program's data folder, so it can be found and fixed.
fn install_crash_log() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let path = default_data_dir().join("crash.log");
        // keep the file small: start again when it gets big
        if std::fs::metadata(&path).map(|m| m.len() > 256 * 1024).unwrap_or(false) {
            let _ = std::fs::remove_file(&path);
        }
        let place = info.location().map(|l| format!("{}:{}", l.file(), l.line())).unwrap_or_default();
        let what = info
            .payload()
            .downcast_ref::<&str>()
            .map(|s| s.to_string())
            .or_else(|| info.payload().downcast_ref::<String>().cloned())
            .unwrap_or_default();
        let line = format!(
            "{} version {} thread {:?}: {} at {}\n",
            chrono::Local::now().format("%Y-%m-%d %H:%M:%S"),
            env!("CARGO_PKG_VERSION"),
            std::thread::current().name().unwrap_or("?"),
            what,
            place
        );
        use std::io::Write;
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
            let _ = f.write_all(line.as_bytes());
        }
        previous(info);
    }));
}

fn main() {
    install_crash_log();
    // a mark the setup looks for (it waits for the program to close before
    // it copies the new files): kept until the program ends
    #[cfg(windows)]
    {
        let name: Vec<u16> = "EzooDownload.Running\0".encode_utf16().collect();
        // SAFETY: a NUL-terminated name; the handle stays open on purpose
        let _ = unsafe { windows_sys::Win32::System::Threading::CreateMutexW(std::ptr::null(), 0, name.as_ptr()) };
    }
    let data_dir = default_data_dir();
    let gpu = Settings::load(&data_dir.join("settings.json")).gpu_drawing;
    // The windows are drawn by the processor unless the user chose the
    // graphics card: drawing with it needs a working OpenGL driver (without
    // one the program closed by itself), takes hundreds of MB on some cards,
    // and the progress window answered the mouse in the wrong place on some
    // Windows 10 computers.
    if std::env::var_os("SLINT_BACKEND").is_none() && !gpu {
        std::env::set_var("SLINT_BACKEND", "winit-software");
    }
    // every window is made away from the screen and comes in once drawn
    // (no white box on the left before a window opens)
    #[cfg(windows)]
    {
        let mut pick = slint::BackendSelector::new().with_winit_window_attributes_hook(winfx::made_away);
        if std::env::var_os("SLINT_BACKEND").is_none() {
            // drawn with the graphics card: still the winit windows
            pick = pick.backend_name("winit".into());
        }
        let _ = pick.select();
    }
    if let Err(e) = run() {
        let text = format!("{e:#}");
        note(&format!("could not start: {text}"));
        if gpu {
            // the graphics card could not draw: the next start uses the processor
            let path = data_dir.join("settings.json");
            let mut s = Settings::load(&path);
            s.gpu_drawing = false;
            let _ = s.save(&path);
        }
        let _ = rfd::MessageDialog::new()
            .set_title("Ezoo Download")
            .set_level(rfd::MessageLevel::Error)
            .set_description(format!(
                "Ezoo Download could not start:\n\n{text}\n\nتعذّر تشغيل Ezoo Download. أعد تشغيل الجهاز ثم جرّب مرة أخرى."
            ))
            .show();
        std::process::exit(1);
    }
}

/// Opened "as administrator" (for the log: the program never needs it).
fn elevated() -> bool {
    #[cfg(windows)]
    {
        // SAFETY: no arguments; it only reads the token of this process
        unsafe { windows_sys::Win32::UI::Shell::IsUserAnAdmin() != 0 }
    }
    #[cfg(not(windows))]
    false
}

/// End a copy of this program that hangs (only ever one of ours: the id
/// came from its own answer on our port, and the name is checked too).
fn end_process(pid: u32) {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::Threading::{
            OpenProcess, QueryFullProcessImageNameW, TerminateProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
            PROCESS_TERMINATE,
        };
        let ours = std::env::current_exe().ok().and_then(|e| e.file_name().map(|n| n.to_string_lossy().to_ascii_lowercase()));
        let ours = ours.unwrap_or_else(|| "ezoodownload.exe".into());
        // SAFETY: a handle of our own, closed below; the name is read into a
        // buffer of the size given
        unsafe {
            let h = OpenProcess(PROCESS_TERMINATE | PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if h.is_null() {
                return;
            }
            let mut buf = [0u16; 1024];
            let mut len = buf.len() as u32;
            let name = (QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, buf.as_mut_ptr(), &mut len) != 0)
                .then(|| String::from_utf16_lossy(&buf[..len as usize]))
                .and_then(|p| std::path::Path::new(&p).file_name().map(|n| n.to_string_lossy().to_ascii_lowercase()));
            // only ever a copy of this program
            if name.as_deref() == Some(ours.as_str()) {
                TerminateProcess(h, 1);
            }
            CloseHandle(h);
        }
    }
    #[cfg(not(windows))]
    let _ = pid;
}

fn run() -> anyhow::Result<()> {
    // started by Windows at sign-in: stay next to the clock, no window
    // --from-browser: opened by the add-in's helper for a download (the
    // download's own window comes; the list stays in the tray)
    let background = std::env::args().any(|a| a == "--background" || a == "--from-browser");
    let data_dir = default_data_dir();
    // the secret key of the browser add-in: made once, kept (encrypted) in
    // the settings; another program on the computer can't talk to the port
    // without it
    let (port, token) = {
        let path = data_dir.join("settings.json");
        let first_start = !path.exists();
        let mut s = Settings::load(&path);
        if first_start {
            // what was chosen in the setup program: its language, and
            // whether torrents are ours
            if let Some(lang) = autostart::setup_value("Language").filter(|l| i18n::LANGS.iter().any(|(code, _)| code == l)) {
                s.language = lang;
            }
            if let Some(t) = autostart::setup_value("Torrents") {
                s.torrent_main = t != "0";
            }
            let _ = std::fs::create_dir_all(&data_dir);
            let _ = s.save(&path);
        }
        if s.api_token.len() < 32 {
            s.api_token = swiftget_engine::secret::random_token();
            let _ = std::fs::create_dir_all(&data_dir);
            let _ = s.save(&path);
        }
        (s.browser_port, s.api_token)
    };
    let _ = api::TOKEN.set(token.clone());
    if std::env::args().any(|a| a == "--quit") {
        // run by the setup: the open copy closes (saving everything), this one too
        api::notify_quit(port);
        return Ok(());
    }
    note(&format!(
        "start{}{}",
        if background { " (with Windows)" } else { "" },
        if elevated() { " (as administrator)" } else { "" }
    ));

    // opened again by the program itself: the old one may still be closing
    let mut first = api::bind(port);
    if first.is_err() && std::env::args().any(|a| a == "--restarted") {
        for _ in 0..60 {
            std::thread::sleep(Duration::from_millis(250));
            first = api::bind(port);
            if first.is_ok() {
                break;
            }
        }
    }
    // a .torrent file / magnet link opened with Ezoo Download (double click)
    let open_torrent = std::env::args().skip(1).find(|a| api::torrent_source_ok(a));
    // a download handed over on the command line ("/d address ...")
    let cli_ask = cli::parse(std::env::args().skip(1)).filter(|c| !c.is_empty());
    // One instance only: if the port is taken by us, bring that one to front.
    let server = match first {
        Ok(s) => Some(s),
        Err(_) => {
            if let Some(src) = &open_torrent {
                if api::notify_open_torrent(port, src) {
                    return Ok(());
                }
            }
            if let Some(ask) = &cli_ask {
                let own = Settings::load(&data_dir.join("settings.json")).api_port;
                if api::notify_cli(port, ask) || (own != 0 && api::notify_cli(own, ask)) {
                    return Ok(());
                }
            }
            match api::notify_existing(port) {
                api::Existing::Shown => {
                    note("already open: brought to the front");
                    return Ok(());
                }
                api::Existing::Hangs(pid) => {
                    note(&format!("already open but not answering (process {pid})"));
                    let yes = matches!(
                        rfd::MessageDialog::new()
                            .set_title(APP)
                            .set_level(rfd::MessageLevel::Warning)
                            .set_description(
                                "Ezoo Download is already open but does not answer.\nClose it and open it again?\n\n\
                                 Ezoo Download مفتوح بالفعل لكنه لا يستجيب.\nهل تريد إغلاقه وفتحه من جديد؟",
                            )
                            .set_buttons(rfd::MessageButtons::YesNo)
                            .show(),
                        rfd::MessageDialogResult::Yes
                    );
                    if !yes || pid == 0 || pid == std::process::id() {
                        return Ok(());
                    }
                    end_process(pid);
                    // its port is free a moment later
                    let mut got = None;
                    for _ in 0..40 {
                        std::thread::sleep(Duration::from_millis(250));
                        if let Ok(s) = api::bind(port) {
                            got = Some(s);
                            break;
                        }
                    }
                    got
                }
                api::Existing::None if api::show_on_own_port(Settings::load(&data_dir.join("settings.json")).api_port) => {
                    // the open copy answered on its own port (the known one
                    // is kept by someone else): it comes to the front
                    note("already open (its own port): brought to the front");
                    return Ok(());
                }
                api::Existing::None => {
                    // the known port is kept by another program, or Windows
                    // keeps it for itself (a range of ports set aside by
                    // Hyper-V / WSL / an update): the program still opens its
                    // own port and the add-in finds it there (token.json, or
                    // the port it was given when it was paired)
                    note(&format!("port {port} can't be opened (another program or Windows keeps it): the add-in uses the program's own port"));
                    None
                }
            }
        }
    };
    // the port the add-in really talks to: random on this computer (kept for
    // the next start), and the add-in folders get it with the key before
    // anything answers there (an add-in reloading right after an update
    // finds both at once)
    api::FRONT_OPEN.store(server.is_some(), std::sync::atomic::Ordering::Relaxed);
    let main_server = {
        let path = data_dir.join("settings.json");
        let mut s = Settings::load(&path);
        let got = api::bind_main(s.api_port);
        if let Some((_, p)) = &got {
            api::MAIN_PORT.store(*p, std::sync::atomic::Ordering::Relaxed);
            if s.api_port != *p {
                s.api_port = *p;
                let _ = s.save(&path);
            }
        }
        browser::prepare_extension_folders();
        // the browser's helper (no port in the browser): on its own thread,
        // nothing at start waits for it
        let dir = data_dir.clone();
        std::thread::spawn(move || nativehost::install(&dir));
        got.map(|(srv, _)| srv)
    };
    let _ = &token;

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()?;
    let mgr = Manager::new(rt.handle().clone(), data_dir.clone())?;
    // yt-dlp and ffmpeg: put back if missing, update silently once a day
    swiftget_engine::tools::spawn_updater(rt.handle(), mgr.client(), data_dir.clone());
    #[cfg(feature = "legacy")]
    offer_ucrt(rt.handle().clone(), mgr.client(), data_dir.clone());

    let main = MainWindow::new()?;
    main.set_app_version(env!("CARGO_PKG_VERSION").into());
    let add = AddDialog::new()?;
    let batch = BatchDialog::new()?;
    let settings_dlg = SettingsDialog::new()?;
    let complete = CompleteDialog::new()?;
    let columns = ColumnsDialog::new()?;
    let category = CategoryDialog::new()?;
    let find = FindDialog::new()?;
    let props = PropertiesDialog::new()?;
    let dup = DuplicateDialog::new()?;
    let countdown = CountdownDialog::new()?;
    let sched = SchedulerDialog::new()?;
    let grabber = GrabberDialog::new()?;
    let tips = TipDialog::new()?;
    let refresh_dlg = RefreshDialog::new()?;
    let playlist_dlg = PlaylistDialog::new()?;
    let torrent_dlg = TorrentDialog::new()?;
    let browsers_dlg = BrowserDialog::new()?;
    let updater_dlg = UpdateDialog::new()?;
    let about_dlg = AboutDialog::new()?;
    {
        about_dlg.on_open_link(|u| {
            if u.starts_with("https://") {
                let _ = open::that_detached(u.as_str());
            }
        });
        let w = about_dlg.as_weak();
        about_dlg.on_close_window(move || {
            if let Some(d) = w.upgrade() {
                let _ = d.hide();
            }
        });
        ABOUT.with(|a| *a.borrow_mut() = Some(about_dlg.as_weak()));
    }

    let ctx = Ctx {
        mgr: mgr.clone(),
        rt: rt.handle().clone(),
        main: main.as_weak(),
        add: add.as_weak(),
        add_state: Arc::new(Mutex::new(AddState::default())),
    };
    let ctx_exit = ctx.clone();
    let ui = Ui {
        ctx: ctx.clone(),
        rows: Rc::new(VecModel::default()),
        queues: Rc::new(VecModel::default()),
        cats: Rc::new(VecModel::default()),
        progress: Rc::new(RefCell::new(HashMap::new())),
        batch: batch.as_weak(),
        settings_dlg: settings_dlg.as_weak(),
        complete: complete.as_weak(),
        complete_id: Rc::new(Cell::new(None)),
        complete_folder: Rc::default(),
        groups_waiting: Rc::default(),
        columns: columns.as_weak(),
        category: category.as_weak(),
        editing_category: Rc::new(RefCell::new(None)),
        find: find.as_weak(),
        props: props.as_weak(),
        props_id: Rc::new(Cell::new(None)),
        dup: dup.as_weak(),
        pending: Rc::new(RefCell::new(None)),
        countdown: countdown.as_weak(),
        power: Rc::new(RefCell::new(None)),
        sched: sched.as_weak(),
        sched_state: Rc::new(RefCell::new(scheduler::SchedState::default())),
        grabber: grabber.as_weak(),
        grab_state: Rc::new(RefCell::new(grab::GrabUi::default())),
        tips: tips.as_weak(),
        refresh_dlg: refresh_dlg.as_weak(),
        refresh_id: Rc::new(Cell::new(None)),
        options_lists: Rc::new(RefCell::new(options::Lists::default())),
        sel: Rc::new(RefCell::new(Selection::default())),
        playlist: playlist_dlg.as_weak(),
        playlist_rows: Rc::new(VecModel::default()),
        torrent: torrent_dlg.as_weak(),
        torrent_rows: Rc::new(VecModel::default()),
        browsers: browsers_dlg.as_weak(),
        updater: updater_dlg.as_weak(),
        columns_model: Rc::new(VecModel::default()),
        browser_list: Rc::new(RefCell::new(Vec::new())),
    };
    main.set_rows(ModelRc::from(ui.rows.clone()));
    main.set_columns(ModelRc::from(ui.columns_model.clone()));
    main.set_queues(ModelRc::from(ui.queues.clone()));
    main.set_categories(ModelRc::from(ui.cats.clone()));
    // Arabic or English (Options > General > Language, View > Language)
    set_language(&ui, i18n::effective(&mgr.settings().language));
    {
        // first run: start with Windows, like other download managers
        let mut s = mgr.settings();
        if !s.autostart_set {
            // the installer asked and left the answer for the program (it
            // writes nothing that starts with Windows itself); a copy run
            // without it starts with Windows
            if !autostart::installed_by_setup() {
                autostart::set(true);
            } else if let Some(v) = autostart::setup_value("Autostart") {
                autostart::set(v == "1");
            }
            s.autostart_set = true;
            let _ = mgr.set_settings(s);
        }
    }
    let tray = tray::Tray::new();
    let has_tray = tray.is_some();
    {
        let s = mgr.settings();
        apply_theme(&ui, s.theme as i32);
        apply_view_settings(&ui, &s);
    }

    wire_main(&ui);
    // a new version of the program itself: from GitHub, installed silently
    update::spawn(&ui.ctx);
    wire_add(&ui);
    wire_batch(&ui);
    wire_complete(&ui);
    options::wire(&ui);
    scheduler::wire(&ui);
    grab::wire(&ui);
    extra::wire(&ui);
    playlist::wire(&ui);
    torrent_ui::wire(&ui);
    browser::wire(&ui);

    // ------------------------------------------------------------ browser + clipboard
    if server.is_some() || main_server.is_some() {
        let ctx = ctx.clone();
        let cfg_mgr = mgr.clone();
        // the API thread only sends; the UI thread owns the windows
        let (tx, rx) = std::sync::mpsc::channel::<api::ApiEvent>();
        let rx = Rc::new(rx);
        if let Some(main_server) = main_server {
            let (tx, cfg_mgr) = (tx.clone(), cfg_mgr.clone());
            api::serve(main_server, api::Door::Main, move || api::config_json(&cfg_mgr.settings()), move |event| {
                let _ = tx.send(event);
                let _ = slint::invoke_from_event_loop(|| {});
            });
        }
        if let Some(server) = server {
            api::serve(server, api::Door::Front, move || api::config_json(&cfg_mgr.settings()), move |event| {
                let _ = tx.send(event);
                let _ = slint::invoke_from_event_loop(|| {});
            });
        } else {
            drop((tx, cfg_mgr));
        }
        let ui2 = ui.clone();
        let api_timer = Timer::default();
        api_timer.start(TimerMode::Repeated, Duration::from_millis(50), move || {
            if modal_open() {
                return; // the requests wait until the message box is closed
            }
            while let Ok(ev) = rx.try_recv() {
                handle_api(&ui2, ev);
            }
        });
        std::mem::forget(api_timer);
        let _ = ctx;
    }
    {
        let enabled_mgr = mgr.clone();
        let ctx = ctx.clone();
        let types_mgr = mgr.clone();
        clipboard::spawn(
            move || enabled_mgr.settings().clipboard_monitor,
            move || {
                types_mgr
                    .settings()
                    .capture_exts
                    .split_whitespace()
                    .map(|e| e.trim_start_matches('.').to_ascii_lowercase())
                    .filter(|e| !e.is_empty() && !e.contains('*'))
                    .collect()
            },
            move |url| {
                let ctx = ctx.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    // a torrent always asks first (it also shares with others)
                    if ctx.mgr.settings().auto_start_clipboard && !swiftget_engine::torrent::is_magnet(&url) {
                        if ctx.mgr.find_url(&url).is_none() {
                            ctx.mgr.add(NewDownload { url, start: true, ..Default::default() });
                        }
                        return;
                    }
                    let busy = ctx.add.upgrade().map(|d| d.window().is_visible()).unwrap_or(true);
                    if !busy {
                        open_add_dialog(&ctx, url, RequestHeaders::default(), None, VideoExtra::default());
                    }
                });
            },
        );
    }

    // ------------------------------------------------------------ refresh loops
    // progress windows: 10 times a second, so bars and numbers move smoothly
    let fast_timer = Timer::default();
    {
        let ui = ui.clone();
        let ticks = Cell::new(0u32);
        fast_timer.start(TimerMode::Repeated, Duration::from_millis(100), move || {
            if modal_open() {
                return;
            }
            if !ui.progress.borrow().is_empty() {
                update_progress_windows(&ui);
            }
            grab::poll(&ui);
            ticks.set(ticks.get().wrapping_add(1));
            if let Some(t) = &tray {
                // the check mark only needs to follow about once a second
                if ticks.get().is_multiple_of(10) {
                    t.set_limiter(ui.ctx.mgr.settings().speed_limit_on);
                }
                for action in t.poll() {
                    tray_action(&ui, action);
                }
                for (id, action) in tray::take_download_actions() {
                    match action {
                        tray::DownloadAction::Show => open_progress(&ui, id),
                        tray::DownloadAction::Pause => ui.ctx.mgr.pause(id),
                    }
                }
            }
        });
    }
    // the list: a few times a second
    let timer = Timer::default();
    {
        let ui = ui.clone();
        let hidden_ticks = Cell::new(0u32);
        timer.start(TimerMode::Repeated, Duration::from_millis(250), move || {
            // the windows are alive (a second copy started by the user asks)
            api::UI_ALIVE.store(api::now_secs(), std::sync::atomic::Ordering::Relaxed);
            if modal_open() {
                return;
            }
            // a file picker that was open is closed again
            api::UI_WAITS.store(false, std::sync::atomic::Ordering::Relaxed);
            // next to the clock (window hidden): the list is brought up to
            // date only every few seconds, nobody looks at it
            let shown = ui.ctx.main.upgrade().map(|m| m.window().is_visible() && !m.window().is_minimized()).unwrap_or(false);
            hidden_ticks.set(if shown { 0 } else { hidden_ticks.get().wrapping_add(1) });
            if shown || hidden_ticks.get() % 12 == 1 {
                refresh(&ui);
            }
            scheduler::poll(&ui);

            // the download behind an open "Download File Info" says nothing
            // until Start is pressed
            let early = early_download(&ui.ctx);
            let completed = ui.ctx.mgr.take_completed();
            extra::finished_well(&ui, completed.len());
            extra::av1_tip(&ui, &completed);
            let finished: Vec<u64> = completed.into_iter().filter(|id| Some(*id) != early).collect();
            let s = ui.ctx.mgr.settings();
            // added together with others (a playlist, a batch): one window
            // once all of them are done, not one for every file
            let mut single = None;
            for id in &finished {
                match ui.ctx.mgr.get(*id).and_then(|v| v.group).filter(|_| !s.complete_each_in_group) {
                    Some(g) => {
                        ui.groups_waiting.borrow_mut().insert(g);
                    }
                    None => single = Some(*id),
                }
            }
            if let Some(last) = single {
                if s.show_complete_dialog {
                    show_complete(&ui, last);
                }
            }
            let waiting: Vec<u64> = ui.groups_waiting.borrow().iter().copied().collect();
            for g in waiting {
                let (all, done, failed, busy) = ui.ctx.mgr.group_state(g);
                if !busy {
                    ui.groups_waiting.borrow_mut().remove(&g);
                    if all > 0 && s.show_complete_dialog {
                        show_group_complete(&ui, g, all, done, failed);
                    }
                }
            }
            handle_events(&ui);
            if let Some(action) = ui.ctx.mgr.take_power_request() {
                extra::start_countdown(&ui, action);
            }
            if ui.ctx.mgr.take_exit_request() {
                let _ = slint::quit_event_loop();
            }
        });
    }
    // shut down / sleep countdown: once a second
    let power_timer = Timer::default();
    {
        let ui = ui.clone();
        power_timer.start(TimerMode::Repeated, Duration::from_secs(1), move || {
            extra::tick_countdown(&ui);
            follow_sizes(&ui);
            // the window may have been shown again from the icon next to the clock
            if let Some(m) = ui.ctx.main.upgrade() {
                if m.window().is_visible() {
                    winfx::set_opacity(m.window(), ui.ctx.mgr.settings().opacity);
                }
            }
        });
    }
    refresh(&ui);

    {
        let mgr = mgr.clone();
        main.window().on_close_requested(move || {
            // with the icon next to the clock, closing only hides the window
            if !(has_tray && mgr.settings().close_to_tray) {
                let _ = slint::quit_event_loop();
            }
            slint::CloseRequestResponse::HideWindow
        });
    }
    // after an update: what is new, once, in the language of the program
    let mut just_updated = false;
    {
        let mut s = mgr.settings();
        let now = env!("CARGO_PKG_VERSION");
        if s.last_version != now {
            // an empty last_version on a copy used before = an update from 1.0.3
            let updated = if s.last_version.is_empty() { s.extension_prompted } else { true };
            s.last_version = now.into();
            let _ = mgr.set_settings(s);
            just_updated = updated;
            if updated {
                let ui = ui.clone();
                Timer::single_shot(Duration::from_millis(1500), move || extra::whats_new(&ui));
            }
        }
    }
    // the size the user gave the main window last time
    if let Some((w, h)) = saved_size(&mgr, "main") {
        main.window().set_size(slint::LogicalSize::new(w, h));
    }
    let was_maximized = mgr.settings().main_maximized;
    if !(background && has_tray) {
        main.show()?;
        // the menus of Windows in the look of the program from the start
        winmenu::set_dark_menus(main.global::<Theme>().get_dark());
        // the main window: in the middle of the screen (once drawn), and it
        // can be maximized; maximized there, so it comes back there
        let w = main.as_weak();
        winfx::place_then(main.as_weak(), true, move || {
            if was_maximized {
                if let Some(m) = w.upgrade() {
                    m.window().set_maximized(true);
                }
            }
        });
        winfx::set_opacity(main.window(), mgr.settings().opacity);
        let mut s = mgr.settings();
        if !s.extension_prompted {
            // first start: help adding the browser extension
            s.extension_prompted = true;
            let _ = mgr.set_settings(s);
            let ui = ui.clone();
            Timer::single_shot(Duration::from_millis(800), move || browser::open(&ui));
        } else if s.show_tips && !just_updated {
            // never together with a message box (What's new, a question…)
            let ui = ui.clone();
            Timer::single_shot(Duration::from_millis(600), move || extra::show_tip_when_free(ui));
        }
    }
    if let Some(src) = open_torrent {
        // opened from Windows with a torrent: its window, once everything is up
        Timer::single_shot(Duration::from_millis(500), move || torrent_ui::open_source(&src));
    }
    if let Some(ask) = cli_ask {
        // started with a download on the command line: once everything is up
        let ui = ui.clone();
        Timer::single_shot(Duration::from_millis(600), move || cli_download(&ui, ask));
    }
    {
        // a .torrent file dropped on the window
        winfx::keep_drawn_with_drop(&main, |path| {
            if path.extension().is_some_and(|e| e.eq_ignore_ascii_case("torrent")) && path.is_file() {
                torrent_ui::open_source(&path.display().to_string());
            }
        });
    }
    slint::run_event_loop_until_quit()?;
    note("closed");
    preview::clean_all();
    {
        // opens maximized next time when it was maximized now
        let max = main.window().is_maximized();
        let mut s = mgr.settings();
        if s.main_maximized != max {
            s.main_maximized = max;
            let _ = mgr.set_settings(s);
        }
    }

    // save everything and stop downloads cleanly (they resume next time)
    drop(timer);
    drop(fast_timer);
    drop(power_timer);
    // a download nobody pressed Start for is not kept
    cancel_early(&ctx_exit);
    mgr.shutdown();
    rt.shutdown_timeout(Duration::from_secs(2));
    if RESTART.load(std::sync::atomic::Ordering::SeqCst) {
        restart_now();
    }
    Ok(())
}


/// Bring a window in front of every other one (the browser too) for a
/// moment, then let it behave normally again.
macro_rules! to_front {
    ($w:expr) => {{
        let w = &$w;
        w.window().set_minimized(false);
        // drawn whole again: what Windows showed of it may be gone
        {
            use $crate::winfx::KeepDrawn as _;
            w.keep_drawn();
        }
        w.set_front(true);
        let weak = w.as_weak();
        slint::Timer::single_shot(std::time::Duration::from_millis(1800), move || {
            if let Some(w) = weak.upgrade() {
                w.set_front(false);
            }
        });
    }};
}
pub(crate) use to_front;

/// Open a window: the first time it is shown (again) it goes to
/// the middle of the screen and can't be maximized (only resized from its
/// edges); then it comes in front of the main window.
macro_rules! open_window {
    ($w:expr) => {{
        let was_open = $w.window().is_visible();
        if !was_open {
            // shown away from the screen, brought in once drawn
            $crate::winfx::send_away($w.window());
        }
        let _ = $w.show();
        if !was_open {
            $crate::winfx::place($w.as_weak(), false);
        }
        $crate::to_front!($w);
    }};
}
pub(crate) use open_window;
