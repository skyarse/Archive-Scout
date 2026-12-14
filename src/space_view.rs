use archive_search::snapshots::{Row, Sort, Source, Store};
use archive_search::{disk as scan, snapshots as store};
use gtk::prelude::*;
use gtk::{gio, glib};
use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

fn horizontal(spacing: i32) -> gtk::Box {
    gtk::Box::new(gtk::Orientation::Horizontal, spacing)
}

fn vertical(spacing: i32) -> gtk::Box {
    gtk::Box::new(gtk::Orientation::Vertical, spacing)
}

fn caption(text: &str) -> gtk::Label {
    let label = gtk::Label::new(Some(text));
    label.set_xalign(0.0);
    label
}

fn faded(text: &str) -> gtk::Label {
    let label = caption(text);
    label.add_css_class("dim-label");
    label
}

fn metric(container: &gtk::Box, text: &str) -> gtk::Label {
    let tile = vertical(4);
    tile.add_css_class("metric");
    tile.set_hexpand(true);
    tile.append(&faded(text));
    let value = caption("—");
    value.add_css_class("title-3");
    tile.append(&value);
    container.append(&tile);
    value
}

fn icon_button(icon: &str, title: &str) -> gtk::Button {
    let button = gtk::Button::from_icon_name(icon);
    button.set_tooltip_text(Some(title));
    button.update_property(&[gtk::accessible::Property::Label(title)]);
    button
}

fn right_column(text: &str, chars: i32) -> gtk::Label {
    let label = caption(text);
    label.set_width_chars(chars);
    label.set_xalign(1.0);
    label
}

fn format_size(bytes: u64) -> String {
    glib::format_size_full(bytes, glib::FormatSizeFlags::IEC_UNITS).to_string()
}

fn date(seconds: i64) -> String {
    glib::DateTime::from_unix_local(seconds)
        .and_then(|value| value.format("%d.%m.%Y %H:%M:%S"))
        .map(|value| value.to_string())
        .unwrap_or_else(|_| "—".into())
}

#[derive(Default)]
struct Position {
    folder: PathBuf,
    page: usize,
}

type ArchiveAction = Box<dyn Fn(&Path)>;

pub struct SpaceView {
    pub body: gtk::Box,
    sidebar: gtk::Widget,
    selected_path: RefCell<Option<PathBuf>>,
    selected_source: RefCell<Option<Source>>,
    filter: gtk::SearchEntry,
    on_archive: RefCell<Option<ArchiveAction>>,
    window: gtk::ApplicationWindow,
    database: PathBuf,
    index: PathBuf,
    report: gtk::Button,
    displayed: Cell<Option<i64>>,
    store: Store,
    start: gtk::Button,
    cancel: gtk::Button,
    free: gtk::Label,
    total: gtk::Label,
    scanned: gtk::Label,
    delta: gtk::Label,
    capacity: gtk::ProgressBar,
    dates: gtk::Label,
    status: gtk::Label,
    progress: gtk::ProgressBar,
    previous_complete: gtk::CheckButton,
    view: gtk::DropDown,
    sort: gtk::DropDown,
    up: gtk::Button,
    path: gtk::Label,
    list: gtk::ListBox,
    scroller: gtk::ScrolledWindow,
    empty: gtk::Label,
    page_label: gtk::Label,
    prev: gtk::Button,
    next: gtk::Button,
    busy: RefCell<Option<Arc<AtomicBool>>>,
    position: RefCell<Position>,
    view_request: Arc<AtomicU64>,
    queries: mpsc::Sender<Box<dyn FnOnce() + Send>>,
    space_request: Cell<u64>,
}

impl SpaceView {
    pub fn new(
        window: &gtk::ApplicationWindow,
        sidebar: &impl IsA<gtk::Widget>,
        database: PathBuf,
        index: PathBuf,
        store: Store,
    ) -> Rc<Self> {
        let body = vertical(12);
        body.add_css_class("workspace");
        let controls = horizontal(8);
        let heading = caption("Место на диске");
        heading.add_css_class("page-title");
        heading.set_hexpand(true);
        controls.append(&heading);
        let report = gtk::Button::with_label("Отчёт");
        controls.append(&report);
        let start = gtk::Button::with_label("Проанализировать диск");
        start.set_tooltip_text(Some(
            "Сохранить размеры папок и файлов для сравнения. Данные не копируются.",
        ));
        start.add_css_class("suggested-action");
        let cancel = gtk::Button::with_label("Отменить");
        cancel.set_visible(false);
        controls.append(&start);
        controls.append(&cancel);
        body.append(&controls);

        let summary = vertical(10);
        summary.add_css_class("metrics");
        let metrics = horizontal(12);
        let scanned = metric(&metrics, "Размер источника");
        let delta = metric(&metrics, "Изменение");
        let free = metric(&metrics, "Свободно на диске");
        let total = metric(&metrics, "Ёмкость диска");
        summary.append(&metrics);
        let capacity = gtk::ProgressBar::new();
        capacity.set_tooltip_text(Some("Занято на всём диске"));
        capacity.set_visible(false);
        summary.append(&capacity);
        body.append(&summary);

        let dates = faded("");
        dates.set_wrap(true);
        body.append(&dates);
        let filter = gtk::SearchEntry::builder()
            .placeholder_text("Найти файл во всём снимке")
            .hexpand(true)
            .build();
        body.append(&filter);
        let bar = horizontal(8);
        let up = icon_button("go-up-symbolic", "На уровень выше");
        let path = caption("");
        path.add_css_class("path");
        path.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
        path.set_hexpand(true);
        let view = gtk::DropDown::from_strings(&["Папки и файлы", "Все файлы"]);
        view.update_property(&[gtk::accessible::Property::Label("Вид снимка")]);
        let sort = gtk::DropDown::from_strings(&[
            "По размеру",
            "По изменению",
            "Сначала выросшие",
            "Сначала уменьшившиеся",
        ]);
        sort.update_property(&[gtk::accessible::Property::Label("Сортировка")]);
        bar.append(&up);
        bar.append(&path);
        bar.append(&view);
        bar.append(&sort);
        body.append(&bar);

        let result = vertical(0);
        result.add_css_class("card");
        let columns = horizontal(14);
        columns.add_css_class("list-row");
        columns.add_css_class("column");
        let name = caption("Имя");
        name.set_hexpand(true);
        columns.append(&name);
        columns.append(&right_column("Размер", 12));
        columns.append(&right_column("Изменение", 17));
        let action_label = right_column("", 3);
        action_label.set_margin_end(8);
        columns.append(&action_label);
        result.append(&columns);
        result.append(&gtk::Separator::new(gtk::Orientation::Horizontal));

        let list = gtk::ListBox::new();
        list.set_selection_mode(gtk::SelectionMode::None);
        list.set_show_separators(true);
        list.add_css_class("rich-list");
        let empty = faded("");
        empty.add_css_class("empty");
        empty.set_xalign(0.5);
        empty.set_wrap(true);
        list.set_placeholder(Some(&empty));
        let scroller = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .vexpand(true)
            .child(&list)
            .build();
        result.append(&scroller);
        body.append(&result);

        let footer = horizontal(8);
        let status = faded("");
        status.set_hexpand(true);
        status.set_wrap(true);
        status.add_css_class("progress-info");
        let previous_complete = gtk::CheckButton::with_label("Показать успешный снимок");
        previous_complete.set_visible(false);
        let prev = icon_button("go-previous-symbolic", "Предыдущая страница");
        let next = icon_button("go-next-symbolic", "Следующая страница");
        let page_label = faded("");
        footer.append(&status);
        footer.append(&previous_complete);
        footer.append(&prev);
        footer.append(&page_label);
        footer.append(&next);
        body.append(&footer);
        let progress = gtk::ProgressBar::new();
        progress.set_visible(false);
        body.append(&progress);

        // Only one snapshot query may run at a time. Discard queued work on new input.
        let (queries, requests) = mpsc::channel::<Box<dyn FnOnce() + Send>>();
        std::thread::spawn(move || {
            while let Ok(query) = requests.recv() {
                requests.try_iter().last().unwrap_or(query)();
            }
        });
        let ui = Rc::new(Self {
            window: window.clone(),
            body,
            sidebar: sidebar.clone().upcast(),
            database,
            index,
            report,
            displayed: Cell::new(None),
            store,
            selected_path: Default::default(),
            selected_source: Default::default(),
            filter,
            on_archive: Default::default(),
            start,
            cancel,
            free,
            total,
            scanned,
            delta,
            capacity,
            dates,
            status,
            progress,
            previous_complete,
            view,
            sort,
            up,
            path,
            list,
            scroller,
            empty,
            page_label,
            prev,
            next,
            busy: RefCell::new(None),
            position: RefCell::default(),
            view_request: Default::default(),
            queries,
            space_request: Cell::new(0),
        });
        ui.connect();
        ui.refresh();
        ui
    }

    pub fn focus_search(&self) {
        let _ = self.filter.grab_focus();
    }

    pub fn connect_archive(&self, action: impl Fn(&Path) + 'static) {
        self.on_archive.replace(Some(Box::new(action)));
    }

    pub fn set_source(self: &Rc<Self>, path: Option<PathBuf>) {
        if *self.selected_path.borrow() == path {
            return;
        }
        self.selected_path.replace(path);
        self.filter.set_text("");
        self.position.replace(Position::default());
        self.previous_complete.set_active(false);
        self.status.set_text("");
        self.load_source();
    }

    fn load_source(self: &Rc<Self>) {
        let source = self
            .selected_path
            .borrow()
            .as_ref()
            .map(|path| self.store.source(path))
            .transpose();
        match source {
            Ok(source) => {
                self.selected_source.replace(source.flatten());
            }
            Err(error) => {
                self.selected_source.replace(None);
                self.error("Не удалось прочитать источник", &error.to_string());
            }
        }
        self.refresh_space();
        self.refresh();
    }

    fn connect(self: &Rc<Self>) {
        self.filter.connect_search_changed(glib::clone!(
            #[weak(rename_to = ui)]
            self,
            move |_| {
                ui.position.borrow_mut().page = 0;
                ui.refresh();
            }
        ));
        self.report.connect_clicked(glib::clone!(
            #[weak(rename_to=ui)]
            self,
            move |_| {
                let Some(id) = ui.displayed.get() else { return };
                let text = match ui.store.report(id) {
                    Ok(Some(text)) => text,
                    Ok(None) => "Для этого старого снимка нет подробного отчёта. Повторите анализ."
                        .to_owned(),
                    Err(e) => return ui.error("Не удалось открыть отчёт", &e.to_string()),
                };
                let root = ui.selected_path.borrow().clone().unwrap_or_default();
                super::panels::show_report(
                    ui.window.upcast_ref(),
                    "Отчёт об анализе диска",
                    &format!("{}\n{}\n\n{text}", root.display(), ui.dates.text()),
                    glib::clone!(
                        #[weak]
                        ui,
                        move || ui.start_scan()
                    ),
                );
            }
        ));
        self.start.connect_clicked(glib::clone!(
            #[weak(rename_to = ui)]
            self,
            move |_| ui.start_scan()
        ));
        self.cancel.connect_clicked(glib::clone!(
            #[weak(rename_to = ui)]
            self,
            move |_| {
                if let Some(flag) = ui.busy.borrow().as_ref() {
                    flag.store(true, Ordering::Relaxed);
                    ui.cancel.set_sensitive(false);
                    ui.status.set_text("Отменяю обход…");
                }
            }
        ));
        self.up.connect_clicked(glib::clone!(
            #[weak(rename_to = ui)]
            self,
            move |_| {
                let parent = ui.position.borrow().folder.parent().map(Path::to_path_buf);
                if let Some(parent) = parent {
                    ui.open_folder(parent);
                }
            }
        ));
        self.prev.connect_clicked(glib::clone!(
            #[weak(rename_to = ui)]
            self,
            move |_| {
                let mut position = ui.position.borrow_mut();
                position.page = position.page.saturating_sub(1);
                drop(position);
                ui.refresh();
            }
        ));
        self.next.connect_clicked(glib::clone!(
            #[weak(rename_to = ui)]
            self,
            move |_| {
                ui.position.borrow_mut().page += 1;
                ui.refresh();
            }
        ));
        self.view.connect_selected_notify(glib::clone!(
            #[weak(rename_to = ui)]
            self,
            move |_| {
                ui.position.borrow_mut().page = 0;
                ui.refresh();
            }
        ));
        self.sort.connect_selected_notify(glib::clone!(
            #[weak(rename_to = ui)]
            self,
            move |_| {
                ui.position.borrow_mut().page = 0;
                ui.refresh();
            }
        ));
        self.previous_complete.connect_toggled(glib::clone!(
            #[weak(rename_to = ui)]
            self,
            move |_| {
                *ui.position.borrow_mut() = Position::default();
                ui.refresh();
            }
        ));
        self.window.connect_close_request(glib::clone!(
            #[weak(rename_to = ui)]
            self,
            #[upgrade_or]
            glib::Propagation::Proceed,
            move |_| {
                ui.view_request.fetch_add(1, Ordering::Relaxed);
                if let Some(flag) = ui.busy.borrow().as_ref() {
                    flag.store(true, Ordering::Relaxed);
                }
                glib::Propagation::Proceed
            }
        ));
    }

    fn selected(&self) -> Option<Source> {
        self.selected_source.borrow().clone()
    }

    fn error(&self, title: &str, detail: &str) {
        super::alert(self.window.upcast_ref(), title, detail);
    }

    fn open_folder(self: &Rc<Self>, folder: PathBuf) {
        self.position.replace(Position { folder, page: 0 });
        if self.view.selected() != 0 {
            self.view.set_selected(0);
        } else {
            self.refresh();
        }
    }

    fn refresh_space(self: &Rc<Self>) {
        let request = self.space_request.get().wrapping_add(1);
        self.space_request.set(request);
        self.capacity.set_visible(false);
        self.free.set_text("—");
        self.total.set_text("—");
        let Some(path) = self.selected_path.borrow().clone() else {
            return;
        };
        let known = self.selected().map(|source| source.fingerprint);
        let (send, recv) = mpsc::channel();
        std::thread::spawn(move || {
            let fingerprint = known
                .map(Ok)
                .unwrap_or_else(|| scan::root_key(&path).map(|key| key.fingerprint()));
            let _ = send.send(fingerprint.and_then(|key| scan::space(&path, &key)));
        });
        let ui = Rc::downgrade(self);
        glib::timeout_add_local(Duration::from_millis(60), move || {
            let Some(ui) = ui.upgrade() else {
                return glib::ControlFlow::Break;
            };
            if ui.space_request.get() != request {
                return glib::ControlFlow::Break;
            }
            match recv.try_recv() {
                Ok(Ok(space)) => {
                    ui.free.set_text(&format_size(space.available));
                    ui.total.set_text(&format_size(space.total));
                    if space.total > 0 {
                        let used = space.total.saturating_sub(space.available);
                        ui.capacity.set_fraction(used as f64 / space.total as f64);
                        ui.capacity.set_visible(true);
                    }
                }
                Ok(Err(_)) => ui.free.set_text("Недоступно"),
                Err(mpsc::TryRecvError::Empty) => return glib::ControlFlow::Continue,
                Err(mpsc::TryRecvError::Disconnected) => {}
            }
            glib::ControlFlow::Break
        });
    }

    fn refresh(self: &Rc<Self>) {
        let latest = Arc::clone(&self.view_request);
        let request = latest.fetch_add(1, Ordering::Relaxed) + 1;
        let source = self.selected();
        let has_source = self.selected_path.borrow().is_some();
        let busy = self.busy.borrow().is_some();
        self.start.set_sensitive(has_source && !busy);
        self.displayed.set(None);
        self.report.set_sensitive(false);
        self.filter.set_sensitive(has_source);
        self.prev.set_visible(false);
        self.next.set_visible(false);
        self.page_label.set_visible(false);
        self.prev.set_sensitive(false);
        self.next.set_sensitive(false);
        self.scanned.set_text("—");
        self.delta.set_text("—");
        self.delta.remove_css_class("positive");
        self.delta.remove_css_class("negative");
        self.delta.set_tooltip_text(Some(
            "Для сравнения нужны два полных снимка одного источника",
        ));
        self.dates.set_text("");
        self.dates.set_tooltip_text(None);
        while let Some(child) = self.list.first_child() {
            self.list.remove(&child);
        }
        self.page_label.set_text("");
        self.up.set_sensitive(false);
        self.view.set_sensitive(false);
        self.sort.set_sensitive(false);
        self.previous_complete.set_visible(false);
        self.path.set_text("");
        self.path.set_tooltip_text(None);
        let Some(source) = source else {
            self.empty.set_text(if has_source {
                "Нажмите «Проанализировать диск». Снимок сохранит размеры папок и файлов без копирования данных. Второй снимок покажет изменения."
            } else {
                "Добавьте или выберите диск слева. Анализ покажет размеры папок, а повторная проверка — изменения."
            });
            return;
        };
        let search = self.filter.text().to_string();
        let all_files = self.view.selected() == 1 || !search.trim().is_empty();
        let position = self.position.borrow();
        let folder = (!all_files).then(|| position.folder.clone());
        let page = position.page;
        let displayed_path = folder
            .as_ref()
            .map(|folder| source.path.join(folder))
            .unwrap_or_else(|| source.path.clone());
        let relative = source
            .path
            .parent()
            .and_then(|base| displayed_path.strip_prefix(base).ok())
            .unwrap_or(&displayed_path);
        self.path.set_text(&relative.to_string_lossy());
        self.path
            .set_tooltip_text(Some(&displayed_path.to_string_lossy()));
        self.up.set_sensitive(
            folder
                .as_ref()
                .is_some_and(|folder| !folder.as_os_str().is_empty()),
        );
        let snapshots = match self.store.snapshots(source.id) {
            Ok(snapshots) => snapshots,
            Err(error) => {
                self.empty.set_text(&error.to_string());
                return;
            }
        };
        let viewing_partial = snapshots.partial.is_some()
            && (!self.previous_complete.is_active() || snapshots.current.is_none());
        self.previous_complete
            .set_visible(snapshots.partial.is_some() && snapshots.current.is_some());
        let (displayed, baseline) = if viewing_partial {
            (
                snapshots.partial,
                snapshots.current.or(snapshots.previous_partial),
            )
        } else {
            (snapshots.current, snapshots.previous)
        };
        let Some(current) = displayed else {
            self.empty
                .set_text("Запустите первое сканирование, чтобы увидеть размеры.");
            return;
        };
        self.displayed.set(Some(current.id));
        self.report.set_sensitive(!busy);
        let comparable = baseline
            .as_ref()
            .is_some_and(|prior| prior.scope == current.scope);
        let mut dates = if viewing_partial {
            format!(
                "Неполный снимок {}  ·  Пропущено участков: {}",
                date(current.date),
                current.skipped
            )
        } else {
            format!("Снимок {}", date(current.date))
        };
        if let Some(old) = &baseline {
            let kind = if old.skipped == 0 {
                "успешный"
            } else {
                "неполный"
            };
            dates.push_str(&format!("  ·  Предыдущий {kind} {}", date(old.date)));
        }
        if baseline.is_some() && !comparable {
            dates.push_str("  ·  Изменились точки монтирования или исключения");
        } else if comparable
            && (viewing_partial || baseline.as_ref().is_some_and(|old| old.skipped != 0))
        {
            dates.push_str("  ·  Сравнение доступных данных");
        }
        if let Some(old) = baseline
            .as_ref()
            .filter(|old| comparable && old.skipped == 0 && current.skipped == 0)
        {
            let change = current.bytes - old.bytes;
            let sign = if change > 0 {
                self.delta.add_css_class("positive");
                "+"
            } else if change < 0 {
                self.delta.add_css_class("negative");
                "−"
            } else {
                ""
            };
            self.delta
                .set_text(&format!("{sign}{}", format_size(change.unsigned_abs())));
            self.delta
                .set_tooltip_text(Some("Изменение размера источника с предыдущего снимка"));
        }
        self.dates.set_text(&dates);
        self.dates.set_tooltip_text(current.issue.as_deref());
        self.scanned.set_text(&format_size(current.bytes as u64));
        self.view.set_sensitive(search.trim().is_empty());
        self.sort.set_sensitive(comparable);
        self.empty.set_text("Читаю снимок…");
        let previous = baseline.filter(|_| comparable).map(|snap| snap.id);
        let sort = match self.sort.selected() {
            1 => Sort::Change,
            2 => Sort::Growth,
            3 => Sort::Shrinkage,
            _ => Sort::Size,
        };
        let database = self.database.clone();
        let (send, recv) = mpsc::channel();
        let _ = self.queries.send(Box::new(move || {
            if latest.load(Ordering::Relaxed) != request {
                return;
            }
            let rows = Store::reader(&database).and_then(|store| {
                store.cancel_when(move || latest.load(Ordering::Relaxed) != request);
                store.filtered_rows(current.id, previous, folder.as_deref(), sort, page, &search)
            });
            let _ = send.send(rows);
        }));
        let ui = Rc::downgrade(self);
        glib::timeout_add_local(Duration::from_millis(35), move || {
            let Some(ui) = ui.upgrade() else {
                return glib::ControlFlow::Break;
            };
            if ui.view_request.load(Ordering::Relaxed) != request {
                return glib::ControlFlow::Break;
            }
            match recv.try_recv() {
                Ok(Ok(rows)) => ui.render(&source, rows, all_files, comparable, page),
                Ok(Err(error)) => ui.empty.set_text(&error.to_string()),
                Err(mpsc::TryRecvError::Empty) => return glib::ControlFlow::Continue,
                Err(mpsc::TryRecvError::Disconnected) => {
                    ui.empty.set_text("Не удалось прочитать снимок.")
                }
            }
            glib::ControlFlow::Break
        });
    }

    fn render(
        self: &Rc<Self>,
        source: &Source,
        rows: Vec<Row>,
        all_files: bool,
        comparing: bool,
        page: usize,
    ) {
        self.empty
            .set_text(if self.filter.text().trim().is_empty() {
                "В этой папке нет элементов."
            } else {
                "В снимке нет совпадений. Попробуйте другую часть имени."
            });
        let paged = page > 0 || rows.len() > store::PAGE_SIZE;
        self.prev.set_visible(paged);
        self.next.set_visible(paged);
        self.page_label.set_visible(paged);
        self.prev.set_sensitive(page > 0);
        self.next.set_sensitive(rows.len() > store::PAGE_SIZE);
        if !rows.is_empty() || page > 0 {
            self.page_label.set_text(&(page + 1).to_string());
        }
        self.scroller.vadjustment().set_value(0.0);
        let largest = rows
            .iter()
            .take(store::PAGE_SIZE)
            .filter_map(|row| row.now)
            .max()
            .unwrap_or_default()
            .max(1);
        for row in rows.into_iter().take(store::PAGE_SIZE) {
            let line = horizontal(14);
            line.add_css_class("list-row");
            let item = horizontal(8);
            item.set_hexpand(true);
            let icon = gtk::Image::from_icon_name(if row.directory {
                "folder-symbolic"
            } else {
                "text-x-generic-symbolic"
            });
            item.append(&icon);
            let name = if all_files {
                row.path.as_os_str()
            } else {
                row.path.file_name().unwrap_or(row.path.as_os_str())
            };
            let label = caption(&name.to_string_lossy());
            label.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
            label.set_hexpand(true);
            label.set_tooltip_text(Some(&source.path.join(&row.path).to_string_lossy()));
            if row.directory {
                let button = gtk::Button::builder().child(&label).hexpand(true).build();
                button.add_css_class("flat");
                button.add_css_class("name-action");
                let path = row.path.clone();
                button.connect_clicked(glib::clone!(
                    #[weak(rename_to = ui)]
                    self,
                    move |_| ui.open_folder(path.clone())
                ));
                item.append(&button);
            } else if row.now.is_some()
                && row
                    .path
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("zip"))
            {
                let link = horizontal(6);
                link.append(&label);
                link.append(&gtk::Image::from_icon_name("go-next-symbolic"));
                let open = gtk::Button::builder().child(&link).hexpand(true).build();
                open.add_css_class("flat");
                open.add_css_class("name-action");
                open.set_tooltip_text(Some("Посмотреть содержимое ZIP"));
                let path = source.path.join(&row.path);
                open.connect_clicked(glib::clone!(
                    #[weak(rename_to = ui)]
                    self,
                    move |_| {
                        if let Some(action) = ui.on_archive.borrow().as_ref() {
                            action(&path);
                        }
                    }
                ));
                item.append(&open);
            } else {
                item.append(&label);
            }
            line.append(&item);
            let bytes = row.now.or(row.old).unwrap_or_default() as u64;
            let size = right_column(&format_size(bytes), 12);
            if row.now.is_none() {
                size.add_css_class("dim-label");
                size.set_tooltip_text(Some("Размер в предыдущем снимке"));
            }
            let size_cell = vertical(4);
            size_cell.set_valign(gtk::Align::Center);
            size_cell.append(&size);
            if let Some(now) = row.now {
                let bar = gtk::ProgressBar::new();
                bar.add_css_class("size-bar");
                bar.set_fraction(now as f64 / largest as f64);
                bar.set_tooltip_text(Some("Относительно самого большого элемента на странице"));
                size_cell.append(&bar);
            }
            line.append(&size_cell);

            let delta = row.delta();
            let change = if comparing && !row.certain {
                "Неполные данные".into()
            } else if comparing {
                let prefix = if delta > 0 {
                    "+"
                } else if delta < 0 {
                    "−"
                } else {
                    ""
                };
                match (row.now, row.old) {
                    (Some(_), None) => format!("Новый · +{}", format_size(delta.unsigned_abs())),
                    (None, Some(_)) => format!("Исчез · −{}", format_size(delta.unsigned_abs())),
                    _ if delta != 0 => format!("{prefix}{}", format_size(delta.unsigned_abs())),
                    _ => "—".into(),
                }
            } else {
                "—".into()
            };
            let change = right_column(&change, 17);
            if comparing && row.certain {
                match (row.now, row.old) {
                    (Some(_), None) => {
                        change.set_tooltip_text(Some("Появился после предыдущего снимка"))
                    }
                    (None, Some(_)) => {
                        change.set_tooltip_text(Some("Исчез после предыдущего снимка"))
                    }
                    _ => {}
                }
                if delta > 0 {
                    change.add_css_class("positive");
                } else if delta < 0 {
                    change.add_css_class("negative");
                }
            }
            line.append(&change);
            let show = icon_button("folder-symbolic", "Показать в Dolphin");
            show.add_css_class("flat");
            show.set_tooltip_text(Some(
                "Показать в Dolphin. Для исчезнувшего элемента откроется ближайшая папка.",
            ));
            let source = source.clone();
            show.connect_clicked(glib::clone!(
                #[weak(rename_to = ui)]
                self,
                move |_| ui.show_in_dolphin(&source, &row.path)
            ));
            line.append(&show);
            self.list.append(&line);
        }
    }

    fn show_in_dolphin(self: &Rc<Self>, source: &Source, relative: &Path) {
        let path = match scan::reveal(&source.path, relative, &source.fingerprint) {
            Ok(path) => path,
            Err(error) => return self.error("Не удалось открыть Dolphin", &error.to_string()),
        };
        let method = if path == source.path.join(relative) {
            "ShowItems"
        } else {
            "ShowFolders"
        };
        let uri = gio::File::for_path(path).uri().to_string();
        let ui = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let result = async {
                let bus = gio::bus_get_future(gio::BusType::Session).await?;
                bus.call_future(
                    Some("org.freedesktop.FileManager1"),
                    "/org/freedesktop/FileManager1",
                    "org.freedesktop.FileManager1",
                    method,
                    Some(&(vec![uri], "").to_variant()),
                    None,
                    gio::DBusCallFlags::NONE,
                    5000,
                )
                .await
            }
            .await;
            if let (Err(error), Some(ui)) = (result, ui.upgrade()) {
                ui.error("Не удалось открыть Dolphin", &error.to_string());
            }
        });
    }

    fn start_scan(self: &Rc<Self>) {
        let Some(selected) = self.selected_path.borrow().clone() else {
            return;
        };
        self.start_batch(vec![(selected, None)]);
    }

    pub fn start_batch(self: &Rc<Self>, tasks: Vec<(PathBuf, Option<scan::Disk>)>) {
        if self.busy.borrow().is_some() || tasks.is_empty() {
            return;
        }
        self.report.set_sensitive(false);
        let flag = Arc::new(AtomicBool::new(false));
        self.busy.replace(Some(Arc::clone(&flag)));
        self.sidebar.set_sensitive(false);
        self.start.set_visible(false);
        self.cancel.set_visible(true);
        self.cancel.set_sensitive(true);
        self.status.set_text("Начинаю обход…");
        self.progress.set_visible(true);
        self.progress.pulse();

        let path = self.database.clone();
        let index = self.index.clone();
        let latest = Arc::new(Mutex::new((String::new(), scan::Progress::default())));
        let worker_progress = Arc::clone(&latest);
        let total = tasks.len();
        let (send, recv) = mpsc::channel();
        std::thread::spawn(move || {
            let mut messages = Vec::new();
            let mut saved = false;
            for (i, (selected, disk)) in tasks.into_iter().enumerate() {
                if flag.load(Ordering::Relaxed) {
                    messages.push("Анализ остановлен".into());
                    break;
                }
                let title = format!("{} из {} · {}", i + 1, total, selected.display());
                *worker_progress.lock().unwrap() = (title.clone(), scan::Progress::default());
                let result = Store::open(&path).and_then(|mut store| {
                    if disk.as_ref().is_some_and(|disk| !disk.still_mounted()) {
                        return Err(std::io::Error::other("Диск отключён или изменился").into());
                    }
                    let db = archive_search::database(&index)?;
                    let id = db.query_row(
                        "SELECT id FROM sources WHERE path=?",
                        [archive_search::text_path(&selected)?],
                        |row| row.get(0),
                    )?;
                    let rules = archive_search::report::Rules::parse(
                        &selected,
                        &archive_search::report::exclusions(&db, id)?,
                    )?;
                    let source = match store.source(&selected)? {
                        Some(source) => source,
                        None => {
                            store.add_source(&selected, &path)?;
                            store
                                .source(&selected)?
                                .ok_or_else(|| std::io::Error::other("Источник исчез"))?
                        }
                    };
                    let excluded = scan::directory_identity(path.parent().unwrap())?;
                    store.scan_with_rules(&source, Some(excluded), &rules, &flag, |progress| {
                        worker_progress.lock().unwrap().1 = progress.clone();
                    })
                });
                let message = match result {
                    Ok(report) => {
                        saved = true;
                        format!(
                            "{} · Файлов: {} · {}",
                            report.stats.summary(),
                            report.stats.files,
                            format_size(report.bytes)
                        )
                    }
                    Err(error) => error.to_string(),
                };
                messages.push(if total == 1 {
                    message
                } else {
                    format!("{title}\n{message}")
                });
            }
            let _ = send.send((messages.join("\n\n"), saved));
        });
        let ui = Rc::downgrade(self);
        glib::timeout_add_local(Duration::from_millis(110), move || {
            let Some(ui) = ui.upgrade() else {
                return glib::ControlFlow::Break;
            };
            match recv.try_recv() {
                Ok((text, saved)) => {
                    if total == 1 {
                        ui.finish_scan(&text, saved);
                    } else {
                        ui.finish_scan("Результаты доступны отдельно для каждой точки.", saved);
                        ui.error("Результаты анализа дисков", &text);
                    }
                }
                Err(mpsc::TryRecvError::Disconnected) => ui.finish_scan("Обход прервался.", false),
                Err(mpsc::TryRecvError::Empty) => {
                    ui.progress.pulse();
                    if ui.cancel.is_sensitive() {
                        let progress = latest.lock().unwrap();
                        ui.status.set_text(&format!(
                            "{} · Элементов: {} · {}",
                            progress.0,
                            progress.1.items,
                            format_size(progress.1.bytes)
                        ));
                    }
                    return glib::ControlFlow::Continue;
                }
            }
            glib::ControlFlow::Break
        });
    }

    fn finish_scan(self: &Rc<Self>, message: &str, saved: bool) {
        self.busy.replace(None);
        self.sidebar.set_sensitive(true);
        self.start.set_visible(true);
        self.cancel.set_visible(false);
        self.progress.set_visible(false);
        self.status.set_text(message);
        if saved {
            *self.position.borrow_mut() = Position::default();
            self.previous_complete.set_active(false);
        }
        self.load_source();
    }
}
