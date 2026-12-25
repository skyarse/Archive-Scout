use super::{App, button, label};
use archive_search::{
    disk::{self, Disk, Drive},
    report,
};
use gtk::{glib, prelude::*};
use std::path::Path;
use std::rc::Rc;
use std::time::Duration;

fn panel(parent: &gtk::Window, title: &str) -> (gtk::Window, gtk::Box) {
    let window = gtk::Window::builder()
        .transient_for(parent)
        .destroy_with_parent(true)
        .modal(true)
        .title(title)
        .default_width(670)
        .default_height(480)
        .build();
    let body = gtk::Box::new(gtk::Orientation::Vertical, 12);
    body.add_css_class("workspace");
    body.append(&label(title, Some("page-title")));
    window.set_child(Some(&body));
    let keys = gtk::EventControllerKey::new();
    keys.connect_key_pressed(glib::clone!(
        #[weak]
        window,
        #[upgrade_or]
        glib::Propagation::Proceed,
        move |_, key, _, _| {
            if key == gtk::gdk::Key::Escape {
                window.close();
                return glib::Propagation::Stop;
            }
            glib::Propagation::Proceed
        }
    ));
    window.add_controller(keys);
    (window, body)
}

fn note(body: &gtk::Box, text: &str) {
    let hint = label(text, Some("dim-label"));
    hint.set_wrap(true);
    hint.set_max_width_chars(68);
    body.append(&hint);
}

fn scroll(body: &gtk::Box, child: &impl IsA<gtk::Widget>) {
    body.append(
        &gtk::ScrolledWindow::builder()
            .vexpand(true)
            .hscrollbar_policy(gtk::PolicyType::Never)
            .child(child)
            .build(),
    );
}

fn text_area(body: &gtk::Box, text: &str, editable: bool) -> gtk::TextBuffer {
    let view = gtk::TextView::builder()
        .editable(editable)
        .cursor_visible(editable)
        .wrap_mode(gtk::WrapMode::WordChar)
        .left_margin(14)
        .right_margin(14)
        .top_margin(12)
        .bottom_margin(12)
        .pixels_below_lines(4)
        .build();
    let buffer = view.buffer();
    buffer.set_text(text);
    scroll(body, &view);
    buffer
}

fn actions(window: &gtk::Window, body: &gtk::Box) -> gtk::Box {
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    let close = button("Закрыть", None);
    close.connect_clicked(glib::clone!(
        #[weak]
        window,
        move |_| window.close()
    ));
    row.append(&close);
    body.append(&row);
    row
}

pub fn show_report(
    parent: &gtk::Window,
    title: &str,
    text: &str,
    retry: impl Fn() + 'static,
) -> gtk::Window {
    let (window, body) = panel(parent, title);
    text_area(&body, text, false);
    let row = actions(&window, &body);
    row.set_halign(gtk::Align::End);
    let again = button("Повторить проверку", Some("suggested-action"));
    again.connect_clicked(glib::clone!(
        #[weak]
        window,
        move |_| {
            window.close();
            retry();
        }
    ));
    row.append(&again);
    window.present();
    window
}

pub fn archive_report(app: &Rc<App>) -> anyhow::Result<gtk::Window> {
    let id = app.selected_source();
    let mut sections = Vec::new();
    for source in archive_search::sources(&app.db)? {
        if id.is_some_and(|id| id != source.id) {
            continue;
        }
        let last = source
            .updated
            .and_then(|ts| glib::DateTime::from_unix_local(ts).ok())
            .and_then(|date| date.format("%d.%m.%Y %H:%M").ok());
        let header = if matches!(
            source.state,
            archive_search::OFFLINE | archive_search::PARTIAL
        ) && !source.detail.is_empty()
            && !source.detail.starts_with("Нет доступа:")
            && !source.detail.starts_with("Ошибок:")
        {
            format!("{} · {}", super::status_text(source.state), source.detail)
        } else {
            super::status_text(source.state).to_owned()
        };
        let details = report::read(&app.db, source.id)?
            .unwrap_or_else(|| "Подробного отчёта пока нет. Запустите проверку архивов.".into());
        sections.push(format!(
            "{}\n{header}\nПоследнее обновление: {}\n\n{details}",
            source.path,
            last.as_deref().unwrap_or("—")
        ));
    }
    Ok(show_report(
        app.parent(),
        "Отчёт об индексации",
        &sections.join("\n────────────────────\n\n"),
        glib::clone!(
            #[weak]
            app,
            move || {
                if let Some(id) = id {
                    if !app.scans.borrow().contains_key(&id) && !app.queue.borrow().contains(&id) {
                        app.queue.borrow_mut().push_back(id);
                    }
                } else if let Err(e) = app.all_sources(false) {
                    app.failure("Не удалось начать проверку", e);
                }
            }
        ),
    ))
}

pub fn edit_rules(app: &Rc<App>) -> anyhow::Result<()> {
    let Some(id) = app.selected_source() else {
        return Ok(());
    };
    let path: String = app
        .db
        .query_row("SELECT path FROM sources WHERE id=?", [id], |row| {
            row.get(0)
        })?;
    let rules = report::exclusions(&app.db, id)?;
    let (window, body) = panel(app.parent(), "Исключения из сканирования");
    note(
        &body,
        &format!(
            "Для {path} укажите по одному имени или полному пути в строке. Имя действует на любой глубине. Например, .cache или {}.",
            Path::new(&path).join("Загрузки").display()
        ),
    );
    note(
        &body,
        "Применяются при следующей индексации и анализе места. Файлы останутся на диске. Снимки с разными правилами не сравниваются.",
    );
    let buffer = text_area(&body, &rules, true);
    let row = actions(&window, &body);
    row.set_halign(gtk::Align::End);
    let save = button("Сохранить", Some("suggested-action"));
    save.connect_clicked(glib::clone!(
        #[weak]
        window,
        #[weak]
        app,
        move |_| {
            let text = buffer.text(&buffer.start_iter(), &buffer.end_iter(), false);
            if let Err(e) = report::set_exclusions(&app.db, id, &text) {
                super::alert(&window, "Не удалось сохранить исключения", &e.to_string());
            } else {
                window.close();
            }
        }
    ));
    row.append(&save);
    window.present();
    Ok(())
}

pub fn discover(app: &Rc<App>) {
    app.device_status.set_label("Поиск накопителей…");
    app.refresh_devices.set_sensitive(false);
    let (send, recv) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = send.send(disk::drives());
    });
    let weak = Rc::downgrade(app);
    glib::timeout_add_local(Duration::from_millis(80), move || {
        let Some(app) = weak.upgrade() else {
            return glib::ControlFlow::Break;
        };
        let found = match recv.try_recv() {
            Ok(Ok(found)) => Some(found),
            Err(std::sync::mpsc::TryRecvError::Empty) => return glib::ControlFlow::Continue,
            _ => None,
        };
        app.refresh_devices.set_sensitive(true);
        app.drives.replace(found.unwrap_or_default());
        render_devices(&app);
        glib::ControlFlow::Break
    });
}

pub fn render_devices(app: &Rc<App>) {
    while let Some(child) = app.device_list.first_child() {
        app.device_list.remove(&child);
    }
    let drives = app.drives.borrow();
    app.device_status
        .set_label(&format!("Накопители · {}", drives.len()));
    for (index, drive) in drives.iter().enumerate() {
        let body = gtk::Box::new(gtk::Orientation::Vertical, 4);
        let title = label(&drive.name, Some("source-name"));
        title.set_ellipsize(gtk::pango::EllipsizeMode::End);
        body.append(&title);
        let paths = drive
            .volumes
            .iter()
            .map(|d| d.path.display().to_string())
            .collect::<Vec<_>>()
            .join("   ");
        let info = label(
            if paths.is_empty() {
                "Нет доступных разделов"
            } else {
                &paths
            },
            Some("source-state"),
        );
        info.set_ellipsize(gtk::pango::EllipsizeMode::End);
        body.append(&info);
        if let Some(first) = drive.volumes.first() {
            if drive.volumes.iter().all(|v| v.device == first.device) {
                if let Some(space) = first.space.as_ref().filter(|s| s.total > 0) {
                    let bar = gtk::ProgressBar::new();
                    bar.add_css_class("size-bar");
                    bar.set_fraction(
                        space.total.saturating_sub(space.available) as f64 / space.total as f64,
                    );
                    bar.set_tooltip_text(Some(&format!(
                        "Свободно {} из {}",
                        glib::format_size(space.available),
                        glib::format_size(space.total)
                    )));
                    body.append(&bar);
                }
            }
        }
        let pick = gtk::Button::builder().child(&body).build();
        pick.add_css_class("flat");
        pick.set_tooltip_text(Some(&format!("{}\n{paths}\nВыбрать разделы", drive.name)));
        pick.connect_clicked(glib::clone!(
            #[weak]
            app,
            move |_| {
                choose_disks(&app, Some(index));
            }
        ));
        app.device_list.append(&pick);
    }
}

fn drive_card(
    drive: &Drive,
    selected: bool,
    choices: &mut Vec<(gtk::CheckButton, Disk)>,
) -> gtk::Box {
    let card = gtk::Box::new(gtk::Orientation::Vertical, 7);
    card.add_css_class("metrics");
    let all = gtk::CheckButton::with_label(&drive.name);
    all.add_css_class("source-name");
    all.set_sensitive(!drive.volumes.is_empty());
    all.set_tooltip_text(Some("Выбрать все доступные разделы и подтома диска"));
    card.append(&all);
    let rows = gtk::Box::new(gtk::Orientation::Vertical, 5);
    rows.set_margin_start(24);
    card.append(&rows);
    let mut children = Vec::new();
    let mut displayed = std::collections::HashSet::new();
    for disk in &drive.volumes {
        let check = gtk::CheckButton::with_label(&disk.description());
        rows.append(&check);
        if let Some(space) = disk
            .space
            .as_ref()
            .filter(|_| displayed.insert(&disk.device))
        {
            let usage = gtk::Box::new(gtk::Orientation::Horizontal, 10);
            usage.set_margin_start(25);
            let bar = gtk::ProgressBar::new();
            bar.set_hexpand(true);
            if space.total > 0 {
                bar.set_fraction(
                    space.total.saturating_sub(space.available) as f64 / space.total as f64,
                );
            }
            usage.append(&bar);
            usage.append(&label(
                &format!(
                    "Свободно {} из {}",
                    glib::format_size(space.available),
                    glib::format_size(space.total)
                ),
                Some("dim-label"),
            ));
            rows.append(&usage);
        }
        choices.push((check.clone(), disk.clone()));
        children.push(check);
    }
    for inactive in &drive.inactive {
        note(
            &rows,
            &format!("{inactive} · нет доступной точки монтирования"),
        );
    }
    let changing = Rc::new(std::cell::Cell::new(false));
    for child in &children {
        let siblings = children.iter().map(|b| b.downgrade()).collect::<Vec<_>>();
        let changing = changing.clone();
        child.connect_toggled(glib::clone!(
            #[weak]
            all,
            move |_| {
                if changing.replace(true) {
                    return;
                }
                let n = siblings
                    .iter()
                    .filter_map(|b| b.upgrade())
                    .filter(|b| b.is_active())
                    .count();
                all.set_inconsistent(n > 0 && n < siblings.len());
                all.set_active(n == siblings.len());
                changing.set(false);
            }
        ));
    }
    all.connect_toggled(move |check| {
        if changing.replace(true) {
            return;
        }
        check.set_inconsistent(false);
        for b in &children {
            b.set_active(check.is_active());
        }
        changing.set(false);
    });
    all.set_active(selected && !drive.volumes.is_empty());
    card
}

pub fn choose_disks(app: &Rc<App>, selected: Option<usize>) -> gtk::Window {
    let (window, body) = panel(app.parent(), "Диски и папки");
    note(
        &body,
        "Выберите диск целиком или отдельные разделы. Например, / и /home проверяются отдельно, даже если подтома Btrfs делят место. При добавлении запускается индексация файлов и архивов (ZIP, 7z, RAR, TAR). Анализ дополнительно сохраняет размеры файлов и папок.",
    );
    let list = gtk::Box::new(gtk::Orientation::Vertical, 10);
    let mut choices = Vec::new();
    for (i, drive) in app.drives.borrow().iter().enumerate() {
        list.append(&drive_card(drive, selected == Some(i), &mut choices));
    }
    if choices.is_empty() {
        note(
            &list,
            if app.refresh_devices.is_sensitive() {
                "Нет доступных дисков. Можно выбрать папку или указать путь вручную."
            } else {
                "Идёт поиск дисков. Откройте список после завершения поиска или выберите папку вручную."
            },
        );
    }
    scroll(&body, &list);
    let row = actions(&window, &body);
    let folder = button("Выбрать папку…", None);
    folder.connect_clicked(glib::clone!(
        #[weak]
        window,
        #[weak]
        app,
        move |_| {
            window.close();
            super::add_folder(&app);
        }
    ));
    row.append(&folder);
    let manual = button("Указать путь", None);
    manual.connect_clicked(glib::clone!(
        #[weak]
        window,
        #[weak]
        app,
        move |_| {
            window.close();
            super::source_dialog(&app);
        }
    ));
    row.append(&manual);
    for (name, analyse) in [("Добавить", false), ("Добавить и проанализировать", true)]
    {
        let add = button(name, analyse.then_some("suggested-action"));
        add.set_sensitive(!choices.is_empty());
        let checks = choices.clone();
        add.connect_clicked(glib::clone!(
            #[weak]
            window,
            #[weak]
            app,
            move |_| {
                let selected = checks
                    .iter()
                    .filter(|(check, _)| check.is_active())
                    .map(|(_, d)| d.clone())
                    .collect::<Vec<_>>();
                if selected.is_empty() {
                    super::alert(
                        &window,
                        "Выберите диск или раздел",
                        "Отметьте нужные строки в списке.",
                    );
                    return;
                }
                if let Err(e) = app.add_volumes(selected, analyse) {
                    super::alert(&window, "Не удалось добавить диски", &e.to_string());
                    return;
                }
                window.close();
            }
        ));
        row.append(&add);
    }
    window.present();
    window
}
