mod panels;
mod space_view;
use archive_search::disk::{Disk, Drive};

use anyhow::{Context, Result};
use archive_search::{
    APP_ID, Hit, NEW, OFFLINE, ONLINE, PAGE_SIZE, PARTIAL, SearchKind, SearchScope,
};
use gtk::gio::{self, prelude::*};
use gtk::glib::{self, ControlFlow};
use gtk::prelude::*;
use rusqlite::Connection;
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant, SystemTime};
use tempfile::{Builder, TempDir};

const TITLE: &str = "Archive Scout";
const PORTAL: &str = "org.freedesktop.portal.Desktop";
const SCAN_INTERVAL: Duration = Duration::from_secs(30 * 60);
const SCAN_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_SCANS: usize = 3;
type SearchResult = Result<(Vec<Hit>, bool)>;
type Request = (u64, String, SearchScope, i64);

fn path_tooltip(path: &Path, display: &str) -> String {
    if path.to_str().is_none() {
        format!("{display}\nИсходный путь не в UTF-8: {path:?}")
    } else {
        display.to_owned()
    }
}

fn main() {
    let arguments: Vec<_> = std::env::args_os().collect();
    if let Some(mode) = arguments.get(1).and_then(|mode| mode.to_str()) {
        let prefix = archive_search::filesystem_root();
        let result = match (mode, arguments.len()) {
            ("--scan", 5) => (|| {
                let mut db = archive_search::database(Path::new(&arguments[2]))?;
                let id = archive_search::text_path(Path::new(&arguments[3]))?.parse()?;
                archive_search::scan(&mut db, id, prefix.as_deref(), Path::new(&arguments[4]))
            })(),
            ("--extract", 7) => (|| {
                archive_search::extract(
                    Path::new(&arguments[2]),
                    archive_search::text_path(Path::new(&arguments[3]))?.parse()?,
                    archive_search::text_path(Path::new(&arguments[4]))?,
                    archive_search::text_path(Path::new(&arguments[5]))?,
                    prefix.as_deref(),
                    Path::new(&arguments[6]),
                )
            })(),
            _ => Err(anyhow::anyhow!("Неизвестные аргументы")),
        };
        if let Err(error) = result {
            eprintln!("{error:#}");
            std::process::exit(1);
        }
        return;
    }

    let application = gtk::Application::builder().application_id(APP_ID).build();
    application.connect_activate(|application| {
        if let Some(window) = application.active_window() {
            window.present();
            return;
        }
        if let Err(error) = create_window(application) {
            eprintln!("{error:#}");
            let window = gtk::ApplicationWindow::builder()
                .application(application)
                .title(TITLE)
                .build();
            window.present();
            alert(
                window.upcast_ref(),
                "Не удалось запустить приложение",
                &format!("{error:#}"),
            );
        }
    });
    application.run();
}

fn status_text(state: i64) -> &'static str {
    match state {
        ONLINE => "Доступен",
        OFFLINE => "Недоступен · сохранённый индекс",
        PARTIAL => "Проверено с пропусками",
        _ => "Ожидает сканирования",
    }
}

fn alert(parent: &gtk::Window, title: &str, detail: &str) {
    gtk::AlertDialog::builder()
        .message(title)
        .detail(detail)
        .modal(true)
        .build()
        .show(Some(parent));
}

fn button(text: &str, class: Option<&str>) -> gtk::Button {
    let button = gtk::Button::with_label(text);
    if let Some(class) = class {
        button.add_css_class(class);
    }
    button
}

fn label(text: &str, class: Option<&str>) -> gtk::Label {
    let label = gtk::Label::new(Some(text));
    label.set_xalign(0.0);
    if let Some(class) = class {
        label.add_css_class(class);
    }
    label
}

struct ScanJob {
    child: Child,
    files: TempDir,
    started: Instant,
}

impl ScanJob {
    fn start(database: &Path, id: i64, directory: &Path) -> Result<Self> {
        let files = Builder::new().prefix("scan-").tempdir_in(directory)?;
        let child = Command::new(std::env::current_exe()?)
            .arg("--scan")
            .arg(database)
            .arg(id.to_string())
            .arg(files.path().join("heartbeat"))
            .stdout(Stdio::null())
            .stderr(File::create(files.path().join("error"))?)
            .spawn()?;
        Ok(Self {
            child,
            files,
            started: Instant::now(),
        })
    }

    fn error(&self) -> String {
        fs::read_to_string(self.files.path().join("error"))
            .unwrap_or_default()
            .trim()
            .to_owned()
    }

    fn stop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.try_wait();
    }
}

struct SourceRow {
    id: i64,
    path: String,
    status: gtk::Label,
    dot: gtk::Label,
    automatic: gtk::CheckButton,
}

struct App {
    window: gtk::ApplicationWindow,
    db: Connection,
    database: PathBuf,
    scratch: TempDir,
    open_cache: PathBuf,
    pages: gtk::Stack,
    space: Rc<space_view::SpaceView>,
    rebuilding_sources: Cell<bool>,
    search_kind: Cell<SearchKind>,
    filter_all: gtk::ToggleButton,
    filter_files: gtk::ToggleButton,
    filter_archives: gtk::ToggleButton,
    archive_filter: RefCell<Option<PathBuf>>,
    archive_chip: gtk::Button,
    drives: RefCell<Vec<Drive>>,
    device_status: gtk::Button,
    device_list: gtk::Box,
    refresh_devices: gtk::Button,
    report: gtk::Button,
    rules: gtk::Button,
    source_list: gtk::ListBox,
    source_rows: RefCell<Vec<SourceRow>>,
    scan_button: gtk::Button,
    scan_status: gtk::Label,
    remove: gtk::Button,
    queue: RefCell<VecDeque<i64>>,
    scans: RefCell<HashMap<i64, ScanJob>>,
    next_scan: Cell<Instant>,
    next_mount_check: Cell<Instant>,
    data_version: Cell<i64>,
    search: gtk::SearchEntry,
    hits: gio::ListStore,
    selection: gtk::SingleSelection,
    results_panel: gtk::Stack,
    result_actions: gtk::Box,
    empty_title: gtk::Label,
    empty_detail: gtk::Label,
    empty_add: gtk::Button,
    search_error: RefCell<Option<String>>,
    page: gtk::Label,
    previous: gtk::Button,
    next: gtk::Button,
    reveal: gtk::Button,
    open: gtk::Button,
    extract: gtk::Button,
    action_running: Cell<bool>,
    offset: Cell<i64>,
    generation: Cell<u64>,
    latest_query: Arc<AtomicU64>,
    rendered: Cell<u64>,
    more: Cell<bool>,
    search_due: Cell<Option<Instant>>,
    refresh_pending: Cell<bool>,
    requests: Sender<Request>,
    results: Receiver<(u64, SearchResult)>,
    shutdown: Cell<bool>,
}

fn search_worker(
    database: PathBuf,
    latest: Arc<AtomicU64>,
) -> (Sender<Request>, Receiver<(u64, SearchResult)>) {
    let (input, requests) = mpsc::channel::<Request>();
    let (results, output) = mpsc::channel();
    std::thread::spawn(move || {
        let db = archive_search::database(&database);
        while let Ok(mut request) = requests.recv() {
            for newer in requests.try_iter() {
                request = newer;
            }
            let (generation, query, scope, offset) = request;
            let result = match &db {
                Ok(db) => {
                    let latest = Arc::clone(&latest);
                    db.progress_handler(
                        2000,
                        Some(move || latest.load(Ordering::Relaxed) != generation),
                    );
                    archive_search::search_scoped(db, &query, &scope, offset)
                }
                Err(error) => Err(anyhow::anyhow!("{error:#}")),
            };
            if results.send((generation, result)).is_err() {
                break;
            }
        }
    });
    (input, output)
}

impl App {
    fn parent(&self) -> &gtk::Window {
        self.window.upcast_ref()
    }

    fn failure(&self, title: &str, error: impl std::fmt::Display) {
        alert(self.parent(), title, &format!("{error}"));
    }

    fn source_model(self: &Rc<Self>, preferred: Option<i64>) -> Result<()> {
        let sources = archive_search::sources(&self.db)?;
        self.rebuilding_sources.set(true);
        while let Some(child) = self.source_list.first_child() {
            self.source_list.remove(&child);
        }
        let mut rows = self.source_rows.borrow_mut();
        rows.clear();
        let all = gtk::ListBoxRow::new();
        let all_box = gtk::Box::new(gtk::Orientation::Horizontal, 9);
        all_box.add_css_class("source-item");
        all_box.append(&gtk::Image::from_icon_name("view-grid-symbolic"));
        all_box.append(&label("Все источники", Some("heading")));
        all.set_child(Some(&all_box));
        self.source_list.append(&all);
        let mut selection = all;
        for source in sources {
            let row = gtk::ListBoxRow::new();
            let box_ = gtk::Box::new(gtk::Orientation::Vertical, 4);
            box_.set_margin_top(9);
            box_.set_margin_bottom(9);
            box_.set_margin_start(10);
            box_.set_margin_end(10);
            let name = Path::new(&source.path)
                .file_name()
                .and_then(|v| v.to_str())
                .unwrap_or(&source.path);
            let name = match source.path.as_str() {
                "/" => "Система (/)",
                "/home" => "Домашние папки (/home)",
                _ => name,
            };
            let path = label(name, Some("source-name"));
            path.set_ellipsize(gtk::pango::EllipsizeMode::Start);
            path.set_tooltip_text(Some(&source.path));
            let state = label("", Some("source-state"));
            state.set_ellipsize(gtk::pango::EllipsizeMode::End);
            box_.append(&path);
            box_.append(&state);
            let line = gtk::Box::new(gtk::Orientation::Horizontal, 3);
            let dot = label("●", Some("source-dot"));
            line.append(&dot);
            box_.set_hexpand(true);
            line.append(&box_);
            row.set_tooltip_text(Some(&source.path));
            row.set_child(Some(&line));
            self.source_list.append(&row);
            if preferred == Some(source.id) {
                selection = row;
            }
            let automatic = gtk::CheckButton::with_label("Автообновление индекса");
            automatic.set_tooltip_text(Some("При запуске и каждые 30 минут для этого источника"));
            automatic.set_active(source.automatic);
            automatic.set_visible(false);
            let id = source.id;
            automatic.connect_toggled(glib::clone!(
                #[weak(rename_to = app)]
                self,
                move |toggle| {
                    if let Err(error) =
                        archive_search::set_automatic(&app.db, id, toggle.is_active())
                    {
                        app.failure("Не удалось сохранить настройку", error);
                        app.source_model(Some(id)).ok();
                    }
                }
            ));
            box_.append(&automatic);
            rows.push(SourceRow {
                id,
                status: state,
                path: source.path,
                dot,
                automatic,
            });
        }
        drop(rows);
        self.source_list.select_row(Some(&selection));
        self.rebuilding_sources.set(false);
        self.scope_changed();
        Ok(())
    }

    fn source_status(&self) -> Result<()> {
        let scans = self.scans.borrow();
        let queue = self.queue.borrow();
        let sources: HashMap<_, _> = archive_search::sources(&self.db)?
            .into_iter()
            .map(|source| (source.id, source))
            .collect();
        for row in self.source_rows.borrow().iter() {
            let id = &row.id;
            if let Some(source) = sources.get(id) {
                let label = &row.status;
                row.dot.set_css_classes(&[
                    "source-dot",
                    match source.state {
                        ONLINE if source.detail.is_empty() => "online",
                        PARTIAL | ONLINE => "warning",
                        _ => "offline",
                    },
                ]);
                let text = if scans.contains_key(id) {
                    if source.state == OFFLINE {
                        "Недоступен · повторная проверка…"
                    } else {
                        "Сканирование…"
                    }
                } else if queue.contains(id) && source.state == NEW {
                    "В очереди"
                } else if matches!(source.state, PARTIAL | ONLINE) && !source.detail.is_empty() {
                    &source.detail
                } else {
                    status_text(source.state)
                };
                let updated = source
                    .updated
                    .and_then(|ts| glib::DateTime::from_unix_local(ts).ok())
                    .and_then(|date| date.format("%d.%m %H:%M").ok());
                let message = match updated {
                    Some(time) if !scans.contains_key(id) && source.detail.is_empty() => {
                        format!("{text} · {time}")
                    }
                    Some(time) if source.state == OFFLINE && !scans.contains_key(id) => {
                        format!("Офлайн · {time}")
                    }
                    _ => text.to_owned(),
                };
                label.set_text(&format!("Индекс · {message}"));
                label.set_tooltip_text(Some(if source.detail.is_empty() {
                    &message
                } else {
                    &source.detail
                }));
            }
        }
        let active = !scans.is_empty() || !queue.is_empty();
        self.scan_button.set_label(if active {
            "Остановить"
        } else {
            "Обновить индекс"
        });
        self.scan_button.set_sensitive(!sources.is_empty());
        self.report.set_sensitive(!sources.is_empty() && !active);
        let selected = self.selected_source();
        let problems = sources
            .values()
            .filter(|s| selected.is_none_or(|id| id == s.id) && s.state == PARTIAL)
            .collect::<Vec<_>>();
        let message = if active {
            let progress = scans
                .values()
                .filter_map(|job| fs::read_to_string(job.files.path().join("heartbeat")).ok())
                .find(|s| !s.is_empty());
            progress.unwrap_or_else(|| {
                format!(
                    "Индексируем файлы и архивы · В работе: {} · В очереди: {}",
                    scans.len(),
                    queue.len()
                )
            })
        } else if problems.len() == 1 {
            format!("{} · Подробнее в отчёте", problems[0].detail)
        } else if !problems.is_empty() {
            format!("С пропусками: {} · Подробнее в отчёте", problems.len())
        } else {
            String::new()
        };
        self.scan_status.set_text(&message);
        self.update_results_panel();
        Ok(())
    }

    fn selected_source(&self) -> Option<i64> {
        let row = self.source_list.selected_row()?;
        self.source_rows
            .try_borrow()
            .ok()?
            .get((row.index() as usize).checked_sub(1)?)
            .map(|item| item.id)
    }

    fn scope_changed(&self) {
        let id = self.selected_source();
        self.remove.set_sensitive(id.is_some());
        self.rules.set_sensitive(id.is_some());
        for row in self.source_rows.borrow().iter() {
            row.automatic.set_visible(Some(row.id) == id);
        }
        self.archive_filter.replace(None);
        self.archive_chip.set_visible(false);
        let path = id.and_then(|id| {
            self.source_rows
                .borrow()
                .iter()
                .find(|item| item.id == id)
                .map(|item| PathBuf::from(&item.path))
        });
        self.space.set_source(path);
        self.schedule_search(true);
        if let Err(e) = self.source_status() {
            self.scan_status.set_text(&e.to_string());
        }
    }

    fn browse_archive(&self, path: &Path) {
        self.archive_filter.replace(Some(path.to_owned()));
        let display = archive_search::display_path(path);
        let path_text = display.as_ref();
        let name = Path::new(path_text)
            .file_name()
            .and_then(|v| v.to_str())
            .unwrap_or(path_text);
        self.archive_chip.set_label(&format!("{name}  ×"));
        self.archive_chip.set_tooltip_text(Some(&format!(
            "{}\nУбрать фильтр по архиву",
            path_tooltip(path, path_text)
        )));
        self.archive_chip.set_visible(true);
        self.filter_archives.set_active(true);
        self.search.set_text("");
        self.pages.set_visible_child_name("archives");
        self.schedule_search(true);
        let _ = self.search.grab_focus();
    }

    fn add_path(self: &Rc<Self>, path: &str) -> Result<()> {
        let path = path.trim_end_matches('/');
        let path = if path.is_empty() { "/" } else { path };
        let path = archive_search::disk::normalize(Path::new(path))?;
        let id = archive_search::add_source(&self.db, archive_search::text_path(&path)?)?;
        if !self.queue.borrow().contains(&id) && !self.scans.borrow().contains_key(&id) {
            self.queue.borrow_mut().push_back(id);
        }
        self.source_model(Some(id))?;
        Ok(())
    }

    fn add_volumes(self: &Rc<Self>, disks: Vec<Disk>, analyse: bool) -> Result<()> {
        let ids = archive_search::catalog::add_volumes(&self.db, &disks)?;
        for id in &ids {
            if !self.queue.borrow().contains(id) && !self.scans.borrow().contains_key(id) {
                self.queue.borrow_mut().push_back(*id);
            }
        }
        self.source_model(ids.first().copied())?;
        if analyse {
            self.pages.set_visible_child_name("space");
            self.space.start_batch(
                disks
                    .into_iter()
                    .map(|d| (d.path.clone(), Some(d)))
                    .collect(),
            );
        }
        Ok(())
    }

    fn all_sources(&self, automatic: bool) -> Result<()> {
        let mut queue = self.queue.borrow_mut();
        let scans = self.scans.borrow();
        for source in archive_search::sources(&self.db)? {
            if automatic && !source.automatic {
                continue;
            }
            if !queue.contains(&source.id) && !scans.contains_key(&source.id) {
                queue.push_back(source.id);
            }
        }
        self.next_scan.set(Instant::now() + SCAN_INTERVAL);
        Ok(())
    }

    fn stop_scans(&self) {
        self.queue.borrow_mut().clear();
        for (_, mut scan) in self.scans.borrow_mut().drain() {
            scan.stop();
        }
        self.next_scan.set(Instant::now() + SCAN_INTERVAL);
    }

    fn tick_scans(&self, now: Instant) -> Result<()> {
        if now >= self.next_mount_check.get() {
            self.next_mount_check.set(now + Duration::from_secs(5));
            let version = self
                .db
                .query_row("PRAGMA data_version", [], |row| row.get::<_, i64>(0))?;
            let changed = self.data_version.replace(version) != version;
            let unmounted = archive_search::mark_unmounted(&self.db)?;
            self.source_status()?;
            if changed || unmounted {
                self.refresh_search();
            }
        }
        if now >= self.next_scan.get()
            && self.scans.borrow().is_empty()
            && self.queue.borrow().is_empty()
        {
            self.all_sources(true)?;
        }

        let mut completed = Vec::new();
        let mut scans = self.scans.borrow_mut();
        for (id, job) in scans.iter_mut() {
            match job.child.try_wait() {
                Ok(Some(status)) => {
                    if !status.success() {
                        archive_search::status(&self.db, *id, PARTIAL, &job.error())?;
                    }
                    completed.push(*id);
                }
                Ok(None) => {
                    let last = fs::metadata(job.files.path().join("heartbeat"))
                        .and_then(|metadata| metadata.modified())
                        .ok()
                        .and_then(|time| time.elapsed().ok())
                        .unwrap_or_else(|| job.started.elapsed());
                    if last >= SCAN_TIMEOUT {
                        job.stop();
                        archive_search::status(
                            &self.db,
                            *id,
                            OFFLINE,
                            "Источник не ответил за 60 секунд",
                        )?;
                        completed.push(*id);
                    }
                }
                Err(error) => {
                    job.stop();
                    let detail = format!("Ошибка сканирования: {error}");
                    archive_search::status(&self.db, *id, PARTIAL, &detail)?;
                    completed.push(*id);
                }
            }
        }
        for id in &completed {
            scans.remove(id);
        }
        let mut started = false;
        while scans.len() < MAX_SCANS {
            let Some(id) = self.queue.borrow_mut().pop_front() else {
                break;
            };
            match ScanJob::start(&self.database, id, self.scratch.path()) {
                Ok(job) => {
                    scans.insert(id, job);
                }
                Err(error) => archive_search::status(&self.db, id, PARTIAL, &error.to_string())?,
            }
            started = true;
        }
        drop(scans);
        if started || !completed.is_empty() {
            self.source_status()?;
        }
        if !completed.is_empty() {
            self.next_scan.set(now + SCAN_INTERVAL);
            self.refresh_search();
        }
        Ok(())
    }

    fn refresh_search(&self) {
        if self.search_due.get().is_some() {
            return;
        }
        // Repeated background index updates must not starve a long user query.
        if self.generation.get() != self.rendered.get() && self.search_error.borrow().is_none() {
            self.refresh_pending.set(true);
        } else {
            self.schedule_search(false);
        }
    }

    fn schedule_search(&self, reset: bool) {
        self.refresh_pending.set(false);
        if reset {
            self.offset.set(0);
            self.generation.set(self.generation.get() + 1);
            self.latest_query
                .store(self.generation.get(), Ordering::Relaxed);
            self.update_actions();
        }
        self.search_due.set(Some(
            Instant::now() + Duration::from_millis(if reset { 180 } else { 0 }),
        ));
        if reset {
            self.search_error.borrow_mut().take();
            self.update_results_panel();
        }
    }

    fn tick_search(&self, now: Instant) {
        if self.search_due.get().is_some_and(|due| now >= due) {
            self.search_due.set(None);
            let generation = self.generation.get() + 1;
            self.generation.set(generation);
            self.latest_query.store(generation, Ordering::Relaxed);
            let _ = self.requests.send((
                generation,
                self.search.text().to_string(),
                SearchScope {
                    source: self.selected_source(),
                    archive: self.archive_filter.borrow().clone(),
                    kind: self.search_kind.get(),
                },
                self.offset.get(),
            ));
        }
        for (generation, result) in self.results.try_iter() {
            if generation == self.generation.get() {
                match result {
                    Ok((hits, more)) => self.render_hits(generation, hits, more),
                    Err(error) => {
                        self.search_error.replace(Some(error.to_string()));
                        self.update_results_panel();
                        self.update_actions();
                    }
                }
                if self.refresh_pending.replace(false) {
                    self.schedule_search(false);
                }
            }
        }
    }

    fn render_hits(&self, generation: u64, hits: Vec<Hit>, more: bool) {
        if hits.is_empty() && self.offset.get() > 0 {
            self.offset.set((self.offset.get() - PAGE_SIZE).max(0));
            self.schedule_search(false);
            return;
        }
        let previous = self.selected_hit();
        let keep = previous.and_then(|old| {
            hits.iter().position(|new| {
                old.kind == new.kind
                    && old.archive == new.archive
                    && old.member == new.member
                    && old.ordinal == new.ordinal
            })
        });
        let count = hits.len();
        let rows: Vec<_> = hits.into_iter().map(glib::BoxedAnyObject::new).collect();
        self.hits.splice(0, self.hits.n_items(), &rows);
        self.selection
            .set_selected(keep.map_or(gtk::INVALID_LIST_POSITION, |index| index as u32));
        self.rendered.set(generation);
        self.more.set(more);
        self.previous.set_sensitive(self.offset.get() > 0);
        self.next.set_sensitive(more);
        self.page.set_text(&if self.offset.get() == 0 && !more {
            format!("Найдено совпадений — {count}")
        } else {
            format!(
                "{}–{}{}",
                self.offset.get() + 1,
                self.offset.get() + count as i64,
                if more { " и далее" } else { "" }
            )
        });
        self.search_error.borrow_mut().take();
        self.update_results_panel();
        self.update_actions();
    }

    fn update_results_panel(&self) {
        let has_sources = !self.source_rows.borrow().is_empty();
        let query = self.search.text();
        let browsing = self.archive_filter.borrow().is_some();
        let query_empty = query.trim().is_empty() && !browsing;
        let error = self.search_error.borrow();
        let has_results = has_sources
            && !query_empty
            && error.is_none()
            && self.rendered.get() == self.generation.get()
            && self.hits.n_items() > 0;
        self.results_panel
            .set_visible_child_name(if has_results { "results" } else { "empty" });
        self.result_actions.set_visible(has_results);
        let has_pages = has_results && (self.offset.get() > 0 || self.more.get());
        self.page.set_visible(has_results);
        self.previous.set_visible(has_pages);
        self.next.set_visible(has_pages);
        self.empty_add.set_visible(!has_sources);

        if has_results {
            return;
        }
        let (title, detail) = if !has_sources {
            (
                "Добавьте папку или диск",
                "На этой вкладке можно искать обычные файлы и содержимое архивов (ZIP, 7z, RAR, TAR) без распаковки. Вкладка «Место на диске» покажет размеры папок и изменения между проверками.",
            )
        } else if let Some(error) = error.as_deref() {
            ("Не удалось выполнить поиск", error)
        } else if self.hits.n_items() == 0
            && (!self.scans.borrow().is_empty() || !self.queue.borrow().is_empty())
        {
            (
                "Индексируем файлы и архивы",
                "Результаты будут появляться по мере сканирования.",
            )
        } else if query_empty {
            (
                "Найдите файл на диске или в архиве",
                "Введите слова в любом порядке. Например, «отчет 2025 *.pdf».",
            )
        } else if self.search_due.get().is_some() || self.generation.get() != self.rendered.get() {
            ("Ищем файлы и архивы…", "")
        } else if browsing && query.trim().is_empty() {
            (
                "В индексе нет файлов этого архива",
                "Обновите индекс и проверьте состояние источника.",
            )
        } else {
            (
                "Ничего не найдено",
                "Попробуйте часть имени, уберите одно из слов, смените фильтр или выберите все источники.",
            )
        };
        self.empty_title.set_text(title);
        self.empty_detail.set_text(detail);
        self.empty_detail.set_visible(!detail.is_empty());
    }

    fn selected_hit(&self) -> Option<Hit> {
        let selected = self
            .selection
            .selected_item()?
            .downcast::<glib::BoxedAnyObject>()
            .ok()?;
        let hit = selected.borrow::<Hit>().clone();
        Some(hit)
    }

    fn update_actions(&self) {
        let hit = self.selected_hit();
        let settled = self.search_error.borrow().is_none()
            && self.rendered.get() == self.generation.get()
            && !self.action_running.get();
        let ready = hit.as_ref().is_some_and(|hit| hit.state != OFFLINE) && settled;
        let is_file = hit.as_ref().is_some_and(Hit::is_file);
        let archive_format = hit
            .as_ref()
            .filter(|hit| hit.is_file())
            .and_then(|hit| archive_search::detect_archive(&hit.archive));
        self.reveal.set_label(if is_file {
            "Показать файл в Dolphin"
        } else {
            "Показать архив в Dolphin"
        });
        self.reveal.set_sensitive(ready);
        self.open.set_sensitive(ready);
        if let Some(format) = archive_format {
            let label = format!("Содержимое {}", format.label());
            self.extract.set_label(&label);
            self.extract.set_visible(true);
            self.extract.set_sensitive(settled);
        } else {
            self.extract.set_label("Извлечь файл…");
            self.extract.set_visible(!is_file);
            self.extract.set_sensitive(ready && !is_file);
        }
    }

    fn action(self: &Rc<Self>, hit: Hit, save: Option<gio::File>) {
        if hit.state == OFFLINE || self.action_running.replace(true) {
            return;
        }
        self.update_actions();
        let app = Rc::clone(self);
        glib::MainContext::default().spawn_local(async move {
            let result = if hit.is_file() {
                app.open_regular_file(hit).await
            } else {
                app.extract_and_use(hit, save).await
            };
            app.action_running.set(false);
            app.update_actions();
            if let Err(error) = result {
                app.failure("Действие с файлом не выполнено", format!("{error:#}"));
            }
        });
    }

    async fn open_regular_file(&self, hit: Hit) -> Result<()> {
        let path = archive_search::open_target(&hit.archive)?;
        open_file(&path).await?;
        Ok(())
    }

    async fn extract_and_use(&self, hit: Hit, save: Option<gio::File>) -> Result<()> {
        let directory = Builder::new()
            .prefix("open-")
            .tempdir_in(&self.open_cache)?;
        let payload = directory.path().join("payload");
        fs::create_dir(&payload)?;
        let path = payload.join(archive_search::member_basename(&hit.member));
        let message = directory.path().join("error");
        let mut child = Command::new(std::env::current_exe()?)
            .arg("--extract")
            .arg(&hit.archive)
            .arg(hit.ordinal.to_string())
            .arg(&hit.member)
            .arg(&hit.stamp)
            .arg(&path)
            .stderr(File::create(&message)?)
            .spawn()?;
        loop {
            if self.shutdown.get() {
                let _ = child.kill();
                let _ = child.try_wait();
                return Ok(());
            }
            if let Some(status) = child.try_wait()? {
                if !status.success() {
                    let detail = fs::read_to_string(&message).unwrap_or_default();
                    anyhow::bail!("{}", detail.trim());
                }
                break;
            }
            glib::timeout_future(Duration::from_millis(150)).await;
        }
        if let Some(destination) = save {
            let source = gio::File::for_path(&path);
            let input = source.read_future(glib::Priority::DEFAULT).await?;
            let output = destination
                .replace_future(
                    None,
                    false,
                    gio::FileCreateFlags::NONE,
                    glib::Priority::DEFAULT,
                )
                .await?;
            output
                .splice_future(
                    &input,
                    gio::OutputStreamSpliceFlags::CLOSE_SOURCE
                        | gio::OutputStreamSpliceFlags::CLOSE_TARGET,
                    glib::Priority::DEFAULT,
                )
                .await?;
            self.scan_status.set_text("Файл извлечён");
        } else {
            if open_file(&path).await? {
                let _ = directory.keep();
            }
        }
        Ok(())
    }
}

async fn open_file(path: &Path) -> Result<bool> {
    if archive_search::filesystem_root().is_none() {
        let uri = gio::File::for_path(path).uri();
        gio::AppInfo::launch_default_for_uri_future(&uri, gio::AppLaunchContext::NONE).await?;
        return Ok(true);
    }

    let connection = gio::bus_get_future(gio::BusType::Session).await?;
    let client = connection
        .unique_name()
        .context("Нет адреса приложения на D-Bus")?;
    let client = client.trim_start_matches(':').replace('.', "_");
    let token = format!("archive_{}", glib::uuid_string_random().replace('-', "_"));
    let request = format!("/org/freedesktop/portal/desktop/request/{client}/{token}");
    let file = File::open(path)?;
    let files = gio::UnixFDList::new();
    let handle = files.append(&file)?;
    let options = HashMap::from([("handle_token", token.to_variant())]);
    let response = Rc::new(Cell::new(None));
    let reply = Rc::clone(&response);
    let subscription = connection.subscribe_to_signal(
        Some(PORTAL),
        Some("org.freedesktop.portal.Request"),
        Some("Response"),
        Some(&request),
        None,
        gio::DBusSignalFlags::NONE,
        move |signal| {
            reply.set(Some(signal.parameters.child_get::<u32>(0)));
        },
    );
    let parameters = ("", glib::variant::Handle(handle), options).to_variant();
    let call = connection
        .call_with_unix_fd_list_future(
            Some(PORTAL),
            "/org/freedesktop/portal/desktop",
            "org.freedesktop.portal.OpenURI",
            "OpenFile",
            Some(&parameters),
            None,
            gio::DBusCallFlags::NONE,
            5000,
            Some(&files),
        )
        .await;
    if call.is_ok() {
        let deadline = Instant::now() + Duration::from_secs(300);
        while response.get().is_none() && Instant::now() < deadline {
            glib::timeout_future(Duration::from_millis(100)).await;
        }
    }
    drop(subscription);
    call?;
    match response.get() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => anyhow::bail!(
            "Система не смогла открыть файл. Его можно извлечь кнопкой «Извлечь файл…»."
        ),
    }
}

fn show_archive(app: &Rc<App>) {
    let Some(hit) = app.selected_hit() else {
        return;
    };
    let app = Rc::clone(app);
    glib::MainContext::default().spawn_local(async move {
        let attempt: Result<()> = async {
            let bus = gio::bus_get_future(gio::BusType::Session).await?;
            let uri = gio::File::for_path(&hit.archive).uri();
            let arguments = (vec![uri.as_str()], "").to_variant();
            bus.call_future(
                Some("org.freedesktop.FileManager1"),
                "/org/freedesktop/FileManager1",
                "org.freedesktop.FileManager1",
                "ShowItems",
                Some(&arguments),
                None,
                gio::DBusCallFlags::NONE,
                5000,
            )
            .await?;
            Ok(())
        }
        .await;
        if let Err(error) = attempt {
            let title = if hit.is_file() {
                "Не удалось показать файл в Dolphin"
            } else {
                "Не удалось показать архив в Dolphin"
            };
            app.failure(title, error);
        }
    });
}

fn add_folder(app: &Rc<App>) {
    let chooser = gtk::FileDialog::builder()
        .title("Выбрать папку")
        .accept_label("Выбрать")
        .modal(true)
        .build();
    let parent = app.window.clone();
    let app = Rc::downgrade(app);
    glib::spawn_future_local(async move {
        let selection = chooser.select_folder_future(Some(&parent)).await;
        let Some(app) = app.upgrade() else { return };
        let result: Result<()> = async {
            let file = match selection {
                Ok(file) => file,
                Err(error)
                    if error.matches(gtk::DialogError::Dismissed)
                        || error.matches(gtk::DialogError::Cancelled) =>
                {
                    return Ok(());
                }
                Err(error) => return Err(error.into()),
            };
            let path = file
                .path()
                .context("Выберите локальную папку или точку монтирования сетевого диска.")?;
            let path = picker_path(&path).await?;
            app.add_path(archive_search::text_path(&path)?)
        }
        .await;
        if let Err(error) = result {
            app.failure(
                "Не удалось добавить папку",
                format!("{error:#}. Нажмите «Добавить диск или папку», затем «Указать путь»."),
            );
        }
    });
}

async fn picker_path(path: &Path) -> Result<PathBuf> {
    let docs = glib::user_runtime_dir().join("doc");
    let Ok(relative) = path.strip_prefix(docs) else {
        return Ok(archive_search::disk::selected_path(path));
    };
    let mut parts = relative.iter();
    let id = parts
        .next()
        .and_then(|p| p.to_str())
        .context("Выберите папку на диске")?;
    parts
        .next()
        .context("Не удалось определить выбранную папку")?;
    let bus = gio::bus_get_future(gio::BusType::Session).await?;
    let reply = bus
        .call_future(
            Some("org.freedesktop.portal.Documents"),
            "/org/freedesktop/portal/documents",
            "org.freedesktop.portal.Documents",
            "GetHostPaths",
            Some(&(vec![id],).to_variant()),
            None,
            gio::DBusCallFlags::NONE,
            5000,
        )
        .await?;
    let paths = reply.child_get::<HashMap<String, Vec<u8>>>(0);
    let bytes = paths.get(id).context("Портал не вернул путь на диске")?;
    use std::os::unix::ffi::OsStrExt;
    let base = Path::new(std::ffi::OsStr::from_bytes(
        bytes.strip_suffix(&[0]).unwrap_or(bytes),
    ));
    anyhow::ensure!(base.is_absolute(), "Не удалось определить путь на диске");
    Ok(base.join(parts.as_path()))
}

fn source_dialog(app: &Rc<App>) {
    let dialog = gtk::Window::builder()
        .destroy_with_parent(true)
        .title("Указать путь")
        .transient_for(app.parent())
        .modal(true)
        .default_width(560)
        .build();
    let cancel = button("Отмена", None);
    let accept = button("Добавить", Some("suggested-action"));
    dialog.set_default_widget(Some(&accept));
    let content = gtk::Box::new(gtk::Orientation::Vertical, 12);
    dialog.set_child(Some(&content));
    content.set_margin_top(16);
    content.set_margin_bottom(16);
    content.set_margin_start(16);
    content.set_margin_end(16);
    content.append(&label(
        "Выберите папку или корень смонтированного диска",
        None,
    ));

    let path_row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    let entry = gtk::Entry::builder()
        .placeholder_text("/mnt/архивы")
        .hexpand(true)
        .activates_default(true)
        .build();
    path_row.append(&entry);
    content.append(&path_row);

    let actions = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    actions.set_halign(gtk::Align::End);
    actions.append(&cancel);
    actions.append(&accept);
    content.append(&actions);
    cancel.connect_clicked(glib::clone!(
        #[weak]
        dialog,
        move |_| dialog.close()
    ));
    let keys = gtk::EventControllerKey::new();
    keys.connect_key_pressed(glib::clone!(
        #[weak]
        dialog,
        #[upgrade_or]
        glib::Propagation::Proceed,
        move |_, key, _, _| {
            if key == gtk::gdk::Key::Escape {
                dialog.close();
                return glib::Propagation::Stop;
            }
            glib::Propagation::Proceed
        }
    ));
    dialog.add_controller(keys);
    accept.connect_clicked(glib::clone!(
        #[weak]
        dialog,
        #[weak]
        app,
        #[weak]
        entry,
        move |_| {
            let text = entry.text();
            if !text.starts_with('/') {
                alert(&dialog, "Укажите абсолютный путь", "Например, /mnt/архивы");
            } else if let Err(error) = app.add_path(&text) {
                alert(
                    &dialog,
                    "Не удалось добавить источник",
                    &format!("{error:#}"),
                );
            } else {
                dialog.close();
            }
        }
    ));
    GtkWindowExt::set_focus(&dialog, Some(&entry));
    dialog.present();
}

fn save_dialog(app: &Rc<App>) {
    let Some(hit) = app.selected_hit() else {
        return;
    };
    let dialog = gtk::FileDialog::builder()
        .title("Извлечь файл")
        .accept_label("Извлечь")
        .initial_name(archive_search::member_basename(&hit.member))
        .modal(true)
        .build();
    let app = Rc::clone(app);
    glib::spawn_future_local(async move {
        match dialog.save_future(Some(app.parent())).await {
            Ok(destination) if !app.shutdown.get() => app.action(hit, Some(destination)),
            Err(error)
                if !error.matches(gtk::DialogError::Dismissed)
                    && !error.matches(gtk::DialogError::Cancelled) =>
            {
                app.failure("Не удалось выбрать файл", error)
            }
            _ => {}
        }
    });
}

fn result_column(view: &gtk::ColumnView, title: &str, file: bool) {
    let factory = gtk::SignalListItemFactory::new();
    factory.connect_setup(|_, item| {
        let item = item.downcast_ref::<gtk::ListItem>().expect("list item");
        let cell = gtk::Box::new(gtk::Orientation::Vertical, 4);
        cell.add_css_class("result-cell");
        for class in ["heading", "dim-label"] {
            let text = label("", Some(class));
            text.set_single_line_mode(true);
            text.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
            cell.append(&text);
        }
        item.set_child(Some(&cell));
    });
    factory.connect_bind(move |_, item| {
        let item = item.downcast_ref::<gtk::ListItem>().expect("list item");
        let boxed = item
            .item()
            .and_downcast::<glib::BoxedAnyObject>()
            .expect("hit");
        let hit = boxed.borrow::<Hit>();
        let is_file = hit.is_file();
        let cell = item.child().and_downcast::<gtk::Box>().expect("cell");
        let name = cell
            .first_child()
            .and_downcast::<gtk::Label>()
            .expect("name");
        let location = cell
            .last_child()
            .and_downcast::<gtk::Label>()
            .expect("path");
        if !file {
            name.remove_css_class("heading");
        }
        let display = archive_search::display_path(&hit.archive);
        let disk_path = Path::new(display.as_ref());
        let legacy = hit.archive.to_str().is_none();
        if file {
            let path = if is_file {
                disk_path
            } else {
                Path::new(&hit.member)
            };
            name.set_text(
                path.file_name()
                    .and_then(|v| v.to_str())
                    .unwrap_or_default(),
            );
            let sub = if is_file && legacy {
                "На диске · путь не в UTF-8".to_owned()
            } else if is_file {
                "На диске".to_owned()
            } else {
                let parent = path.parent().and_then(|v| v.to_str()).unwrap_or_default();
                if parent.is_empty() {
                    match archive_search::detect_archive(&hit.archive) {
                        Some(format) => format!("В корне {}", format.label()),
                        None => "В корне архива".to_owned(),
                    }
                } else {
                    parent.to_owned()
                }
            };
            location.set_text(&sub);
            if is_file {
                cell.set_tooltip_text(Some(&path_tooltip(&hit.archive, &display)));
            } else {
                cell.set_tooltip_text(Some(&hit.member));
            }
        } else {
            let parent_dir = disk_path.parent().unwrap_or(Path::new("/"));
            let title = if is_file {
                parent_dir
                    .file_name()
                    .and_then(|v| v.to_str())
                    .filter(|s| !s.is_empty())
                    .unwrap_or("/")
            } else {
                disk_path
                    .file_name()
                    .and_then(|v| v.to_str())
                    .unwrap_or_default()
            };
            name.set_text(title);
            let parent = parent_dir.to_str().unwrap_or_default();
            let base = Path::new(&hit.source_path)
                .parent()
                .unwrap_or(Path::new("/"));
            let rel_parent = Path::new(parent)
                .strip_prefix(base)
                .ok()
                .and_then(Path::to_str)
                .filter(|text| !text.is_empty())
                .unwrap_or(parent);
            let shown = if is_file && rel_parent == title {
                parent
            } else {
                rel_parent
            };
            let mut description = String::new();
            if hit.state != ONLINE {
                description.push_str(status_text(hit.state));
                description.push_str(" · ");
            }
            if legacy && !is_file {
                description.push_str("Путь не в UTF-8 · ");
            }
            description.push_str(shown);
            location.set_text(&description);
            cell.set_tooltip_text(Some(&format!(
                "{}{}",
                path_tooltip(&hit.archive, &display),
                if hit.detail.is_empty() {
                    String::new()
                } else {
                    format!("\n{}", hit.detail)
                }
            )));
        }
    });
    let column = gtk::ColumnViewColumn::new(Some(title), Some(factory));
    column.set_fixed_width(if file { 240 } else { 190 });
    column.set_resizable(true);
    column.set_expand(true);
    view.append_column(&column);
}

fn create_window(application: &gtk::Application) -> Result<Rc<App>> {
    let database = glib::user_data_dir().join(APP_ID).join("index.sqlite3");
    let mut db = archive_search::initialize(&database)?;
    let snapshots = database.with_file_name("snapshots.sqlite");
    let legacy =
        archive_search::catalog::previous_databases(&glib::user_data_dir(), &glib::home_dir());
    let (disk_store, import_warning) =
        archive_search::catalog::open_snapshots_with_warning(&mut db, &snapshots, &legacy)?;
    let cache = glib::user_cache_dir().join(APP_ID);
    fs::create_dir_all(&cache)?;
    let scratch = Builder::new().prefix("session-").tempdir_in(&cache)?;
    let open_cache = cache.join("opened");
    fs::create_dir_all(&open_cache)?;
    for entry in fs::read_dir(&open_cache)?.flatten() {
        let old = entry
            .metadata()
            .and_then(|metadata| metadata.modified())
            .ok()
            .and_then(|time: SystemTime| time.elapsed().ok())
            .is_some_and(|age| age > Duration::from_secs(86400));
        if old && entry.file_name().to_string_lossy().starts_with("open-") {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
    let latest_query = Arc::new(AtomicU64::new(0));
    let (requests, results) = search_worker(database.clone(), Arc::clone(&latest_query));

    let window = gtk::ApplicationWindow::builder()
        .application(application)
        .title(TITLE)
        .default_width(1080)
        .default_height(710)
        .build();
    let pages = gtk::Stack::new();
    pages.set_hexpand(true);
    pages.set_hhomogeneous(false);
    pages.set_vhomogeneous(false);
    let switcher = gtk::StackSwitcher::new();
    switcher.set_stack(Some(&pages));
    switcher.add_css_class("mode-tabs");
    let sidebar_toggle = gtk::ToggleButton::builder()
        .icon_name("folder-symbolic")
        .active(true)
        .build();
    sidebar_toggle.set_tooltip_text(Some("Показать или скрыть источники"));
    sidebar_toggle.update_property(&[gtk::accessible::Property::Label(
        "Показать или скрыть источники",
    )]);
    let brand = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    brand.append(&sidebar_toggle);
    brand.append(&label(TITLE, Some("app-name")));
    let toolbar = gtk::CenterBox::new();
    toolbar.add_css_class("app-toolbar");
    toolbar.set_start_widget(Some(&brand));
    toolbar.set_center_widget(Some(&switcher));
    let shell = gtk::Box::new(gtk::Orientation::Vertical, 0);
    shell.append(&toolbar);
    shell.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
    let style = gtk::CssProvider::new();
    style.load_from_data(include_str!("style.css"));
    gtk::style_context_add_provider_for_display(
        &gtk::prelude::WidgetExt::display(&window),
        &style,
        gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
    );

    let outer = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    let sidebar = gtk::Box::new(gtk::Orientation::Vertical, 10);
    sidebar.set_size_request(254, -1);
    sidebar.set_hexpand(false);
    sidebar.add_css_class("source-pane");
    let side_title = label("ДИСКИ И ПАПКИ", Some("heading"));
    sidebar.append(&side_title);
    let discovered = gtk::Box::new(gtk::Orientation::Horizontal, 5);
    let device_status = button("Поиск накопителей…", Some("flat"));
    device_status.set_hexpand(true);
    device_status.set_tooltip_text(Some("Посмотреть доступные разделы и подтома"));
    let refresh_devices = gtk::Button::from_icon_name("view-refresh-symbolic");
    refresh_devices.set_tooltip_text(Some("Заново найти подключённые диски"));
    refresh_devices.add_css_class("flat");
    discovered.append(&device_status);
    discovered.append(&refresh_devices);
    sidebar.append(&discovered);
    let device_list = gtk::Box::new(gtk::Orientation::Vertical, 4);
    let devices_scroll = gtk::ScrolledWindow::builder()
        .child(&device_list)
        .hscrollbar_policy(gtk::PolicyType::Never)
        .max_content_height(146)
        .propagate_natural_height(true)
        .build();
    sidebar.append(&devices_scroll);
    sidebar.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
    let source_list = gtk::ListBox::new();
    source_list.add_css_class("navigation-sidebar");
    let empty = label("Добавьте диск или папку", Some("dim-label"));
    empty.set_margin_top(12);
    empty.set_margin_start(4);
    source_list.set_placeholder(Some(&empty));
    let source_scroll = gtk::ScrolledWindow::builder()
        .vexpand(true)
        .hscrollbar_policy(gtk::PolicyType::Never)
        .child(&source_list)
        .build();
    sidebar.append(&source_scroll);
    let source_actions = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    let add = button("Добавить диск или папку", None);
    sidebar.append(&add);
    let rules = button("Исключения", Some("flat"));
    rules.set_hexpand(true);
    rules.set_tooltip_text(Some(
        "Выберите папку слева, чтобы исключить пути из обеих проверок",
    ));
    source_actions.append(&rules);
    let remove = gtk::Button::from_icon_name("list-remove-symbolic");
    remove.set_tooltip_text(Some("Убрать выбранный источник"));
    remove.update_property(&[gtk::accessible::Property::Label(
        "Убрать выбранный источник",
    )]);
    remove.set_sensitive(false);
    source_actions.append(&remove);
    sidebar.append(&source_actions);

    let main = gtk::Box::new(gtk::Orientation::Vertical, 12);
    main.set_hexpand(true);
    main.add_css_class("workspace");
    let heading = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    let title = label("Найти файл", Some("page-title"));
    title.set_hexpand(true);
    heading.append(&title);
    let scan_button = button("Обновить индекс", None);
    let report = button("Отчёт", None);
    report.set_tooltip_text(Some(
        "Проверенные файлы, архивы, пропуски и ошибки для выбранных источников",
    ));
    scan_button.set_tooltip_text(Some(
        "Обновить индекс файлов и архивов во всех добавленных папках без распаковки",
    ));
    heading.append(&report);
    heading.append(&scan_button);
    main.append(&heading);
    let search = gtk::SearchEntry::builder()
        .placeholder_text("Имя, путь или расширение файла")
        .hexpand(true)
        .build();
    main.append(&search);
    let filter_row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    filter_row.set_halign(gtk::Align::Start);
    let filter_tabs = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    filter_tabs.add_css_class("mode-tabs");
    let filter_all = gtk::ToggleButton::with_label("Все");
    filter_all.set_active(true);
    let filter_files = gtk::ToggleButton::with_label("На диске");
    filter_files.set_group(Some(&filter_all));
    let filter_archives = gtk::ToggleButton::with_label("В архивах");
    filter_archives.set_group(Some(&filter_all));
    filter_tabs.append(&filter_all);
    filter_tabs.append(&filter_files);
    filter_tabs.append(&filter_archives);
    let archive_chip = button("", None);
    archive_chip.set_halign(gtk::Align::Start);
    archive_chip.set_visible(false);
    filter_row.append(&filter_tabs);
    filter_row.append(&archive_chip);
    main.append(&filter_row);
    let hits = gio::ListStore::new::<glib::BoxedAnyObject>();
    let selection = gtk::SingleSelection::new(Some(hits.clone()));
    selection.set_autoselect(false);
    selection.set_can_unselect(true);
    let view = gtk::ColumnView::new(Some(selection.clone()));
    view.set_show_row_separators(true);
    view.add_css_class("archive-results");
    result_column(&view, "Файл", true);
    result_column(&view, "Где найден", false);
    let scroll = gtk::ScrolledWindow::builder()
        .vexpand(true)
        .has_frame(false)
        .child(&view)
        .build();
    let empty = gtk::Box::new(gtk::Orientation::Vertical, 10);
    empty.set_halign(gtk::Align::Center);
    empty.set_valign(gtk::Align::Center);
    empty.set_margin_start(20);
    empty.set_margin_end(20);
    let empty_icon = gtk::Image::from_icon_name("system-search-symbolic");
    empty_icon.set_pixel_size(40);
    empty_icon.add_css_class("dim-label");
    empty.append(&empty_icon);
    let empty_title = label("", Some("title-2"));
    empty_title.set_xalign(0.5);
    empty.append(&empty_title);
    let empty_detail = label("", Some("dim-label"));
    empty_detail.set_xalign(0.5);
    empty_detail.set_justify(gtk::Justification::Center);
    empty_detail.set_wrap(true);
    empty_detail.set_max_width_chars(50);
    empty.append(&empty_detail);
    let empty_add = button("Добавить диск или папку", Some("suggested-action"));
    empty_add.set_halign(gtk::Align::Center);
    empty_add.set_margin_top(6);
    empty.append(&empty_add);

    let results_panel = gtk::Stack::new();
    results_panel.set_vexpand(true);
    results_panel.add_named(&empty, Some("empty"));
    results_panel.add_named(&scroll, Some("results"));
    main.append(&results_panel);

    let scan_status = label("", Some("dim-label"));
    let page = label("", Some("dim-label"));
    page.set_visible(false);
    let previous = button("←", None);
    previous.set_tooltip_text(Some("Предыдущие результаты"));
    previous.set_sensitive(false);
    let next = button("→", None);
    next.set_tooltip_text(Some("Следующие результаты"));
    next.set_sensitive(false);
    let footer = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    scan_status.set_hexpand(true);
    scan_status.set_ellipsize(gtk::pango::EllipsizeMode::End);
    footer.append(&scan_status);
    footer.append(&page);
    footer.append(&previous);
    footer.append(&next);
    main.append(&footer);
    let actions = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    let reveal = button("Показать архив в Dolphin", None);
    let open = button("Открыть файл", Some("suggested-action"));
    let extract = button("Извлечь файл…", None);
    actions.append(&open);
    actions.append(&extract);
    actions.append(&reveal);
    main.append(&actions);
    outer.append(&sidebar);
    outer.append(&gtk::Separator::new(gtk::Orientation::Vertical));
    let space =
        space_view::SpaceView::new(&window, &sidebar, snapshots, database.clone(), disk_store);
    pages.add_titled(&main, Some("archives"), "Поиск");
    pages.add_titled(&space.body, Some("space"), "Место на диске");
    outer.append(&pages);
    sidebar_toggle.connect_toggled(move |toggle| sidebar.set_visible(toggle.is_active()));
    outer.set_vexpand(true);
    shell.append(&outer);
    window.set_child(Some(&shell));

    let app = Rc::new(App {
        window,
        pages,
        space,
        search_kind: Cell::new(SearchKind::All),
        filter_all,
        filter_files,
        filter_archives,
        archive_chip,
        archive_filter: Default::default(),
        rebuilding_sources: Cell::new(false),
        db,
        database,
        scratch,
        open_cache,
        source_list,
        report,
        rules,
        device_status,
        device_list,
        refresh_devices,
        drives: Default::default(),
        source_rows: Default::default(),
        scan_button,
        scan_status,
        remove,
        queue: Default::default(),
        scans: Default::default(),
        next_scan: Cell::new(Instant::now()),
        next_mount_check: Cell::new(Instant::now()),
        data_version: Cell::new(0),
        search,
        hits,
        selection,
        results_panel,
        result_actions: actions,
        empty_title,
        empty_detail,
        empty_add,
        search_error: RefCell::new(None),
        page,
        previous,
        next,
        reveal,
        open,
        extract,
        action_running: Cell::new(false),
        offset: Cell::new(0),
        generation: Cell::new(0),
        latest_query,
        rendered: Cell::new(0),
        more: Cell::new(false),
        search_due: Cell::new(None),
        refresh_pending: Cell::new(false),
        requests,
        results,
        shutdown: Cell::new(false),
    });

    app.source_model(None)?;
    app.space.connect_archive({
        let app = Rc::downgrade(&app);
        move |path| {
            if let Some(app) = app.upgrade() {
                app.browse_archive(path);
            }
        }
    });
    app.archive_chip.connect_clicked({
        let app = Rc::downgrade(&app);
        move |_| {
            if let Some(app) = app.upgrade() {
                app.archive_filter.replace(None);
                app.archive_chip.set_visible(false);
                app.filter_all.set_active(true);
                app.schedule_search(true);
                let _ = app.search.grab_focus();
            }
        }
    });
    for (toggle, kind) in [
        (&app.filter_all, SearchKind::All),
        (&app.filter_files, SearchKind::Files),
        (&app.filter_archives, SearchKind::Archives),
    ] {
        toggle.connect_toggled({
            let app = Rc::downgrade(&app);
            move |button| {
                if !button.is_active() {
                    return;
                }
                if let Some(app) = app.upgrade() {
                    app.search_kind.set(kind);
                    if kind != SearchKind::Archives && app.archive_filter.borrow().is_some() {
                        app.archive_filter.replace(None);
                        app.archive_chip.set_visible(false);
                    }
                    app.schedule_search(true);
                }
            }
        });
    }
    app.pages.connect_visible_child_name_notify({
        let app = Rc::downgrade(&app);
        move |pages| {
            if let Some(app) = app.upgrade() {
                if pages.visible_child_name().as_deref() == Some("space")
                    && app.selected_source().is_none()
                {
                    if let Some(row) = app.source_list.row_at_index(1) {
                        app.source_list.select_row(Some(&row));
                    }
                }
            }
        }
    });
    let keys = gtk::EventControllerKey::new();
    keys.connect_key_pressed({
        let app = Rc::downgrade(&app);
        move |_, key, _, state| {
            if key == gtk::gdk::Key::o && state.contains(gtk::gdk::ModifierType::CONTROL_MASK) {
                if let Some(app) = app.upgrade().filter(|app| app.source_list.is_sensitive()) {
                    add_folder(&app);
                    return glib::Propagation::Stop;
                }
            }
            if key == gtk::gdk::Key::f && state.contains(gtk::gdk::ModifierType::CONTROL_MASK) {
                if let Some(app) = app.upgrade() {
                    if app.pages.visible_child_name().as_deref() == Some("space") {
                        app.space.focus_search();
                    } else {
                        let _ = app.search.grab_focus();
                    }
                    return glib::Propagation::Stop;
                }
            }
            glib::Propagation::Proceed
        }
    });
    app.window.add_controller(keys);
    app.update_actions();
    panels::discover(&app);
    app.refresh_devices.connect_clicked(glib::clone!(
        #[weak]
        app,
        move |_| panels::discover(&app)
    ));
    app.rules.connect_clicked(glib::clone!(
        #[weak]
        app,
        move |_| {
            if let Err(e) = panels::edit_rules(&app) {
                app.failure("Не удалось открыть исключения", e);
            }
        }
    ));
    app.report.connect_clicked(glib::clone!(
        #[weak]
        app,
        move |_| {
            if let Err(e) = panels::archive_report(&app) {
                app.failure("Не удалось открыть отчёт", e);
            }
        }
    ));
    for control in [&add, &app.device_status] {
        control.connect_clicked(glib::clone!(
            #[weak]
            app,
            move |_| {
                if app.source_list.is_sensitive() {
                    panels::choose_disks(&app, None);
                }
            }
        ));
    }
    app.empty_add.connect_clicked(move |_| add.emit_clicked());
    app.source_list.connect_row_selected({
        let app = Rc::downgrade(&app);
        move |_, _| {
            if let Some(app) = app.upgrade().filter(|app| !app.rebuilding_sources.get()) {
                app.scope_changed();
            }
        }
    });
    app.remove.connect_clicked({
        let app = Rc::downgrade(&app);
        move |_| {
            let Some(app) = app.upgrade() else { return };
            let Some(id) = app.selected_source() else {
                return;
            };
            let dialog = gtk::AlertDialog::builder()
                .modal(true)
                .message("Убрать источник?")
                .detail("Его записи в индексе и снимки будут удалены. Файлы на диске сохранятся.")
                .buttons(["Отмена", "Убрать"])
                .cancel_button(0)
                .default_button(0)
                .build();
            glib::spawn_future_local(async move {
                if dialog.choose_future(Some(app.parent())).await != Ok(1) {
                    return;
                }
                if let Some(mut job) = app.scans.borrow_mut().remove(&id) {
                    job.stop();
                }
                app.queue.borrow_mut().retain(|queued| *queued != id);
                if let Err(error) = archive_search::catalog::remove_source(&app.db, id)
                    .and_then(|_| app.source_model(None))
                {
                    app.failure("Источник не удалён", error);
                }
            });
        }
    });
    app.scan_button.connect_clicked({
        let app = Rc::downgrade(&app);
        move |_| {
            let Some(app) = app.upgrade() else { return };
            let result = if app.scans.borrow().is_empty() && app.queue.borrow().is_empty() {
                app.all_sources(false)
            } else {
                app.stop_scans();
                Ok(())
            };
            if let Err(error) = result.and_then(|_| app.source_status()) {
                app.failure("Не удалось обновить индекс", error);
            }
        }
    });
    app.search.connect_search_changed({
        let app = Rc::downgrade(&app);
        move |_| {
            if let Some(app) = app.upgrade() {
                app.schedule_search(true);
            }
        }
    });
    app.selection.connect_selected_notify({
        let app = Rc::downgrade(&app);
        move |_| {
            if let Some(app) = app.upgrade() {
                app.update_actions();
            }
        }
    });
    app.previous.connect_clicked({
        let app = Rc::downgrade(&app);
        move |_| {
            if let Some(app) = app.upgrade() {
                app.offset.set((app.offset.get() - PAGE_SIZE).max(0));
                app.schedule_search(false);
            }
        }
    });
    app.next.connect_clicked({
        let app = Rc::downgrade(&app);
        move |_| {
            if let Some(app) = app.upgrade().filter(|app| app.more.get()) {
                app.offset.set(app.offset.get() + PAGE_SIZE);
                app.schedule_search(false);
            }
        }
    });
    app.reveal.connect_clicked({
        let app = Rc::downgrade(&app);
        move |_| {
            if let Some(app) = app.upgrade() {
                show_archive(&app);
            }
        }
    });
    app.open.connect_clicked({
        let app = Rc::downgrade(&app);
        move |_| {
            if let Some(app) = app.upgrade() {
                if let Some(hit) = app.selected_hit() {
                    app.action(hit, None);
                }
            }
        }
    });
    app.extract.connect_clicked({
        let app = Rc::downgrade(&app);
        move |_| {
            if let Some(app) = app.upgrade() {
                if let Some(hit) = app.selected_hit().filter(Hit::is_file) {
                    app.browse_archive(&hit.archive);
                } else {
                    save_dialog(&app);
                }
            }
        }
    });
    view.connect_activate({
        let app = Rc::downgrade(&app);
        move |_, position| {
            if let Some(app) = app.upgrade() {
                app.selection.set_selected(position);
                if app.open.is_sensitive() {
                    if let Some(hit) = app.selected_hit() {
                        app.action(hit, None);
                    }
                }
            }
        }
    });
    app.window.connect_close_request({
        let app = Rc::downgrade(&app);
        move |_| {
            if let Some(app) = app.upgrade() {
                app.shutdown.set(true);
                app.latest_query.store(u64::MAX, Ordering::Relaxed);
                app.stop_scans();
            }
            glib::Propagation::Proceed
        }
    });
    app.window.present();
    let _ = app.search.grab_focus();
    if let Some(detail) = import_warning {
        alert(
            app.parent(),
            "Не удалось перенести одну из старых баз",
            &format!("Исходный файл сохранён. Поиск по архивам доступен.\n{detail}"),
        );
    }
    let state = Rc::clone(&app);
    glib::timeout_add_local(Duration::from_millis(100), move || {
        let app = &state;
        if app.shutdown.get() {
            return ControlFlow::Break;
        }
        let now = Instant::now();
        if let Err(error) = app.tick_scans(now) {
            app.scan_status
                .set_text(&format!("Ошибка индекса: {error}"));
        }
        app.tick_search(now);
        ControlFlow::Continue
    });
    Ok(app)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[track_caller]
    fn wait_until(predicate: impl Fn() -> bool) {
        let context = glib::MainContext::default();
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            while context.pending() {
                context.iteration(false);
            }
            if predicate() {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(predicate(), "GTK window did not reach the expected state");
    }

    fn widget<T: IsA<gtk::Widget> + Clone>(
        root: &impl IsA<gtk::Widget>,
        matches: impl Fn(&T) -> bool,
    ) -> Option<T> {
        let mut queue = VecDeque::from([root.as_ref().clone()]);
        while let Some(next) = queue.pop_front() {
            if let Ok(typed) = next.clone().downcast::<T>() {
                if matches(&typed) {
                    return Some(typed);
                }
            }
            let mut child = next.first_child();
            while let Some(current) = child {
                child = current.next_sibling();
                queue.push_back(current);
            }
        }
        None
    }

    #[track_caller]
    fn preview(window: &impl IsA<gtk::Window>, name: &str) -> Result<()> {
        let window: &gtk::Window = window.as_ref();
        let Some(folder) = std::env::var_os("ARCHIVE_SCOUT_PREVIEWS") else {
            return Ok(());
        };
        let folder = PathBuf::from(folder);
        fs::create_dir_all(&folder)?;
        // A static dialog may not get another frame after its first paint.
        let painted = Rc::new(Cell::new(false));
        window.add_tick_callback({
            let painted = painted.clone();
            move |_, _| {
                painted.set(true);
                ControlFlow::Break
            }
        });
        let paintable = gtk::WidgetPaintable::new(Some(window));
        let rendered = std::cell::OnceCell::new();
        window.queue_draw();
        wait_until(|| {
            if !painted.get() || !window.is_mapped() || window.width() <= 0 || window.height() <= 0
            {
                return false;
            }
            let snapshot = gtk::Snapshot::new();
            paintable.snapshot(&snapshot, window.width() as f64, window.height() as f64);
            snapshot
                .to_node()
                .is_some_and(|node| rendered.set(node).is_ok())
        });
        let node = rendered.into_inner().context("Окно ещё не отрисовано")?;
        window
            .renderer()
            .context("Нет GTK renderer")?
            .render_texture(&node, None)
            .save_to_png(folder.join(name))?;
        Ok(())
    }

    #[test]
    #[ignore = "requires an isolated XDG data directory and Wayland display"]
    fn wayland_results_and_offline_actions() -> Result<()> {
        gtk::init()?;
        let display = gtk::gdk::Display::default().context("Missing Wayland display")?;
        assert_eq!(display.type_().name(), "GdkWaylandDisplay");
        let application = gtk::Application::builder()
            .application_id(APP_ID)
            .flags(gio::ApplicationFlags::NON_UNIQUE)
            .build();
        application.register(gio::Cancellable::NONE)?;
        let app = create_window(&application)?;
        app.next_scan.set(Instant::now() + Duration::from_secs(60));
        assert_eq!(
            app.results_panel.visible_child_name().as_deref(),
            Some("empty")
        );
        assert!(app.empty_add.get_visible());
        assert!(!app.result_actions.get_visible());

        wait_until(|| widget(&app.window, |tabs: &gtk::StackSwitcher| tabs.is_mapped()).is_some());
        wait_until(|| app.refresh_devices.is_sensitive());
        let volume = |path: &str, inside: &str| Disk {
            path: path.into(),
            device: "/dev/nvme0n1p3".into(),
            kind: "btrfs".into(),
            inside: inside.into(),
            mount_id: 1,
            space: Some(archive_search::disk::Space {
                total: 512_000_000_000,
                available: 156_000_000_000,
            }),
        };
        app.drives.replace(vec![Drive {
            name: "Системный SSD · nvme0n1".into(),
            volumes: vec![volume("/", "/root"), volume("/home", "/home")],
            inactive: vec!["/dev/nvme0n1p2".into()],
        }]);
        panels::render_devices(&app);
        let fixture = tempfile::tempdir()?;
        let folder = fixture.path().join("Проекты");
        fs::create_dir(&folder)?;
        let mut zip = zip::ZipWriter::new(File::create(folder.join("documents.zip"))?);
        zip.start_file(
            "Документы/Тест.txt",
            zip::write::SimpleFileOptions::default(),
        )?;
        zip.write_all(b"wayland fixture")?;
        for name in [
            "2025/Отчёт за май.pdf",
            "2025/Отчёт за июнь.pdf",
            "2025/Сверка/Годовой отчёт.pdf",
            "2024/Отчёт за апрель.pdf",
        ] {
            zip.start_file(name, zip::write::SimpleFileOptions::default())?;
            zip.write_all(b"sample")?;
        }
        zip.finish()?;
        app.add_path(archive_search::text_path(&folder)?)?;
        assert_eq!(app.empty_title.text(), "Индексируем файлы и архивы");
        let id = app
            .queue
            .borrow_mut()
            .pop_front()
            .context("Missing source")?;
        let toggle = app.source_rows.borrow()[0].automatic.clone();
        assert!(toggle.is_active());
        toggle.set_active(false);
        app.all_sources(true)?;
        assert!(app.queue.borrow().is_empty());
        app.all_sources(false)?;
        assert_eq!(app.queue.borrow_mut().pop_front(), Some(id));
        toggle.set_active(true);
        app.all_sources(true)?;
        assert_eq!(app.queue.borrow_mut().pop_front(), Some(id));
        let mut archive_db = archive_search::database(&app.database)?;
        let heartbeat = fixture.path().join("heartbeat");
        archive_search::scan(&mut archive_db, id, None, &heartbeat)?;
        app.source_status()?;
        assert_eq!(app.empty_title.text(), "Найдите файл на диске или в архиве");
        app.search.set_text("нет такого файла");
        wait_until(|| app.empty_title.text() == "Ничего не найдено");
        assert!(!app.result_actions.get_visible());
        app.search.set_text("документы/тест");
        wait_until(|| app.hits.n_items() == 1);
        assert_eq!(
            app.results_panel.visible_child_name().as_deref(),
            Some("results")
        );
        assert!(app.result_actions.get_visible());
        app.selection.set_selected(0);
        assert!(app.open.is_sensitive());
        assert!(app.extract.is_sensitive());
        assert!(app.reveal.is_sensitive());
        assert_eq!(app.selected_hit().unwrap().member, "Документы/Тест.txt");

        app.search.set_text("отчет 2025 *.pdf");
        wait_until(|| app.hits.n_items() == 3 && app.rendered.get() == app.generation.get());
        app.selection.set_selected(0);
        preview(&app.window, "search.png")?;

        fs::create_dir(folder.join("Макеты"))?;
        fs::write(folder.join("Макеты/Проект.bin"), vec![0; 48 * 1024])?;
        app.pages.set_visible_child_name("space");
        let scan_button = widget(&app.space.body, |b: &gtk::Button| {
            b.label().as_deref() == Some("Проанализировать диск")
        })
        .unwrap();
        scan_button.emit_clicked();
        wait_until(|| {
            scan_button.get_visible()
                && widget(&app.space.body, |l: &gtk::Label| {
                    l.text() == "documents.zip"
                })
                .is_some()
        });
        fs::write(folder.join("Макеты/Проект.bin"), vec![0; 160 * 1024])?;
        fs::write(folder.join("План работ.txt"), b"sample")?;
        scan_button.emit_clicked();
        wait_until(|| {
            scan_button.get_visible()
                && widget(&app.space.body, |l: &gtk::Label| {
                    l.text() == "План работ.txt"
                })
                .is_some()
        });
        assert!(
            widget(&app.space.body, |label: &gtk::Label| {
                label.has_css_class("title-3") && label.text().starts_with('+')
            })
            .is_some()
        );
        preview(&app.window, "space.png")?;
        let filter = widget(&app.space.body, |_: &gtk::SearchEntry| true).unwrap();
        filter.set_text("проект *.bin");
        wait_until(|| {
            widget(&app.space.body, |l: &gtk::Label| {
                l.text() == "Макеты/Проект.bin"
            })
            .is_some()
        });
        assert!(
            widget(&app.space.body, |l: &gtk::Label| l.text()
                == "План работ.txt")
            .is_none()
        );
        filter.set_text("");
        wait_until(|| {
            widget(&app.space.body, |b: &gtk::Button| {
                b.tooltip_text().as_deref() == Some("Посмотреть содержимое ZIP")
            })
            .is_some()
        });
        let browse = widget(&app.space.body, |b: &gtk::Button| {
            b.tooltip_text().as_deref() == Some("Посмотреть содержимое ZIP")
        })
        .unwrap();
        browse.emit_clicked();
        wait_until(|| app.hits.n_items() == 5 && app.rendered.get() == app.generation.get());
        assert_eq!(app.pages.visible_child_name().as_deref(), Some("archives"));
        assert!(app.archive_chip.get_visible());
        app.archive_chip.emit_clicked();
        let first_member = || {
            app.hits
                .item(0)
                .and_downcast::<glib::BoxedAnyObject>()
                .map(|boxed| boxed.borrow::<Hit>().member.clone())
        };
        archive_search::scan(&mut archive_db, id, None, &heartbeat)?;
        app.search.set_text("план");
        wait_until(|| {
            app.hits.n_items() == 1
                && app.rendered.get() == app.generation.get()
                && first_member().as_deref() == Some("План работ.txt")
        });
        app.selection.set_selected(0);
        let disk_hit = app.selected_hit().unwrap();
        assert!(disk_hit.is_file());
        assert_eq!(disk_hit.member, "План работ.txt");
        assert!(!app.extract.get_visible());
        assert_eq!(
            app.reveal.label().as_deref(),
            Some("Показать файл в Dolphin")
        );
        app.filter_archives.set_active(true);
        wait_until(|| app.empty_title.text() == "Ничего не найдено");
        app.filter_files.set_active(true);
        wait_until(|| {
            app.hits.n_items() == 1
                && app.rendered.get() == app.generation.get()
                && first_member().as_deref() == Some("План работ.txt")
        });
        app.search.set_text("documents.zip");
        wait_until(|| {
            app.hits.n_items() == 1
                && app.rendered.get() == app.generation.get()
                && first_member().as_deref() == Some("documents.zip")
        });
        app.selection.set_selected(0);
        assert!(app.extract.get_visible());
        assert_eq!(app.extract.label().as_deref(), Some("Содержимое ZIP"));
        use std::os::unix::ffi::OsStrExt;
        let legacy = folder.join(std::ffi::OsStr::from_bytes(b"\xee\xf2\xf7\xb8\xf2.zip"));
        fs::rename(folder.join("documents.zip"), &legacy)?;
        archive_search::scan(&mut archive_db, id, None, &heartbeat)?;
        app.search.set_text("отчет.zip");
        wait_until(|| {
            app.hits.n_items() == 1
                && app.rendered.get() == app.generation.get()
                && first_member().as_deref() == Some("отчёт.zip")
        });
        app.selection.set_selected(0);
        assert_eq!(app.selected_hit().unwrap().archive, legacy);
        app.extract.emit_clicked();
        wait_until(|| app.hits.n_items() == 5 && app.rendered.get() == app.generation.get());
        assert_eq!(app.archive_chip.label().as_deref(), Some("отчёт.zip  ×"));
        app.archive_chip.emit_clicked();

        app.filter_all.set_active(true);
        app.search.set_text("документы/тест");
        wait_until(|| {
            app.hits.n_items() == 1
                && app.rendered.get() == app.generation.get()
                && first_member().as_deref() == Some("Документы/Тест.txt")
        });
        app.selection.set_selected(0);
        assert!(app.extract.get_visible());
        assert_eq!(
            app.reveal.label().as_deref(),
            Some("Показать архив в Dolphin")
        );

        fs::rename(folder, fixture.path().join("offline"))?;
        archive_search::scan(&mut archive_db, id, None, &heartbeat)?;
        app.refresh_search();
        wait_until(|| app.selected_hit().is_some_and(|hit| hit.state == OFFLINE));
        assert!(!app.open.is_sensitive());
        assert!(!app.extract.is_sensitive());
        assert_eq!(app.hits.n_items(), 1);
        source_dialog(&app);
        let dialog = gtk::Window::list_toplevels()
            .into_iter()
            .filter_map(|window| window.downcast::<gtk::Window>().ok())
            .find(|window| window.title().as_deref() == Some("Указать путь"))
            .context("Missing manual source dialog")?;
        widget(&dialog, |b: &gtk::Button| {
            b.label().as_deref() == Some("Отмена")
        })
        .unwrap()
        .emit_clicked();
        assert!(!dialog.is_visible());
        let choices = panels::choose_disks(&app, None);
        let all = widget(&choices, |b: &gtk::CheckButton| {
            b.label().as_deref() == Some("Системный SSD · nvme0n1")
        })
        .unwrap();
        all.set_active(true);
        let home = widget(&choices, |b: &gtk::CheckButton| {
            b.label().is_some_and(|s| s.contains("/home"))
        })
        .unwrap();
        assert!(home.is_active());
        preview(&choices, "drives.png")?;
        home.set_active(false);
        assert!(all.is_inconsistent());
        choices.close();
        let demo_id = archive_search::add_source(&app.db, "/")?;
        archive_search::set_automatic(&app.db, demo_id, false)?;
        let mut stats = archive_search::report::Stats {
            files: 184532,
            directories: 12481,
            archives: 347,
            elapsed: Duration::from_millis(38200),
            ..Default::default()
        };
        for path in ["/root", "/var/lib/private"] {
            stats.problem(
                Path::new(path),
                &std::io::Error::from_raw_os_error(libc::EACCES).into(),
            );
        }
        stats.problem(
            Path::new("/opt/sample.zip"),
            &anyhow::anyhow!("Некорректный архив"),
        );
        stats.mount(Path::new("/home"));
        stats.exclude(Path::new("/var/cache"));
        stats.save(&app.db, demo_id)?;
        app.db.execute(
            "INSERT INTO last_scan(source,root,updated) VALUES(?,'/',unixepoch())",
            [demo_id],
        )?;
        archive_search::status(&app.db, demo_id, PARTIAL, &stats.summary())?;
        app.source_model(Some(demo_id))?;
        app.rules.emit_clicked();
        let editor = gtk::Window::list_toplevels()
            .into_iter()
            .filter_map(|window| window.downcast::<gtk::Window>().ok())
            .find(|window| window.title().as_deref() == Some("Исключения из сканирования"))
            .context("Missing rules editor")?;
        let buffer = widget(&editor, |_: &gtk::TextView| true).unwrap().buffer();
        buffer.set_text("/var/cache");
        widget(&editor, |b: &gtk::Button| {
            b.label().as_deref() == Some("Сохранить")
        })
        .unwrap()
        .emit_clicked();
        assert_eq!(
            archive_search::report::exclusions(&app.db, demo_id)?,
            "/var/cache"
        );
        let demo = panels::archive_report(&app)?;
        preview(&demo, "report.png")?;
        demo.close();
        app.window.close();
        Ok(())
    }
}
