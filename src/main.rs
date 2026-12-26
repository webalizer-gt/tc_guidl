#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod clips;
mod config;
mod download;
mod external;
mod player;
mod twitch;

use std::collections::HashMap;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use chrono::{Datelike, Local, NaiveDate};
use slint::{
    ComponentHandle, Image, Model, ModelRc, Rgba8Pixel, SharedPixelBuffer, SharedString, Timer, TimerMode, VecModel,
    Weak,
};

use clips::{Entry, Scope, Sort};
use config::{ConfigStore, LoadStatus};
use twitch::Twitch;

slint::include_modules!();

/// Search results, owned by the UI thread (the mutex only makes it `Send`).
#[derive(Default)]
struct Home {
    entries: Vec<Entry>,
    /// Indices into `entries`, in display order.
    visible: Vec<usize>,
    /// Entry shown in the preview panel.
    current: Option<usize>,
}

type Thumbs = Arc<Mutex<HashMap<String, SharedPixelBuffer<Rgba8Pixel>>>>;

#[derive(Clone)]
struct Ctx {
    twitch: Arc<Twitch>,
    home: Arc<Mutex<Home>>,
    cancel: Arc<AtomicBool>,
    /// External player (VLC/mpv), if installed.
    external: Option<external::Player>,
    /// Embedded libmpv player; set once it has been loaded in the background.
    embedded: Arc<OnceLock<player::Player>>,
    /// Last size of the video area in physical pixels.
    video_size: Arc<Mutex<(u32, u32)>>,
    thumbs: Thumbs,
}

thread_local! {
    static STATUS_TIMER: Timer = Timer::default();
}

fn main() -> Result<()> {
    let path = config::config_path();
    let (cfg, load_status) = config::load(&path);
    let store = Arc::new(ConfigStore::new(path, cfg.clone()));
    let ctx = Ctx {
        twitch: Arc::new(Twitch::new(store.clone())?),
        home: Arc::default(),
        cancel: Arc::default(),
        external: external::find_player(),
        embedded: Arc::default(),
        video_size: Arc::default(),
        thumbs: Arc::default(),
    };

    let ui = AppWindow::new()?;
    let version = config::Version::current();
    ui.set_version(format!("{}.{}", version.major, version.minor).into());
    ui.set_player_name(ctx.external.as_ref().map(|p| p.name).unwrap_or_default().into());
    ui.set_config_path(store.path().display().to_string().into());
    let folder = store.path().parent().filter(|d| d.is_dir()).map(|d| d.display().to_string());
    ui.set_config_folder(folder.unwrap_or_default().into());
    ui.set_schema_parts(ModelRc::new(VecModel::from(
        config::SCHEMA_PARTS
            .iter()
            .map(|(label, value)| SchemaPart { label: (*label).into(), value: (*value).into() })
            .collect::<Vec<_>>(),
    )));

    // Default date range like before: the last two days up to today.
    let today = Local::now().date_naive();
    ui.set_date_from(to_day(today - chrono::Duration::days(2)));
    ui.set_date_to(to_day(today));
    ui.set_today(to_day(today));

    load_settings_into_ui(&ui, &store.get());
    ui.set_broadcaster(cfg.user.default_user_name.clone().into());
    ui.set_download_folder(cfg.user.dl_folder.clone().into());

    match load_status {
        LoadStatus::Loaded if cfg.version.major == 0 => {
            show_status(&ui, "Warning: Old config file. Please check your File Name Schema!")
        }
        LoadStatus::Loaded => show_status(&ui, format!("Running version {}.{}", version.major, version.minor)),
        LoadStatus::NotFound => show_status(&ui, "No configuration file found. Please configure the app."),
        LoadStatus::Invalid(e) => show_status(&ui, format!("Error: Unable to read {}: {e}", store.path().display())),
    }
    if cfg.auth.client_id.is_empty() {
        ui.set_page(1);
    }

    setup_home(&ui, &ctx);
    setup_player(&ui, &ctx);
    setup_settings(&ui, &ctx);
    {
        // Load libmpv only after the window is up: it pulls in the whole ffmpeg
        // stack and would otherwise delay the first frame by ~60 ms.
        let (weak, ctx) = (ui.as_weak(), ctx.clone());
        Timer::single_shot(Duration::from_millis(500), move || {
            if let Some(ui) = weak.upgrade() {
                start_embedded_player(&ui, &ctx);
            }
        });
    }
    ui.on_open_url(|url| {
        let _ = open::that(url.as_str());
    });

    ui.run()?;
    ctx.cancel.store(true, Ordering::Relaxed);
    Ok(())
}

// ---------------------------------------------------------------- helpers

fn show_status(ui: &AppWindow, msg: impl Into<SharedString>) {
    let msg = msg.into();
    let timeout = if msg.starts_with("Error") { 12 } else { 6 };
    ui.set_status_text(msg);
    let weak = ui.as_weak();
    STATUS_TIMER.with(|t| {
        t.start(TimerMode::SingleShot, Duration::from_secs(timeout), move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_status_text(SharedString::new());
            }
        })
    });
}

fn post_status(weak: &Weak<AppWindow>, msg: impl Into<String>) {
    let msg = msg.into();
    let _ = weak.upgrade_in_event_loop(move |ui| show_status(&ui, msg));
}

fn to_day(d: NaiveDate) -> Day {
    Day { year: d.year(), month: d.month() as i32, day: d.day() as i32 }
}

fn from_day(d: &Day) -> Option<NaiveDate> {
    NaiveDate::from_ymd_opt(d.year, d.month as u32, d.day as u32)
}

fn row_of(e: &Entry, index: usize) -> ClipRow {
    ClipRow {
        index: index as i32,
        checked: e.checked,
        date: e.clip.created_at.with_timezone(&Local).format("%Y-%m-%d %H:%M").to_string().into(),
        game: e.game.clone().into(),
        title: e.clip.title.clone().into(),
        creator: e.clip.creator_name.clone().into(),
        views: e.clip.view_count.min(i32::MAX as u64) as i32,
        duration: clips::format_duration(e.clip.duration).into(),
        filename: e.filename.clone().into(),
        status: e.status.clone().into(),
        progress: e.progress,
    }
}

/// Recomputes filter + sort and replaces the list model.
fn rebuild_rows(ui: &AppWindow, home: &mut Home) {
    home.visible = clips::visible_indices(
        &home.entries,
        ui.get_filter_text().as_str(),
        Scope::from_index(ui.get_filter_scope()),
        Sort::from_index(ui.get_sort_mode()),
    );
    let rows: Vec<ClipRow> = home.visible.iter().map(|&i| row_of(&home.entries[i], i)).collect();
    ui.set_clips(ModelRc::new(VecModel::from(rows)));
    ui.set_total_count(home.entries.len() as i32);
    let current_row = home.current.and_then(|c| home.visible.iter().position(|&i| i == c));
    ui.set_current_row(current_row.map_or(-1, |p| p as i32));
    update_counts(ui, home);
}

/// Updates a single row in place (used for download progress).
fn update_entry(ui: &AppWindow, home: &Home, index: usize) {
    if let Some(pos) = home.visible.iter().position(|&i| i == index) {
        ui.get_clips().set_row_data(pos, row_of(&home.entries[index], index));
    }
}

fn update_counts(ui: &AppWindow, home: &Home) {
    let selected = home.visible.iter().filter(|&&i| home.entries[i].checked).count();
    ui.set_selected_count(selected as i32);
}

fn set_entry_state(weak: &Weak<AppWindow>, home: &Arc<Mutex<Home>>, index: usize, status: String, progress: f32) {
    let home = home.clone();
    let _ = weak.upgrade_in_event_loop(move |ui| {
        let mut home = home.lock().unwrap();
        if let Some(e) = home.entries.get_mut(index) {
            e.status = status;
            e.progress = progress;
        }
        update_entry(&ui, &home, index);
    });
}

/// Checks (debounced) whether a broadcaster exists while the user is typing.
fn schedule_broadcaster_check(
    timer: &Timer,
    twitch: Arc<Twitch>,
    weak: Weak<AppWindow>,
    get: fn(&AppWindow) -> SharedString,
    set_ok: fn(&AppWindow, bool),
) {
    timer.start(TimerMode::SingleShot, Duration::from_millis(800), move || {
        let Some(ui) = weak.upgrade() else { return };
        let name = get(&ui).trim().to_string();
        if name.is_empty() || ui.get_client_id().is_empty() {
            return;
        }
        let (twitch, weak) = (twitch.clone(), weak.clone());
        std::thread::spawn(move || {
            let result = twitch.user(&name);
            let _ = weak.upgrade_in_event_loop(move |ui| {
                if get(&ui).trim() != name {
                    return; // the text changed in the meantime
                }
                match result {
                    Ok(Some(user)) => {
                        set_ok(&ui, true);
                        show_status(&ui, format!("Broadcaster {} found", user.display_name));
                    }
                    Ok(None) => show_status(&ui, format!("Error: User '{name}' not found.")),
                    Err(e) => show_status(&ui, format!("Error: {e:#}")),
                }
            });
        });
    });
}

fn pick_folder(current: &str) -> Option<String> {
    let mut dialog = rfd::FileDialog::new().set_title("Select Download Folder");
    if !current.is_empty() {
        dialog = dialog.set_directory(current);
    }
    dialog.pick_folder().map(|p| p.display().to_string())
}

fn gql_client_id(twitch: &Twitch) -> String {
    twitch
        .store
        .get()
        .gql_client_id
        .filter(|id| !id.is_empty())
        .unwrap_or_else(|| download::DEFAULT_GQL_CLIENT_ID.to_string())
}

// ---------------------------------------------------------------- home page

fn setup_home(ui: &AppWindow, ctx: &Ctx) {
    let check_timer = Rc::new(Timer::default());
    {
        let (weak, twitch, timer) = (ui.as_weak(), ctx.twitch.clone(), check_timer.clone());
        ui.on_broadcaster_edited(move |_| {
            let ui = weak.unwrap();
            ui.set_broadcaster_ok(false);
            schedule_broadcaster_check(
                &timer,
                twitch.clone(),
                weak.clone(),
                AppWindow::get_broadcaster,
                AppWindow::set_broadcaster_ok,
            );
        });
    }

    {
        let (weak, ctx) = (ui.as_weak(), ctx.clone());
        ui.on_search(move || start_search(&weak.unwrap(), &ctx));
    }

    {
        let (weak, home) = (ui.as_weak(), ctx.home.clone());
        ui.on_filter_changed(move || rebuild_rows(&weak.unwrap(), &mut home.lock().unwrap()));
    }

    {
        let (weak, home) = (ui.as_weak(), ctx.home.clone());
        ui.on_toggle_clip(move |pos| {
            let ui = weak.unwrap();
            let mut home = home.lock().unwrap();
            let Some(&index) = home.visible.get(pos as usize) else { return };
            home.entries[index].checked ^= true;
            update_entry(&ui, &home, index);
            update_counts(&ui, &home);
        });
    }

    {
        let (weak, home) = (ui.as_weak(), ctx.home.clone());
        ui.on_set_all_checked(move |checked| {
            let ui = weak.unwrap();
            let mut home = home.lock().unwrap();
            let visible = home.visible.clone();
            for i in visible {
                home.entries[i].checked = checked;
            }
            rebuild_rows(&ui, &mut home);
        });
    }

    {
        let (weak, ctx) = (ui.as_weak(), ctx.clone());
        ui.on_select_clip(move |pos| {
            let ui = weak.unwrap();
            let (index, changed) = {
                let mut home = ctx.home.lock().unwrap();
                let Some(&index) = home.visible.get(pos as usize) else { return };
                let changed = home.current != Some(index);
                home.current = Some(index);
                (index, changed)
            };
            if changed {
                stop_video(&ui, &ctx);
            }
            ui.set_current_row(pos);
            load_thumbnail(&ui, &ctx, index);
        });
    }

    {
        let (weak, ctx) = (ui.as_weak(), ctx.clone());
        ui.on_preview_clip(move |pos| {
            let ui = weak.unwrap();
            let Some(entry) = ({
                let home = ctx.home.lock().unwrap();
                home.visible.get(pos as usize).map(|&i| home.entries[i].clone())
            }) else {
                return;
            };
            preview_clip(&ui, &ctx, entry);
        });
    }

    {
        let (weak, home) = (ui.as_weak(), ctx.home.clone());
        ui.on_open_in_browser(move |pos| {
            let home = home.lock().unwrap();
            if let Some(&i) = home.visible.get(pos as usize)
                && let Err(e) = open::that(&home.entries[i].clip.url)
            {
                show_status(&weak.unwrap(), format!("Error: Cannot open browser: {e}"));
            }
        });
    }

    {
        let weak = ui.as_weak();
        ui.on_browse_folder(move || {
            let ui = weak.unwrap();
            if let Some(folder) = pick_folder(ui.get_download_folder().as_str()) {
                ui.set_download_folder(folder.into());
            }
        });
    }

    {
        let weak = ui.as_weak();
        ui.on_open_folder(move || {
            let ui = weak.unwrap();
            if let Err(e) = open::that(ui.get_download_folder().as_str()) {
                show_status(&ui, format!("Error: Cannot open folder: {e}"));
            }
        });
    }

    {
        let (weak, ctx) = (ui.as_weak(), ctx.clone());
        ui.on_download(move |open_after| start_download(&weak.unwrap(), &ctx, open_after));
    }

    {
        let (weak, cancel) = (ui.as_weak(), ctx.cancel.clone());
        ui.on_cancel_download(move || {
            cancel.store(true, Ordering::Relaxed);
            show_status(&weak.unwrap(), "Cancelling…");
        });
    }
}

fn start_search(ui: &AppWindow, ctx: &Ctx) {
    if ui.get_busy() || ui.get_downloading() {
        return;
    }
    let name = ui.get_broadcaster().trim().to_string();
    if name.is_empty() {
        show_status(ui, "Error: Broadcaster cannot be empty.");
        return;
    }
    let (Some(from), Some(to)) = (from_day(&ui.get_date_from()), from_day(&ui.get_date_to())) else {
        show_status(ui, "Error: Invalid date.");
        return;
    };
    if to < from {
        show_status(ui, "Error: End date cannot be earlier than start date.");
        return;
    }

    ui.set_busy(true);
    ui.set_has_thumbnail(false);
    stop_video(ui, ctx);
    {
        let mut home = ctx.home.lock().unwrap();
        *home = Home::default();
        rebuild_rows(ui, &mut home);
    }
    show_status(ui, format!("Searching clips of {name}…"));

    let (weak, ctx) = (ui.as_weak(), ctx.clone());
    std::thread::spawn(move || {
        let progress_weak = Mutex::new(weak.clone());
        let result = (|| -> Result<(Vec<Entry>, String)> {
            let twitch = &ctx.twitch;
            let user = twitch.user(&name)?.ok_or_else(|| anyhow!("User '{name}' not found."))?;
            let clips = twitch.clips(&user.id, from, to, &|done, total| {
                if total > 1 {
                    post_status(&progress_weak.lock().unwrap(), format!("Searching… day {done} of {total}"));
                }
            })?;
            let ids: Vec<String> = clips.iter().map(|c| c.game_id.clone()).collect();
            let games = twitch.game_names(&ids).unwrap_or_default();
            let schema = twitch.store.get().user.spacer;
            Ok((clips::build_entries(clips, &games, &schema), user.display_name))
        })();

        let home = ctx.home.clone();
        // The token may have been renewed automatically during the search.
        let token = token_info(&ctx.twitch.store.get());
        let _ = weak.upgrade_in_event_loop(move |ui| {
            ui.set_busy(false);
            ui.set_token_info(token.into());
            match result {
                Ok((entries, display_name)) => {
                    let count = entries.len();
                    let mut home = home.lock().unwrap();
                    home.entries = entries;
                    rebuild_rows(&ui, &mut home);
                    ui.set_broadcaster_ok(true);
                    show_status(&ui, format!("{count} clips found for {display_name}."));
                }
                Err(e) => show_status(&ui, format!("Error: {e:#}")),
            }
        });
    });
}

fn load_thumbnail(ui: &AppWindow, ctx: &Ctx, index: usize) {
    let url = ctx.home.lock().unwrap().entries[index].clip.thumbnail_url.clone();
    if let Some(buf) = ctx.thumbs.lock().unwrap().get(&url) {
        ui.set_thumbnail(Image::from_rgba8(buf.clone()));
        ui.set_has_thumbnail(true);
        return;
    }
    ui.set_has_thumbnail(false);
    if url.is_empty() {
        return;
    }

    let (weak, ctx) = (ui.as_weak(), ctx.clone());
    std::thread::spawn(move || {
        let result = (|| -> Result<SharedPixelBuffer<Rgba8Pixel>> {
            let bytes = ctx.twitch.http.get(&url).timeout(Duration::from_secs(15)).send()?.error_for_status()?.bytes()?;
            let img = image::load_from_memory(&bytes)?.into_rgba8();
            Ok(SharedPixelBuffer::clone_from_slice(img.as_raw(), img.width(), img.height()))
        })();
        let Ok(buf) = result else { return };
        ctx.thumbs.lock().unwrap().insert(url, buf.clone());
        let home = ctx.home.clone();
        let _ = weak.upgrade_in_event_loop(move |ui| {
            if home.lock().unwrap().current == Some(index) {
                ui.set_thumbnail(Image::from_rgba8(buf));
                ui.set_has_thumbnail(true);
            }
        });
    });
}

/// Plays a clip in VLC/mpv: the local file if it was already downloaded,
/// otherwise streamed directly from Twitch.
fn preview_clip(ui: &AppWindow, ctx: &Ctx, entry: Entry) {
    let Some(player) = ctx.external.clone() else {
        let _ = open::that(&entry.clip.url);
        show_status(ui, "No VLC/mpv found – opened the clip in the browser instead.");
        return;
    };
    let title = entry.clip.title.clone();
    let local = PathBuf::from(ui.get_download_folder().as_str()).join(&entry.filename);
    if !ui.get_download_folder().is_empty() && local.is_file() {
        let result = external::open_in_player(&player, &[local.display().to_string()], Some(&title));
        show_status(ui, result.map_or_else(|e| format!("Error: {e:#}"), |_| format!("Playing {title}")));
        return;
    }

    show_status(ui, format!("Opening {title} in {}…", player.name));
    let (weak, twitch) = (ui.as_weak(), ctx.twitch.clone());
    std::thread::spawn(move || {
        let result = download::resolve_clip_url(&twitch.http, &gql_client_id(&twitch), &entry.clip.id)
            .and_then(|url| external::open_in_player(&player, &[url], Some(&title)));
        if let Err(e) = result {
            let _ = open::that(&entry.clip.url);
            post_status(&weak, format!("Error: {e:#} – opened the clip in the browser instead."));
        }
    });
}

fn start_download(ui: &AppWindow, ctx: &Ctx, open_after: bool) {
    if ui.get_downloading() || ui.get_busy() {
        return;
    }
    let folder = PathBuf::from(ui.get_download_folder().trim());
    if folder.as_os_str().is_empty() {
        show_status(ui, "Error: Download folder is not set.");
        return;
    }
    if let Err(e) = std::fs::create_dir_all(&folder) {
        show_status(ui, format!("Error: Cannot create {}: {e}", folder.display()));
        return;
    }
    let jobs: Vec<(usize, twitch::Clip, String)> = {
        let mut home = ctx.home.lock().unwrap();
        let jobs: Vec<_> = home
            .visible
            .iter()
            .filter(|&&i| home.entries[i].checked)
            .map(|&i| (i, home.entries[i].clip.clone(), home.entries[i].filename.clone()))
            .collect();
        for (i, _, _) in &jobs {
            home.entries[*i].status = "Queued".into();
            home.entries[*i].progress = 0.0;
        }
        rebuild_rows(ui, &mut home);
        jobs
    };
    if jobs.is_empty() {
        show_status(ui, "Error: No clips selected for download.");
        return;
    }

    ctx.cancel.store(false, Ordering::Relaxed);
    ui.set_downloading(true);
    ui.set_overall_progress(0.0);
    ui.set_overall_text(format!("0 of {} done", jobs.len()).into());

    let workers = ctx.twitch.store.get().user.parallel_downloads.clamp(1, MAX_PARALLEL_DOWNLOADS) as usize;
    let (weak, ctx) = (ui.as_weak(), ctx.clone());
    std::thread::spawn(move || {
        let run = DownloadRun {
            gql_id: gql_client_id(&ctx.twitch),
            ytdlp: download::find_ytdlp(),
            folder,
            progress: Mutex::new(vec![0.0; jobs.len()]),
            finished: AtomicUsize::new(0),
            running: AtomicUsize::new(0),
            weak: weak.clone(),
            ctx: ctx.clone(),
        };
        let next = AtomicUsize::new(0);
        let outcomes: Mutex<Vec<(usize, Outcome)>> = Mutex::new(Vec::new());

        // Each worker takes the next clip from the shared queue.
        std::thread::scope(|scope| {
            for _ in 0..workers.min(jobs.len()) {
                scope.spawn(|| {
                    loop {
                        let n = next.fetch_add(1, Ordering::SeqCst);
                        let Some((index, clip, filename)) = jobs.get(n) else { break };
                        let outcome = run.download(n, *index, clip, filename);
                        outcomes.lock().unwrap().push((n, outcome));
                    }
                });
            }
        });

        // Keep the list order for the VLC playlist.
        let mut outcomes = outcomes.into_inner().unwrap();
        outcomes.sort_by_key(|(n, _)| *n);
        let count = |f: fn(&Outcome) -> bool| outcomes.iter().filter(|(_, o)| f(o)).count();
        let (done, skipped, failed) = (
            count(|o| matches!(o, Outcome::Downloaded(_))),
            count(|o| matches!(o, Outcome::Existed(_))),
            count(|o| matches!(o, Outcome::Failed)),
        );
        let files: Vec<String> = outcomes
            .into_iter()
            .filter_map(|(_, o)| match o {
                Outcome::Downloaded(f) | Outcome::Existed(f) => Some(f),
                _ => None,
            })
            .collect();

        let cancelled = ctx.cancel.load(Ordering::Relaxed);
        let player = ctx.external.clone();
        let _ = weak.upgrade_in_event_loop(move |ui| {
            ui.set_downloading(false);
            let mut msg = format!("Download finished: {done} downloaded, {skipped} already existed");
            if failed > 0 {
                msg = format!("Error: {msg}, {failed} failed");
            }
            if cancelled {
                msg.push_str(" (cancelled)");
            }
            show_status(&ui, msg);
            if open_after
                && !cancelled
                && !files.is_empty()
                && let Some(player) = player
                && let Err(e) = external::open_in_player(&player, &files, None)
            {
                show_status(&ui, format!("Error: {e:#}"));
            }
        });
    });
}

const MAX_PARALLEL_DOWNLOADS: u32 = 5;

enum Outcome {
    Downloaded(String),
    Existed(String),
    Failed,
    Cancelled,
}

/// State shared by the download workers of one run.
struct DownloadRun {
    gql_id: String,
    ytdlp: Option<PathBuf>,
    folder: PathBuf,
    /// Progress (0..1) of every job, for the overall progress bar.
    progress: Mutex<Vec<f32>>,
    finished: AtomicUsize,
    running: AtomicUsize,
    weak: Weak<AppWindow>,
    ctx: Ctx,
}

impl DownloadRun {
    fn download(&self, n: usize, index: usize, clip: &twitch::Clip, filename: &str) -> Outcome {
        let (weak, home, cancel) = (&self.weak, &self.ctx.home, &self.ctx.cancel);
        if cancel.load(Ordering::Relaxed) {
            set_entry_state(weak, home, index, String::new(), 0.0);
            return Outcome::Cancelled;
        }
        let dest = self.folder.join(filename);
        if dest.exists() {
            set_entry_state(weak, home, index, "Exists".into(), 1.0);
            self.finish(n);
            return Outcome::Existed(dest.display().to_string());
        }

        self.running.fetch_add(1, Ordering::SeqCst);
        set_entry_state(weak, home, index, "Loading…".into(), 0.0);
        self.report();
        let http = &self.ctx.twitch.http;
        let mut last_update = Instant::now();
        let mut on_progress = |bytes: u64, size: Option<u64>| {
            if last_update.elapsed() < Duration::from_millis(150) {
                return;
            }
            last_update = Instant::now();
            let p = size.map_or(0.0, |s| bytes as f32 / s.max(1) as f32);
            set_entry_state(weak, home, index, format!("{:.0} %", p * 100.0), p);
            self.progress.lock().unwrap()[n] = p;
            self.report();
        };
        let direct = download::resolve_clip_url(http, &self.gql_id, &clip.id)
            .and_then(|url| download::download_file(http, &url, &dest, cancel, &mut on_progress));
        let result = match (direct, &self.ytdlp) {
            (Err(e), Some(ytdlp)) if !cancel.load(Ordering::Relaxed) => {
                set_entry_state(weak, home, index, "yt-dlp…".into(), 0.0);
                download::download_with_ytdlp(ytdlp, &clip.url, &dest).map_err(|e2| anyhow!("{e:#}; fallback failed: {e2:#}"))
            }
            (r, _) => r,
        };
        self.running.fetch_sub(1, Ordering::SeqCst);

        let outcome = match result {
            Ok(()) => {
                set_entry_state(weak, home, index, "Done".into(), 1.0);
                Outcome::Downloaded(dest.display().to_string())
            }
            Err(_) if cancel.load(Ordering::Relaxed) => {
                set_entry_state(weak, home, index, "Cancelled".into(), 0.0);
                Outcome::Cancelled
            }
            Err(e) => {
                set_entry_state(weak, home, index, "Error".into(), 0.0);
                post_status(weak, format!("Error: {filename}: {e:#}"));
                Outcome::Failed
            }
        };
        self.finish(n);
        outcome
    }

    fn finish(&self, n: usize) {
        self.progress.lock().unwrap()[n] = 1.0;
        self.finished.fetch_add(1, Ordering::SeqCst);
        self.report();
    }

    fn report(&self) {
        let (sum, total) = {
            let progress = self.progress.lock().unwrap();
            (progress.iter().sum::<f32>(), progress.len())
        };
        let finished = self.finished.load(Ordering::SeqCst);
        let running = self.running.load(Ordering::SeqCst);
        let text = if running > 0 {
            format!("{finished} of {total} done, {running} running")
        } else {
            format!("{finished} of {total} done")
        };
        let _ = self.weak.upgrade_in_event_loop(move |ui| {
            ui.set_overall_progress(sum / total.max(1) as f32);
            ui.set_overall_text(text.into());
        });
    }
}

// ---------------------------------------------------------------- embedded player

/// Loads libmpv in a background thread.
fn start_embedded_player(ui: &AppWindow, ctx: &Ctx) {
    let (weak, embedded, video_size) = (ui.as_weak(), ctx.embedded.clone(), ctx.video_size.clone());
    std::thread::spawn(move || {
        let frame_weak = weak.clone();
        let result = player::Player::start(move |update| {
            let _ = frame_weak.upgrade_in_event_loop(move |ui| match update {
                player::Update::Frame(frame) => {
                    if ui.get_video_active() {
                        ui.set_video_frame(Image::from_rgba8(frame));
                        ui.set_video_has_frame(true);
                    }
                }
                player::Update::State(state) => {
                    ui.set_video_position(state.position as f32);
                    ui.set_video_duration(state.duration as f32);
                    ui.set_video_paused(state.paused || state.eof);
                }
                player::Update::Error(e) => {
                    ui.set_video_active(false);
                    ui.set_video_has_frame(false);
                    show_status(&ui, format!("Error: Playback failed: {e}"));
                }
            });
        });
        match result {
            Ok(player) => {
                let (w, h) = *video_size.lock().unwrap();
                if w > 0 && h > 0 {
                    player.resize(w, h);
                }
                let _ = embedded.set(player);
                let _ = weak.upgrade_in_event_loop(|ui| ui.set_embedded_player(true));
            }
            // Not an error: without libmpv the external player is used.
            Err(e) => {
                eprintln!("Embedded player not available: {e:#}");
                let reason = SharedString::from(format!("{e:#}"));
                let _ = weak.upgrade_in_event_loop(move |ui| ui.set_embedded_player_error(reason));
            }
        }
    });
}

fn stop_video(ui: &AppWindow, ctx: &Ctx) {
    if ui.get_video_active()
        && let Some(player) = ctx.embedded.get()
    {
        player.stop();
    }
    ui.set_video_active(false);
    ui.set_video_has_frame(false);
    ui.set_video_position(0.0);
    ui.set_video_duration(0.0);
}

/// Plays a clip in the preview panel: the local file if it was already
/// downloaded, otherwise streamed directly from Twitch.
fn play_embedded(ui: &AppWindow, ctx: &Ctx, entry: Entry) {
    let Some(player) = ctx.embedded.get() else {
        preview_clip(ui, ctx, entry);
        return;
    };
    ui.set_video_active(true);
    ui.set_video_has_frame(false);
    ui.set_video_paused(false);

    let folder = ui.get_download_folder();
    let local = PathBuf::from(folder.as_str()).join(&entry.filename);
    if !folder.is_empty() && local.is_file() {
        player.load(local.display().to_string());
        return;
    }
    let (weak, twitch, embedded) = (ui.as_weak(), ctx.twitch.clone(), ctx.embedded.clone());
    std::thread::spawn(move || {
        match download::resolve_clip_url(&twitch.http, &gql_client_id(&twitch), &entry.clip.id) {
            Ok(url) => {
                if let Some(player) = embedded.get() {
                    player.load(url);
                }
            }
            Err(e) => {
                let _ = weak.upgrade_in_event_loop(move |ui| {
                    ui.set_video_active(false);
                    show_status(&ui, format!("Error: {e:#}"));
                });
            }
        }
    });
}

fn setup_player(ui: &AppWindow, ctx: &Ctx) {
    {
        let (weak, ctx) = (ui.as_weak(), ctx.clone());
        ui.on_play_clip(move |pos| {
            let ui = weak.unwrap();
            let entry = {
                let mut home = ctx.home.lock().unwrap();
                let Some(&index) = home.visible.get(pos as usize) else { return };
                home.current = Some(index);
                home.entries[index].clone()
            };
            ui.set_current_row(pos);
            if ctx.embedded.get().is_some() {
                play_embedded(&ui, &ctx, entry);
            } else {
                preview_clip(&ui, &ctx, entry);
            }
        });
    }
    {
        let embedded = ctx.embedded.clone();
        ui.on_video_toggle(move || {
            if let Some(p) = embedded.get() {
                p.toggle_pause();
            }
        });
    }
    {
        let embedded = ctx.embedded.clone();
        ui.on_video_seek(move |seconds| {
            if let Some(p) = embedded.get() {
                p.seek(seconds as f64);
            }
        });
    }
    {
        let (weak, ctx) = (ui.as_weak(), ctx.clone());
        ui.on_video_stop(move || stop_video(&weak.unwrap(), &ctx));
    }
    {
        let embedded = ctx.embedded.clone();
        ui.on_video_leave(move || {
            if let Some(p) = embedded.get() {
                p.pause();
            }
        });
    }
    {
        let (weak, embedded, video_size) = (ui.as_weak(), ctx.embedded.clone(), ctx.video_size.clone());
        ui.on_video_resized(move |w, h| {
            let scale = weak.unwrap().window().scale_factor();
            let size = ((w * scale).round() as u32, (h * scale).round() as u32);
            *video_size.lock().unwrap() = size;
            if let Some(p) = embedded.get() {
                p.resize(size.0, size.1);
            }
        });
    }
}

// ---------------------------------------------------------------- settings page

fn token_info(cfg: &config::Config) -> String {
    if cfg.auth.access_token.is_empty() {
        return "No token yet".into();
    }
    match twitch::parse_expiry(&cfg.auth.expires_at) {
        Some(exp) if exp > Local::now() => format!("Token valid until {}", exp.format("%Y-%m-%d %H:%M")),
        _ => "Token expired – it will be renewed automatically".into(),
    }
}

fn load_settings_into_ui(ui: &AppWindow, cfg: &config::Config) {
    ui.set_client_id(cfg.auth.client_id.clone().into());
    ui.set_client_secret(cfg.auth.client_secret.clone().into());
    ui.set_token_info(token_info(cfg).into());
    ui.set_default_broadcaster(cfg.user.default_user_name.clone().into());
    ui.set_settings_folder(cfg.user.dl_folder.clone().into());
    ui.set_schema(cfg.user.spacer.clone().into());
    ui.set_parallel_downloads_index(cfg.user.parallel_downloads.clamp(1, MAX_PARALLEL_DOWNLOADS) as i32 - 1);
    update_schema_example(ui);
}

fn update_schema_example(ui: &AppWindow) {
    let sample = twitch::Clip {
        id: "Example".into(),
        url: String::new(),
        broadcaster_name: "Streamer".into(),
        creator_name: "Clipper".into(),
        game_id: String::new(),
        title: "What a play!".into(),
        view_count: 0,
        created_at: chrono::Utc::now(),
        thumbnail_url: String::new(),
        duration: 0.0,
    };
    let name = clips::format_filename(ui.get_schema().as_str(), &sample, "Just Chatting");
    ui.set_schema_example(format!("{name}.mp4").into());
}

fn setup_settings(ui: &AppWindow, ctx: &Ctx) {
    let check_timer = Rc::new(Timer::default());
    {
        let (weak, twitch, timer) = (ui.as_weak(), ctx.twitch.clone(), check_timer.clone());
        ui.on_settings_broadcaster_edited(move |_| {
            weak.unwrap().set_default_broadcaster_ok(false);
            schedule_broadcaster_check(
                &timer,
                twitch.clone(),
                weak.clone(),
                AppWindow::get_default_broadcaster,
                AppWindow::set_default_broadcaster_ok,
            );
        });
    }

    {
        let (weak, twitch) = (ui.as_weak(), ctx.twitch.clone());
        ui.on_renew_token(move || {
            let ui = weak.unwrap();
            let id = ui.get_client_id().trim().to_string();
            let secret = ui.get_client_secret().trim().to_string();
            ui.set_busy(true);
            let (weak, twitch) = (weak.clone(), twitch.clone());
            std::thread::spawn(move || {
                let result = twitch.renew_token(&id, &secret);
                let cfg = twitch.store.get();
                let _ = weak.upgrade_in_event_loop(move |ui| {
                    ui.set_busy(false);
                    ui.set_token_info(token_info(&cfg).into());
                    match result {
                        Ok(_) => show_status(&ui, "Connection successful – token created."),
                        Err(e) => show_status(&ui, format!("Error: {e:#}")),
                    }
                });
            });
        });
    }

    {
        let weak = ui.as_weak();
        ui.on_settings_browse_folder(move || {
            let ui = weak.unwrap();
            if let Some(folder) = pick_folder(ui.get_settings_folder().as_str()) {
                ui.set_settings_folder(folder.into());
            }
        });
    }

    {
        let weak = ui.as_weak();
        ui.on_schema_changed(move || update_schema_example(&weak.unwrap()));
    }

    {
        let (weak, ctx) = (ui.as_weak(), ctx.clone());
        ui.on_save_settings(move || {
            let ui = weak.unwrap();
            match save_settings(&ui, &ctx) {
                Ok(()) => show_status(&ui, format!("Configuration saved to {}.", ctx.twitch.store.path().display())),
                Err(e) => show_status(&ui, format!("Error: {e:#}")),
            }
        });
    }
}

fn save_settings(ui: &AppWindow, ctx: &Ctx) -> Result<()> {
    let broadcaster = ui.get_default_broadcaster().trim().to_string();
    let folder = ui.get_settings_folder().trim().to_string();
    let schema = ui.get_schema().trim().to_string();
    let client_id = ui.get_client_id().trim().to_string();
    let client_secret = ui.get_client_secret().trim().to_string();
    let parallel = (ui.get_parallel_downloads_index() + 1).clamp(1, MAX_PARALLEL_DOWNLOADS as i32) as u32;
    if broadcaster.is_empty() {
        return Err(anyhow!("Default Broadcaster cannot be empty."));
    }
    if folder.is_empty() {
        return Err(anyhow!("Download Folder cannot be empty."));
    }
    if schema.is_empty() {
        return Err(anyhow!("File Name Schema cannot be empty."));
    }

    ctx.twitch
        .store
        .update(|cfg| {
            if cfg.auth.client_id != client_id || cfg.auth.client_secret != client_secret {
                // New credentials: the old token belongs to another app.
                cfg.auth.access_token.clear();
                cfg.auth.expires_at.clear();
            }
            cfg.auth.client_id = client_id;
            cfg.auth.client_secret = client_secret;
            cfg.user.default_user_name = broadcaster.clone();
            cfg.user.dl_folder = folder.clone();
            cfg.user.spacer = schema.clone();
            cfg.user.parallel_downloads = parallel;
        })
        .context("Failed to save configuration")?;
    ui.set_token_info(token_info(&ctx.twitch.store.get()).into());

    if ui.get_broadcaster().trim().is_empty() {
        ui.set_broadcaster(broadcaster.into());
    }
    if ui.get_download_folder().trim().is_empty() {
        ui.set_download_folder(folder.into());
    }

    // Apply the new schema to the current search result.
    let mut home = ctx.home.lock().unwrap();
    if !home.entries.is_empty() {
        let old = std::mem::take(&mut home.entries);
        let games: HashMap<String, String> =
            old.iter().map(|e| (e.clip.game_id.clone(), e.game.clone())).collect();
        let checked: Vec<bool> = old.iter().map(|e| e.checked).collect();
        home.entries = clips::build_entries(old.into_iter().map(|e| e.clip).collect(), &games, &schema);
        for (e, c) in home.entries.iter_mut().zip(checked) {
            e.checked = c;
        }
        rebuild_rows(ui, &mut home);
    }
    Ok(())
}
